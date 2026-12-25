//! `boubou` on macOS and Linux: serves a model to apps, prepares and checks models, and keeps
//! cloned voices.

use crate::{
    listener::{self, Listen},
    progress, serve,
};
use anyhow::{Context, Result, ensure};
use boubou_runtime::{
    Cancelled,
    profiles::{self, Model},
    voices::{self as library, quality},
};
use boubou_server::host as modular;
use clap::{
    CommandFactory, FromArgMatches, Parser, Subcommand,
    builder::{PossibleValuesParser, TypedValueParser},
};
use crossterm::terminal;
use std::{
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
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

/// The operations that `serve --apis` names, in any order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ServeApis {
    realtime: bool,
    speech: bool,
    transcription: bool,
}

impl std::str::FromStr for ServeApis {
    type Err = String;

    fn from_str(list: &str) -> Result<Self, String> {
        let mut apis = Self::default();
        for name in list.split(',') {
            let named = match name {
                "realtime" => &mut apis.realtime,
                "speech" => &mut apis.speech,
                "transcription" => &mut apis.transcription,
                _ => {
                    return Err(
                        "list realtime, speech and transcription, as in realtime,speech".into(),
                    );
                }
            };
            if std::mem::replace(named, true) {
                return Err(format!("{name} is listed twice"));
            }
        }
        Ok(apis)
    }
}

impl std::fmt::Display for ServeApis {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let names = [
            (self.realtime, "realtime"),
            (self.speech, "speech"),
            (self.transcription, "transcription"),
        ];
        let named: Vec<_> = names
            .iter()
            .filter(|(on, _)| *on)
            .map(|(_, name)| *name)
            .collect();
        f.write_str(&named.join(","))
    }
}

/// The model IDs this build serves. A test build has no package beside it, so it takes the
/// catalog's.
fn model_ids() -> Vec<&'static str> {
    if cfg!(test) {
        return profiles::catalog().profiles.clone();
    }
    Model::all().map(Model::id).collect()
}

fn model_parser() -> impl TypedValueParser<Value = Model> {
    let ids = model_ids();
    PossibleValuesParser::new(ids.clone()).map(move |id| {
        let known = ids.iter().copied().find(|known| *known == id);
        Model(known.expect("validated model ID"))
    })
}

#[derive(Subcommand)]
enum Action {
    /// List supported model IDs.
    List,
    /// Run the local server for apps, or talk with a model through a browser page, on this
    /// computer or a phone on the same Wi-Fi.
    Serve {
        /// The model to talk with. Without one, Boubou runs as a service for apps on this
        /// computer, as with --headless, and loads no model at start.
        #[arg(value_parser = model_parser())]
        model: Option<Model>,
        /// Offer only these API operations: realtime, speech and transcription, separated by
        /// commas. Lists with realtime work with any preset that has a voice API and any built-in
        /// voice. Without realtime, no language model is loaded, on Apple Silicon or x86-64 Linux
        /// only: use pocket-tts:english_2026-10, or the Whisper preset for transcription alone on
        /// Apple Silicon.
        #[arg(long, value_name = "LIST")]
        apis: Option<ServeApis>,
        /// Use cached assets only. Never download.
        #[arg(long)]
        offline: bool,
        #[command(flatten)]
        listen: Listen,
        /// Use a built-in voice for apps and phones. With a cloned voice, only model listing
        /// and file transcription are available. Qwen3-TTS has aiden, ryan, ono_anna,
        /// sohee, vivian, serena, uncle_fu, dylan and eric; Kokoro has af_heart, ef_dora,
        /// jf_alpha and 51 more, each speaking the language its first letter names; KittenTTS
        /// has bella, jasper, luna, bruno, rosie, hugo, kiki and leo; Supertonic has m1 to m5
        /// and f1 to f5; Pocket TTS has alba, marius, lola and 24 more, each speaking the
        /// config's language; Phonon has zoey, miles, old-mortlake and 34 more.
        #[arg(long)]
        voice: Option<String>,
        /// Also let every app with the key read text aloud in this cloned voice, until you press
        /// W or Boubou stops. Apps see a random ID instead of its name. Needs a Qwen3-TTS model
        /// on Apple Silicon.
        #[arg(long, value_name = "NAME")]
        share_voice: Option<String>,
        /// The language to talk in, as a code such as fr, for a model whose voices speak
        /// several: Supertonic, in 24 European languages, and Qwen3-TTS, in zh, en, ja, ko, de,
        /// fr, ru, pt, es and it.
        #[arg(long)]
        language: Option<String>,
        /// Prepare the optional local action model (about 600 MB). Sessions must still opt in.
        #[arg(long)]
        decision_model: bool,
        /// Speech-to-speech options that replace a modular model's own, such as
        /// `--stt mlx-audio-whisper`. Put them after Boubou's options.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        pipeline: Vec<String>,
    },
    /// Clone a voice on a page in your browser, from a recording or a clip. It stays on this
    /// Mac. boubou voices lists the commands that use it.
    Clone,
    /// List the voices you cloned, the commands that use them, and the folder that keeps them.
    Voices {
        /// Inspect one clone's language, reader, terms, local ID and revision without changing
        /// the library. Add --json for machine-readable output. Inspection grants no access.
        #[arg(long, value_name = "NAME", conflicts_with_all = [
            "folder", "export", "import", "names", "check", "words", "heard",
            "accept_noncommercial", "yes", "prepare"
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
        /// Read OmniVoice's noncommercial terms and accept them, so the voices it reads can speak.
        #[arg(long, conflicts_with_all = ["folder", "export", "import", "check"])]
        accept_noncommercial: bool,
        /// Accept without asking again, as the clone page does after its own box is ticked.
        #[arg(long, hide = true, requires = "accept_noncommercial")]
        yes: bool,
        /// Download VoxCPM2 or OmniVoice, which read voices cloned in languages Qwen3-TTS does not
        /// speak, as the clone page asks when such a voice first speaks.
        #[arg(long, hide = true, value_parser = [modular::VOXCPM, modular::OMNIVOICE],
              conflicts_with_all = ["folder", "export", "import", "check", "accept_noncommercial"])]
        prepare: Option<String>,
    },
    /// Download and verify the selected model and its inference backend.
    Pull {
        #[arg(value_parser = model_parser())]
        model: Model,
        #[arg(long)]
        offline: bool,
    },
    /// Show the selected profile and verify cached assets without networking.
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

