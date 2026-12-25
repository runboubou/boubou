//! `boubou` on Windows: checks an unpacked runner and serves the local API.

use boubou_runtime::{
    models::windows as verify,
    workers::windows::{Cancelled, SelectedMode, interrupt},
};
use clap::Parser;
use std::{io::Write, path::PathBuf, process::ExitCode};

#[derive(Parser)]
#[command(name = "boubou", bin_name = "boubou", version)]
enum Cli {
    /// Serve the local API on loopback, offline and with a key. Each request picks its models.
    Serve {
        /// Serve only this installed Pocket speech profile instead.
        #[arg(requires_all = ["apis", "headless", "local", "require_key", "runner"])]
        model: Option<String>,
        #[arg(long, requires = "model")]
        apis: Option<String>,
        #[arg(long)]
        headless: bool,
        #[arg(long)]
        local: bool,
        #[arg(long)]
        require_key: bool,
        /// An installed runner instead of the release one.
        #[arg(long, value_name = "DIR", requires_all = ["index", "index_sha256"])]
        runner: Option<PathBuf>,
        #[arg(long, value_name = "FILE", requires = "runner")]
        index: Option<PathBuf>,
        #[arg(long, value_name = "DIGEST", requires = "runner")]
        index_sha256: Option<String>,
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
            runner,
            index,
            index_sha256,
            ..
        }) => {
            let source = runner
                .zip(index)
                .zip(index_sha256)
                .map(|((runner, index), pin)| (runner, index, pin));
            let mode = apis.as_deref().and_then(|apis| match apis {
                "speech" => Some(SelectedMode::Speech),
                "transcription" => Some(SelectedMode::Transcription),
                "speech,transcription" | "transcription,speech" => {
                    Some(SelectedMode::SpeechTranscription)
                }
                _ => None,
            });
            let served = match (model.as_deref(), mode, source) {
                (None, _, source) => interrupt::watch().and_then(|stopped| {
                    boubou_server::windows::local(source, stopped, std::io::stdout())
                }),
                (
                    Some(boubou_runtime::models::POCKET_SPEECH_PROFILE),
                    Some(mode),
                    Some((runner, index, pin)),
                ) => interrupt::watch().and_then(|stopped| {
                    boubou_server::windows::serve(&runner, &index, &pin, mode, stopped)
                }),
                _ => {
                    let _ = writeln!(
                        std::io::stderr(),
                        "Use the Pocket English profile with --apis speech, transcription or speech,transcription."
                    );
                    return ExitCode::from(2);
                }
            };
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
                "Usage: boubou verify <RUNNER> <INDEX> --index-sha256 <DIGEST> [--decision-model <DIR>]\n       boubou serve [--offline] [--runner <DIR> --index <FILE> --index-sha256 <DIGEST>]\n       boubou serve pocket-tts:english_2026-10 --apis speech --headless --local --require-key --runner <DIR> --index <FILE> --index-sha256 <DIGEST> [--offline]"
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serve_needs_no_profile_and_takes_a_whole_runner_or_none() {
        let runner = "--runner r --index i --index-sha256 d";
        let profile = "pocket-tts:english_2026-10 --apis speech";
        let flags = "--headless --local --require-key";
        for (args, parses) in [
            (String::new(), true),
            (format!("{flags} --offline"), true),
            (runner.into(), true),
            ("--runner r".into(), false),
            ("--runner r --index i".into(), false),
            ("--index i --index-sha256 d".into(), false),
            ("--apis speech".into(), false),
            (format!("{profile} {flags} {runner}"), true),
            (format!("{profile} {runner}"), false),
            (format!("{profile} {flags}"), false),
            (
                format!("pocket-tts:english_2026-10 {flags} {runner}"),
                false,
            ),
        ] {
            let parsed = Cli::try_parse_from(
                ["boubou", "serve"]
                    .into_iter()
                    .chain(args.split_whitespace()),
            );
            assert_eq!(parsed.is_ok(), parses, "{args}");
        }
    }
}
