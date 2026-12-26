//! Speech and recognition through Runtime, without a worker's HTTP API.
use super::*;
use boubou_runtime::{
    models::catalog::{self, Speech},
    workers::InferenceError,
};

const FORMATS: [&str; 3] = ["json", "text", "verbose_json"];

/// What a file can be sent as, and how a conversation names its models.
pub(super) fn capabilities(details: &mut Value) {
    let transcription = &mut details["transcription"];
    transcription.as_object_mut().unwrap().remove("model");
    transcription["input_formats"] = json!(["wav", "flac", "mp3", "ogg"]);
    transcription["formats"] = json!(FORMATS);
    transcription["max_file_bytes"] = MAX_FILE_BYTES.into();
    transcription["max_seconds"] = MAX_SECONDS.into();
    if details["realtime"].is_object() {
        details["realtime"] = json!({
            "selection": ["stt", "llm", "tts"], "turn_detection": ["manual", "server_vad"],
            "sample_rates_hz": [16000, 24000], "default_sample_rate_hz": 24000,
            "max_turn_seconds": boubou_runtime::audio::MAX_TURN_SAMPLES/16000,
            "min_commit_ms": boubou_runtime::audio::MIN_TURN_SAMPLES/16, "max_message_bytes": MAX_MESSAGE
        });
    }
}

/// One binding of recognition or generation, or null for another operation.
pub(super) fn describe(model: Model, _: &mut Value) -> Value {
    match model {
        Model::Recognition(binding) => {
            let codes = crate::host::LANGUAGES.map(|(code, _)| code);
            let codes = codes.iter().filter(|code| binding.accepts_language(code));
            json!({
                "id": binding.backend, "formats": FORMATS,
                "incremental": false, "sample_rate_hz": 16000, "max_seconds": MAX_SECONDS,
                "language_codes": codes.collect::<Vec<_>>(), "temperature": catalog::Recognizer::TEMPERATURE
            })
        }
        Model::Generation(binding) => {
            let (temperature, top_p) = binding.default_sampling();
            json!({"id": binding.backend,"context_tokens":binding.context_tokens,
                "default_context_tokens":binding.defaults.total,"default_max_output_tokens":binding.defaults.output,
                "default_temperature":temperature,"default_top_p":top_p,
                "max_prompt_bytes":boubou_runtime::generation::MAX_PROMPT,
                "incremental":true,"tools":true})
        }
        _ => Value::Null,
    }
}

// A live WAV has no final size. Its HTTP chunk terminator is the receipt.
fn wave(bytes: Option<usize>) -> [u8; 44] {
    let mut header =
        *b"RIFF....WAVEfmt \x10\0\0\0\x01\0\x01\0\xc0\x5d\0\0\x80\xbb\0\0\x02\0\x10\0data....";
    header[4..8].copy_from_slice(&bytes.map_or(u32::MAX, |n| n as u32 + 36).to_le_bytes());
    header[40..].copy_from_slice(&bytes.map_or(u32::MAX, |n| n as u32).to_le_bytes());
    header
}

fn chunk(client: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    write!(client, "{:x}\r\n", bytes.len())?;
    client.write_all(bytes)?;
    client.write_all(b"\r\n")?;
    client.flush()
}

impl Request<'_, '_> {
    /// Fails once `stop` is set or the client has left. Keeps in `early` what it sends meanwhile.
    pub(super) fn waiting(
        &self,
        client: &mut impl Read,
        early: &mut Vec<u8>,
        stop: &AtomicBool,
    ) -> Result<()> {
        crate::check_cancel(stop)?;
        self.socket.set_nonblocking(true)?;
        let connected = connected(client, early);
        self.socket.set_nonblocking(false)?;
        ensure!(connected, boubou_runtime::Cancelled);
        Ok(())
    }

    /// Checks every field before decoding the recording or acquiring a worker.
    pub(super) fn transcription(
        &self,
        mut client: impl Stream,
        _: &str,
        form: &form::Form<'_>,
    ) -> Result<()> {
        let (model, backend) = match choice(form) {
            Ok(choice) => choice,
            Err(field) => return self.bad(&mut client, field, "Specify a non-empty value."),
        };
        let binding = match catalog::recognition(model, backend) {
            Ok(binding) => binding,
            Err(cause) => return self.unsupported(&mut client, cause),
        };
        let language = form.fields.get("language").copied().unwrap_or_default();
        let language = language.trim().to_ascii_lowercase();
        for (name, value) in &form.fields {
            let valid = match name.as_str() {
                "model" | "backend" => true,
                "response_format" => FORMATS.contains(value),
                "language" => language.is_empty() || binding.accepts_language(&language),
                "prompt" => value.trim().is_empty(),
                "temperature" => value
                    .trim()
                    .parse::<f64>()
                    .is_ok_and(|t| t == catalog::Recognizer::TEMPERATURE),
                "stream" => *value == "false",
                _ => false,
            };
            if !valid {
                let reason = "Unsupported transcription option or value.";
                return self.bad(&mut client, name, reason);
            }
        }
        if form.file.len() as u64 > MAX_FILE_BYTES {
            let error = json!({"type": "invalid_request_error", "code": "file_too_large",
                "param": "file", "message": "Send a recording of at most 25 MiB."});
            let error = json!({"error": error});
            return self.send(&mut client, "413 Content Too Large", error);
        }
        let Some(_working) = self.begin() else {
            return Refusal::ShuttingDown.send(&mut client, self.cors, false);
        };
        let Ok(pcm) = boubou_runtime::audio::decode(form.file) else {
            let reason = "Send WAV, FLAC, MP3 or Ogg Vorbis audio of up to 600 seconds.";
            return self.option_error(&mut client, "file", "invalid_audio", reason);
        };
        let hint = (!language.is_empty()).then_some(language.as_str());
        let visitor = RefCell::new(&mut client);
        let heard = self.runtime.recognize(binding, &pcm, hint, &|| {
            let stop = &self.desk.cancelled;
            self.waiting(&mut *visitor.borrow_mut(), &mut Vec::new(), stop)
        });
        let text = match heard {
            Ok(text) => text,
            Err(error) => return self.stopped(&mut client, error),
        };
        let format = form.fields.get("response_format").copied();
        let (kind, body) = match format {
            Some("text") => ("text/plain", text),
            Some("verbose_json") => {
                // Whole milliseconds at 16 kHz. The recognizer does not report a language.
                let duration = (pcm.len() as f64 / 16.).round() / 1000.;
                let body = json!({"task": "transcribe", "language": "", "duration": duration,
                    "text": text});
                ("application/json", body.to_string())
            }
            _ => ("application/json", json!({"text": text}).to_string()),
        };
        self.complete(&mut client, kind, binding.backend, &body)
    }