/// What `boubou serve` prints once it is ready, and how it waits: see [`listener`].
struct Listener;

impl modular::Front for Listener {
    fn announce(&self, door: &serve::Door) -> Result<()> {
        listener::announce(door)
    }

    fn wait(
        &self,
        door: &serve::Door,
        stopped: &AtomicBool,
        idle: &mut dyn FnMut() -> Result<()>,
    ) -> Result<()> {
        listener::wait(door, stopped, idle)
    }
}

/// A service manager's stop request is how a service is meant to end.
fn stopped_cleanly(result: Result<()>) -> Result<()> {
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
    validate_serve_apis(
        &cli,
        cfg!(all(target_os = "macos", target_arch = "aarch64")),
        cfg!(all(target_os = "linux", target_arch = "x86_64")),
    )?;
    let shared = shared_voice(
        &cli,
        cfg!(all(target_os = "macos", target_arch = "aarch64")),
        library::accepted,
    )?;
    let Some(command) = cli.command else {
        command_line().print_help()?;
        println!();
        return Ok(());
    };
    let (cache_dir, voices_dir) = (cli.cache_dir, cli.voices_dir);
    // Opening the library can move old recordings out of the cache.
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
    let needs_library = match &command {
        Action::Serve {
            apis: Some(apis), ..
        } if !apis.realtime => false,
        Action::Serve { model: None, .. } => false,
        Action::Serve {
            model: Some(model),
            voice,
            ..
        } => model.library_voice(voice.as_deref()),
        _ => true,
    };
    if needs_library {
        library::open(&cache, voices_dir)?;
    }
    if let Action::Serve {
        model: Some(model),
        voice,
        decision_model: true,
        ..
    } = &command
    {
        ensure!(
            !model.library_voice(voice.as_deref()),
            "--decision-model requires Realtime with a built-in voice."
        );
    }
    match command {
        Action::List => {
            for model in Model::all() {
                println!("{}", model.id());
            }
            Ok(())
        }
        Action::Doctor { model } => modular::doctor(model.id(), &cache),
        Action::Clone => {
            ensure!(
                cfg!(target_os = "macos") && modular::packaged(),
                "Cloning a voice needs Qwen3-TTS, on a Mac with Apple silicon."
            );
            let clone = Model(modular::CLONE);
            let voices = modular::Voices::local(clone.id(), None, &cache);
            voices.show_terms(clone.id());
            let _checklist = checklist(
                "boubou clone".to_owned(),
                clone,
                &voices,
                &cache,
                true,
                false,
            );
            crate::clone::clone(&cache, &library::folder(&cache), &voices)
        }
        Action::Voices {
            prepare: Some(profile),
            ..
        } => {
            let voices = modular::Voices::default();
            voices.show_terms(&profile);
            modular::prepare(&profile, &voices, &cache, false).map(drop)
        }
        Action::Voices {
            accept_noncommercial: true,
            yes,
            ..
        } => library::accept_command(yes),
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
        Action::Pull { model, offline } => {
            let voices = modular::Voices::local(model.id(), None, &cache);
            voices.show_terms(model.id());
            let _checklist = checklist(
                format!("boubou pull {}", model.id()),
                model,
                &voices,
                &cache,
                false,
                false,
            );
            modular::prepare(model.id(), &voices, &cache, offline)?;
            let ready = format!("{0} is ready. Run: boubou serve {0} --offline", model.id());
            if !progress::finish(&ready) {
                eprintln!("{ready}");
            }
            Ok(())
        }
        Action::Serve {
            model: None,
            offline,
            listen,
            ..
        } => {
            let options = serve::Options {
                headless: true,
                ..listen.options(offline, serve::Beside::ALL)
            };
            let stopped = interrupted()?;
            stopped_cleanly(boubou_server::local::serve(
                &cache, offline, &options, &stopped,
            ))
        }
        Action::Serve {
            model: Some(model),
            apis,
            offline,
            listen,
            voice,
            share_voice: _,
            language,
            decision_model,
            pipeline,
        } => {
            let stopped = interrupted()?;
            if let Some(apis) = apis.filter(|apis| !apis.realtime) {
                let options = listen.options(offline, serve::Beside::ALL);
                options.check(&cache, true)?;
                return stopped_cleanly(match (apis.speech, apis.transcription) {
                    (true, true) => modular::serve_speech_transcription(
                        &cache, offline, &options, &stopped, &Listener,
                    ),
                    (true, false) => {
                        modular::serve_speech(&cache, offline, &options, &stopped, &Listener)
                    }
                    (false, _) => {
                        modular::serve_transcription(&cache, offline, &options, &stopped, &Listener)
                    }
                });
            }
            let headless = listen.headless();
            ensure!(
                headless || io::stdin().is_terminal(),
                "boubou serve needs a terminal. To run it as a service, add --headless."
            );
            let beside = apis.map_or(serve::Beside::ALL, |apis| serve::Beside {
                speech: apis.speech,
                transcription: apis.transcription,
            });
            let options = listen.options(offline, beside);
            let command = if model.library_voice(voice.as_deref()) {
                format!("Starting {} with a private voice", model.id())
            } else if shared.is_some() {
                format!("Starting {} with a shared private voice", model.id())
            } else {
                format!(
                    "boubou serve {}{}{}{}",
                    model.id(),
                    apis.map_or_else(String::new, |apis| format!(" --apis {apis}")),
                    voice_options(&voice, &language),
                    listen.command_flags(offline)
                )
            };
            let (model, voice) = model.voiced(voice.as_deref(), language.as_deref(), &cache)?;
            let voices =
                modular::Voices::serve(model, voice, language.as_deref(), &pipeline, &cache);
            let voices = match &shared {
                Some(shared) => voices.share(model.id(), shared)?,
                None => voices,
            };
            ensure!(
                apis.is_none() || voices.public.is_some(),
                "--apis with realtime requires a built-in voice."
            );
            voices.show_terms(model.id());
            options.check(&cache, headless)?;
            let _checklist = checklist(command, model, &voices, &cache, true, decision_model);
            let result = modular::serve(
                model.id(),
                &cache,
                offline,
                &options,
                decision_model,
                &voices,
                language.is_some(),
                &pipeline,
                &stopped,
                &Listener,
            );
            if headless {
                stopped_cleanly(result)
            } else {
                result
            }
        }
    }
}

