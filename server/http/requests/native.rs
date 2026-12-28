//! File recognition and streaming or buffered speech.
use super::speech::Voice;
use super::*;
use boubou_runtime::{models::catalog::Recognizer, workers::InferenceError};

pub(super) const FORMATS: [&str; 3] = ["json", "text", "verbose_json"];

// A live WAV has no final size. Its HTTP chunk terminator is the receipt.
pub(super) fn wave(bytes: Option<usize>) -> [u8; 44] {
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

pub(super) enum Permission {
    BuiltIn,
    Private(Arc<boubou_runtime::voices::registry::Registered>),
    #[cfg(unix)]
    Preview(boubou_runtime::voices::Pinned),
}

impl Permission {
    fn deliver<T>(&self, send: impl FnOnce() -> T) -> Option<T> {
        match self {
            Self::BuiltIn => Some(send()),
            Self::Private(grant) => grant.deliver(send),
            #[cfg(unix)]
            Self::Preview(voice) => (!voice.changed()).then(send),
        }
    }
}

/// A slow client cannot keep its grant alive. Authorize each nonblocking
/// write, including buffered audio, TLS flushes and the final HTTP chunk.
pub(super) struct Output<'a, W> {
    pub(super) client: &'a RefCell<W>,
    pub(super) permission: &'a Permission,
    pub(super) cancelled: &'a AtomicBool,
    pub(super) started: bool,
}

impl<W: Write> Output<'_, W> {
    fn send<T>(&self, mut write: impl FnMut(&mut W) -> io::Result<T>) -> io::Result<T> {
        let start = Instant::now();
        loop {
            if self.cancelled.load(Ordering::SeqCst) {
                return Err(ErrorKind::PermissionDenied.into());
            }
            let result = self
                .permission
                .deliver(|| write(&mut self.client.borrow_mut()));
            match result.ok_or(ErrorKind::PermissionDenied)? {
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    if start.elapsed() >= WRITE_TIMEOUT {
                        return Err(ErrorKind::TimedOut.into());
                    }
                    thread::sleep(ADMITTING);
                }
                result => return result,
            }
        }
    }
}

impl<W: Write> Write for Output<'_, W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let n = self.send(|client| client.write(&bytes[..bytes.len().min(16 * 1024)]))?;
        self.started |= n > 0;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.send(Write::flush)
    }
}

impl Request<'_, '_> {
    /// Fails once `stop` is set or the client has left.
    pub(super) fn waiting(&self, client: &mut impl Read, stop: &AtomicBool) -> Result<()> {
        boubou_runtime::check_cancel(stop)?;
        self.socket.set_nonblocking(true)?;
        let connected = connected(client);
        self.socket.set_nonblocking(false)?;
        ensure!(connected, boubou_runtime::Cancelled);
        Ok(())
    }

