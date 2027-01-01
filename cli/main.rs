#[cfg(not(any(
    target_os = "macos",
    target_os = "linux",
    all(windows, target_arch = "x86_64", target_env = "msvc")
)))]
compile_error!("Boubou supports macOS, Linux and Windows x64 MSVC.");

mod models;
mod pin;
mod realtime;
mod run;
mod speaker;

use anyhow::Result;
use boubou_runtime::{Cancelled, models::cache};
use clap::{
    CommandFactory, FromArgMatches, Parser, Subcommand,
    error::{ContextKind, ErrorKind},
};
use std::{
    io::{self, IsTerminal, Write},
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
    /// Use a separate store for models and local API credentials.
    #[arg(long, global = true, env = "BOUBOU_HOME")]
    cache_dir: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Action>,
}

#[derive(Subcommand)]
enum Action {
    /// List supported built-ins, or the IDs stored in this cache.
    List {
        /// Show saved model IDs, even if their files need repair.
        #[arg(long)]
        pins: bool,
    },
    /// Run a model directly. Reuse a saved Hub selection without going online.
    Run(run::Run),
    /// Have a local voice conversation using the microphone and speakers.
    Realtime(realtime::Options),
    /// Pin a Hugging Face model or voice into a deterministic JSON record.
    Pin(pin::Pin),
    /// Forget a stored bd1. ID and its names. Keep shared model files.
    Forget {
        /// A local bd1. ID from boubou list --pins.
        id: String,
    },
    /// Run the local server for apps.
    Serve(models::Serve),
    /// Download and verify a model, or update a saved Hub selection.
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

fn error_message(error: &anyhow::Error) -> String {
    let mut message = format!("{error:#}");
    if let Some(cache::NoSpace::Records) = error.downcast_ref() {
        message.push_str(" Use the same BOUBOU_HOME or --cache-dir for both commands.");
    }
    message
}

fn main() {
    let code = match run() {
        Ok(()) => 0,
        Err(error) if error.is::<Cancelled>() => 130,
        Err(error) => {
            // The terminal may already be gone; printing must not panic on the way out.
            if run::stderr(format!("\nboubou: {}\n", error_message(&error)))
                .is_err_and(|e| e.is::<Cancelled>())
            {
                130
            } else if error.is::<run::Usage>() {
                2
            } else {
                1
            }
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

fn progress(label: &str) {
    // A cache hit can check many voices from the same bundle.
    static LAST: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
    if let Ok(mut last) = LAST.lock()
        && *last != label
    {
        let _ = run::stderr(format!("{label}\n"));
        label.clone_into(&mut last);
    }
}

fn speech_progress(label: &str) {
    if !io::stderr().is_terminal()
        || !["Verifying ", "Connecting ", "Receiving "]
            .iter()
            .any(|prefix| label.starts_with(prefix))
    {
        progress(label);
    }
}

fn run() -> Result<()> {
    if std::env::args_os().skip(1).eq(["--setup-check"]) {
        writeln!(io::stdout(), "boubou {}", env!("CARGO_PKG_VERSION"))?;
        return Ok(());
    }
    boubou_runtime::installation::pin_cli()?;
    let matches = match command_line().try_get_matches() {
        Ok(matches) => matches,
        Err(e) => {
            // Keep the usage line without echoing unquoted text or rejected values.
            if (e.kind() == ErrorKind::UnknownArgument
                || e.get(ContextKind::InvalidValue).is_some())
                && let Some(usage) = e.get(ContextKind::Usage)
                && usage.to_string().contains("boubou run ")
            {
                clap::Error::raw(e.kind(), format!(
                    "Invalid argument. Quote text or put -- before leading hyphens.\n\n{usage}\n"
                )).exit();
            }
            e.exit()
        }
    };
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());
    let Some(command) = cli.command else {
        command_line().print_help()?;
        writeln!(io::stdout())?;
        return Ok(());
    };
    let cache = match cli.cache_dir {
        Some(dir) => dir,
        None => cache::account_root()?,
    };
    match command {
        Action::Run(_) => (),
        Action::Realtime(_) => cache::listen(speech_progress),
        _ => cache::listen(progress),
    }
    match command {
        Action::List { pins: true } => {
            let runtime = boubou_runtime::Runtime::new(&cache, true);
            let check = run::interruptible()?;
            let write = run::writer(io::stdout(), &check)?;
            for id in runtime.record_ids()? {
                write(format!("{id}\n").into_bytes())?;
            }
            Ok(())
        }
        Action::List { .. } => {
            let mut out = io::BufWriter::new(io::stdout().lock());
            for model in models::supported() {
                writeln!(out, "{}", model.id())?;
            }
            out.flush()?;
            Ok(())
        }
        Action::Run(model) => model.execute(&cache),
        Action::Realtime(options) => options.execute(&cache),
        Action::Pin(pin) => pin.execute(&cache),
        Action::Forget { id } => {
            anyhow::ensure!(
                boubou_runtime::models::pin::valid_id(&id),
                run::Usage::new("Use a stored model ID from `boubou list --pins`.")
            );
            let check = run::interruptible()?;
            boubou_runtime::Runtime::new(&cache, true).forget(&id, &check)?;
            run::stderr(format!("Forgot {id}. Kept shared files.\n"))
        }
        Action::Serve(serve) => serve.run(&cache),
        Action::Pull { model, offline } => models::pull(model, &cache, offline),
        Action::Doctor(model) => models::doctor(model, &cache),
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
                assert_eq!(model.resolve(None).unwrap().id(), listed.id());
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
            include_str!("service/boubou-offline.service")
                .lines()
                .find_map(|line| line.strip_prefix("ExecStart="))
                .unwrap()
                .split_whitespace()
                .collect()
        };
        let program = if cfg!(target_os = "macos") {
            "/Users/USER/.local/bin/boubou"
        } else {
            "%h/.local/opt/boubou/boubou"
        };
        assert_eq!(line[0], program);
        let cli = Cli::try_parse_from(&line).unwrap();
        let Some(Action::Serve(serve)) = cli.command else {
            panic!("{line:?}")
        };
        assert!(serve.offline && serve.headless, "{line:?}");
    }
}