fn validate_serve_apis(cli: &Cli, apple_silicon: bool, linux_x86_64: bool) -> Result<()> {
    let Some(Action::Serve {
        model,
        apis,
        voice,
        language,
        share_voice,
        decision_model,
        pipeline,
        ..
    }) = &cli.command
    else {
        return Ok(());
    };
    let Some(model) = model else {
        ensure!(
            apis.is_none()
                && voice.is_none()
                && language.is_none()
                && share_voice.is_none()
                && !decision_model
                && pipeline.is_empty(),
            "boubou serve without a model takes no --apis, --voice, --language, --share-voice, \
             --decision-model or pipeline options. Name a model to use them."
        );
        return Ok(());
    };
    ensure!(
        !pipeline
            .iter()
            .any(|arg| arg == "--apis" || arg.starts_with("--apis=")),
        "Put --apis before pipeline options."
    );
    let Some(apis) = apis else {
        return Ok(());
    };
    if apis.realtime {
        // The same service as without --apis, so the same models, voices and options.
        ensure!(
            !model.library_voice(voice.as_deref()),
            "--apis {apis} requires a built-in voice."
        );
        return Ok(());
    }
    let profile = if apple_silicon && !apis.speech {
        modular::WHISPER_PROFILE
    } else {
        modular::POCKET_SPEECH_PROFILE
    };
    ensure!(
        apple_silicon || linux_x86_64,
        "--apis {apis} requires Apple Silicon or x86-64 Linux."
    );
    ensure!(
        model.id() == profile,
        "--apis {apis} requires model {profile}."
    );
    ensure!(
        voice.is_none() && language.is_none() && !decision_model && pipeline.is_empty(),
        "--apis {apis} cannot use --voice, --language, --decision-model, or pipeline options."
    );
    Ok(())
}

/// Checks everything that `--share-voice` needs before any download, and reads the voice it names.
fn shared_voice(
    cli: &Cli,
    apple_silicon: bool,
    accepted: impl FnOnce() -> bool,
) -> Result<Option<library::Pinned>> {
    // A serve without a model has already refused --share-voice and pipeline options.
    let Some(Action::Serve {
        model: Some(model),
        apis,
        listen,
        voice,
        share_voice,
        pipeline,
        ..
    }) = &cli.command
    else {
        return Ok(None);
    };
    const PIPELINE: &str = "--share-voice cannot be combined with pipeline options.";
    let Some(name) = share_voice else {
        // After a pipeline option it would reach the runner, which prints what it does not know.
        ensure!(
            !pipeline
                .iter()
                .any(|arg| arg == "--share-voice" || arg.starts_with("--share-voice=")),
            PIPELINE
        );
        return Ok(None);
    };
    ensure!(
        apple_silicon && modular::base(model.id()).is_some(),
        "--share-voice needs a Qwen3-TTS model on a Mac with Apple silicon."
    );
    ensure!(
        !listen.headless(),
        "A service cannot share a private voice, because it would share it again after every restart. Run boubou serve in a terminal with --share-voice."
    );
    ensure!(
        apis.is_none_or(|apis| apis.speech),
        "--share-voice needs speech in --apis."
    );
    ensure!(
        !model.library_voice(voice.as_deref()),
        "--share-voice needs a built-in default voice. Remove --voice or name a built-in one."
    );
    ensure!(pipeline.is_empty(), PIPELINE);
    let shared = library::read(cli.voices_dir.clone(), name)?;
    ensure!(
        shared.reader != modular::Reader::OmniVoice || accepted(),
        "Accept OmniVoice's terms first with boubou voices --accept-noncommercial."
    );
    Ok(Some(shared))
}