    pub(super) fn native_speech(
        &self,
        client: &mut impl Stream,
        binding: &'static Speech,
        text: &str,
        wav: bool,
        streaming: bool,
    ) -> Result<()> {
        let Some(_working) = self.begin() else {
            return Refusal::ShuttingDown.send(client, self.cors, false);
        };
        let client = RefCell::new(client);
        // Discard trailing bytes so they cannot hide EOF on this one-request connection.
        let check = |stop| self.waiting(&mut *client.borrow_mut(), &mut Vec::new(), stop);
        let mut started = false;
        let transfer = (|| -> Result<()> {
            let mut reading = self
                .runtime
                .speak(binding, text, &|| check(&self.desk.closing))?;
            let mut buffered = Vec::new();
            let head = |client: &mut dyn Write| -> io::Result<()> {
                let format = if wav { "wav" } else { "pcm" };
                write!(
                    client,
                    "HTTP/1.1 200 OK\r\nContent-Type: audio/{format}\r\n\
                     Cache-Control: no-store\r\n{}Boubou-Backend: {}\r\n\
                     Boubou-Voice: {}\r\nConnection: close\r\n",
                    self.cors, binding.backend, binding.voice,
                )
            };
            while let Some(frame) = reading.next_pcm(&|| check(&self.desk.cancelled))? {
                if streaming {
                    let mut client = client.borrow_mut();
                    if !started {
                        started = true;
                        head(&mut *client)?;
                        client.write_all(b"Transfer-Encoding: chunked\r\n\r\n")?;
                        if wav {
                            chunk(&mut *client, &wave(None))?;
                        }
                    }
                    chunk(&mut *client, frame)?;
                } else {
                    buffered.extend_from_slice(frame);
                }
            }
            let mut client = client.borrow_mut();
            if streaming {
                chunk(&mut *client, &[])?;
            } else {
                started = true;
                head(&mut *client)?;
                let size = buffered.len();
                let length = size + if wav { 44 } else { 0 };
                write!(client, "Content-Length: {length}\r\n\r\n")?;
                if wav {
                    client.write_all(&wave(Some(size)))?;
                }
                client.write_all(&buffered)?;
                client.flush()?;
            }
            Ok(())
        })();
        let Err(error) = transfer else { return Ok(()) };
        // Once committed, closing without the final chunk signals truncation.
        if started {
            return Ok(());
        }
        self.stopped(client.into_inner(), error)
    }

    /// Says why Runtime did not finish, while no part of an answer has been sent.
    pub(super) fn stopped(&self, client: &mut impl Write, error: anyhow::Error) -> Result<()> {
        let stage = error.downcast_ref::<Model>().map(|m| match m {
            Model::Speech(_) => "tts",
            Model::Recognition(_) => "stt",
            Model::Generation(_) => "llm",
            _ => "model",
        });
        let failure = error.downcast_ref::<InferenceError>();
        let (status, code) = match failure {
            Some(InferenceError::InvalidInput) => {
                return self.bad(client, "input", &error.to_string());
            }
            Some(InferenceError::MissingFiles) => ("503 Service Unavailable", "missing_files"),
            Some(InferenceError::Timeout) => ("504 Gateway Timeout", "runner_timeout"),
            Some(InferenceError::Failed) => ("500 Internal Server Error", "inference_failed"),
            None if stage.is_some()
                && !error.is::<Unavailable>()
                && !error.is::<boubou_runtime::Cancelled>() =>
            {
                ("503 Service Unavailable", "runner_unavailable")
            }
            None => return self.failure(client, error),
        };
        self.send(
            client,
            status,
            json!({"error": {
                "message": failure.map_or_else(||"Could not load the selected model.".to_string(),ToString::to_string), "type": "server_error", "code": code, "param": stage
            }}),
        )
    }
}
