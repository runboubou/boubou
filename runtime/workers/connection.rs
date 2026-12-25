//! One authenticated connection to the private modular runner.

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::{
    io::{self, ErrorKind, Read, Write},
    net::{Ipv4Addr, Shutdown, SocketAddr, TcpStream},
    thread,
    time::{Duration, Instant},
};
use tungstenite::{Error, HandshakeError, Message, WebSocket, client::IntoClientRequest};

const POLL: Duration = Duration::from_millis(10);
const WRITE_TIMEOUT: Duration = Duration::from_secs(3);

#[cfg(test)]
thread_local! {
    /// A clock that a test stops and advances itself. Unset, it reads the real clock.
    static TEST_NOW: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
}

/// The clock that write deadlines are measured against, so a test can control it.
fn now() -> Instant {
    #[cfg(test)]
    if let Some(now) = TEST_NOW.get() {
        return now;
    }
    Instant::now()
}

pub struct Connection(WebSocket<Wire>);

impl Connection {
    /// With an absolute deadline, even reads of continuously arriving fragments
    /// return control to the liveness check. Unix retains its per-phase waits.
    pub fn connect(
        stream: TcpStream,
        address: SocketAddr,
        key: &str,
        silence_ms: Option<usize>,
        deadline: Option<Instant>,
        check: impl Fn() -> Result<()>,
    ) -> Result<Self> {
        ensure!(
            address.ip() == Ipv4Addr::LOCALHOST && stream.peer_addr().ok() == Some(address),
            "Invalid private voice endpoint"
        );
        let check_until = |until, phase| {
            check()?;
            ensure!(Instant::now() < until, "Timed out waiting for {phase}");
            Ok(())
        };

        let upgrade = "private WebSocket upgrade";
        let upgrade_until = deadline.unwrap_or_else(|| Instant::now() + Duration::from_secs(10));
        check_until(upgrade_until, upgrade)?;
        stream
            .set_nonblocking(true)
            .map_err(|error| transport("Cannot prepare the private WebSocket", error))?;
        let mut request = format!("ws://{address}/v1/realtime")
            .into_client_request()
            .map_err(|error| transport("Invalid private WebSocket request", error))?;
        let mut value = tungstenite::http::HeaderValue::from_str(key)
            .map_err(|error| transport("Invalid private runner credential", error))?;
        value.set_sensitive(true);
        request.headers_mut().insert("boubou-runner-key", value);

        let wire = Wire {
            stream,
            read_until: deadline.map(poll_until),
            #[cfg(any(windows, test))]
            write_until: None,
            #[cfg(all(windows, any(test, feature = "test-support")))]
            after_flush: None,
        };
        check_until(upgrade_until, upgrade)?;
        let mut handshake = tungstenite::client(request, wire);
        let (socket, _) = loop {
            check_until(upgrade_until, upgrade)?;
            match handshake {
                Ok(connected) => break connected,
                Err(HandshakeError::Failure(error)) => {
                    let phase = "The modular voice runner rejected the WebSocket";
                    if cfg!(windows)
                        && let Error::Http(response) = &error
                    {
                        bail!("{phase} (HTTP {})", response.status().as_u16());
                    }
                    return Err(transport(phase, error));
                }
                Err(HandshakeError::Interrupted(mut pending)) => {
                    thread::sleep(POLL);
                    check_until(upgrade_until, upgrade)?;
                    pending.get_mut().get_mut().read_until = deadline.map(poll_until);
                    handshake = pending.handshake();
                }
            }
        };

        let mut connection = Self(socket);
        if deadline.is_none() {
            connection.set_io_timeouts()?;
        }
        let created = connection.wait_for("session.created", deadline, check_until)?;
        let id = created["session"]["id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .context("The modular voice runner did not identify its session")?;
        let mut detection = json!({"type":"server_vad","interrupt_response":true});
        if let Some(ms) = silence_ms {
            detection["silence_duration_ms"] = ms.into();
        }
        let format = json!({"type":"audio/pcm","rate":24000});
        // Omit the input format to retain the runner's private 16 kHz default.
        let update = json!({"type":"session.update","session":{"type":"realtime","audio":{
            "input":{"turn_detection":detection},
            "output":{"format":format}
        }}});
        let update_until = deadline.unwrap_or_else(|| Instant::now() + Duration::from_secs(30));
        check_until(update_until, "session.update")?;
        let sent = connection.0.send(message(update));
        match sent {
            Err(ref error) if deadline.is_some() && would_wait(error) => {
                // Tungstenite has queued the frame. Flush it without sending a second update.
                loop {
                    thread::sleep(POLL);
                    check_until(update_until, "session.update")?;
                    match connection.0.flush() {
                        Ok(()) => break,
                        Err(ref error) if would_wait(error) => continue,
                        Err(error) => return Err(transport("Cannot send session.update", error)),
                    }
                }
            }
            result => result.map_err(|error| transport("Cannot send session.update", error))?,
        }
        let updated = connection.wait_for("session.updated", deadline, check_until)?;
        let session = &updated["session"];
        ensure!(
            session["id"] == id,
            "The modular voice runner acknowledged a different session"
        );
        let accepted = &session["audio"]["output"]["format"];
        ensure!(
            accepted["type"] == format["type"] && accepted["rate"] == format["rate"],
            "The modular voice runner did not accept 24 kHz PCM output"
        );
        let accepted = &session["audio"]["input"]["turn_detection"];
        ensure!(
            detection
                .as_object()
                .unwrap()
                .iter()
                .all(|(key, value)| &accepted[key] == value),
            "The modular voice runner did not accept the requested turn detection"
        );
        if let Some(until) = deadline {
            connection.set_io_timeouts()?;
            check_until(until, "session.updated")?;
        } else {
            check()?;
        }
        Ok(connection)
    }

    fn set_io_timeouts(&mut self) -> Result<()> {
        let wire = self.0.get_mut();
        wire.read_until = None;
        let stream = &wire.stream;
        stream
            .set_nonblocking(false)
            .and_then(|()| stream.set_read_timeout(Some(POLL)))
            .and_then(|()| stream.set_write_timeout(Some(WRITE_TIMEOUT)))
            .map_err(|error| transport("Cannot configure the private WebSocket", error))
    }

    fn wait_for(
        &mut self,
        kind: &'static str,
        deadline: Option<Instant>,
        check_until: impl Fn(Instant, &'static str) -> Result<()>,
    ) -> Result<Value> {
        let until = deadline.unwrap_or_else(|| Instant::now() + Duration::from_secs(30));
        loop {
            check_until(until, kind)?;
            let event = self
                .read_event(deadline.map(poll_until), deadline.is_some())
                .with_context(|| format!("While awaiting {kind}"))?;
            if let Some(event) = event {
                match event["type"].as_str() {
                    Some("error") if cfg!(windows) => {
                        bail!("The modular voice runner rejected setup while awaiting {kind}")
                    }
                    Some("error") => bail!(
                        "Modular runtime while awaiting {kind}: {}",
                        event["error"]["message"]
                    ),
                    Some(found) if found == kind => {
                        check_until(until, kind)?;
                        return Ok(event);
                    }
                    Some("session.updated") => bail!("Unsolicited session.updated"),
                    _ => {}
                }
            } else if deadline.is_some() {
                thread::sleep(POLL);
            }
        }
    }

    pub fn read(&mut self) -> Result<Option<Value>> {
        // The socket timeout bounds a single receive. Bound repeated receives
        // too so the Windows owner can check liveness between polls.
        let until = cfg!(windows).then(|| Instant::now() + POLL);
        self.read_event(until, false)
    }

    fn read_event(
        &mut self,
        read_until: Option<Instant>,
        nonblocking: bool,
    ) -> Result<Option<Value>> {
        self.0.get_mut().read_until = read_until;
        match self.0.read() {
            Ok(Message::Text(text)) => serde_json::from_str(&text)
                .map(Some)
                .map_err(|error| transport("Invalid Realtime event JSON", error)),
            Ok(Message::Ping(_)) => match self.0.flush() {
                Err(ref error) if nonblocking && would_wait(error) => Ok(None),
                result => result.map(|()| None).map_err(|error| {
                    transport("Cannot acknowledge the private WebSocket ping", error)
                }),
            },
            Ok(Message::Close(_)) => bail!("The modular voice runner closed the conversation"),
            Ok(_) => Ok(None),
            Err(ref error) if would_wait(error) => Ok(None),
            Err(error) => Err(transport(
                "Lost connection to the modular voice runner",
                error,
            )),
        }
    }

    pub fn send_event(&mut self, event: Value) -> Result<()> {
        self.0
            .send(message(event))
            .map_err(|error| transport("Cannot send to the modular voice runner", error))
    }

    /// Deliver only once. An error leaves the session unsafe to reuse.
    #[cfg(any(windows, test))]
    pub fn send_recorded_audio(
        &mut self,
        samples: &[i16],
        current: impl Fn() -> Result<bool>,
    ) -> Result<bool> {
        let deadline = Instant::now() + WRITE_TIMEOUT;
        self.0
            .get_ref()
            .stream
            .set_nonblocking(true)
            .map_err(|_| anyhow::anyhow!("Cannot prepare the private audio write"))?;
        let written = write_audio(&mut self.0, samples, deadline, &current)?;
        self.0.get_mut().write_until = None;
        self.0
            .get_ref()
            .stream
            .set_nonblocking(false)
            .map_err(|_| anyhow::anyhow!("Cannot restore the private WebSocket mode"))?;
        if written {
            check_audio(deadline, &current, true)?;
        }
        Ok(written)
    }

    pub fn shutdown(&self) {
        let _ = self.0.get_ref().stream.shutdown(Shutdown::Both);
    }

    #[cfg(all(windows, any(test, feature = "test-support")))]
    pub fn after_next_flush(&mut self, notify: impl FnOnce() + Send + 'static) {
        self.0.get_mut().after_flush = Some(Box::new(notify));
    }

    #[cfg(all(unix, test))]
    pub fn peer_addr(&self) -> io::Result<SocketAddr> {
        self.0.get_ref().stream.peer_addr()
    }
}

pub fn audio_append(samples: impl Iterator<Item = i16>) -> Value {
    let bytes: Vec<_> = samples.flat_map(i16::to_le_bytes).collect();
    json!({"type":"input_audio_buffer.append","audio":STANDARD.encode(bytes)})
}

pub fn audio_boundary() -> Value {
    json!({"type":"boubou.input_audio_boundary"})
}

fn message(value: Value) -> Message {
    Message::Text(value.to_string().into())
}

fn would_wait(error: &Error) -> bool {
    matches!(error, Error::Io(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut))
}

fn transport(phase: &'static str, error: impl Into<anyhow::Error>) -> anyhow::Error {
    if cfg!(windows) {
        // The underlying error can carry HTTP headers, bodies or event contents.
        anyhow::anyhow!("{phase}")
    } else {
        error.into().context(phase)
    }
}

fn poll_until(deadline: Instant) -> Instant {
    deadline.min(now() + POLL)
}

#[cfg(any(windows, test))]
fn check_audio(
    deadline: Instant,
    current: &impl Fn() -> Result<bool>,
    attempted: bool,
) -> Result<bool> {
    let current = current()?;
    ensure!(!attempted || current, "Private audio write revoked");
    ensure!(now() < deadline, "Private audio write timed out");
    Ok(current)
}

#[cfg(any(windows, test))]
fn write_audio(
    socket: &mut WebSocket<Wire<impl Read + Write>>,
    samples: &[i16],
    deadline: Instant,
    current: &impl Fn() -> Result<bool>,
) -> Result<bool> {
    const APPEND_SAMPLES: usize = 8_000;
    ensure!(!samples.is_empty(), "Empty private audio write");
    let events = samples
        .chunks(APPEND_SAMPLES)
        .map(|chunk| audio_append(chunk.iter().copied()))
        .chain(std::iter::once_with(audio_boundary));
    let mut attempted = false;
    for event in events {
        let mut frame = Some(message(event));
        loop {
            if !check_audio(deadline, current, attempted)? {
                return Ok(false);
            }
            socket.get_mut().write_until = Some(poll_until(deadline));
            // Even the first send may fail after partially writing the frame.
            attempted = true;
            let result = match frame.take() {
                Some(frame) => socket.send(frame),
                // Tungstenite retains the unwritten suffix on WouldBlock.
                None => socket.flush(),
            };
            match result {
                Ok(()) => break,
                Err(Error::Io(error)) if error.kind() == ErrorKind::WouldBlock => {
                    thread::sleep(POLL.min(deadline.saturating_duration_since(now())));
                }
                Err(_) => bail!("Cannot deliver private audio"),
            }
        }
    }
    check_audio(deadline, current, attempted)
}

struct Wire<S = TcpStream> {
    stream: S,
    read_until: Option<Instant>,
    #[cfg(any(windows, test))]
    write_until: Option<Instant>,
    #[cfg(all(windows, any(test, feature = "test-support")))]
    after_flush: Option<Box<dyn FnOnce() + Send>>,
}

impl<S: Read> Read for Wire<S> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.read_until.is_some_and(|until| Instant::now() >= until) {
            return Err(ErrorKind::WouldBlock.into());
        }
        self.stream.read(buf)
    }
}

impl<S: Write> Write for Wire<S> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        #[cfg(any(windows, test))]
        if self.write_until.is_some_and(|until| now() >= until) {
            return Err(ErrorKind::WouldBlock.into());
        }
        self.stream.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()?;
        #[cfg(all(windows, any(test, feature = "test-support")))]
        if let Some(notify) = self.after_flush.take() {
            notify();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