/// How a command names the voice and the language it was given.
fn voice_options(voice: &Option<String>, language: &Option<String>) -> String {
    let voice = voice.iter().map(|voice| format!(" --voice {voice}"));
    let language = language.iter().map(|code| format!(" --language {code}"));
    voice.chain(language).collect()
}

/// The startup checklist for `serve`, `pull` and `clone` on a terminal. Its first step names this
/// computer and compares its memory with the model's estimate, before anything is downloaded.
fn checklist(
    command: String,
    model: Model,
    voices: &modular::Voices,
    cache: &Path,
    start: bool,
    decision_model: bool,
) -> Option<progress::Checklist> {
    const GIB: f64 = (1u64 << 30) as f64;
    let mut parts = modular::parts(model.id(), voices, cache).unwrap_or_default();
    if decision_model {
        parts.push(modular::decision_part(cache));
    }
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

/// Waits up to `timeout` and returns whether the terminal has input, failing once it closes.
pub fn terminal_input(timeout: Duration) -> Result<bool> {
    let mut input = libc::pollfd {
        fd: libc::STDIN_FILENO,
        events: libc::POLLIN,
        revents: 0,
    };
    let millis = timeout.as_millis().min(libc::c_int::MAX as u128) as libc::c_int;
    if unsafe { libc::poll(&mut input, 1, millis) } <= 0 {
        // Timed out, or a signal interrupted the wait; callers check their cancellation flags.
        return Ok(false);
    }
    let mut pending: libc::c_int = 0;
    ensure!(
        input.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) == 0
            && unsafe { libc::ioctl(libc::STDIN_FILENO, libc::FIONREAD, &mut pending) } == 0
            && pending > 0,
        "The terminal closed."
    );
    Ok(true)
}

/// The terminal in raw mode, so that one key answers a question, until this is dropped.
pub struct Terminal;

impl Terminal {
    pub fn enter() -> Result<Self> {
        terminal::enable_raw_mode()?;
        Ok(Self)
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = terminal::disable_raw_mode();
        let _ = writeln!(io::stderr());
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::fs;

    fn validate_serve_apis(cli: &Cli, apple_silicon: bool) -> Result<()> {
        super::validate_serve_apis(cli, apple_silicon, false)
    }

    /// A model every catalog has.
    const KOKORO: &str = "kokoro:82m";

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

    /// Set in the process that a terminal test starts for itself.
    pub(crate) const TERMINAL_CHILD: &str = "BOUBOU_TEST_HANGUP";

    /// Close a real terminal under a separate process, without a controlling-terminal SIGHUP
    /// to hide a stuck reader. The child must leave through the hang-up error, not a signal.
    pub(crate) fn hang_up(test: &str, ready: &str, run: impl FnOnce() -> Result<()>) {
        hang_up_with_input(test, b"", &[(ready, b"")], run);
    }

    pub(crate) fn hang_up_with_input(
        test: &str,
        input: &[u8],
        replies: &[(&str, &[u8])],
        run: impl FnOnce() -> Result<()>,
    ) {
        use std::{
            io::{BufRead, BufReader, Read},
            os::{
                fd::{AsRawFd, FromRawFd, OwnedFd},
                unix::net::UnixStream,
            },
            process::{Command, Stdio},
        };
        if std::env::var(TERMINAL_CHILD).as_deref() == Ok(test) {
            let error = run().unwrap_err();
            assert!(
                error.to_string().contains("The terminal closed"),
                "{error:#}"
            );
            return;
        }
        let (mut master, mut slave) = (-1, -1);
        assert_eq!(
            unsafe {
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            },
            0
        );
        let (master, slave) =
            unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
        for fd in [&master, &slave] {
            assert_eq!(
                unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) },
                0
            );
        }
        let mut master = fs::File::from(master);
        master.write_all(input).unwrap();
        let (capture, log) = UnixStream::pair().unwrap();
        capture
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        let mut lines = BufReader::new(capture);
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture"])
            .env(TERMINAL_CHILD, test)
            .stdin(slave)
            .stdout(Stdio::null())
            .stderr(OwnedFd::from(log))
            .spawn()
            .unwrap();
        let mut output = String::new();
        let result = (|| -> io::Result<()> {
            for &(ready, keys) in replies {
                while !output.contains(ready) {
                    if lines.read_line(&mut output)? == 0 {
                        return Err(io::Error::other("child exited before reading keys"));
                    }
                }
                master.write_all(keys)?;
            }
            drop(master);
            lines.read_to_string(&mut output)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = child.kill();
        }
        let status = child.wait().unwrap();
        assert!(
            result.is_ok() && status.success(),
            "{test}: {result:?}, {status}\n{output}"
        );
    }

    #[test]
    fn waiting_for_a_key_ends_when_the_terminal_closes() {
        hang_up(
            "unix::tests::waiting_for_a_key_ends_when_the_terminal_closes",
            "waiting for a key",
            || {
                eprintln!("waiting for a key");
                while !terminal_input(Duration::from_millis(20))? {}
                anyhow::bail!("A key arrived from a terminal that sent none.")
            },
        );
    }

