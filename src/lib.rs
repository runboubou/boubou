#![cfg(any(target_os = "macos", target_os = "linux"))]
// On Linux, items used only by the macOS menu and audio helper are expected to be unused.
#![cfg_attr(target_os = "linux", allow(dead_code))]

mod assets;
mod audio;
mod backend;
mod gaps;
mod library;
mod link;
mod liquid;
mod live;
mod media;
mod modular;
#[cfg(target_os = "macos")]
pub use modular::desktop;
mod onboarding;
mod owner;
mod profiles;
mod progress;
mod quality;
mod realtime;
mod serve;
mod talk;
#[cfg(test)]
mod test_support;
mod trace;
mod tui;
mod update;
mod voice;

use anyhow::{Context, Result, bail, ensure};
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use crossterm::{
    event::{self, Event},
    terminal,
};
use realtime::Realtime;
use std::{
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::Duration,
};
use trace::trace;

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

#[derive(Subcommand)]
enum Action {
    /// List supported model IDs.
    List,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[cfg_attr(
        target_os = "linux",
        doc = "List the microphones and speakers that `run` can use instead of the default ones."
    )]
    #[cfg_attr(
        target_os = "macos",
        doc = "List microphones, speakers and system defaults (diagnostic only; does not select devices)."
    )]
    Devices,
    /// Start a local voice conversation with automatic context clearing.
    Run {
        #[arg(value_parser = profiles::value_parser())]
        model: profiles::Model,
        /// Use cached assets only. Never download or check for updates.
        #[arg(long)]
        offline: bool,
        /// Press Enter to start and submit recording, or interrupt a reply. Turns auto-submit at 30 seconds.
        #[arg(long, conflicts_with = "input")]
        manual: bool,
        /// Speak from PCM16 mono 16 kHz WAV files of up to 30 seconds instead of the microphone.
        /// Repeat to send multiple turns in one conversation. Needs no terminal or audio device.
        #[arg(long)]
        input: Vec<PathBuf>,
        /// Save the spoken replies to one PCM16 mono 24 kHz WAV (requires --input). A failed
        /// run leaves no file, not even an earlier one.
        #[arg(long, requires = "input")]
        output: Option<PathBuf>,
        /// Who speaks, for a model with several voices. Qwen3-TTS has aiden, ryan, ono_anna,
        /// sohee, vivian, serena, uncle_fu, dylan and eric; Kokoro has af_heart, ef_dora,
        /// jf_alpha and 51 more, each speaking the language its first letter names; KittenTTS
        /// has bella, jasper, luna, bruno, rosie, hugo, kiki and leo; Supertonic has m1 to m5
        /// and f1 to f5; Pocket TTS has alba, marius, lola and 24 more, each speaking the
        /// config's language; Phonon has zoey, miles, old-mortlake and 34 more.
        #[arg(long)]
        voice: Option<String>,
        /// The language to talk in, as a code such as fr, for a model whose voices speak
        /// several: Supertonic, in 24 European languages, and Qwen3-TTS, in zh, en, ja, ko, de,
        /// fr, ru, pt, es and it.
        #[arg(long)]
        language: Option<String>,
        /// A folder that holds an app's mailbox, or a game's data folder. Repeat for more.
        /// A linked game supplies instructions and tools and handles action requests.
        #[arg(long, value_name = "FOLDER", conflicts_with = "input")]
        game_folder: Vec<PathBuf>,
        /// Prepare the optional local action model (about 600 MB). Sessions must still opt in.
        #[arg(long, conflicts_with = "input")]
        decision_model: bool,
        #[command(flatten)]
        route: audio::Route,
        /// Speech-to-speech options that replace a modular model's own, such as
        /// `--stt mlx-audio-whisper`. Put them after Boubou's options.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        pipeline: Vec<String>,
    },
    /// Talk with a model through a browser page, on this computer or a phone on the same Wi-Fi.
    Serve {
        #[arg(value_parser = profiles::value_parser())]
        model: profiles::Model,
        /// Offer only these API operations: realtime, speech and transcription, separated by
        /// commas. Lists with realtime work with any preset that has a voice API and any built-in
        /// voice. Without realtime, no language model is loaded, on Apple Silicon or x86-64 Linux
        /// only: use pocket-tts:english_2026-10, or the Whisper preset for transcription alone on
        /// Apple Silicon.
        #[arg(long, value_name = "LIST")]
        apis: Option<ServeApis>,
        /// Use cached assets only. Never download or check for updates.
        #[arg(long)]
        offline: bool,
        #[command(flatten)]
        door: serve::Options,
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
    /// Mac. To talk with it, use the local run command printed by boubou voices.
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
        #[arg(value_parser = profiles::value_parser())]
        model: profiles::Model,
        #[arg(long)]
        offline: bool,
    },
    /// Ask a text question about one local PNG/JPEG image or short MP4/MOV video.
    Ask {
        #[arg(value_parser = profiles::value_parser())]
        model: profiles::Model,
        file: PathBuf,
        question: String,
        #[arg(long)]
        offline: bool,
    },
    /// Show the selected profile and verify cached assets without networking.
    Doctor {
        #[arg(value_parser = profiles::value_parser(), default_value = profiles::DEFAULT.id)]
        model: profiles::Model,
    },
}

pub fn run_cli() {
    let code = match run() {
        Ok(()) => 0,
        Err(error) if error.is::<Cancelled>() => 130,
        Err(error) => {
            // The terminal may already be gone; printing must not panic on the way out.
            let _ = writeln!(io::stderr(), "\nboubou: {error:#}");
            1
        }
    };
    update::notice();
    if code != 0 {
        std::process::exit(code);
    }
}

/// The command line, whose help and usage name what the user types to start Boubou.
fn command_line() -> clap::Command {
    Cli::command().bin_name(update::program())
}

#[derive(Debug)]
struct Cancelled;

impl std::fmt::Display for Cancelled {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Cancelled")
    }
}

impl std::error::Error for Cancelled {}

