#[cfg(not(any(
    target_os = "macos",
    target_os = "linux",
    all(windows, target_arch = "x86_64", target_env = "msvc")
)))]
compile_error!("Boubou supports macOS, Linux and Windows x64 MSVC.");

#[cfg(target_os = "macos")]
mod clone;
mod models;

use anyhow::{Context, Result};
use boubou_runtime::Cancelled;
#[cfg(unix)]
use boubou_runtime::voices::{self as library, quality};
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use std::{
    io::{self, Write},
    path::PathBuf,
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
    #[cfg(unix)]
    /// The folder of cloned voices for this command. `voices --folder` chooses one for good.
    #[arg(long, global = true, env = "BOUBOU_VOICES_DIR")]
    voices_dir: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Action>,
}

#[derive(Subcommand)]
enum Action {
    /// List the models that pull and doctor take. Apps discover every model at /v1/models.
    List,
    /// Run the local server for apps.
    Serve(models::Serve),
    #[cfg(target_os = "macos")]
    /// Clone a voice on a page in your browser, from a recording or a clip. It stays on this
    /// Mac. boubou voices lists the commands that use it.
    Clone,
    #[cfg(unix)]
    /// List the voices you cloned, the commands that use them, and the folder that keeps them.
    Voices {
        /// Inspect one clone's language, reader, local ID and revision without changing
        /// the library. Add --json for machine-readable output. Inspection grants no access.
        #[arg(long, value_name = "NAME", conflicts_with_all = [
            "folder", "export", "import", "names", "check"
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
        /// Answer in JSON.
        #[arg(long)]
        json: bool,
    },
    /// Download and verify the selected model and what runs it.
    Pull {
        #[command(flatten)]
        model: models::Selection,
        /// Use cached assets only. Never download.
        #[arg(long)]
        offline: bool,
    },
    /// Show the selected model and verify its cached files without networking.
    Doctor(models::Selection),
}

fn main() {
    #[cfg(unix)]
    boubou_runtime::progress::listen(|label| {
        let _ = writeln!(io::stderr(), "{label}");
    });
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

fn interrupted() -> Result<Arc<AtomicBool>> {
    let stopped = Arc::new(AtomicBool::new(false));
    let flag = stopped.clone();
    ctrlc::set_handler(move || flag.store(true, Ordering::SeqCst))?;
    Ok(stopped)
}

fn run() -> Result<()> {
    let cli = Cli::from_arg_matches(&command_line().get_matches()).unwrap_or_else(|e| e.exit());
    let Some(command) = cli.command else {
        command_line().print_help()?;
        println!();
        return Ok(());
    };
    #[cfg(unix)]
    let voices_dir = cli.voices_dir;
    #[cfg(unix)]
    if let Action::Voices {
        inspect: Some(name),
        json,
        ..
    } = &command
    {
        return library::inspect(voices_dir, name, *json);
    }
    let cache = cli
        .cache_dir
        .or_else(|| {
            dirs::cache_dir().map(|p| p.join(if cfg!(windows) { "BouBou" } else { "boubou" }))
        })
        .context("Cannot find a cache directory. Set BOUBOU_HOME or --cache-dir.")?;
    match command {
        Action::List => {
            for model in models::supported() {
                println!("{}", model.id());
            }
            Ok(())
        }
        Action::Serve(serve) => serve.run(&cache),
        Action::Pull { model, offline } => models::pull(model, &cache, offline),
        Action::Doctor(model) => models::doctor(model, &cache),
        #[cfg(target_os = "macos")]
        Action::Clone => crate::clone::clone(&cache, &library::open(voices_dir)?),
        #[cfg(unix)]
        Action::Voices {
            check: Some(wav),
            json,
            ..
        } => quality::command(&wav, None, None, json),
        #[cfg(unix)]
        Action::Voices {
            folder,
            export,
            import,
            names,
            json,
            ..
        } => library::command(
            &library::open(voices_dir)?,
            folder,
            export,
            import,
            &names,
            json,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pull_and_doctor_take_every_listed_model_and_need_one() {
        for command in ["pull", "doctor"] {
            for listed in models::supported() {
                let cli = Cli::try_parse_from(["boubou", command, listed.id()]).unwrap();
                let (Some(Action::Pull { model, .. }) | Some(Action::Doctor(model))) = cli.command
                else {
                    unreachable!()
                };
                assert_eq!(model.resolve().unwrap().id(), listed.id());
            }
            assert!(Cli::try_parse_from(["boubou", command]).is_err());
            assert!(Cli::try_parse_from(["boubou", command, "other"]).is_err());
        }
    }

    #[cfg(unix)]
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
        assert!(serve.offline && serve.headless, "{line:?}");
    }
}