    #[test]
    fn retired_commands_and_options_are_gone() {
        for line in [
            &["boubou", "run", KOKORO][..],
            &["boubou", "ask", KOKORO, "photo.png", "What is here?"],
            &["boubou", "devices"],
        ] {
            let error = Cli::try_parse_from(line).err().unwrap();
            assert_eq!(
                error.kind(),
                clap::error::ErrorKind::InvalidSubcommand,
                "{line:?}"
            );
        }
        for option in ["--wyoming-port", "--manual", "--input", "--game-folder"] {
            let line = ["boubou", "serve", KOKORO, option, "1"];
            let cli = Cli::try_parse_from(line).unwrap();
            // Unknown options after the model are the pipeline's, never Boubou's.
            let Some(Action::Serve { pipeline, .. }) = cli.command else {
                unreachable!()
            };
            assert_eq!(pipeline, [option, "1"]);
        }
        assert!(Cli::try_parse_from(["boubou", "doctor"]).is_err());
    }

    #[test]
    fn model_name_matches_the_catalog_and_only_serve_may_omit_it() {
        for command in ["serve", "pull", "doctor"] {
            for &id in &profiles::catalog().profiles {
                let cli = Cli::try_parse_from(["boubou", command, id]).unwrap();
                let selected = match cli.command.unwrap() {
                    Action::Serve {
                        model: Some(model), ..
                    }
                    | Action::Pull { model, .. }
                    | Action::Doctor { model } => model,
                    _ => unreachable!(),
                };
                assert_eq!(selected.id(), id);
            }
            assert_eq!(
                Cli::try_parse_from(["boubou", command]).is_ok(),
                command == "serve"
            );
            assert!(Cli::try_parse_from(["boubou", command, "LFM3-Audio-2B"]).is_err());
            assert!(Cli::try_parse_from(["boubou", command, "other"]).is_err());
        }
    }

    #[test]
    fn decision_model_is_an_explicit_host_option() {
        let parse = |extra: &[&str]| {
            let args = ["boubou", "serve", KOKORO]
                .into_iter()
                .chain(extra.iter().copied());
            match Cli::try_parse_from(args).unwrap().command.unwrap() {
                Action::Serve {
                    decision_model,
                    pipeline,
                    ..
                } => (decision_model, pipeline),
                _ => unreachable!(),
            }
        };
        assert_eq!(parse(&["--offline"]), (false, vec![]));
        let (enabled, pipeline) = parse(&["--decision-model", "--offline", "--stt", "whisper"]);
        assert!(enabled);
        assert_eq!(pipeline, ["--stt", "whisper"]);
    }

    #[test]
    fn serve_without_a_model_takes_only_listener_options_on_every_mac_and_linux() {
        let parse = |args: &[&str]| Cli::try_parse_from(["boubou", "serve"].iter().chain(args));
        for args in [
            &[] as &[&str],
            &["--offline", "--port", "3000", "--require-key"],
            &["--headless", "--lan"],
        ] {
            let cli = parse(args).unwrap();
            assert!(
                matches!(cli.command, Some(Action::Serve { model: None, .. })),
                "{args:?}"
            );
            for (mac, linux) in [(true, false), (false, true), (false, false)] {
                assert!(
                    super::validate_serve_apis(&cli, mac, linux).is_ok(),
                    "{args:?}"
                );
            }
            assert!(super::shared_voice(&cli, true, || true).unwrap().is_none());
        }
        // --lan still needs --headless, as with a model.
        assert!(parse(&["--lan"]).is_err());
        let refused = "boubou serve without a model takes no --apis, --voice, --language, \
                       --share-voice, --decision-model or pipeline options. Name a model to use them.";
        let mut pipeline = parse(&[KOKORO, "--stt", "whisper"]).unwrap();
        let Some(Action::Serve { model, .. }) = &mut pipeline.command else {
            unreachable!()
        };
        *model = None;
        for cli in [
            parse(&["--apis", "speech"]).unwrap(),
            parse(&["--apis", "realtime"]).unwrap(),
            parse(&["--voice", "alba"]).unwrap(),
            parse(&["--language", "en"]).unwrap(),
            parse(&["--share-voice", "granny"]).unwrap(),
            parse(&["--decision-model"]).unwrap(),
            pipeline,
        ] {
            let error = super::validate_serve_apis(&cli, true, false).unwrap_err();
            assert_eq!(error.to_string(), refused);
        }
    }

    #[test]
    fn the_example_service_files_start_a_headless_offline_serve() {
        let systemd = include_str!("../docs/service/boubou.service")
            .lines()
            .find_map(|line| line.strip_prefix("ExecStart="))
            .unwrap()
            .split_whitespace()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let plist = include_str!("../docs/service/com.runboubou.boubou.plist");
        let (_, arguments) = plist.split_once("<key>ProgramArguments</key>").unwrap();
        let (arguments, _) = arguments.split_once("</array>").unwrap();
        let launchd = arguments
            .split("<string>")
            .skip(1)
            .map(|item| item.split_once("</string>").unwrap().0.to_owned())
            .collect::<Vec<_>>();
        for line in [systemd, launchd] {
            assert!(line[0].ends_with("/boubou"), "{line:?}");
            let cli = Cli::try_parse_from(&line).unwrap();
            let Some(Action::Serve {
                offline,
                listen,
                pipeline,
                ..
            }) = cli.command
            else {
                panic!("{line:?}")
            };
            assert!(
                offline && listen.headless() && pipeline.is_empty(),
                "{line:?}"
            );
        }
    }

