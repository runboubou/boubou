//! File recognition.
use crate::http::{Refusal, Request, Stream, form};
use anyhow::Result;
use boubou_runtime::models::catalog::{Model, Recognizer, Unsupported};
use serde_json::json;
use std::cell::RefCell;

pub(crate) const FORMATS: [&str; 3] = ["json", "text", "verbose_json"];

impl Request<'_, '_> {
    /// Checks every field before decoding the recording or acquiring a worker.
    pub(crate) fn transcription(
        &self,
        mut client: impl Stream,
        model: &str,
        backend: Option<&str>,
        form: &form::Form<'_>,
    ) -> Result<()> {
        let binding = match self.runtime().resolve_id("transcription", model, backend) {
            Ok(Model::Recognition(binding)) => binding,
            Ok(_) => return self.unsupported(&mut client, Unsupported::Model),
            Err(error) => return self.unsupported(&mut client, error),
        };
        let language = form.fields.get("language").copied().unwrap_or_default();
        let language = language.trim().to_ascii_lowercase();
        for (&name, value) in &form.fields {
            let valid = match name {
                "model" | "backend" => true,
                "response_format" => FORMATS.contains(value),
                "language" => language.is_empty() || binding.accepts_language(&language),
                "prompt" => value.trim().is_empty(),
                "temperature" => value
                    .trim()
                    .parse::<f64>()
                    .is_ok_and(|t| t == Recognizer::TEMPERATURE),
                "stream" => *value == "false",
                _ => false,
            };
            if !valid {
                let reason = "Unsupported transcription option or value.";
                return self.bad(&mut client, name, reason);
            }
        }
        let Some(_working) = self.begin() else {
            return self.refuse(&mut client, Refusal::ShuttingDown);
        };
        let Ok(pcm) = boubou_runtime::audio::decode(form.file) else {
            let reason = "Send WAV, FLAC, MP3 or Ogg (Vorbis or Opus) audio of up to 600 seconds.";
            return self.option_error(&mut client, "file", "invalid_audio", reason);
        };
        let hint = (!language.is_empty()).then_some(language.as_str());
        let visitor = RefCell::new(&mut client);
        let heard = self
            .runtime()
            .recognize_language(&binding, &pcm, hint, &|| {
                self.waiting(&mut *visitor.borrow_mut(), self.cancelled())
            });
        let (text, language) = match heard {
            Ok(result) => result,
            Err(error) => return self.stopped(&mut client, error),
        };
        let format = form.fields.get("response_format").copied();
        let (kind, body) = match format {
            Some("text") => ("text/plain", text),
            Some("verbose_json") => {
                // Whole milliseconds at 16 kHz.
                let duration = (pcm.len() as f64 / 16.).round() / 1000.;
                let body = json!({"task": "transcribe", "language": language.unwrap_or_default(), "duration": duration,
                    "text": text});
                ("application/json", body.to_string())
            }
            _ => ("application/json", json!({"text": text}).to_string()),
        };
        self.complete(&mut client, kind, binding.backend, &body)
    }
}
