//! `boubou` on macOS and Linux: serves models to apps, prepares and checks them, and keeps cloned
//! voices.

use crate::{
    models::{self, Model},
    progress,
};
use anyhow::{Context, Result, ensure};
use boubou_runtime::{
    Cancelled, profiles,
    progress::Part,
    voices::{self as library, quality},
};
use boubou_server::host as modular;
use clap::{
    CommandFactory, FromArgMatches, Parser, Subcommand,
    builder::{PossibleValuesParser, TypedValueParser},
};
use std::{
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

#[derive(Parser)]
#[command(
    name = "boubou",
    version,
    about = "Run voice AI locally with open-source models. Bring it to any device with one command."
)]
struct Cli {
    /// Storage for pinned models and inference binaries.
    #[arg(long, global = true, env = "BOUBOU_HOME")]
    cache_dir: Option<PathBuf>,
    /// The folder of cloned voices for this command. `voices --folder` chooses one for good.
    #[arg(long, global = true, env = "BOUBOU_VOICES_DIR")]
    voices_dir: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Action>,
}

pub(crate) fn model_parser() -> impl TypedValueParser<Value = Model> {
    PossibleValuesParser::new(models::supported().map(Model::id)).map(|id| {
        models::supported()
            .find(|model| model.id() == id)
            .expect("validated model ID")
    })
}

#[derive(Subcommand)]
enum Action {
    /// List the models that pull and doctor take. Apps discover every model at /v1/models.
    List,
    /// Run the local server for apps.
    Serve(models::Serve),
    /// Clone a voice on a page in your browser, from a recording or a clip. It stays on this
    /// Mac. boubou voices lists the commands that use it.
    Clone,
    /// List the voices you cloned, the commands that use them, and the folder that keeps them.
    Voices {
        /// Inspect one clone's language, reader, local ID and revision without changing
        /// the library. Add --json for machine-readable output. Inspection grants no access.
        #[arg(long, value_name = "NAME", conflicts_with_all = [
            "folder", "export", "import", "names", "check", "words", "heard", "prepare"
        ])]
        inspect: Option<String>,
        /// Keep voices in this folder from now on, and move them there.
        #[arg(long)]
        folder: Option<PathBuf>,
        /// Write the voices NAMES names, or all of them, to a zip file.
        #[arg(long, value_name = "ZIP", conflicts_with = "folder")]
        export: Option<PathBuf>,
        /// Add the voices in a zip file. A voice whose name is taken gets the next free one.
        #[arg(long, value_name = "ZIP", conflicts_with_all = ["folder", "export"])]
        import: Option<PathBuf>,
        #[arg(requires = "export")]
        names: Vec<String>,
        /// Say whether a WAV recording will clone well, and what to fix.
        #[arg(long, value_name = "WAV", conflicts_with_all = ["folder", "export", "import"])]
        check: Option<PathBuf>,
        /// The words the recording should say, and the words Whisper heard, for --check.
        #[arg(long, requires = "check", hide = true)]
        words: Option<String>,
        #[arg(long, requires = "words", hide = true)]
        heard: Option<String>,
        /// Answer in JSON, as the clone page reads it.
        #[arg(long, hide = true)]
        json: bool,
        /// Download VoxCPM2 or OmniVoice, which read voices cloned in languages Qwen3-TTS does not
        /// speak, as the clone page asks when such a voice first speaks.
        #[arg(long, hide = true, value_parser = [modular::VOXCPM, modular::OMNIVOICE],
              conflicts_with_all = ["folder", "export", "import", "check"])]
        prepare: Option<String>,
    },
    /// Download and verify the selected model and what runs it.
    Pull {
        #[arg(value_parser = model_parser())]
        model: Model,
        /// Use cached assets only. Never download.
        #[arg(long)]
        offline: bool,
    },
    /// Show the selected model and verify its cached files without networking.
    Doctor {
        #[arg(value_parser = model_parser())]
        model: Model,
    },
}

