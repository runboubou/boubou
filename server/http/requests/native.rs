//! File recognition and streaming or buffered inference responses.
use super::speech::Voice;
use super::*;
use boubou_runtime::{InferenceError, models::catalog::Recognizer};

pub(super) const FORMATS: [&str; 3] = ["json", "text", "verbose_json"];

// A live WAV has no final size. Its HTTP chunk terminator is the receipt.
fn wave(bytes: Option<usize>) -> [u8; 44] {
    let mut header =
        *b"RIFF....WAVEfmt \x10\0\0\0\x01\0\x01\0\xc0\x5d\0\0\x80\xbb\0\0\x02\0\x10\0data....";
    header[4..8].copy_from_slice(&bytes.map_or(u32::MAX, |n| n as u32 + 36).to_le_bytes());
    header[40..].copy_from_slice(&bytes.map_or(u32::MAX, |n| n as u32).to_le_bytes());
    header
}

pub(super) fn chunk(client: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    write!(client, "{:x}\r\n", bytes.len())?;
    client.write_all(bytes)?;
    client.write_all(b"\r\n")?;
    client.flush()
}

/// Nonblocking writes let shutdown interrupt a stalled transfer.
pub(super) struct Output<'a, W> {
    client: &'a RefCell<W>,
    cancelled: &'a AtomicBool,
    pub(super) started: bool,
}

