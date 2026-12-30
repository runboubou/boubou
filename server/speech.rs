//! Speech from a named voice or a reference recording.
use crate::http::{Refusal, Request, Stream, chunk, finish, form};
use anyhow::Result;
use boubou_runtime::{
    activity,
    models::{
        MAX_INPUT_CHARS,
        catalog::{self, Model, Unsupported},
        pin,
    },
    tts::Sample,
};
use serde_json::{Map, Value};
use std::io::Write;

enum Voice<'a> {
    Named(&'a catalog::Bound<catalog::Speech>, Option<&'a str>),
    Reference(Sample<'a>),
}

// A live WAV has no final size. Its HTTP chunk terminator is the receipt.
fn wave(bytes: Option<usize>) -> [u8; 44] {
    let mut header =
        *b"RIFF....WAVEfmt \x10\0\0\0\x01\0\x01\0\xc0\x5d\0\0\x80\xbb\0\0\x02\0\x10\0data....";
    header[4..8].copy_from_slice(&bytes.map_or(u32::MAX, |n| n as u32 + 36).to_le_bytes());
    header[40..].copy_from_slice(&bytes.map_or(u32::MAX, |n| n as u32).to_le_bytes());
    header
}

impl Request<'_, '_> {
    pub(crate) fn speaker(
        &self,
        model: &str,
        backend: Option<&str>,
        voice: Option<&str>,
    ) -> Result<catalog::Bound<catalog::Speech>, Unsupported> {
        match self.runtime().resolve_id("speech", model, backend)? {
            Model::Speech(binding) => binding.with_voice(voice),
            _ => Err(Unsupported::Model),
        }
    }

    pub(crate) fn reference_speech(
        &self,
        mut client: impl Stream,
        model: &str,
        backend: Option<&str>,
        form: &form::Form<'_>,
    ) -> Result<()> {
        let binding = match self.runtime().resolve_id("reference", model, backend) {
            Ok(Model::Reference(binding)) => binding,
            Ok(_) => return self.unsupported(&mut client, Unsupported::Model),
            Err(error) => return self.unsupported(&mut client, error),
        };
        let fields = &form.fields;
        for (&name, &value) in fields {
            let valid = match name {
                "model" | "backend" | "input" | "language" | "reference_text" => true,
                "stream" => matches!(value, "true" | "false"),
                "response_format" => matches!(value, "wav" | "pcm"),
                "stream_format" => value == "audio",
                "speed" => value.trim().parse::<f64>() == Ok(catalog::Speech::SPEED.into()),
                "instructions" => value.trim().is_empty(),
                _ => false,
            };
            if !valid {
                return self.bad(&mut client, name, "Unsupported speech option or value.");
            }
        }
        let field = |name: &str| fields.get(name).copied().unwrap_or_default();
        let input = field("input");
        if input.trim().is_empty() || input.chars().count() > MAX_INPUT_CHARS {
            return self.bad(
                &mut client,
                "input",
                "Send 1 to 4096 characters of nonblank text.",
            );
        }
        let Some(_working) = self.begin() else {
            return self.refuse(&mut client, Refusal::ShuttingDown);
        };
        let sample = match Sample::new(
            binding,
            form.file,
            field("reference_text"),
            field("language"),
        ) {
            Ok(sample) => sample,
            Err("file") => {
                return self.option_error(
                    &mut client,
                    "file",
                    "invalid_audio",
                    "Send 3 to 30 seconds of WAV, FLAC, MP3, Ogg (Vorbis or Opus) or M4A (AAC-LC) audio.",
                );
            }
            Err(name) => {
                return self.bad(
                    &mut client,
                    name,
                    "Send 1 to 500 reference characters and an exact supported language code.",
                );
            }
        };
        self.native_speech(
            &mut client,
            Voice::Reference(sample),
            input,
            field("response_format") != "pcm",
            field("stream") == "true",
        )
    }

    pub(crate) fn speech(
        &self,
        mut client: impl Stream,
        fields: &Map<String, Value>,
    ) -> Result<()> {
        let text_field = |name: &str| fields.get(name).and_then(Value::as_str);
        let Some(model) = text_field("model").filter(|s| !s.trim().is_empty()) else {
            return self.bad(&mut client, "model", "Specify a speech model.");
        };
        let Some(text) = text_field("input") else {
            return self.bad(
                &mut client,
                "input",
                "Provide the text to read as a string.",
            );
        };
        for name in ["backend", "voice", "language"] {
            if fields
                .get(name)
                .is_some_and(|value| value.as_str().is_none_or(|s| s.trim().is_empty()))
            {
                return self.bad(&mut client, name, "Specify a non-empty string.");
            }
        }
        let backend = text_field("backend");
        let named = text_field("voice");
        let binding = match self.speaker(model, backend, named) {
            Ok(binding) => binding,
            Err(error) => return self.unsupported(&mut client, error),
        };
        for (key, value) in fields {
            let valid = match key.as_str() {
                "model" | "backend" | "input" | "voice" => true,
                "language" => binding.languages().any(|code| code == value),
                "stream" => value.is_boolean(),
                "response_format" => matches!(value.as_str(), Some("wav" | "pcm")),
                "stream_format" => value == "audio",
                "speed" => value.as_f64() == Some(catalog::Speech::SPEED.into()),
                "instructions" => value.as_str().is_some_and(|s| s.trim().is_empty()),
                _ => false,
            };
            if !valid {
                return self.bad(&mut client, key, "Unsupported speech option or value.");
            }
        }
        let Some(_working) = self.begin() else {
            return self.refuse(&mut client, Refusal::ShuttingDown);
        };
        self.native_speech(
            &mut client,
            Voice::Named(&binding, text_field("language")),
            text,
            text_field("response_format") != Some("pcm"),
            fields
                .get("stream")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        )
    }

    fn native_speech(
        &self,
        client: &mut impl Stream,
        voice: Voice<'_>,
        text: &str,
        wav: bool,
        streaming: bool,
    ) -> Result<()> {
        self.transfer(client, |output, check| {
            let runtime = self.runtime();
            let begin = || check(self.closing());
            let (mut reading, backend, name) = match voice {
                Voice::Named(binding, language) => (
                    runtime.speak_language(binding, text, language, &begin)?,
                    binding.backend,
                    // A pinned label can hold any text, which a header cannot carry intact.
                    (!pin::valid_id(binding.id())).then(|| binding.voice()),
                ),
                Voice::Reference(sample) => {
                    let backend = sample.backend();
                    (
                        runtime.speak_reference(sample, text, &begin)?,
                        backend,
                        None,
                    )
                }
            };
            // Synthesis and delivery overlap. Stay active between frames and until the last write.
            let _delivery = activity::processing();
            let kind = if wav { "audio/wav" } else { "audio/pcm" };
            let mut buffered = Vec::new();
            while let Some(frame) = reading.next_pcm(&|| check(self.cancelled()))? {
                if streaming {
                    if !output.started {
                        self.start(output, kind, Some(backend), name, None)?;
                        if wav {
                            chunk(output, &wave(None))?;
                        }
                    }
                    chunk(output, frame)?;
                } else {
                    buffered.extend_from_slice(frame);
                }
            }
            if streaming {
                finish(output)?;
            } else {
                let size = buffered.len();
                let length = size + if wav { 44 } else { 0 };
                self.start(output, kind, Some(backend), name, Some(length))?;
                if wav {
                    output.write_all(&wave(Some(size)))?;
                }
                output.write_all(&buffered)?;
                output.flush()?;
            }
            Ok(())
        })
    }
}