    /// Checks every field before decoding the recording or acquiring a worker.
    pub(super) fn transcription(
        &self,
        mut client: impl Stream,
        binding: &'static Recognizer,
        form: &form::Form<'_>,
    ) -> Result<()> {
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
        if form.file.len() > boubou_runtime::audio::MAX_INPUT_BYTES {
            let error = json!({"type": "invalid_request_error", "code": "file_too_large",
                "param": "file", "message": "Send a recording of at most 25 MiB."});
            let error = json!({"error": error});
            return self.send(&mut client, "413 Content Too Large", error);
        }
        let Some(_working) = self.begin() else {
            return Refusal::ShuttingDown.send(&mut client, self.cors, false);
        };
        let Ok(pcm) = boubou_runtime::audio::decode(form.file) else {
            let reason = "Send WAV, FLAC, MP3 or Ogg (Vorbis or Opus) audio of up to 600 seconds.";
            return self.option_error(&mut client, "file", "invalid_audio", reason);
        };
        let hint = (!language.is_empty()).then_some(language.as_str());
        let visitor = RefCell::new(&mut client);
        let heard = self
            .desk
            .runtime
            .recognize_language(binding, &pcm, hint, &|| {
                let stop = &self.desk.cancelled;
                self.waiting(&mut *visitor.borrow_mut(), stop)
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

    pub(super) fn native_speech(
        &self,
        client: &mut impl Stream,
        voice: Voice,
        text: &str,
        language: Option<&str>,
        wav: bool,
        streaming: bool,
    ) -> Result<()> {
        let Some(_working) = self.begin() else {
            return Refusal::ShuttingDown.send(client, self.cors, false);
        };
        self.socket.set_nonblocking(true)?;
        let client = RefCell::new(client);
        let permission = match &voice {
            Voice::BuiltIn(_) => Permission::BuiltIn,
            Voice::Private(grant) => Permission::Private(grant.clone()),
        };
        let mut output = Output {
            client: &client,
            permission: &permission,
            cancelled: &self.desk.cancelled,
            started: false,
        };
        // Discard trailing bytes so they cannot hide EOF on this one-request connection.
        let check = |stop| {
            boubou_runtime::check_cancel(stop)?;
            ensure!(
                permission.deliver(|| connected(&mut *client.borrow_mut())) == Some(true),
                boubou_runtime::Cancelled
            );
            Ok(())
        };
        let transfer = (|| -> Result<()> {
            let runtime = &self.desk.runtime;
            let begin = || check(&self.desk.closing);
            let (mut reading, backend, name) = match &voice {
                Voice::BuiltIn(binding) => (
                    runtime.speak_language(binding, text, language, &begin)?,
                    binding.backend,
                    Some(binding.voice),
                ),
                Voice::Private(grant) => (
                    runtime.speak_private(grant, text, &begin)?,
                    grant.binding.backend,
                    None,
                ),
            };
            let mut buffered = Vec::new();
            let head = |client: &mut dyn Write| -> io::Result<()> {
                let format = if wav { "wav" } else { "pcm" };
                write!(
                    client,
                    "HTTP/1.1 200 OK\r\nContent-Type: audio/{format}\r\n\
                     Cache-Control: no-store\r\n{}Boubou-Backend: {backend}\r\nConnection: close\r\n",
                    self.cors,
                )?;
                if let Some(name) = name {
                    write!(client, "Boubou-Voice: {name}\r\n")?;
                }
                Ok(())
            };
            while let Some(frame) = reading.next_pcm(&|| check(&self.desk.cancelled))? {
                if streaming {
                    if !output.started {
                        head(&mut output)?;
                        output.write_all(b"Transfer-Encoding: chunked\r\n\r\n")?;
                        if wav {
                            chunk(&mut output, &wave(None))?;
                        }
                    }
                    chunk(&mut output, frame)?;
                } else {
                    buffered.extend_from_slice(frame);
                }
            }
            if streaming {
                chunk(&mut output, &[])?;
            } else {
                head(&mut output)?;
                let size = buffered.len();
                let length = size + if wav { 44 } else { 0 };
                write!(output, "Content-Length: {length}\r\n\r\n")?;
                if wav {
                    output.write_all(&wave(Some(size)))?;
                }
                output.write_all(&buffered)?;
                output.flush()?;
            }
            Ok(())
        })();
        let Err(error) = transfer else { return Ok(()) };
        // Once committed, closing without the final chunk signals truncation.
        if output.started {
            return Ok(());
        }
        self.socket.set_nonblocking(false)?;
        if permission.deliver(|| ()).is_none() {
            return Refusal::VoiceUnavailable.send(client.into_inner(), self.cors, false);
        }
        self.stopped(client.into_inner(), error)
    }

    /// Says why Runtime did not finish, while no part of an answer has been sent.
    pub(super) fn stopped(&self, client: &mut impl Write, error: anyhow::Error) -> Result<()> {
        if error.is::<boubou_runtime::Cancelled>() && !self.desk.closing() {
            return Ok(());
        }
        let (status, cause) = self.problem(&error);
        self.send(client, status, json!({"error":cause}))
    }

    /// HTTP and WebSocket failures identify the same stage and cause.
    pub(super) fn problem(&self, error: &anyhow::Error) -> (&'static str, Value) {
        let stage = error.downcast_ref::<Model>().map(|m| match m {
            _ if self.parsed.method == Some("POST") => "model",
            Model::Speech(_) => "tts",
            Model::Recognition(_) => "stt",
            Model::Generation(_) => "llm",
            Model::Detector(b) if b.turn_completion => "turn",
            Model::Detector(_) => "vad",
            Model::Reference(_) => "model",
        });
        if let Some(space) = error.downcast_ref::<boubou_runtime::assets::NoSpace>() {
            return (
                "503 Service Unavailable",
                json!({
                    "type":"server_error","code":"insufficient_capacity","param":stage,"message":space.to_string()
                }),
            );
        }
        let failure = error.downcast_ref::<InferenceError>();
        let (status, code) = match failure {
            Some(cause @ InferenceError::InvalidInput) => {
                return (
                    "400 Bad Request",
                    json!({
                        "code":"invalid_request", "type":"invalid_request_error",
                        "message":cause.to_string(), "param":"input"
                    }),
                );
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
            None => {
                return match error.downcast_ref::<Unavailable>() {
                    Some(Unavailable::Busy) => Refusal::Busy.details(),
                    Some(Unavailable::Capacity) => (
                        "503 Service Unavailable",
                        json!({
                            "code":"insufficient_capacity", "type":"server_error",
                            "message":"The model set exceeds local capacity.", "param":null
                        }),
                    ),
                    None if error.is::<boubou_runtime::Cancelled>() => {
                        Refusal::ShuttingDown.details()
                    }
                    None => Refusal::RunnerUnavailable.details(),
                };
            }
        };
        let message = failure.map_or_else(
            || "Could not load the selected model.".to_string(),
            ToString::to_string,
        );
        (
            status,
            json!({"message":message,"type":"server_error","code":code,"param":stage}),
        )
    }
}

#[cfg(test)]
#[test]
fn withdrawing_a_voice_stops_an_in_progress_write_to_a_blocked_socket() -> Result<()> {
    use boubou_runtime::voices::{keep, registry::Registry};
    let folder = crate::http::tests::cache();
    keep(&folder, "tone", "en");
    let registry = Registry::default();
    let grant = registry.enroll(
        catalog::QWEN_BASE,
        &fs::read(folder.join("tone.wav"))?,
        "Hello.",
        "en",
    )?;
    fs::remove_dir_all(folder)?;
    let voice = registry.get(&grant.id, &grant.token).unwrap();
    blocked_output(Permission::Private(voice), || {
        assert!(registry.revoke(&grant.id, &grant.token));
        Ok(())
    })
}

#[cfg(all(unix, test))]
#[test]
fn saved_preview_stops_on_replacement_or_loss_of_permission() -> Result<()> {
    use boubou_runtime::voices;
    use std::os::unix::fs::PermissionsExt;
    let folder = crate::http::tests::cache();
    voices::keep(&folder, "tone", "en");
    let pin = || voices::read(Some(folder.clone()), "tone");
    let first = pin()?;
    let words = folder.join("tone.json");
    blocked_output(Permission::Preview(first), || {
        voices::write(&words, &fs::read(&words)?)
    })?;
    let second = pin()?;
    blocked_output(Permission::Preview(second), || {
        Ok(fs::set_permissions(
            folder.join("tone.wav"),
            fs::Permissions::from_mode(0o000),
        )?)
    })?;
    fs::remove_dir_all(folder)?;
    Ok(())
}

#[cfg(test)]
fn blocked_output(permission: Permission, revoke: impl FnOnce() -> Result<()>) -> Result<()> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let mut visitor = TcpStream::connect(listener.local_addr()?)?;
    visitor.set_read_timeout(Some(WRITE_TIMEOUT))?;
    let sending = listener.accept()?.0;
    socket2::SockRef::from(&sending).set_send_buffer_size(4096)?;
    sending.set_nonblocking(true)?;
    let (result, done) = mpsc::channel();
    let writer = thread::spawn(move || {
        let writer = RefCell::new(sending);
        let mut output = Output {
            client: &writer,
            permission: &permission,
            cancelled: &AtomicBool::new(false),
            started: false,
        };
        let bytes = vec![1; 8 << 20];
        result.send(output.write_all(&bytes)).unwrap();
        assert!(output.started);
        assert_eq!(
            output.write(b"late").unwrap_err().kind(),
            ErrorKind::PermissionDenied
        );
        let mut fresh = Output {
            started: false,
            ..output
        };
        assert_eq!(
            fresh.write(b"HTTP/1.1 200 OK").unwrap_err().kind(),
            ErrorKind::PermissionDenied
        );
        assert!(!fresh.started);
    });
    let mut prefix = [0; 64];
    visitor.read_exact(&mut prefix)?;
    assert_eq!(prefix, [1; 64]);
    assert!(matches!(
        done.recv_timeout(Duration::from_millis(100)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    revoke()?;
    assert_eq!(
        done.recv_timeout(Duration::from_secs(1))?
            .unwrap_err()
            .kind(),
        ErrorKind::PermissionDenied
    );
    writer.join().unwrap();
    Ok(())
}