impl<W: Write> Output<'_, W> {
    fn send<T>(&self, mut write: impl FnMut(&mut W) -> io::Result<T>) -> io::Result<T> {
        let start = Instant::now();
        loop {
            if self.cancelled.load(Ordering::SeqCst) {
                return Err(ErrorKind::ConnectionAborted.into());
            }
            match write(&mut self.client.borrow_mut()) {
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

fn unavailable(cause: &Unavailable) -> (&'static str, Value) {
    let (code, message) = match cause {
        Unavailable::Busy => return Refusal::Busy.details(),
        Unavailable::Capacity => (
            "insufficient_capacity",
            "The model set exceeds local capacity.",
        ),
        Unavailable::Limit(reason) => ("insufficient_capacity", reason.as_str()),
        Unavailable::Measurement(reason) => ("runner_unavailable", *reason),
    };
    (
        "503 Service Unavailable",
        json!({"code":code, "type":"server_error", "message":message, "param":null}),
    )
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
        binding: &catalog::Bound<Recognizer>,
        form: &form::Form<'_>,
    ) -> Result<()> {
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
                    .is_ok_and(|t| t == catalog::Recognizer::TEMPERATURE),
                "stream" => *value == "false",
                _ => false,
            };
            if !valid {
                let reason = "Unsupported transcription option or value.";
                return self.bad(&mut client, name, reason);
            }
        }
        let Some(_working) = self.begin() else {
            return Refusal::ShuttingDown.send(&mut client, self.cors, self.parsed);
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

    /// Delay the HTTP status until the first usable output. Once committed, an
    /// interrupted transfer closes without a final chunk to signal truncation.
    pub(super) fn transfer<W: Stream>(
        &self,
        client: W,
        send: impl FnOnce(&mut Output<'_, W>, &dyn Fn(&AtomicBool) -> Result<()>) -> Result<()>,
    ) -> Result<()> {
        self.socket.set_nonblocking(true)?;
        let client = RefCell::new(client);
        let mut output = Output {
            client: &client,
            cancelled: &self.desk.cancelled,
            started: false,
        };
        // Discard trailing bytes so they cannot hide EOF on this one-request connection.
        let check = |stop: &AtomicBool| {
            boubou_runtime::check_cancel(stop)?;
            ensure!(
                connected(&mut *client.borrow_mut()),
                boubou_runtime::Cancelled
            );
            Ok(())
        };
        let Err(error) = send(&mut output, &check) else {
            return Ok(());
        };
        if output.started {
            return Ok(());
        }
        self.socket.set_nonblocking(false)?;
        self.stopped(&mut client.into_inner(), error)
    }

    pub(super) fn native_speech(
        &self,
        client: &mut impl Stream,
        voice: Voice<'_>,
        text: &str,
        wav: bool,
        streaming: bool,
    ) -> Result<()> {
        self.transfer(client, |output, check| {
            let runtime = &self.desk.runtime;
            let begin = || check(&self.desk.closing);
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
                        head(output)?;
                        output.write_all(b"Transfer-Encoding: chunked\r\n\r\n")?;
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
                chunk(output, &[])?;
            } else {
                head(output)?;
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
        })
    }

    /// Says why Runtime did not finish, while no part of an answer has been sent.
    pub(super) fn stopped(&self, client: &mut impl Write, error: anyhow::Error) -> Result<()> {
        if error.is::<boubou_runtime::Cancelled>() && !self.desk.closing() {
            return Ok(());
        }
        // Shutdown can interrupt the first nonblocking write before it commits any headers.
        if self.desk.cancelled.load(Ordering::SeqCst) && error.is::<io::Error>() {
            return Refusal::ShuttingDown.send(client, self.cors, self.parsed);
        }
        let (status, cause) = self.problem(&error);
        self.send(client, status, json!({"error":cause}))
    }

    /// HTTP and WebSocket failures identify the same stage and cause.
    pub(super) fn problem(&self, error: &anyhow::Error) -> (&'static str, Value) {
        let stage = error.downcast_ref::<Model>().map(|m| {
            if self.parsed.method == Some("POST") {
                "model"
            } else {
                prepare::stage(m)
            }
        });
        if error.is::<pin::Incompatible>() {
            return (
                "400 Bad Request",
                json!({
                    "type":"invalid_request_error","code":"unsupported_model",
                    "message":pin::Incompatible.to_string(), "param":stage.unwrap_or("model")
                }),
            );
        }
        if let Some(space) = error.downcast_ref::<boubou_runtime::models::cache::NoSpace>() {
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
                    Some(cause) => unavailable(cause),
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

#[test]
fn shutdown_interrupts_a_blocked_transfer() -> Result<()> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let mut visitor = TcpStream::connect(listener.local_addr()?)?;
    visitor.set_read_timeout(Some(WRITE_TIMEOUT))?;
    let sending = listener.accept()?.0;
    socket2::SockRef::from(&sending).set_send_buffer_size(4096)?;
    sending.set_nonblocking(true)?;
    let (result, done) = mpsc::channel();
    let cache = crate::http::tests::cache();
    let door = Door::open(
        &Options::loopback(0),
        &cache,
        Arc::new(Runtime::new(&cache, true)),
    )?;
    let desk = door.desk.upgrade().unwrap();
    let owner = desk.clone();
    let writer = thread::spawn(move || {
        let writer = RefCell::new(sending);
        let mut output = Output {
            client: &writer,
            cancelled: &owner.cancelled,
            started: false,
        };
        let bytes = vec![1; 8 << 20];
        result.send(output.write_all(&bytes)).unwrap();
        assert!(output.started);
        let mut fresh = Output {
            started: false,
            ..output
        };
        let error = fresh.write(b"HTTP/1.1 200 OK").unwrap_err();
        assert!(!fresh.started);
        error
    });
    let mut prefix = [0; 64];
    visitor.read_exact(&mut prefix)?;
    assert_eq!(prefix, [1; 64]);
    assert!(matches!(
        done.recv_timeout(Duration::from_millis(100)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    door.stop_admission();
    desk.cancelled.store(true, Ordering::SeqCst);
    assert_eq!(
        done.recv_timeout(Duration::from_secs(1))?
            .unwrap_err()
            .kind(),
        ErrorKind::ConnectionAborted
    );
    let before_headers = writer.join().unwrap();
    let mut response = Vec::new();
    Request {
        desk: &desk,
        socket: &visitor,
        parsed: &httparse::Request::new(&mut []),
        early: &[],
        cors: "",
    }
    .stopped(&mut response, before_headers.into())?;
    let response = String::from_utf8(response)?;
    assert!(
        response.starts_with("HTTP/1.1 503 ") && response.contains("shutting_down"),
        "{response}"
    );
    drop(desk);
    drop(door);
    fs::remove_dir_all(cache)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refusals_distinguish_a_limit_from_a_failed_reading() {
        for (cause, code) in [
            (Unavailable::Limit("detail".into()), "insufficient_capacity"),
            (Unavailable::Measurement("detail"), "runner_unavailable"),
        ] {
            let (status, error) = unavailable(&cause);
            assert_eq!(status, "503 Service Unavailable");
            assert_eq!(error["code"], code);
            assert_eq!(error["message"], "detail");
        }
    }
}