    #[test]
    fn transcription_api_cli_validation() {
        let parse = |extra: &[&str]| {
            Cli::try_parse_from(
                ["boubou", "serve", KOKORO]
                    .into_iter()
                    .chain(extra.iter().copied()),
            )
        };
        let mut cli = parse(&[]).unwrap();
        assert!(validate_serve_apis(&cli, false).is_ok());
        assert!(
            validate_serve_apis(
                &parse(&["--stt", "whisper", "--language", "auto"]).unwrap(),
                false
            )
            .is_ok()
        );
        for args in [
            vec!["--apis", "invalid"],
            vec!["--apis", "transcription", "--apis", "transcription"],
            vec!["--apis"],
        ] {
            assert!(parse(&args).is_err(), "{args:?}");
        }
        cli = parse(&["--apis=transcription"]).unwrap();
        assert!(
            validate_serve_apis(&cli, false)
                .unwrap_err()
                .to_string()
                .contains("Apple Silicon")
        );
        assert!(
            validate_serve_apis(&cli, true)
                .unwrap_err()
                .to_string()
                .contains(modular::WHISPER_PROFILE)
        );
        let cli = Cli::try_parse_from([
            "boubou",
            "serve",
            modular::WHISPER_PROFILE,
            "--apis",
            "transcription",
        ])
        .unwrap();
        assert!(validate_serve_apis(&cli, true).is_ok());
        for args in [
            vec!["--voice", "aiden"],
            vec!["--language", "en"],
            vec!["--decision-model"],
            vec!["--stt", "whisper"],
        ] {
            let mut cli = parse(&[&["--apis", "transcription"][..], &args].concat()).unwrap();
            let Some(Action::Serve { model, .. }) = &mut cli.command else {
                unreachable!()
            };
            *model = Some(Model(modular::WHISPER_PROFILE));
            assert!(
                validate_serve_apis(&cli, true)
                    .unwrap_err()
                    .to_string()
                    .contains("cannot use"),
                "{args:?}"
            );
        }
        for args in [
            vec!["--stt", "whisper", "--apis", "transcription"],
            vec!["--stt", "whisper", "--apis=transcription"],
        ] {
            assert!(
                validate_serve_apis(&parse(&args).unwrap(), true)
                    .unwrap_err()
                    .to_string()
                    .contains("before pipeline"),
                "{args:?}"
            );
        }
    }

    #[test]
    fn speech_api_cli_validation() {
        let parse = |extra: &[&str]| {
            Cli::try_parse_from(
                ["boubou", "serve", KOKORO]
                    .into_iter()
                    .chain(extra.iter().copied()),
            )
        };
        let cli = parse(&["--apis", "speech"]).unwrap();
        assert!(
            validate_serve_apis(&cli, false)
                .unwrap_err()
                .to_string()
                .contains("--apis speech")
        );
        assert!(
            validate_serve_apis(&cli, true)
                .unwrap_err()
                .to_string()
                .contains(modular::POCKET_SPEECH_PROFILE)
        );
        let cli = Cli::try_parse_from([
            "boubou",
            "serve",
            modular::POCKET_SPEECH_PROFILE,
            "--apis",
            "speech",
        ])
        .unwrap();
        assert!(validate_serve_apis(&cli, true).is_ok());
        for args in [
            vec!["--voice", "alba"],
            vec!["--language", "en"],
            vec!["--decision-model"],
            vec!["--stt", "whisper"],
        ] {
            let mut cli = parse(&[&["--apis", "speech"][..], &args].concat()).unwrap();
            let Some(Action::Serve { model, .. }) = &mut cli.command else {
                unreachable!()
            };
            *model = Some(Model(modular::POCKET_SPEECH_PROFILE));
            assert!(
                validate_serve_apis(&cli, true)
                    .unwrap_err()
                    .to_string()
                    .contains("cannot use"),
                "{args:?}"
            );
        }
        for args in [
            vec!["--apis", "speech", "--apis", "speech"],
            vec!["--apis", "unknown"],
        ] {
            assert!(parse(&args).is_err(), "{args:?}");
        }
        for arg in ["--apis", "--apis=speech"] {
            let args = if arg == "--apis" {
                vec!["--stt", "whisper", arg, "speech"]
            } else {
                vec!["--stt", "whisper", arg]
            };
            assert!(
                validate_serve_apis(&parse(&args).unwrap(), true)
                    .unwrap_err()
                    .to_string()
                    .contains("before pipeline")
            );
        }
    }

    #[test]
    fn speech_api_host_matrix_and_linux_guards() {
        let parse = |api: &str, extra: &[&str]| {
            let mut cli = Cli::try_parse_from(
                ["boubou", "serve", KOKORO, "--apis", api]
                    .into_iter()
                    .chain(extra.iter().copied()),
            )
            .unwrap();
            let Some(Action::Serve { model, .. }) = &mut cli.command else {
                unreachable!()
            };
            *model = Some(Model(modular::POCKET_SPEECH_PROFILE));
            cli
        };
        let speech = parse("speech", &[]);
        for (mac, linux, accepted) in [
            (true, false, true),
            (false, true, true),
            (false, false, false),
        ] {
            assert_eq!(
                super::validate_serve_apis(&speech, mac, linux).is_ok(),
                accepted
            );
        }
        let transcription = parse("transcription", &[]);
        assert!(super::validate_serve_apis(&transcription, false, true).is_ok());
        assert!(super::validate_serve_apis(&transcription, false, false).is_err());
        assert!(super::validate_serve_apis(&transcription, true, false).is_err());
        let options = [
            &["--voice", "alba"][..],
            &["--language", "en"],
            &["--decision-model"],
            &["--stt", "whisper"],
        ];
        for option in options {
            assert!(
                super::validate_serve_apis(&parse("transcription", option), false, true).is_err()
            );
        }
        for api in ["speech,transcription", "transcription,speech"] {
            let cli = parse(api, &[]);
            assert!(super::validate_serve_apis(&cli, false, true).is_ok());
            assert!(super::validate_serve_apis(&cli, false, false).is_err());
            for option in options {
                assert!(super::validate_serve_apis(&parse(api, option), false, true).is_err());
            }
        }
        let mut wrong_profile = parse("speech", &[]);
        let Some(Action::Serve { model, .. }) = &mut wrong_profile.command else {
            unreachable!()
        };
        *model = Some(Model(modular::WHISPER_PROFILE));
        assert!(
            super::validate_serve_apis(&wrong_profile, false, true)
                .unwrap_err()
                .to_string()
                .contains(modular::POCKET_SPEECH_PROFILE)
        );
        for option in options {
            assert!(
                super::validate_serve_apis(&parse("speech", option), false, true)
                    .unwrap_err()
                    .to_string()
                    .contains("cannot use")
            );
        }
    }

