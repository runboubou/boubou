//! Conversation profiles off Apple silicon. `boubou serve` can hold one conversation model for a
//! browser page, or run the same local service without one.

mod terminal;

use crate::{
    listener::Listen,
    progress,
    serve::{Beside, DEFAULT_PORT},
    unix::{checklist, interrupted, model_parser, stopped_cleanly},
};
use anyhow::{Result, ensure};
use boubou_server::host;
use std::{
    io::{self, IsTerminal},
    path::Path,
};
use terminal::Listener;

pub use boubou_runtime::profiles::Model;

/// The models this build serves. A test build has no package beside it, so it takes the catalog's.
pub fn supported() -> impl Iterator<Item = Model> {
    let models: Vec<_> = if cfg!(test) {
        let catalog = boubou_runtime::profiles::catalog();
        catalog.profiles.iter().copied().map(Model).collect()
    } else {
        Model::all().collect()
    };
    models.into_iter()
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

#[derive(clap::Args)]
pub struct Serve {
    /// The model to talk with through a browser page, on this computer or a phone on the same
    /// Wi-Fi. Without one, Boubou runs as a service for apps on this computer, as with
    /// --headless, and loads no model at start.
    #[arg(value_parser = model_parser())]
    model: Option<Model>,
    /// Limit the service to speech, transcription or both, separated by commas.
    /// Apps name the model in each request. For a conversation preset, include
    /// realtime and any file operations you want to offer beside it.
    #[arg(long, value_name = "LIST")]
    apis: Option<ServeApis>,
    /// Use cached assets only. Never download.
    #[arg(long)]
    pub offline: bool,
    #[command(flatten)]
    pub listen: Listen,
    /// Use a built-in voice for apps and phones. Kokoro has af_heart, ef_dora, jf_alpha and 51
    /// more, each speaking the language its first letter names; KittenTTS has bella, jasper,
    /// luna, bruno, rosie, hugo, kiki and leo; Supertonic has m1 to m5 and f1 to f5; Pocket TTS
    /// has alba, marius, lola and 24 more, each speaking the config's language; Phonon has zoey,
    /// miles, old-mortlake and 34 more.
    #[arg(long)]
    voice: Option<String>,
    /// The language to talk in, as a code such as fr, for a model whose voices speak several:
    /// Supertonic, in 24 European languages.
    #[arg(long)]
    language: Option<String>,
    /// Prepare the optional local action model (about 600 MB). Sessions must still opt in.
    #[arg(long)]
    decision_model: bool,
    /// Speech-to-speech options that replace a modular model's own, such as `--stt whisper`.
    /// Put them after Boubou's options.
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pipeline: Vec<String>,
}

impl Serve {
    pub fn run(self, cache: &Path) -> Result<()> {
        self.validate(cfg!(all(target_os = "linux", target_arch = "x86_64")))?;
        let stopped = interrupted()?;
        let files = self.apis.map(|apis| Beside {
            speech: apis.speech,
            transcription: apis.transcription,
        });
        let options = self.listen.options(self.offline, files);
        let Some(model) = self.model else {
            return stopped_cleanly(boubou_server::local::serve(
                cache,
                self.offline,
                &options,
                &stopped,
            ));
        };
        if self.apis.is_some_and(|apis| !apis.realtime) {
            options.check(cache, true)?;
            return stopped_cleanly(host::serve_transcription(
                cache,
                self.offline,
                &options,
                &stopped,
                &Listener,
            ));
        }
        let headless = self.listen.headless;
        ensure!(
            headless || io::stdin().is_terminal(),
            "boubou serve needs a terminal. To run it as a service, add --headless."
        );
        let command = self.command_line(model);
        let language = self.language.as_deref();
        let (model, voice) = model.voiced(self.voice.as_deref(), language, cache)?;
        let voices = host::Voices::serve(model, voice, language, &self.pipeline, cache);
        ensure!(
            self.apis.is_none() || voices.public.is_some(),
            "--apis with realtime requires a built-in voice."
        );
        options.check(cache, headless)?;
        let decision = self.decision_model.then(|| host::decision_part(cache));
        let _checklist = checklist(command, model, &voices, cache, true, decision);
        let result = host::serve(
            model.id(),
            cache,
            self.offline,
            &options,
            self.decision_model,
            &voices,
            language.is_some(),
            &self.pipeline,
            &stopped,
            &Listener,
        );
        if headless {
            stopped_cleanly(result)
        } else {
            result
        }
    }

    /// Refuses options that cannot work together, before anything is prepared. `file_apis` says
    /// whether this computer can run the file operations.
    fn validate(&self, file_apis: bool) -> Result<()> {
        let Some(model) = self.model else {
            ensure!(
                self.apis.is_none_or(|apis| !apis.realtime)
                    && self.voice.is_none()
                    && self.language.is_none()
                    && !self.decision_model
                    && self.pipeline.is_empty(),
                "boubou serve without a model accepts only listener options, --offline and file \
                 operations in --apis."
            );
            ensure!(
                self.apis.is_none() || file_apis,
                "File APIs require Apple Silicon or x86-64 Linux."
            );
            return Ok(());
        };
        ensure!(
            !self
                .pipeline
                .iter()
                .any(|arg| arg == "--apis" || arg.starts_with("--apis=")),
            "Put --apis before pipeline options."
        );
        // With realtime it is the same service as without --apis, so the same models, voices and
        // options.
        let Some(apis) = self.apis.filter(|apis| !apis.realtime) else {
            return Ok(());
        };
        ensure!(
            !apis.speech,
            "Run `boubou serve --apis {apis}` without a model. Send the model with each request."
        );
        ensure!(file_apis, "--apis {apis} requires x86-64 Linux.");
        let profile = host::POCKET_SPEECH_PROFILE;
        ensure!(
            model.id() == profile,
            "--apis {apis} requires model {profile}."
        );
        ensure!(
            self.voice.is_none()
                && self.language.is_none()
                && !self.decision_model
                && self.pipeline.is_empty(),
            "--apis {apis} cannot use --voice, --language, --decision-model, or pipeline options."
        );
        Ok(())
    }

    /// The command the checklist shows. It keeps the voice, listener and access policy when
    /// someone copies it.
    fn command_line(&self, model: Model) -> String {
        let mut line = format!("boubou serve {}", model.id());
        if let Some(apis) = self.apis {
            line.push_str(&format!(" --apis {apis}"));
        }
        if let Some(voice) = &self.voice {
            line.push_str(&format!(" --voice {voice}"));
        }
        if let Some(language) = &self.language {
            line.push_str(&format!(" --language {language}"));
        }
        let listen = &self.listen;
        if listen.port != DEFAULT_PORT {
            line.push_str(&format!(" --port {}", listen.port));
        }
        for (on, flag) in [
            (listen.local, " --local"),
            (listen.require_key, " --require-key"),
            (listen.headless, " --headless"),
            (listen.lan, " --lan"),
            (self.offline, " --offline"),
            (listen.self_signed && !self.offline, " --self-signed"),
        ] {
            if on {
                line.push_str(flag);
            }
        }
        line
    }
}

pub fn pull(model: Model, cache: &Path, offline: bool) -> Result<()> {
    let id = model.id();
    let voices = host::Voices::local(id, None, cache);
    let command = format!("boubou pull {id}");
    let _checklist = checklist(command, model, &voices, cache, false, None);
    host::prepare(id, &voices, cache, offline)?;
    let ready = format!("{id} is ready. Run: boubou serve {id} --offline");
    if !progress::finish(&ready) {
        eprintln!("{ready}");
    }
    Ok(())
}

pub fn doctor(model: Model, cache: &Path) -> Result<()> {
    host::doctor(model.id(), cache)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    /// A model every catalog has.
    const KOKORO: &str = "kokoro:82m";

    #[derive(Parser)]
    struct Line {
        #[command(flatten)]
        serve: Serve,
    }

    fn parse(args: &[&str]) -> Result<Serve, clap::Error> {
        Line::try_parse_from([&["serve"], args].concat()).map(|line| line.serve)
    }

    fn refusal(args: &[&str]) -> String {
        let serve = parse(args).unwrap();
        serve.validate(true).unwrap_err().to_string()
    }

    #[test]
    fn serve_without_a_model_accepts_listener_options_and_file_filters() {
        for args in [
            &[] as &[&str],
            &["--offline", "--port", "3000", "--require-key"],
            &["--headless", "--lan"],
            &["--apis", "speech"],
            &["--apis", "transcription"],
            &["--apis", "speech,transcription"],
            &["--apis=transcription,speech", "--offline"],
        ] {
            let serve = parse(args).unwrap();
            assert!(serve.model.is_none(), "{args:?}");
            assert!(serve.validate(true).is_ok(), "{args:?}");
            assert_eq!(
                serve.validate(false).is_ok(),
                serve.apis.is_none(),
                "{args:?}"
            );
        }
        // --lan still needs --headless, as with a model.
        assert!(parse(&["--lan"]).is_err());
        for args in [
            &["--apis", "speech", "--voice", "alba"][..],
            &["--apis", "realtime"],
            &["--voice", "alba"],
            &["--language", "en"],
            &["--decision-model"],
        ] {
            assert_eq!(
                refusal(args),
                "boubou serve without a model accepts only listener options, --offline and file \
                 operations in --apis."
            );
        }
    }

    #[test]
    fn file_filters_reject_ambiguous_lists_and_a_speech_preset() {
        for list in [
            "",
            "invalid",
            "speech,speech",
            "speech,,transcription",
            "speech, transcription",
            "Speech",
            "realtime,realtime",
            "realtime,",
            ",realtime",
        ] {
            assert!(parse(&["--apis", list]).is_err(), "{list}");
        }
        assert!(parse(&["--apis"]).is_err());
        assert!(parse(&["--apis", "speech", "--apis", "transcription"]).is_err());
        for list in ["speech", "speech,transcription", "transcription,speech"] {
            let error = refusal(&[host::POCKET_SPEECH_PROFILE, "--apis", list]);
            assert!(error.contains("without a model"), "{error}");
        }
    }

    #[test]
    fn the_transcription_preset_is_checked_before_startup() {
        let preset = [host::POCKET_SPEECH_PROFILE, "--apis", "transcription"];
        let serve = parse(&preset).unwrap();
        assert!(serve.validate(true).is_ok());
        assert!(serve.validate(false).is_err());
        assert!(
            refusal(&[KOKORO, "--apis", "transcription"]).contains(host::POCKET_SPEECH_PROFILE)
        );
        for option in [
            &["--voice", "alba"][..],
            &["--language", "en"],
            &["--decision-model"],
            &["--stt", "whisper"],
        ] {
            let error = refusal(&[&preset[..], option].concat());
            assert!(error.contains("cannot use"), "{option:?}: {error}");
        }
        for late in [&["--apis", "transcription"][..], &["--apis=transcription"]] {
            let error = refusal(&[&[KOKORO, "--stt", "whisper"], late].concat());
            assert!(error.contains("before pipeline"), "{error}");
        }
    }

    #[test]
    fn apis_with_realtime_take_any_order_and_the_options_of_the_full_service() {
        for (list, name) in [
            ("realtime", "realtime"),
            ("speech,realtime", "realtime,speech"),
            ("transcription,realtime", "realtime,transcription"),
            (
                "transcription,speech,realtime",
                "realtime,speech,transcription",
            ),
        ] {
            for options in [
                &[] as &[&str],
                &["--voice", "af_heart"],
                &["--language", "fr"],
                &["--decision-model"],
                &["--stt", "whisper"],
            ] {
                let serve = parse(&[&[KOKORO, "--apis", list], options].concat()).unwrap();
                assert_eq!(serve.apis.unwrap().to_string(), name);
                assert!(serve.validate(false).is_ok(), "{list} {options:?}");
            }
        }
    }

    #[test]
    fn the_shown_command_keeps_the_voice_and_listener() {
        let shown = |args: &[&str]| {
            let serve = parse(args).unwrap();
            serve.command_line(serve.model.unwrap())
        };
        assert_eq!(shown(&[KOKORO]), "boubou serve kokoro:82m");
        assert_eq!(
            shown(&[
                KOKORO,
                "--self-signed",
                "--lan",
                "--headless",
                "--port",
                "3000",
                "--voice",
                "af_heart",
                "--apis",
                "speech,realtime",
            ]),
            "boubou serve kokoro:82m --apis realtime,speech --voice af_heart --port 3000 \
             --headless --lan --self-signed"
        );
    }

    #[test]
    fn pipeline_options_follow_the_model_and_boubou_options() {
        let serve = parse(&[KOKORO, "--decision-model", "--offline"]).unwrap();
        assert!(serve.offline && serve.decision_model && serve.pipeline.is_empty());
        // Boubou's own --language comes before the pipeline's options; a later one is theirs, as
        // is an option Boubou has retired.
        for (args, voice, pipeline) in [
            (
                &["--offline", "--stt", "whisper", "--language", "auto"][..],
                None,
                "--stt whisper --language auto",
            ),
            (
                &["--voice", "af_heart", "--tts", "kokoro", "--port", "1"],
                Some("af_heart"),
                "--tts kokoro --port 1",
            ),
            (&["--wyoming-port", "1"], None, "--wyoming-port 1"),
        ] {
            let serve = parse(&[&[KOKORO], args].concat()).unwrap();
            assert_eq!(serve.voice.as_deref(), voice);
            assert_eq!(serve.pipeline.join(" "), pipeline);
            assert!(serve.language.is_none());
            assert_eq!(serve.listen.port, DEFAULT_PORT);
        }
    }
}