/// Ctrl+C at the command line. The handler is process-wide, so it is installed once and each
/// command shares its flag. A caller that owns its own lifetime passes its own stop flag instead.
fn interrupted() -> Result<Arc<AtomicBool>> {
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

fn check_cancel(stopped: &AtomicBool) -> Result<()> {
    if stopped.load(Ordering::SeqCst) {
        return Err(Cancelled.into());
    }
    Ok(())
}

#[derive(Debug, PartialEq)]
enum Output {
    Heard(String),
    Text(String),
    Audio(Vec<i16>),
    /// The modular runner detected speech and cancelled its reply.
    SpeechStarted,
    Done,
    /// The modular runner could not finish its reply. It can still answer the next turn.
    Failed(String),
    Interrupted,
    ContextCleared,
}

trait Conversation {
    fn busy(&self) -> bool;
    fn ready_for_audio(&mut self) -> Result<bool>;
    fn append_audio(&mut self, samples: &[i16]) -> Result<()>;
    fn finish_audio(&mut self) -> Result<()>;
    fn interrupt(&mut self) -> Result<bool>;
    fn poll(&mut self) -> Result<Option<Output>>;
    fn end_input_without_response(&mut self) -> Result<()>;
    /// Discard this phone visit. Keep new audio queued until the next session is ready.
    fn end_visit(&mut self) -> Result<()>;
}

impl Conversation for Realtime {
    fn busy(&self) -> bool {
        self.busy()
    }
    fn ready_for_audio(&mut self) -> Result<bool> {
        self.ready_for_audio()
    }
    fn append_audio(&mut self, samples: &[i16]) -> Result<()> {
        self.append_audio(samples)
    }
    fn finish_audio(&mut self) -> Result<()> {
        self.finish_audio()
    }
    fn interrupt(&mut self) -> Result<bool> {
        self.interrupt()
    }
    fn poll(&mut self) -> Result<Option<Output>> {
        self.poll()
    }
    fn end_input_without_response(&mut self) -> Result<()> {
        self.end_input_without_response()
    }
    fn end_visit(&mut self) -> Result<()> {
        self.end_visit()
    }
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
    // Opening the library can move old recordings out of the cache.
    if let Some(Action::Voices {
        inspect: Some(name),
        json,
        ..
    }) = &cli.command
    {
        return library::inspect(cli.voices_dir, name, *json);
    }
    let guided = cli.command.is_none();
    let mut check = None;
    let cache = cli
        .cache_dir
        .or_else(|| dirs::cache_dir().map(|p| p.join("boubou")))
        .context("Cannot find a cache directory. Set BOUBOU_HOME or --cache-dir.")?;
    let needs_library = match &cli.command {
        // Keep the macOS inventory read-only without changing Linux startup.
        #[cfg(target_os = "macos")]
        Some(Action::Devices) => false,
        Some(Action::Serve {
            apis: Some(apis), ..
        }) if !apis.realtime => false,
        Some(Action::Serve { model, voice, .. }) => model.library_voice(voice.as_deref()),
        _ => true,
    };
    if needs_library {
        library::open(&cache, cli.voices_dir)?;
    }
    let command = match cli.command {
        Some(command) => command,
        None => {
            if !io::stdin().is_terminal()
                || !io::stdout().is_terminal()
                || std::env::var("TERM").as_deref() == Ok("dumb")
            {
                command_line().print_help()?;
                println!();
                return Ok(());
            }
            update::check(&cache);
            match onboarding::start(&cache)? {
                onboarding::Choice::Clone => Action::Clone,
                onboarding::Choice::Talk(selected) => {
                    check = selected.check;
                    Action::Run {
                        model: selected.model,
                        offline: selected.offline,
                        manual: false,
                        input: Vec::new(),
                        output: None,
                        voice: selected.voice,
                        language: selected.language,
                        game_folder: Vec::new(),
                        decision_model: false,
                        route: audio::Route::default(),
                        pipeline: Vec::new(),
                    }
                }
            }
        }
    };
    if let Action::Run {
        model: profiles::Model::Liquid(_),
        decision_model,
        pipeline,
        ..
    }
    | Action::Serve {
        model: profiles::Model::Liquid(_),
        decision_model,
        pipeline,
        ..
    } = &command
    {
        ensure!(
            !decision_model,
            "--decision-model requires a modular voice model."
        );
        ensure!(
            pipeline.is_empty(),
            "Pipeline options apply to the modular runtime only."
        );
    }
    if let Action::Serve {
        model,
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
    // The commands that may download anyway also look for a newer Boubou. A service never updates.
    let service = match &command {
        Action::Serve { door, apis, .. } => {
            door.headless() || apis.is_some_and(|apis| !apis.realtime)
        }
        _ => false,
    };
    if !guided
        && !service
        && matches!(
            command,
            Action::Run { offline: false, .. }
                | Action::Serve { offline: false, .. }
                | Action::Clone
                | Action::Pull { offline: false, .. }
                | Action::Ask { offline: false, .. }
        )
    {
        update::check(&cache);
    }
    let program = update::program();
    let result = (|| match command {
        Action::List => {
            for model in profiles::Model::all() {
                println!("{}", model.id());
            }
            Ok(())
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        Action::Devices => {
            #[cfg(target_os = "linux")]
            let listing = audio::devices::list()?;
            #[cfg(target_os = "macos")]
            let listing = audio::macos_devices::list(&cache)?;
            print!("{listing}");
            Ok(())
        }
        Action::Doctor {
            model: profiles::Model::Modular(id),
        } => modular::doctor(id, &cache),
        Action::Doctor {
            model: profiles::Model::Liquid(model),
        } => {
            println!("boubou {}", env!("CARGO_PKG_VERSION"));
            println!(
                "Platform: {} / {}",
                std::env::consts::OS,
                std::env::consts::ARCH
            );
            println!(
                "Profile: Liquid AI {} · {} · {}",
                model.id,
                model.quantization,
                model.runtime()?.label
            );
            println!(
                "Voice chat: {} · audio input 16 kHz · audio output 24 kHz",
                model.voice_chat_language
            );
            println!(
                "Conversation context: {} tokens; automatically cleared before it fills",
                model.context_tokens
            );
            println!("Cache: {}", cache.display());
            assets::status(model, &cache)
        }
        Action::Clone => {
            ensure!(
                cfg!(target_os = "macos") && modular::packaged(),
                "Cloning a voice needs Qwen3-TTS, on a Mac with Apple silicon."
            );
            let clone = profiles::Model::Modular(modular::CLONE);
            let voices = modular::Voices::local(clone.id(), None, &cache);
            voices.show_terms(clone.id());
            let _checklist = checklist(
                format!("{program} clone"),
                check.take(),
                clone,
                &voices,
                &cache,
                true,
                false,
            );
            modular::clone(&cache, &library::folder(&cache), &voices)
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
                format!("{program} pull {}", model.id()),
                check.take(),
                model,
                &voices,
                &cache,
                false,
                false,
            );
            match model {
                profiles::Model::Liquid(profile) => {
                    assets::prepare(profile, &cache, offline)?;
                }
                profiles::Model::Modular(id) => {
                    modular::prepare(id, &voices, &cache, offline)?;
                }
            }
            let ready = format!("{0} is ready. Run: {program} run {0} --offline", model.id());
            if !progress::finish(&ready) {
                eprintln!("{ready}");
            }
            Ok(())
        }
        Action::Ask {
            model,
            file,
            question,
            offline,
        } => {
            let profiles::Model::Liquid(model) = model else {
                bail!("This model supports voice chat only.");
            };
            let input = media::Input::new(model, &file, &question)?;
            let files = assets::prepare(model, &cache, offline)?;
            let stopped = interrupted()?;
            let _progress = progress::Progress::new("Answering the media question locally", None);
            input.answer(&files, &cache, &question, &stopped)
        }
        Action::Run {
            model,
            offline,
            manual,
            input,
            output,
            voice,
            language,
            game_folder,
            decision_model,
            route,
            pipeline,
        } => {
            ensure!(
                !pipeline.iter().any(|arg| {
                    let name = arg.split_once('=').map_or(arg.as_str(), |(name, _)| name);
                    matches!(name, "--input" | "--output")
                }),
                "Put --input and --output before pipeline options."
            );
            ensure!(
                !pipeline.iter().any(|arg| {
                    let name = arg.split_once('=').map_or(arg.as_str(), |(name, _)| name);
                    matches!(name, "--microphone" | "--speaker")
                }),
                if cfg!(target_os = "linux") {
                    "Put --microphone and --speaker before pipeline options."
                } else {
                    "Choosing a microphone or speaker works only on Linux."
                }
            );
            // Check the files before downloading models or acquiring audio devices.
            let recordings = Recordings::open(&input, output.as_deref())?;
            if let Some(devices) = route.check()? {
                eprintln!("{devices}");
            }
            // Only one BouBou per user answers games. Another one leaves their mailboxes alone.
            let writer = if recordings.is_none() {
                owner::MailboxWriter::claim()?
            } else {
                None
            };
            if recordings.is_none() && writer.is_none() {
                eprintln!(
                    "Another BouBou is already answering games for this user. This one won't link a game."
                );
            }
            let mailboxes = writer.as_ref().map(|_| link::Mailboxes::new(game_folder));
            let command = format!(
                "{program} run {}{}{}{}",
                model.id(),
                voice_options(&voice, &language),
                route.options(),
                if offline { " --offline" } else { "" }
            );
            let (model, voice) = model.voiced(voice.as_deref(), language.as_deref(), &cache)?;
            let voices = modular::Voices::local(model.id(), voice, &cache);
            voices.show_terms(model.id());
            let _checklist = checklist(
                command,
                check.take(),
                model,
                &voices,
                &cache,
                true,
                decision_model,
            );
            ensure!(
                recordings.is_some() || io::stdin().is_terminal(),
                "Microphone mode needs a terminal. Use --input question.wav for a file."
            );
            let model = match model {
                profiles::Model::Liquid(profile) => profile,
                profiles::Model::Modular(id) => {
                    return modular::run(
                        id,
                        &cache,
                        offline,
                        None,
                        manual,
                        decision_model,
                        voices,
                        language.is_some(),
                        &pipeline,
                        mailboxes,
                        recordings.as_ref(),
                        &route,
                        &*interrupted()?,
                    );
                }
            };
            with_liquid(model, &cache, offline, |chat, stopped| {
                if let Some(recordings) = &recordings {
                    from_files(recordings, chat, stopped)
                } else {
                    live::microphone(
                        &cache,
                        live::Model::liquid(chat),
                        stopped,
                        manual,
                        &route,
                        model.voice_chat_language,
                        || {
                            mailboxes
                                .map(|mailboxes| link::Game::new(mailboxes, link::Ready::liquid()))
                                .transpose()
                        },
                    )
                }
            })
        }
        Action::Serve {
            model,
            apis,
            offline,
            door,
            voice,
            share_voice: _,
            language,
            decision_model,
            pipeline,
        } => {
            if let Some(apis) = apis.filter(|apis| !apis.realtime) {
                let door = if offline { door.offline() } else { door };
                door.check(&cache, true)?;
                let stopped = interrupted()?;
                let result = match (apis.speech, apis.transcription) {
                    (true, true) => {
                        modular::serve_speech_transcription(&cache, offline, &door, &stopped)
                    }
                    (true, false) => modular::serve_speech(&cache, offline, &door, &stopped),
                    (false, _) => modular::serve_transcription(&cache, offline, &door, &stopped),
                };
                return result.or_else(|error| {
                    if error.is::<Cancelled>() {
                        Ok(())
                    } else {
                        Err(error)
                    }
                });
            }
            let headless = door.headless();
            ensure!(
                headless || io::stdin().is_terminal(),
                "boubou serve needs a terminal. To run it as a service, add --headless."
            );
            if headless && let profiles::Model::Liquid(profile) = model {
                bail!(
                    "{} offers no voice API to serve unattended. Try {program} serve kokoro:82m --headless.",
                    profile.id
                );
            }
            let door = if offline { door.offline() } else { door };
            let door = match apis {
                Some(apis) => door.beside_realtime(apis.speech, apis.transcription),
                None => door,
            };
            let command = if model.library_voice(voice.as_deref()) {
                format!("Starting {} with a private voice", model.id())
            } else if shared.is_some() {
                format!("Starting {} with a shared private voice", model.id())
            } else {
                format!(
                    "{program} serve {}{}{}{}",
                    model.id(),
                    apis.map_or_else(String::new, |apis| format!(" --apis {apis}")),
                    voice_options(&voice, &language),
                    door.command_flags(offline)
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
            door.check(&cache, headless)?;
            let _checklist = checklist(
                command,
                check.take(),
                model,
                &voices,
                &cache,
                true,
                decision_model,
            );
            match model {
                profiles::Model::Liquid(profile) => {
                    with_liquid(profile, &cache, offline, |chat, stopped| {
                        let service = serve::Service::Liquid(profile.id);
                        let door = serve::Door::open(&door, &cache, service)?;
                        from_browser(&door, chat, stopped)
                    })
                }
                profiles::Model::Modular(id) => modular::run(
                    id,
                    &cache,
                    offline,
                    Some(&door),
                    false,
                    decision_model,
                    voices,
                    language.is_some(),
                    &pipeline,
                    None,
                    None,
                    &audio::Route::default(),
                    &*interrupted()?,
                )
                // A service manager's stop request is how a service is meant to end.
                .or_else(|error| {
                    if headless && error.is::<Cancelled>() {
                        Ok(())
                    } else {
                        Err(error)
                    }
                }),
            }
        }
    })();
    if guided {
        return result.map_err(onboarding::explain_failure);
    }
    result
}

fn validate_serve_apis(cli: &Cli, apple_silicon: bool, linux_x86_64: bool) -> Result<()> {
    let Some(Action::Serve {
        model,
        apis,
        voice,
        language,
        decision_model,
        pipeline,
        ..
    }) = &cli.command
    else {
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
            matches!(model, profiles::Model::Modular(_)),
            "--apis {apis} requires a model with a voice API, such as kokoro:82m."
        );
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
        matches!(model, profiles::Model::Modular(id) if *id == profile),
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
    let Some(Action::Serve {
        model,
        apis,
        door,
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
        !door.headless(),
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

/// Loads a Liquid model and lends its conversation to `converse`.
fn with_liquid(
    model: &'static profiles::Profile,
    cache: &Path,
    offline: bool,
    converse: impl FnOnce(&mut dyn Conversation, &AtomicBool) -> Result<()>,
) -> Result<()> {
    let files = assets::prepare(model, cache, offline)?;
    let stopped = interrupted()?;
    check_cancel(&stopped)?;
    let backend = backend::Backend::start(&files, cache, &stopped)?;
    let result = match model.protocol {
        profiles::Protocol::Realtime => {
            let mut connection = {
                let _progress = progress::Progress::new("Connecting the voice session", None);
                Realtime::connect(backend.realtime()?, files.profile, &stopped)?
            };
            converse(&mut connection, &stopped).map_err(|error| backend.explain_failure(error))
        }
        profiles::Protocol::LiquidAudio { .. } => converse(
            &mut liquid::Liquid::new(files, cache.to_path_buf(), backend),
            &stopped,
        ),
    };
    check_cancel(&stopped)?;
    result
}

/// How a command names the voice and the language it was given.
fn voice_options(voice: &Option<String>, language: &Option<String>) -> String {
    let voice = voice.iter().map(|voice| format!(" --voice {voice}"));
    let language = language.iter().map(|code| format!(" --language {code}"));
    voice.chain(language).collect()
}

/// The startup checklist for `run`, `serve` and `pull` on a terminal. A command typed by hand
/// checks this Mac's memory here; the menu has done so already.
fn checklist(
    command: String,
    check: Option<String>,
    model: profiles::Model,
    voices: &modular::Voices,
    cache: &Path,
    start: bool,
    decision_model: bool,
) -> Option<progress::Checklist> {
    let mut parts = match model {
        profiles::Model::Liquid(profile) => assets::parts(profile, cache),
        profiles::Model::Modular(id) => modular::parts(id, voices, cache),
    }
    .unwrap_or_default();
    if decision_model {
        parts.push(modular::decision_part(cache));
    }
    #[cfg(target_os = "macos")]
    let check = check.or_else(|| onboarding::fit(model, cache));
    let check = check.unwrap_or_else(|| {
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
        format!("{os} · {arch}")
    });
    progress::Checklist::begin(command, check, parts, start)
}

fn read_wav(path: &Path) -> Result<Vec<i16>> {
    let mut wav =
        hound::WavReader::open(path).with_context(|| format!("Cannot read {}", path.display()))?;
    let spec = wav.spec();
    ensure!(
        spec.channels == 1
            && spec.sample_rate == 16_000
            && spec.bits_per_sample == 16
            && spec.sample_format == hound::SampleFormat::Int,
        "{} must be a PCM16 mono WAV at 16 kHz",
        path.display()
    );
    ensure!(
        wav.duration() > 0 && wav.duration() as usize <= voice::MAX_TURN_SAMPLES,
        "Input WAV must be between 0 and 30 seconds"
    );
    wav.samples()
        .collect::<std::result::Result<Vec<i16>, _>>()
        .context("Invalid PCM16 samples")
}

/// The turns of `run --input`, and where their replies go.
struct Recordings {
    turns: Vec<Vec<i16>>,
    output: Option<PathBuf>,
}

impl Recordings {
    /// Reads every input and checks the output path. `None` without inputs.
    fn open(inputs: &[PathBuf], output: Option<&Path>) -> Result<Option<Self>> {
        if inputs.is_empty() {
            return Ok(None);
        }
        let turns = inputs
            .iter()
            .map(|path| read_wav(path))
            .collect::<Result<_>>()?;
        let output = output.map(|path| reply_path(path, inputs)).transpose()?;
        Ok(Some(Self { turns, output }))
    }
}

/// The file that `--output` names. Refuses one that cannot be replaced, or that is an input.
fn reply_path(path: &Path, inputs: &[PathBuf]) -> Result<PathBuf> {
    let Ok(target) = path.canonicalize() else {
        ensure!(
            path.symlink_metadata().is_err(),
            "Cannot save the reply to {}: it is a link to a missing file",
            path.display()
        );
        // A bare file name has an empty parent.
        let folder = path
            .parent()
            .filter(|folder| !folder.as_os_str().is_empty());
        ensure!(
            path.file_name().is_some() && folder.is_none_or(Path::is_dir),
            "Cannot save the reply to {}: its folder does not exist",
            path.display()
        );
        return Ok(path.to_path_buf());
    };
    ensure!(
        target.is_file(),
        "Cannot save the reply to {}: it is not a regular file",
        path.display()
    );
    ensure!(
        !inputs
            .iter()
            .any(|input| input.canonicalize().is_ok_and(|input| input == target)),
        "--output must not name an input file: {}",
        path.display()
    );
    Ok(target)
}

/// Creates the reply file. Fails if anything has that name, even a link: in a shared folder,
/// someone else could have put one there while the model was running.
fn create_reply(path: &Path) -> io::Result<std::fs::File> {
    std::fs::File::create_new(path)
}

fn save_reply(path: &Path, pcm: &[i16]) -> Result<()> {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: 24_000,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let cannot = || format!("Cannot save the reply to {}", path.display());
    let file = create_reply(path).with_context(cannot)?;
    let save = || -> std::result::Result<(), hound::Error> {
        let mut writer = hound::WavWriter::new(io::BufWriter::new(file), spec)?;
        for sample in pcm {
            writer.write_sample(*sample)?;
        }
        writer.finalize()
    };
    save().map_err(|error| {
        let _ = std::fs::remove_file(path);
        anyhow::Error::new(error).context(cannot())
    })
}

/// Speaks the recorded turns in order, in one conversation. The output file appears only at the
/// end, so that a file never looks like the result of a failed run. Only text without speech,
/// which Liquid can return, still saves the other replies.
fn from_files(
    recordings: &Recordings,
    chat: &mut dyn Conversation,
    stopped: &AtomicBool,
) -> Result<()> {
    let Recordings { turns, output } = recordings;
    if let Some(path) = output {
        // Removes the reply of an earlier run, and shows that a new one can be saved.
        std::fs::remove_file(path)
            .or_else(|error| match error.kind() {
                io::ErrorKind::NotFound => Ok(()),
                _ => Err(error),
            })
            .and_then(|()| create_reply(path))
            .and_then(|_| std::fs::remove_file(path))
            .with_context(|| format!("Cannot save the reply to {}", path.display()))?;
    }
    let mut reply = Vec::new();
    progress::finish("Ready. Sending the input files.");
    let mut missing_speech = false;
    for (i, pcm) in turns.iter().enumerate() {
        eprintln!("Turn {}", i + 1);
        while !chat.ready_for_audio()? {
            check_cancel(stopped)?;
            if let Some(Output::ContextCleared) = chat.poll()? {
                eprintln!("[Earlier conversation context cleared.]");
            }
        }
        for chunk in pcm.chunks(1600) {
            check_cancel(stopped)?;
            chat.append_audio(chunk)?;
        }
        chat.finish_audio()?;
        let mut audio_samples = 0;
        let mut has_text = false;
        while chat.busy() && !stopped.load(Ordering::SeqCst) {
            match chat.poll()? {
                Some(Output::Text(text)) => {
                    has_text |= !text.trim().is_empty();
                    print!("{}", talk::plain_lines(&text, "\n"));
                    io::stdout().flush()?;
                }
                Some(Output::Audio(pcm)) => {
                    audio_samples += pcm.len();
                    if output.is_some() {
                        reply.extend(pcm);
                    }
                }
                _ => {}
            }
        }
        println!();
        if stopped.load(Ordering::SeqCst) {
            chat.interrupt()?;
            return Err(Cancelled.into());
        }
        if audio_samples == 0 {
            ensure!(
                has_text,
                "The model returned neither text nor speech for this turn"
            );
            missing_speech = true;
            eprintln!("Turn {} returned text without speech; continuing.", i + 1);
        } else {
            eprintln!(
                "Generated {:.2} s of speech locally.",
                audio_samples as f64 / 24_000.0
            );
        }
    }
    if let Some(path) = output {
        save_reply(path, &reply)?;
    }
    ensure!(
        !missing_speech,
        "The model returned text without speech for one or more turns"
    );
    Ok(())
}

/// Returns the next key or resize event, or waits up to `timeout` for input.
///
/// crossterm 0.29 retries a closed terminal forever inside `event::poll`, and its blocking read
/// can start without input. So crossterm reads only when the terminal has input, or when its
/// last read may still hold parsed events, and never waits itself. A resize sends no input, so
/// it is noticed by comparing the terminal size.
fn next_event(timeout: Duration) -> Result<Option<Event>> {
    static BUFFERED: AtomicBool = AtomicBool::new(false);
    // Until a size is recorded, the first call only records it; a failed or empty read leaves
    // the hang-up check to report a closed terminal.
    if let Some((columns, rows)) = terminal_size() {
        let packed = u32::from(columns) << 16 | u32::from(rows);
        let previous = TERMINAL_SIZE.swap(packed, Ordering::Relaxed);
        if previous != 0 && previous != packed {
            return Ok(Some(Event::Resize(columns, rows)));
        }
    }
    for wait in [Duration::ZERO, timeout] {
        // Check for a hang-up first, even when crossterm may hold buffered events.
        let input = terminal_input(wait)?;
        if (input || BUFFERED.load(Ordering::Relaxed)) && event::poll(Duration::ZERO)? {
            BUFFERED.store(true, Ordering::Relaxed);
            return Ok(Some(event::read()?));
        }
        BUFFERED.store(false, Ordering::Relaxed);
    }
    Ok(None)
}

/// The terminal size `next_event` last saw, to report a resize.
static TERMINAL_SIZE: AtomicU32 = AtomicU32::new(0);

fn terminal_size() -> Option<(u16, u16)> {
    let mut size = unsafe { std::mem::zeroed::<libc::winsize>() };
    (unsafe { libc::ioctl(libc::STDIN_FILENO, libc::TIOCGWINSZ, &mut size) } == 0
        && size.ws_col > 0
        && size.ws_row > 0)
        .then_some((size.ws_col, size.ws_row))
}

/// Records the size a screen is about to draw for. Otherwise a resize between the first draw and
/// the first `next_event` would become the recorded size and never be reported.
fn watch_resizes() {
    if let Some((columns, rows)) = terminal_size() {
        TERMINAL_SIZE.store(
            u32::from(columns) << 16 | u32::from(rows),
            Ordering::Relaxed,
        );
    }
}

/// Waits up to `timeout` and returns whether the terminal has input, failing once it closes.
fn terminal_input(timeout: Duration) -> Result<bool> {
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

struct Terminal;
impl Terminal {
    fn enter() -> Result<Self> {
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

/// Lends the conversation to one browser page at a time, until Ctrl+C.
fn from_browser(
    door: &serve::Door,
    chat: &mut dyn Conversation,
    stopped: &AtomicBool,
) -> Result<()> {
    while let Some(guest) = door.wait(stopped, || chat.poll().map(drop))? {
        let (mut browser, captured) = guest.start();
        let result = live::converse(
            live::Model::liquid(chat),
            &mut browser,
            &captured,
            stopped,
            false,
            None,
            Some(door),
        );
        if !browser.left() || stopped.load(Ordering::SeqCst) {
            return result;
        }
        chat.end_visit()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::VecDeque, fs, sync::atomic::AtomicU64};

    fn validate_serve_apis(cli: &Cli, apple_silicon: bool) -> Result<()> {
        super::validate_serve_apis(cli, apple_silicon, false)
    }

    #[test]
    fn the_stop_source_is_installed_once_and_every_caller_shares_its_flag() {
        let slot = std::sync::Mutex::new(None);
        let mut installs = 0;
        assert!(
            shared_flag(&slot, |_| {
                installs += 1;
                bail!("refused")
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
        assert!(check_cancel(&second).unwrap_err().is::<Cancelled>());
    }

    /// Set in the process that a terminal test starts for itself.
    pub(super) const TERMINAL_CHILD: &str = "BOUBOU_TEST_HANGUP";

    /// Close a real terminal under a separate process, without a controlling-terminal SIGHUP
    /// to hide a stuck reader. The child must leave through the hang-up error, not a signal.
    pub(super) fn hang_up(test: &str, ready: &str, run: impl FnOnce() -> Result<()>) {
        hang_up_with_input(test, b"", &[(ready, b"")], run);
    }

    pub(super) fn hang_up_with_input(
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

    #[derive(Default)]
    pub(super) struct ScriptedChat {
        responses: VecDeque<Vec<Output>>,
        current: std::vec::IntoIter<Output>,
    }

    impl Conversation for ScriptedChat {
        fn busy(&self) -> bool {
            !self.current.as_slice().is_empty()
        }
        fn ready_for_audio(&mut self) -> Result<bool> {
            Ok(!self.busy())
        }
        fn append_audio(&mut self, _: &[i16]) -> Result<()> {
            Ok(())
        }
        fn finish_audio(&mut self) -> Result<()> {
            self.current = self.responses.pop_front().unwrap().into_iter();
            Ok(())
        }
        fn interrupt(&mut self) -> Result<bool> {
            self.current = Vec::new().into_iter();
            Ok(true)
        }
        fn poll(&mut self) -> Result<Option<Output>> {
            Ok(self.current.next())
        }
        fn end_input_without_response(&mut self) -> Result<()> {
            Ok(())
        }
        fn end_visit(&mut self) -> Result<()> {
            self.interrupt().map(drop)
        }
    }

    struct TestWav {
        path: PathBuf,
    }

    impl TestWav {
        fn new(spec: hound::WavSpec, samples: usize) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let directory = std::env::temp_dir().join(format!(
                "boubou-wav-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&directory).unwrap();
            let fixture = Self {
                path: directory.join("input.wav"),
            };
            let mut writer = hound::WavWriter::create(&fixture.path, spec).unwrap();
            for _ in 0..samples {
                match spec.sample_format {
                    hound::SampleFormat::Int => writer.write_sample(123_i32).unwrap(),
                    hound::SampleFormat::Float => writer.write_sample(0.25_f32).unwrap(),
                }
            }
            writer.finalize().unwrap();
            fixture
        }
    }

    impl Drop for TestWav {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(self.path.parent().unwrap());
        }
    }

    fn input_wav_spec() -> hound::WavSpec {
        hound::WavSpec {
            channels: 1,
            sample_rate: 16_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        }
    }

    fn scripted(turns: Vec<Vec<Output>>) -> ScriptedChat {
        ScriptedChat {
            responses: turns.into(),
            ..ScriptedChat::default()
        }
    }

    fn replies(path: &Path) -> Vec<i16> {
        let wav = hound::WavReader::open(path).unwrap();
        assert_eq!((wav.spec().sample_rate, wav.spec().channels), (24_000, 1));
        wav.into_samples()
            .collect::<std::result::Result<_, _>>()
            .unwrap()
    }

    #[test]
    fn file_batch_keeps_later_audio_but_reports_missing_speech() {
        for (first, remaining, expected_pcm, expected_error) in [
            (
                vec![Output::Text("Okay.".into()), Output::Done],
                0,
                Some(vec![123, -456]),
                Some("text without speech"),
            ),
            (vec![Output::Done], 1, None, Some("neither text nor speech")),
            (
                vec![Output::Audio(vec![321]), Output::Done],
                0,
                Some(vec![321, 123, -456]),
                None,
            ),
        ] {
            let fixture = TestWav::new(input_wav_spec(), 320);
            let output = fixture.path.with_file_name("output.wav");
            fs::write(&output, "the reply of an earlier run").unwrap();
            let mut chat = scripted(vec![
                first,
                vec![Output::Audio(vec![123, -456]), Output::Done],
            ]);
            let recordings =
                Recordings::open(&[fixture.path.clone(), fixture.path.clone()], Some(&output));
            let result = from_files(
                &recordings.unwrap().unwrap(),
                &mut chat,
                &AtomicBool::new(false),
            );
            match expected_error {
                Some(message) => assert!(result.unwrap_err().to_string().contains(message)),
                None => result.unwrap(),
            }
            assert_eq!(chat.responses.len(), remaining);
            assert_eq!(output.exists().then(|| replies(&output)), expected_pcm);
        }
    }

    #[test]
    fn a_cancelled_file_batch_saves_nothing() {
        let fixture = TestWav::new(input_wav_spec(), 320);
        let output = fixture.path.with_file_name("output.wav");
        let recordings = Recordings::open(std::slice::from_ref(&fixture.path), Some(&output))
            .unwrap()
            .unwrap();
        let mut chat = scripted(vec![vec![Output::Audio(vec![1]), Output::Done]]);
        let error = from_files(&recordings, &mut chat, &AtomicBool::new(true)).unwrap_err();
        assert!(error.is::<Cancelled>() && !output.exists());
    }

    #[test]
    fn the_reply_path_is_checked_before_any_work() {
        let fixture = TestWav::new(input_wav_spec(), 320);
        let folder = fixture.path.parent().unwrap();
        let open = |output: &Path| {
            Recordings::open(std::slice::from_ref(&fixture.path), Some(output))
                .map(|recordings| recordings.unwrap().output.unwrap())
                .map_err(|error| error.to_string())
        };
        // A bare name goes to the current folder.
        let bare = Path::new("boubou-no-such-reply.wav");
        assert_eq!(open(bare).unwrap(), bare);
        let new = folder.join("reply.wav");
        assert_eq!(open(&new).unwrap(), new);
        assert!(!new.exists());
        assert!(
            open(&folder.join("none/reply.wav"))
                .unwrap_err()
                .contains("folder")
        );
        assert!(open(folder).unwrap_err().contains("regular file"));
        assert!(
            open(Path::new("/dev/null"))
                .unwrap_err()
                .contains("regular file")
        );

        // A link is followed, so that it survives, and cannot hide an input.
        let link = folder.join("link.wav");
        std::os::unix::fs::symlink(&fixture.path, &link).unwrap();
        for path in [&fixture.path, &link] {
            assert!(open(path).unwrap_err().contains("must not name an input"));
        }
        fs::remove_file(&link).unwrap();
        fs::write(&new, "old").unwrap();
        std::os::unix::fs::symlink(&new, &link).unwrap();
        assert_eq!(open(&link).unwrap(), new.canonicalize().unwrap());
        fs::remove_file(&new).unwrap();
        assert!(open(&link).unwrap_err().contains("link to a missing file"));
        assert!(Recordings::open(&[], None).unwrap().is_none());
    }

    #[test]
    fn a_reply_never_follows_a_link_or_replaces_a_file_that_appears_during_the_run() {
        let fixture = TestWav::new(input_wav_spec(), 320);
        let folder = fixture.path.parent().unwrap();
        let (reply, other) = (folder.join("reply.wav"), folder.join("other"));
        fs::write(&other, "someone's file").unwrap();
        // Saving over another name of an input leaves the input alone.
        fs::hard_link(&fixture.path, &reply).unwrap();
        let recordings = Recordings::open(std::slice::from_ref(&fixture.path), Some(&reply));
        let mut chat = scripted(vec![vec![Output::Audio(vec![9]), Output::Done]]);
        from_files(
            &recordings.unwrap().unwrap(),
            &mut chat,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(replies(&reply), [9]);
        assert_eq!(read_wav(&fixture.path).unwrap(), vec![123; 320]);
        fs::remove_file(&reply).unwrap();

        let plant: [fn(&Path, &Path); 3] = [
            |other, reply| std::os::unix::fs::symlink(other, reply).unwrap(),
            |other, reply| fs::hard_link(other, reply).unwrap(),
            |other, reply| {
                std::os::unix::fs::symlink(other.with_file_name("missing"), reply).unwrap();
            },
        ];
        for plant in plant {
            plant(&other, &reply);
            assert!(save_reply(&reply, &[1, 2]).is_err());
            assert_eq!(fs::read_to_string(&other).unwrap(), "someone's file");
            assert!(!folder.join("missing").exists());
            // What someone else put there is left alone.
            assert!(reply.symlink_metadata().is_ok());
            fs::remove_file(&reply).unwrap();
        }
        save_reply(&reply, &[1, 2]).unwrap();
        assert_eq!(replies(&reply), [1, 2]);
    }

    #[test]
    fn reads_pcm16_mono_input_and_accepts_exactly_thirty_seconds() {
        let short = TestWav::new(input_wav_spec(), 320);
        assert_eq!(read_wav(&short.path).unwrap(), vec![123; 320]);

        let boundary = TestWav::new(input_wav_spec(), 30 * 16_000);
        assert_eq!(read_wav(&boundary.path).unwrap().len(), 30 * 16_000);
    }

    #[test]
    fn rejects_empty_and_overlong_wav_input() {
        for samples in [0, 30 * 16_000 + 1] {
            let fixture = TestWav::new(input_wav_spec(), samples);
            assert!(
                read_wav(&fixture.path).is_err(),
                "Accepted {samples} samples"
            );
        }
    }

    #[test]
    fn rejects_unsupported_wav_formats() {
        for spec in [
            hound::WavSpec {
                channels: 2,
                ..input_wav_spec()
            },
            hound::WavSpec {
                sample_rate: 44_100,
                ..input_wav_spec()
            },
            hound::WavSpec {
                bits_per_sample: 8,
                ..input_wav_spec()
            },
            hound::WavSpec {
                bits_per_sample: 24,
                ..input_wav_spec()
            },
            hound::WavSpec {
                bits_per_sample: 32,
                sample_format: hound::SampleFormat::Float,
                ..input_wav_spec()
            },
        ] {
            let fixture = TestWav::new(spec, 320);
            assert!(read_wav(&fixture.path).is_err(), "Accepted {spec:?}");
        }
    }

    #[test]
    fn rejects_missing_malformed_and_truncated_wav_input() {
        let fixture = TestWav::new(input_wav_spec(), 320);
        assert!(read_wav(&fixture.path.with_file_name("missing.wav")).is_err());

        let length = fs::metadata(&fixture.path).unwrap().len();
        fs::OpenOptions::new()
            .write(true)
            .open(&fixture.path)
            .unwrap()
            .set_len(length - 1)
            .unwrap();
        assert!(read_wav(&fixture.path).is_err());

        fs::write(&fixture.path, b"not a WAV file").unwrap();
        assert!(read_wav(&fixture.path).is_err());
    }

    #[test]
    fn model_name_is_explicit_and_matches_the_upstream_model() {
        for command in ["run", "serve", "pull"] {
            for profile in profiles::PROFILES {
                let cli = Cli::try_parse_from(["boubou", command, profile.id]).unwrap();
                let selected = match cli.command.unwrap() {
                    Action::Run { model, .. }
                    | Action::Serve { model, .. }
                    | Action::Pull { model, .. } => model,
                    _ => unreachable!(),
                };
                assert!(
                    matches!(selected, profiles::Model::Liquid(p) if std::ptr::eq(p, *profile))
                );
            }
            assert!(Cli::try_parse_from(["boubou", command]).is_err());
            assert!(Cli::try_parse_from(["boubou", command, "liquid"]).is_err());
            assert!(Cli::try_parse_from(["boubou", command, "other"]).is_err());
        }
    }

    #[test]
    fn output_requires_a_file_input() {
        assert!(
            Cli::try_parse_from([
                "boubou",
                "run",
                profiles::DEFAULT.id,
                "--output",
                "reply.wav"
            ])
            .is_err()
        );
        assert!(Cli::try_parse_from(["boubou", "run", profiles::DEFAULT.id, "--offline"]).is_ok());
        assert!(Cli::try_parse_from(["boubou", "run", "other"]).is_err());
    }

    #[test]
    fn decision_model_is_an_explicit_host_option() {
        for command in ["run", "serve"] {
            let parse = |extra: &[&str]| {
                let args = ["boubou", command, profiles::DEFAULT.id]
                    .into_iter()
                    .chain(extra.iter().copied());
                match Cli::try_parse_from(args).unwrap().command.unwrap() {
                    Action::Run {
                        decision_model,
                        pipeline,
                        ..
                    }
                    | Action::Serve {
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
        for mut line in [systemd, launchd] {
            assert!(line[0].ends_with("/boubou"), "{line:?}");
            // Modular presets are listed only beside a packaged runner, so check this one by
            // name and parse the rest with a preset every build lists.
            assert!(
                profiles::catalog().profiles.contains(&line[2].as_str()),
                "{line:?}"
            );
            line[2] = profiles::DEFAULT.id.into();
            let cli = Cli::try_parse_from(&line).unwrap();
            let Some(Action::Serve {
                offline,
                door,
                pipeline,
                ..
            }) = cli.command
            else {
                panic!("{line:?}")
            };
            assert!(
                offline && door.headless() && pipeline.is_empty(),
                "{line:?}"
            );
        }
    }

    #[test]
    fn transcription_api_cli_validation() {
        let parse = |extra: &[&str]| {
            Cli::try_parse_from(
                ["boubou", "serve", profiles::DEFAULT.id]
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
        let Some(Action::Serve { model, .. }) = &mut cli.command else {
            unreachable!()
        };
        *model = profiles::Model::Modular(modular::WHISPER_PROFILE);
        assert!(validate_serve_apis(&cli, true).is_ok());
        if profiles::Model::all().any(|model| model.id() == modular::WHISPER_PROFILE) {
            let cli = Cli::try_parse_from([
                "boubou",
                "serve",
                modular::WHISPER_PROFILE,
                "--apis",
                "transcription",
            ])
            .unwrap();
            assert!(validate_serve_apis(&cli, true).is_ok());
        }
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
            *model = profiles::Model::Modular(modular::WHISPER_PROFILE);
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
                ["boubou", "serve", profiles::DEFAULT.id]
                    .into_iter()
                    .chain(extra.iter().copied()),
            )
        };
        let mut cli = parse(&["--apis", "speech"]).unwrap();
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
        let Some(Action::Serve { model, .. }) = &mut cli.command else {
            unreachable!()
        };
        *model = profiles::Model::Modular(modular::POCKET_SPEECH_PROFILE);
        assert!(validate_serve_apis(&cli, true).is_ok());
        if profiles::Model::all().any(|model| model.id() == modular::POCKET_SPEECH_PROFILE) {
            let cli = Cli::try_parse_from([
                "boubou",
                "serve",
                modular::POCKET_SPEECH_PROFILE,
                "--apis",
                "speech",
            ])
            .unwrap();
            assert!(validate_serve_apis(&cli, true).is_ok());
        }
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
            *model = profiles::Model::Modular(modular::POCKET_SPEECH_PROFILE);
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
                ["boubou", "serve", profiles::DEFAULT.id, "--apis", api]
                    .into_iter()
                    .chain(extra.iter().copied()),
            )
            .unwrap();
            let Some(Action::Serve { model, .. }) = &mut cli.command else {
                unreachable!()
            };
            *model = profiles::Model::Modular(modular::POCKET_SPEECH_PROFILE);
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
        for option in [
            &["--voice", "alba"][..],
            &["--language", "en"],
            &["--decision-model"],
            &["--stt", "whisper"],
        ] {
            assert!(
                super::validate_serve_apis(&parse("transcription", option), false, true).is_err()
            );
        }
        for api in ["speech,transcription", "transcription,speech"] {
            let cli = parse(api, &[]);
            assert!(super::validate_serve_apis(&cli, false, true).is_ok());
            assert!(super::validate_serve_apis(&cli, false, false).is_err());
            for option in [
                &["--voice", "alba"][..],
                &["--language", "en"],
                &["--decision-model"],
                &["--stt", "whisper"],
            ] {
                assert!(super::validate_serve_apis(&parse(api, option), false, true).is_err());
            }
        }
        let mut wrong_profile = parse("speech", &[]);
        let Some(Action::Serve { model, .. }) = &mut wrong_profile.command else {
            unreachable!()
        };
        *model = profiles::Model::Modular(modular::WHISPER_PROFILE);
        assert!(
            super::validate_serve_apis(&wrong_profile, false, true)
                .unwrap_err()
                .to_string()
                .contains(modular::POCKET_SPEECH_PROFILE)
        );
        for option in [
            &["--voice", "alba"][..],
            &["--language", "en"],
            &["--decision-model"],
            &["--stt", "whisper"],
        ] {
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
                ["boubou", "serve", profiles::DEFAULT.id]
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
            *model = profiles::Model::Modular(modular::POCKET_SPEECH_PROFILE);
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
            *model = profiles::Model::Modular(modular::POCKET_SPEECH_PROFILE);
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
        // A test build offers only the Liquid models on the command line.
        let parse = |id: profiles::Model, args: &[&str]| {
            let line = ["boubou", "serve", profiles::DEFAULT.id];
            let mut cli = Cli::try_parse_from(line.iter().chain(args))?;
            if let Some(Action::Serve { model, .. }) = &mut cli.command {
                *model = id;
            }
            Ok::<_, clap::Error>(cli)
        };
        let kokoro = profiles::Model::Modular("kokoro:82m");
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
                let cli = parse(kokoro, &["--apis", list]).unwrap();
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
                    let cli = parse(kokoro, &args).unwrap();
                    assert!(super::validate_serve_apis(&cli, true, false).is_ok());
                }
            }
        }
        for (model, voice, reason) in [
            (
                profiles::Model::Liquid(&profiles::DEFAULT),
                &[][..],
                "a model with a voice API",
            ),
            (
                profiles::Model::Modular("qwen3-tts:0.6b-customvoice"),
                &["--voice", "grandma"],
                "a built-in voice",
            ),
        ] {
            let args = [&["--apis", "speech,realtime"], voice].concat();
            let error = super::validate_serve_apis(&parse(model, &args).unwrap(), true, false);
            let error = error.unwrap_err().to_string();
            assert!(
                error.starts_with("--apis realtime,speech ") && error.contains(reason),
                "{error}"
            );
        }
        for list in [
            "realtime,realtime",
            "realtime,",
            ",realtime",
            "realtime,phone",
        ] {
            assert!(parse(kokoro, &["--apis", list]).is_err(), "{list}");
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
            // A test build offers only the Liquid models on the command line.
            let folder = folder.to_str().unwrap();
            let line = [
                "boubou",
                "--voices-dir",
                folder,
                "serve",
                profiles::DEFAULT.id,
            ];
            let mut cli = Cli::try_parse_from(line.iter().chain(args)).unwrap();
            if let Some(Action::Serve { model, .. }) = &mut cli.command {
                *model = profiles::Model::Modular(id);
            }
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
            ("kokoro:82m", true, from(1), model),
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
        let parse = |line: &str| {
            let cli = Cli::try_parse_from(line.split(' ')).unwrap();
            match cli.command.unwrap() {
                Action::Run {
                    offline, pipeline, ..
                }
                | Action::Serve {
                    offline, pipeline, ..
                } => (offline, pipeline.join(" ")),
                _ => unreachable!(),
            }
        };
        let id = profiles::DEFAULT.id;
        for command in ["run", "serve"] {
            assert_eq!(
                parse(&format!("boubou {command} {id} --offline")),
                (true, String::new())
            );
            assert_eq!(
                parse(&format!(
                    "boubou {command} {id} --offline --stt whisper --language auto"
                )),
                (true, "--stt whisper --language auto".into())
            );
        }
        let voice = |line: &str| match Cli::try_parse_from(line.split(' ')).unwrap().command {
            Some(Action::Run { voice, .. } | Action::Serve { voice, .. }) => voice,
            _ => unreachable!(),
        };
        for command in ["run", "serve"] {
            let line = format!("boubou {command} {id} --voice ono_anna --stt whisper");
            assert_eq!(voice(&line).as_deref(), Some("ono_anna"));
            assert_eq!(parse(&line), (false, "--stt whisper".into()));
            assert_eq!(voice(&format!("boubou {command} {id}")), None);
        }
        // Boubou's own --language comes before the pipeline's options; a later one is theirs.
        let language = |line: &str| match Cli::try_parse_from(line.split(' ')).unwrap().command {
            Some(Action::Run { language, .. } | Action::Serve { language, .. }) => language,
            _ => unreachable!(),
        };
        for command in ["run", "serve"] {
            let line = format!("boubou {command} {id} --voice ryan --language de");
            assert_eq!(language(&line).as_deref(), Some("de"));
            assert_eq!(parse(&line), (false, String::new()));
            let line = format!("boubou {command} {id} --stt whisper --language auto");
            assert_eq!(language(&line), None);
        }
        // The first pipeline option ends Boubou's own: a later --port goes to the pipeline.
        assert_eq!(
            parse(&format!(
                "boubou serve {id} --port 3000 --tts kokoro --port 1"
            )),
            (false, "--tts kokoro --port 1".into())
        );
    }

    #[test]
    fn manual_recording_is_available_only_for_the_microphone() {
        assert!(
            Cli::try_parse_from([
                "boubou",
                "run",
                profiles::DEFAULT.id,
                "--manual",
                "--offline"
            ])
            .is_ok()
        );
        assert!(
            Cli::try_parse_from([
                "boubou",
                "run",
                profiles::DEFAULT.id,
                "--manual",
                "--input",
                "question.wav"
            ])
            .is_err()
        );
    }
}