pub fn main() {
    progress::listen();
    let code = match run() {
        Ok(()) => 0,
        Err(error) if error.is::<Cancelled>() => 130,
        Err(error) => {
            // The terminal may already be gone; printing must not panic on the way out.
            let _ = writeln!(io::stderr(), "\nboubou: {error:#}");
            1
        }
    };
    if code != 0 {
        std::process::exit(code);
    }
}

/// The command line, whose help and usage name what the user types to start Boubou.
fn command_line() -> clap::Command {
    Cli::command().bin_name("boubou")
}

/// Ctrl+C at the command line. The handler is process-wide, so it is installed once and each
/// command shares its flag. A caller that owns its own lifetime passes its own stop flag instead.
pub(crate) fn interrupted() -> Result<Arc<AtomicBool>> {
    static FLAG: std::sync::Mutex<Option<Arc<AtomicBool>>> = std::sync::Mutex::new(None);
    shared_flag(&FLAG, |flag| {
        ctrlc::set_handler(move || flag.store(true, Ordering::SeqCst))?;
        Ok(())
    })
}

/// The flag in `slot`, installing its only source the first time.
fn shared_flag(
    slot: &std::sync::Mutex<Option<Arc<AtomicBool>>>,
    install: impl FnOnce(Arc<AtomicBool>) -> Result<()>,
) -> Result<Arc<AtomicBool>> {
    let mut slot = slot.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(flag) = &*slot {
        return Ok(flag.clone());
    }
    let flag = Arc::new(AtomicBool::new(false));
    install(flag.clone())?;
    *slot = Some(flag.clone());
    Ok(flag)
}

/// A service manager's stop request is how a service is meant to end.
pub(crate) fn stopped_cleanly(result: Result<()>) -> Result<()> {
    result.or_else(|error| {
        if error.is::<Cancelled>() {
            Ok(())
        } else {
            Err(error)
        }
    })
}

fn run() -> Result<()> {
    let cli = Cli::from_arg_matches(&command_line().get_matches()).unwrap_or_else(|e| e.exit());
    let Some(command) = cli.command else {
        command_line().print_help()?;
        println!();
        return Ok(());
    };
    let (cache_dir, voices_dir) = (cli.cache_dir, cli.voices_dir);
    if let Action::Voices {
        inspect: Some(name),
        json,
        ..
    } = &command
    {
        return library::inspect(voices_dir, name, *json);
    }
    let cache = cache_dir
        .or_else(|| dirs::cache_dir().map(|p| p.join("boubou")))
        .context("Cannot find a cache directory. Set BOUBOU_HOME or --cache-dir.")?;
    if matches!(command, Action::Clone | Action::Voices { .. }) {
        library::open(voices_dir)?;
    }
    match command {
        Action::List => {
            for model in models::supported() {
                println!("{}", model.id());
            }
            Ok(())
        }
        Action::Serve(serve) => serve.run(&cache),
        Action::Pull { model, offline } => models::pull(model, &cache, offline),
        Action::Doctor { model } => models::doctor(model, &cache),
        Action::Clone => {
            ensure!(
                cfg!(target_os = "macos") && modular::packaged(),
                "Cloning a voice needs Qwen3-TTS, on a Mac with Apple silicon."
            );
            let clone = profiles::Model(modular::CLONE);
            let voices = modular::Voices::local(clone.id(), None, &cache);
            let command = "boubou clone".to_owned();
            let _checklist = checklist(command, clone, &voices, &cache, true, None);
            crate::clone::clone(&cache, &library::folder(&cache), &voices)
        }
        Action::Voices {
            prepare: Some(profile),
            ..
        } => modular::prepare(&profile, &modular::Voices::default(), &cache, false).map(drop),
        Action::Voices {
            check: Some(wav),
            words,
            heard,
            json,
            ..
        } => quality::command(&wav, words.as_deref(), heard.as_deref(), json),
        Action::Voices {
            folder,
            export,
            import,
            names,
            json,
            ..
        } => library::command(
            &library::folder(&cache),
            folder,
            export,
            import,
            &names,
            json,
        ),
    }
}

