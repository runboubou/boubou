//! `boubou` on Windows: checks an unpacked runner and serves the selected Pocket APIs locally.

use boubou_runtime::{
    models::windows as verify,
    workers::windows::{Cancelled, SelectedMode, interrupt},
};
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
}

pub fn main() -> ExitCode {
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
            let mode = match (model.as_str(), apis.as_str()) {
                ("pocket-tts:english_2026-10", "speech") => SelectedMode::Speech,
                ("pocket-tts:english_2026-10", "transcription") => SelectedMode::Transcription,
                ("pocket-tts:english_2026-10", "speech,transcription" | "transcription,speech") => {
                    SelectedMode::SpeechTranscription
                }
                _ => {
                    let _ = writeln!(
                        std::io::stderr(),
                        "Use the Pocket English profile with --apis speech, transcription or speech,transcription."
                    );
                    return ExitCode::from(2);
                }
            };
            let served = interrupt::watch().and_then(|stopped| {
                boubou_server::windows::serve(&runner, &index, &index_sha256, mode, stopped)
            });
            return match served {
                Ok(()) => ExitCode::SUCCESS,
                // Ctrl+C, as on macOS and Linux.
                Err(error) if error.is::<Cancelled>() => ExitCode::from(130),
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
        Err(help) if !help.use_stderr() => help.exit(),
        Err(_) => {
            // Parser errors can include the argument that failed.
            let _ = writeln!(
                std::io::stderr(),
                "Usage: boubou verify <RUNNER> <INDEX> --index-sha256 <DIGEST> [--decision-model <DIR>]\n       boubou serve pocket-tts:english_2026-10 --apis speech --headless --local --require-key --runner <DIR> --index <FILE> --index-sha256 <DIGEST> [--offline]"
            );
            return ExitCode::from(2);
        }
    };
    let result = verify::runner(&runner, &index, &index_sha256).and_then(|count| {
        let extra = decision_model
            .as_deref()
            .map(verify::decision)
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
