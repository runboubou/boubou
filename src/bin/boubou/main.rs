#[cfg(not(any(
    target_os = "macos",
    target_os = "linux",
    all(windows, target_arch = "x86_64", target_env = "msvc")
)))]
compile_error!("Boubou supports macOS, Linux and Windows x64 MSVC.");

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn main() {
    boubou::run_cli();
}

#[cfg(any(windows, test))]
#[path = "../../modular/windows/mod.rs"]
mod windows;

/// The parts of the library that the Windows host shares. It does not use all of them.
#[cfg(windows)]
#[allow(dead_code)]
#[path = "../.."]
mod shared {
    pub(crate) mod gaps;
    pub(crate) mod link;
    pub(crate) mod owner;
    pub(crate) mod trace;
    pub(crate) mod voice;
}
#[cfg(windows)]
use shared::{
    gaps,
    trace::{self, trace},
    voice,
};
#[cfg(all(test, target_os = "linux"))]
#[allow(dead_code)]
#[path = "../../gaps.rs"]
mod gaps;
#[cfg(all(test, target_os = "linux"))]
#[allow(dead_code)]
#[path = "../../trace.rs"]
mod trace;
#[cfg(all(test, target_os = "linux"))]
use trace::trace;
#[cfg(all(test, target_os = "linux"))]
#[allow(dead_code)]
#[path = "../.."]
mod shared {
    pub(crate) mod link {
        pub(crate) mod app;
    }
}

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    use clap::Parser;
    use std::{io::Write, path::PathBuf, process::ExitCode};

    #[derive(Parser)]
    #[command(name = "boubou", bin_name = "boubou", version)]
    enum Cli {
        /// Serve the installed Pocket speech profile locally.
        Serve {
            model: String,
            #[arg(long)]
            apis: String,
            #[arg(long, required = true)]
            headless: bool,
            #[arg(long, required = true)]
            local: bool,
            #[arg(long, required = true)]
            require_key: bool,
            #[arg(long)]
            runner: PathBuf,
            #[arg(long)]
            index: PathBuf,
            #[arg(long)]
            index_sha256: String,
            #[arg(long)]
            offline: bool,
        },
        /// Check an unpacked Windows T1 runner offline.
        Verify {
            runner: PathBuf,
            index: PathBuf,
            /// SHA-256 of the index from a trusted source.
            #[arg(long, value_name = "DIGEST")]
            index_sha256: String,
            /// Also check the separately installed decision model offline.
            #[arg(long, value_name = "DIR")]
            decision_model: Option<PathBuf>,
        },
        /// Talk with a verified Windows T1 runner by holding Right Ctrl or typing.
        /// Keeps the microphone open. Replies are spoken.
        Run {
            runner: PathBuf,
            index: PathBuf,
            /// SHA-256 of the index from a trusted source.
            #[arg(long, value_name = "DIGEST")]
            index_sha256: String,
            /// A folder that holds an app's mailbox, or a game's data folder. Repeat for more.
            #[arg(long, value_name = "FOLDER")]
            game_folder: Vec<PathBuf>,
        },
    }

    let (runner, index, index_sha256, decision_model) = match Cli::try_parse() {
        Ok(Cli::Serve {
            model,
            apis,
            headless: _,
            local: _,
            require_key: _,
            runner,
            index,
            index_sha256,
            offline: _,
        }) => {
            if model != "pocket-tts:english_2026-10"
                || !matches!(
                    apis.as_str(),
                    "speech" | "transcription" | "speech,transcription" | "transcription,speech"
                )
            {
                let _ = writeln!(
                    std::io::stderr(),
                    "Use the Pocket English profile with --apis speech, transcription or speech,transcription."
                );
                return ExitCode::from(2);
            }
            let mode = match apis.as_str() {
                "speech" => windows::runner::SelectedMode::Speech,
                "transcription" => windows::runner::SelectedMode::Transcription,
                _ => windows::runner::SelectedMode::SpeechTranscription,
            };
            return match windows::selected::serve(&runner, &index, &index_sha256, mode) {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) if error.is::<windows::runner::Cancelled>() => ExitCode::from(130),
                Err(error) => {
                    let _ = writeln!(std::io::stderr(), "boubou: {error}");
                    ExitCode::FAILURE
                }
            };
        }
        Ok(Cli::Verify {
            runner,
            index,
            index_sha256,
            decision_model,
        }) => (runner, index, index_sha256, decision_model),
        Ok(Cli::Run {
            runner,
            index,
            index_sha256,
            game_folder,
        }) => {
            return match windows::console::run(&runner, &index, &index_sha256, game_folder) {
                Ok(()) => ExitCode::SUCCESS,
                // Ctrl+C, as on macOS and Linux.
                Err(error) if error.is::<windows::runner::Cancelled>() => ExitCode::from(130),
                Err(error) => {
                    let _ = writeln!(std::io::stderr(), "boubou: {error}");
                    ExitCode::FAILURE
                }
            };
        }
        Err(help) if !help.use_stderr() => help.exit(),
        Err(_) => {
            // Parser errors can include the argument that failed.
            let _ = writeln!(
                std::io::stderr(),
                "Usage: boubou verify <RUNNER> <INDEX> --index-sha256 <DIGEST> [--decision-model <DIR>]\n       boubou run <RUNNER> <INDEX> --index-sha256 <DIGEST> [--game-folder <FOLDER>]...\n       boubou serve pocket-tts:english_2026-10 --apis speech --headless --local --require-key --runner <DIR> --index <FILE> --index-sha256 <DIGEST> [--offline]"
            );
            return ExitCode::from(2);
        }
    };
    let result = windows::verify::runner(&runner, &index, &index_sha256).and_then(|count| {
        let extra = decision_model
            .as_deref()
            .map(windows::verify::decision)
            .transpose()?;
        Ok((count, extra))
    });
    match result {
        Ok((count, extra)) => {
            let _ = writeln!(std::io::stdout(), "Verified {count} T1 runner files.");
            if let Some(extra) = extra {
                let _ = writeln!(std::io::stdout(), "Verified {extra} decision model files.");
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            let _ = writeln!(std::io::stderr(), "boubou: {error}");
            ExitCode::FAILURE
        }
    }
}
