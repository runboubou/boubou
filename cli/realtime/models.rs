//! Built-in choices for a terminal conversation. Every stage is required.
use crate::{models::supported, run::Usage};
use anyhow::{Context, Result, bail};
use boubou_runtime::models::{
    catalog::{Model, Selection},
    pin::alias,
};

#[derive(clap::Args, Clone, Debug)]
pub(crate) struct Options {
    /// Speech recognition model.
    #[arg(long, value_name = "MODEL", default_value = "whisper-base")]
    stt: String,
    /// Language model.
    #[arg(long, value_name = "MODEL", default_value = "Qwen3.5-4B-Q4_K_M")]
    llm: String,
    /// Speech model.
    #[arg(long, value_name = "MODEL", default_value = "phonon:31m-en")]
    tts: String,
    /// Built-in voice. Defaults to the speech model's first voice.
    #[arg(long, value_name = "NAME")]
    voice: Option<String>,
}

impl Options {
    pub(super) fn resolve(&self) -> Result<Selection> {
        let stages = [
            ("stt", alias(&self.stt)),
            ("llm", alias(&self.llm)),
            ("tts", alias(&self.tts)),
        ];
        let unsupported = |stage: &str| {
            Usage::dynamic(format!(
                "Unsupported --{stage} model. Use `boubou list` for built-in models."
            ))
        };
        let voice = self.voice.as_deref().map(|name| ("voice", name));
        Selection::resolve(stages.into_iter().chain(voice)).map_err(|error| {
            match (error.hardware, error.field) {
                (Some(reason), _) => anyhow::anyhow!(reason),
                (_, "voice") => Usage::new(
                    "Unsupported --voice for this --tts model. Omit --voice to use its default.",
                )
                .into(),
                (_, stage) => unsupported(stage).into(),
            }
        })
    }

    /// Move one picker row (STT, LLM, TTS, voice) to its next or previous choice.
    pub(super) fn cycle(&mut self, row: usize, forward: bool) -> Result<()> {
        let Selection {
            stt: Some(stt),
            llm: Some(llm),
            tts: Some(tts),
            ..
        } = self.resolve()?
        else {
            unreachable!("resolve fills every stage")
        };
        match row {
            0 => {
                let ids = ids(|m| matches!(m, Model::Recognition(_)));
                self.stt = adjacent(ids, stt.id(), forward)?;
            }
            1 => {
                let ids = ids(|m| matches!(m, Model::Generation(_)));
                self.llm = adjacent(ids, llm.id(), forward)?;
            }
            2 => {
                let ids = ids(|m| matches!(m, Model::Speech(_)));
                self.tts = adjacent(ids, tts.id(), forward)?;
                self.voice = None;
            }
            3 => {
                let voices = tts.voices().map(str::to_owned);
                self.voice = Some(adjacent(voices, tts.voice(), forward)?);
            }
            _ => bail!("Unknown realtime choice."),
        }
        Ok(())
    }
}

/// Match the variant because reference models also report the speech operation.
fn ids(stage: fn(&Model) -> bool) -> impl Iterator<Item = String> {
    supported().filter(stage).map(|m| m.id().to_owned())
}

fn adjacent(choices: impl Iterator<Item = String>, current: &str, forward: bool) -> Result<String> {
    let choices: Vec<_> = choices.collect();
    let at = choices
        .iter()
        .position(|choice| choice == current)
        .context("The current choice is no longer available.")?;
    let step = if forward { 1 } else { choices.len() - 1 };
    Ok(choices[(at + step) % choices.len()].clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Cli {
        #[command(flatten)]
        options: Options,
    }

    fn options(args: &[&str]) -> Options {
        Cli::parse_from([&["realtime"][..], args].concat()).options
    }

    /// The resolved choices in picker order.
    fn rows(options: &Options) -> [String; 4] {
        let selection = options.resolve().unwrap();
        let tts = selection.tts.unwrap();
        [
            selection.stt.unwrap().id().into(),
            selection.llm.unwrap().id().into(),
            tts.id().into(),
            tts.voice().into(),
        ]
    }

    #[test]
    fn defaults_and_aliases_resolve_to_the_same_models() {
        let expected = ["whisper-base", "Qwen3.5-4B-Q4_K_M", "phonon:31m-en", "Zoey"];
        assert_eq!(rows(&options(&[])), expected);
        let aliases = ["--stt=whisper", "--llm=qwen3.5:4b", "--tts=phonon"];
        assert_eq!(rows(&options(&aliases)), expected);
    }

    #[test]
    fn invalid_choices_name_their_option() {
        let stored = format!("--llm=bd1.{}", "A".repeat(43));
        for (arg, option) in [
            ("--stt=phonon", "--stt"),
            ("--llm=missing", "--llm"),
            (stored.as_str(), "--llm"),
            ("--tts=qwen3-tts:0.6b-base", "--tts"),
            ("--voice=missing", "--voice"),
        ] {
            let error = options(&[arg]).resolve().unwrap_err();
            assert!(error.is::<Usage>(), "{arg}: {error}");
            assert!(
                error
                    .to_string()
                    .starts_with(&format!("Unsupported {option} ")),
                "{arg}: {error}"
            );
        }
    }

    #[test]
    fn every_row_wraps_through_valid_choices_in_both_directions() {
        for row in 0..4 {
            let mut options = options(&[]);
            let start = rows(&options);
            options.cycle(row, false).unwrap();
            let previous = rows(&options);
            assert_ne!(previous[row], start[row]);
            options.cycle(row, true).unwrap();
            assert_eq!(rows(&options), start);

            let mut seen = vec![start[row].clone()];
            loop {
                options.cycle(row, true).unwrap();
                let current = rows(&options);
                if current == start {
                    break;
                }
                assert!(!seen.contains(&current[row]), "{current:?}");
                seen.push(current[row].clone());
            }
            assert_eq!(seen.last(), Some(&previous[row]));
        }
    }

    #[test]
    fn changing_the_speech_model_resets_the_voice() {
        let mut options = options(&["--voice=Juniper"]);
        options.cycle(2, true).unwrap();
        options.cycle(2, false).unwrap();
        assert_eq!(rows(&options)[3], "Zoey");
    }
}