    #[test]
    fn speech_transcription_api_cli_validation() {
        let parse = |extra: &[&str]| {
            Cli::try_parse_from(
                ["boubou", "serve", KOKORO]
                    .into_iter()
                    .chain(extra.iter().copied()),
            )
        };
        for args in [
            vec!["--apis", "speech,transcription"],
            vec!["--apis", "transcription,speech"],
            vec!["--apis=speech,transcription"],
            vec!["--apis=transcription,speech"],
        ] {
            let mut cli = parse(&args).unwrap();
            assert!(
                validate_serve_apis(&cli, false)
                    .unwrap_err()
                    .to_string()
                    .contains("--apis speech,transcription")
            );
            assert!(
                validate_serve_apis(&cli, true)
                    .unwrap_err()
                    .to_string()
                    .contains(modular::POCKET_SPEECH_PROFILE)
            );
            let Some(Action::Serve { model, apis, .. }) = &mut cli.command else {
                unreachable!()
            };
            let both = ServeApis {
                realtime: false,
                speech: true,
                transcription: true,
            };
            assert_eq!(*apis, Some(both));
            *model = Some(Model(modular::POCKET_SPEECH_PROFILE));
            assert!(validate_serve_apis(&cli, true).is_ok());
            assert!(super::validate_serve_apis(&cli, false, true).is_ok());
        }
        for args in [
            vec![
                "--apis",
                "speech,transcription",
                "--apis",
                "speech,transcription",
            ],
            vec!["--apis", ""],
            vec!["--apis", "speech,speech"],
            vec!["--apis", "transcription,transcription"],
            vec!["--apis", "speech,,transcription"],
            vec!["--apis", "speech, transcription"],
            vec!["--apis", "Speech"],
        ] {
            assert!(parse(&args).is_err(), "{args:?}");
        }
        for args in [
            vec!["--voice", "alba"],
            vec!["--language", "en"],
            vec!["--decision-model"],
            vec!["--stt", "whisper"],
        ] {
            let mut cli =
                parse(&[&["--apis", "transcription,speech"][..], &args].concat()).unwrap();
            let Some(Action::Serve { model, .. }) = &mut cli.command else {
                unreachable!()
            };
            *model = Some(Model(modular::POCKET_SPEECH_PROFILE));
            assert!(
                validate_serve_apis(&cli, true)
                    .unwrap_err()
                    .to_string()
                    .contains("--apis speech,transcription cannot use")
            );
        }
        for args in [
            vec!["--stt", "whisper", "--apis", "speech,transcription"],
            vec!["--stt", "whisper", "--apis=transcription,speech"],
        ] {
            assert!(
                validate_serve_apis(&parse(&args).unwrap(), true)
                    .unwrap_err()
                    .to_string()
                    .contains("before pipeline")
            );
        }
    }

    #[test]
    fn apis_with_realtime_take_any_order_and_the_options_of_the_full_service() {
        let parse = |model: &str, args: &[&str]| {
            let line = ["boubou", "serve", model];
            Cli::try_parse_from(line.iter().chain(args))
        };
        for (lists, name, speech, transcription) in [
            (&["realtime"][..], "realtime", false, false),
            (
                &["realtime,speech", "speech,realtime"],
                "realtime,speech",
                true,
                false,
            ),
            (
                &["realtime,transcription", "transcription,realtime"],
                "realtime,transcription",
                false,
                true,
            ),
            (
                &[
                    "realtime,speech,transcription",
                    "realtime,transcription,speech",
                    "speech,realtime,transcription",
                    "speech,transcription,realtime",
                    "transcription,realtime,speech",
                    "transcription,speech,realtime",
                ],
                "realtime,speech,transcription",
                true,
                true,
            ),
        ] {
            for list in lists {
                let cli = parse(KOKORO, &["--apis", list]).unwrap();
                let Some(Action::Serve {
                    apis: Some(apis), ..
                }) = &cli.command
                else {
                    unreachable!()
                };
                let expected = ServeApis {
                    realtime: true,
                    speech,
                    transcription,
                };
                assert_eq!((*apis, apis.to_string().as_str()), (expected, name));
                assert!(super::validate_serve_apis(&cli, false, false).is_ok());
                for options in [
                    &["--voice", "af_heart"][..],
                    &["--language", "fr"],
                    &["--decision-model"],
                    &["--stt", "mlx-audio-whisper"],
                ] {
                    let args = [&["--apis", list], options].concat();
                    let cli = parse(KOKORO, &args).unwrap();
                    assert!(super::validate_serve_apis(&cli, true, false).is_ok());
                }
            }
        }
        let args = ["--apis", "speech,realtime", "--voice", "grandma"];
        let cli = parse("qwen3-tts:0.6b-customvoice", &args).unwrap();
        let error = super::validate_serve_apis(&cli, true, false).unwrap_err();
        assert_eq!(
            error.to_string(),
            "--apis realtime,speech requires a built-in voice."
        );
        for list in [
            "realtime,realtime",
            "realtime,",
            ",realtime",
            "realtime,phone",
        ] {
            assert!(parse(KOKORO, &["--apis", list]).is_err(), "{list}");
        }
    }

