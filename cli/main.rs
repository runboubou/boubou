#[cfg(not(any(
    target_os = "macos",
    target_os = "linux",
    all(windows, target_arch = "x86_64", target_env = "msvc")
)))]
compile_error!("Boubou supports macOS, Linux and Windows x64 MSVC.");

mod models;
mod run;

use anyhow::{Context, Result};
use boubou_runtime::Cancelled;
use clap::{
    CommandFactory, FromArgMatches, Parser, Subcommand,
    error::{ContextKind, ErrorKind},
};
use std::{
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
    #[command(subcommand)]
    command: Option<Action>,
}

#[derive(Subcommand)]
enum Action {
    /// List the model IDs available on this computer.
    List,
    /// Run one model directly. Download missing files unless offline.
    Run(run::Run),
    /// Run the local server for apps.
    Serve(models::Serve),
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
    boubou_runtime::models::cache::listen(|label| {
        let _ = run::stderr(format!("{label}\n"));
    });
    let code = match run() {
        Ok(()) => 0,
        Err(error) if error.is::<Cancelled>() => 130,
        Err(error) => {
            // The terminal may already be gone; printing must not panic on the way out.
            if run::stderr(format!("\nboubou: {error:#}\n")).is_err_and(|e| e.is::<Cancelled>()) {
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

fn run() -> Result<()> {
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
        println!();
        return Ok(());
    };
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
        Action::Run(model) => model.execute(&cache),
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