/// The startup checklist for a packaged profile on a terminal. Its first step names this computer
/// and compares its memory with the model's estimate, before anything is downloaded.
pub(crate) fn checklist(
    command: String,
    model: profiles::Model,
    voices: &modular::Voices,
    cache: &Path,
    start: bool,
    extra: Option<Part>,
) -> Option<progress::Checklist> {
    const GIB: f64 = (1u64 << 30) as f64;
    let mut parts = modular::parts(model.id(), voices, cache).unwrap_or_default();
    parts.extend(extra);
    #[cfg(target_os = "macos")]
    let os = modular::macos_version().map_or_else(
        |_| "macOS".to_owned(),
        |(major, minor, patch)| format!("macOS {major}.{minor}.{patch}"),
    );
    #[cfg(not(target_os = "macos"))]
    let os = "Linux".to_owned();
    let arch = match std::env::consts::ARCH {
        "aarch64" if cfg!(target_os = "macos") => "Apple Silicon",
        "aarch64" => "arm64",
        "x86_64" => "x86-64",
        other => other,
    };
    let mut check = format!("{os} · {arch}");
    if let (Some(needs), Some(memory)) = (model.memory_gib(), profiles::memory()) {
        let memory = memory as f64 / GIB;
        check.push_str(&format!(
            " · {memory:.0} GiB memory · needs about {needs} GiB"
        ));
        if memory < (needs + 2) as f64 {
            check.push_str(" · may be slow or fail to start");
        }
    }
    progress::Checklist::begin(command, check, parts, start)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_stop_source_is_installed_once_and_every_caller_shares_its_flag() {
        let slot = std::sync::Mutex::new(None);
        let mut installs = 0;
        assert!(
            shared_flag(&slot, |_| {
                installs += 1;
                anyhow::bail!("refused")
            })
            .is_err()
        );
        let first = shared_flag(&slot, |_| {
            installs += 1;
            Ok(())
        })
        .unwrap();
        let second = shared_flag(&slot, |_| unreachable!("installed twice")).unwrap();
        assert_eq!(installs, 2, "a failed install is retried");
        assert!(Arc::ptr_eq(&first, &second));
        first.store(true, Ordering::SeqCst);
        let stopped = boubou_runtime::check_cancel(&second).unwrap_err();
        assert!(stopped.is::<Cancelled>());
    }

    #[test]
    fn pull_and_doctor_take_every_listed_model_and_need_one() {
        for command in ["pull", "doctor"] {
            for listed in models::supported() {
                let cli = Cli::try_parse_from(["boubou", command, listed.id()]).unwrap();
                let (Some(Action::Pull { model, .. }) | Some(Action::Doctor { model })) =
                    cli.command
                else {
                    unreachable!()
                };
                assert_eq!(model.id(), listed.id());
            }
            assert!(Cli::try_parse_from(["boubou", command]).is_err());
            assert!(Cli::try_parse_from(["boubou", command, "other"]).is_err());
        }
    }

    #[test]
    fn the_example_service_file_starts_a_headless_offline_serve() {
        // Each file is for one platform, whose own command line has to accept it.
        let line: Vec<_> = if cfg!(target_os = "macos") {
            let plist = include_str!("service/com.runboubou.boubou.plist");
            let (_, arguments) = plist.split_once("<key>ProgramArguments</key>").unwrap();
            let (arguments, _) = arguments.split_once("</array>").unwrap();
            arguments
                .split("<string>")
                .skip(1)
                .map(|item| item.split_once("</string>").unwrap().0)
                .collect()
        } else {
            include_str!("service/boubou.service")
                .lines()
                .find_map(|line| line.strip_prefix("ExecStart="))
                .unwrap()
                .split_whitespace()
                .collect()
        };
        assert!(line[0].ends_with("/boubou"), "{line:?}");
        let cli = Cli::try_parse_from(&line).unwrap();
        let Some(Action::Serve(serve)) = cli.command else {
            panic!("{line:?}")
        };
        assert!(serve.offline && serve.listen.headless, "{line:?}");
    }
}