    #[test]
    fn sharing_a_voice_is_refused_before_anything_is_downloaded() {
        let root = std::env::temp_dir().join(format!("boubou-share-voice-{}", std::process::id()));
        let folder = root.join("voices");
        library::keep(&folder, "granny", "en");
        library::keep(&folder, "auntie", "yue");
        let qwen = "qwen3-tts:0.6b-customvoice";
        let check = |id: &'static str, mac: bool, accepted: bool, args: &[&str]| {
            let folder = folder.to_str().unwrap();
            let line = ["boubou", "--voices-dir", folder, "serve", id];
            let cli = Cli::try_parse_from(line.iter().chain(args)).unwrap();
            super::shared_voice(&cli, mac, || accepted)
                .map(|voice| voice.map(|voice| voice.language.1))
                .map_err(|error| format!("{error:#}"))
        };
        assert_eq!(check(qwen, true, false, &[]), Ok(None));
        for args in [
            &["--share-voice", "granny"][..],
            &["--share-voice", "granny", "--voice", "ryan"],
            &[
                "--share-voice",
                "granny",
                "--apis",
                "realtime,speech",
                "--local",
            ],
        ] {
            assert_eq!(
                check(qwen, true, false, args),
                Ok(Some("English")),
                "{args:?}"
            );
        }
        let auntie = &["--share-voice", "auntie"];
        assert_eq!(check(qwen, true, true, auntie), Ok(Some("Cantonese")));

        // Each line breaks its own rule and every later one, so this also checks the order.
        let model = "--share-voice needs a Qwen3-TTS model on a Mac with Apple silicon.";
        let headless = "A service cannot share a private voice, because it would share it again after every restart. Run boubou serve in a terminal with --share-voice.";
        let speech = "--share-voice needs speech in --apis.";
        let default =
            "--share-voice needs a built-in default voice. Remove --voice or name a built-in one.";
        let pipeline = "--share-voice cannot be combined with pipeline options.";
        let missing = "Cannot find the voice recording. Check the name and folder: No such file or directory (os error 2)";
        let terms = "Accept OmniVoice's terms first with boubou voices --accept-noncommercial.";
        let all = [
            "--share-voice=nobody",
            "--headless",
            "--apis=realtime",
            "--voice=granny",
            "--stt=whisper",
        ];
        let from = |first: usize| {
            let mut args = all.to_vec();
            args.drain(1..first);
            args
        };
        for (id, mac, args, reason) in [
            (qwen, false, from(1), model),
            (KOKORO, true, from(1), model),
            (qwen, true, from(1), headless),
            (qwen, true, from(2), speech),
            (qwen, true, from(3), default),
            (qwen, true, from(4), pipeline),
            (qwen, true, from(5), missing),
            (qwen, true, auntie.to_vec(), terms),
            // The runner would show what follows its own options.
            (
                qwen,
                true,
                vec!["--stt", "a", "--share-voice", "granny"],
                pipeline,
            ),
            (
                qwen,
                true,
                vec!["--stt=a", "--share-voice=granny"],
                pipeline,
            ),
        ] {
            let error = check(id, mac, false, &args).unwrap_err();
            assert_eq!(error, reason, "{args:?}");
        }
        for name in ["Granny", "ryan", "../granny"] {
            let error = check(qwen, true, false, &["--share-voice", name]).unwrap_err();
            assert!(!error.contains(name), "{error}");
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn pipeline_options_follow_the_model_and_boubou_options() {
        let serve = |line: &str| match Cli::try_parse_from(line.split(' ')).unwrap().command {
            Some(Action::Serve {
                offline,
                pipeline,
                voice,
                language,
                ..
            }) => (offline, pipeline.join(" "), voice, language),
            _ => unreachable!(),
        };
        let id = KOKORO;
        assert_eq!(
            serve(&format!("boubou serve {id} --offline")),
            (true, String::new(), None, None)
        );
        assert_eq!(
            serve(&format!(
                "boubou serve {id} --offline --stt whisper --language auto"
            )),
            (true, "--stt whisper --language auto".into(), None, None)
        );
        let line = format!("boubou serve {id} --voice ono_anna --stt whisper");
        assert_eq!(
            serve(&line),
            (false, "--stt whisper".into(), Some("ono_anna".into()), None)
        );
        // Boubou's own --language comes before the pipeline's options; a later one is theirs.
        let line = format!("boubou serve {id} --voice ryan --language de");
        assert_eq!(serve(&line).3.as_deref(), Some("de"));
        assert_eq!(serve(&line).1, "");
        // The first pipeline option ends Boubou's own: a later --port goes to the pipeline.
        assert_eq!(
            serve(&format!(
                "boubou serve {id} --port 3000 --tts kokoro --port 1"
            ))
            .1,
            "--tts kokoro --port 1"
        );
    }
}
