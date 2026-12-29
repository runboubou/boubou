//! One WebSocket drives one Rust session. Audio is base64 only on this wire.
use super::*;
use boubou_runtime::{
    models::catalog::SelectionError,
    realtime::{Command, Event, Output},
};
mod wire;
use std::collections::VecDeque;
use tungstenite::{
    Error, Message, WebSocket,
    handshake::derive_accept_key,
    protocol::{CloseFrame, Role, WebSocketConfig, frame::coding::CloseCode},
};
use wire::{Input, encode, error_event, parse};

/// How long a client may leave an event partly unread before it is disconnected.
const STALLED: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 5 });
/// Keep the smaller header and pre-ready limits independent of the ready socket.
pub(super) const MAX_READY_MESSAGE: usize = 2 << 20;
/// Limit the socket's write buffer independently of the session's inbound queue.
const MAX_UNSENT: usize = 4 << 20;
/// Before session.created, bound both total payload bytes and empty messages.
const MAX_EARLY: usize = 64;

impl Request<'_, '_> {
    /// Names the stage field to correct.
    pub(super) fn unselected(&self, client: &mut impl Write, error: SelectionError) -> Result<()> {
        if let Some(reason) = error.hardware {
            return self.hardware(client, Some(error.field), reason);
        }
        let reason = match error.code {
            "missing_files" => return self.missing_record(client, error.field),
            "unsupported_model" => MODEL_ERROR,
            "unsupported_backend" => BACKEND_ERROR,
            _ if error.field == "voice" => "Specify one voice offered by the selected tts backend.",
            _ if matches!(error.field, "vad" | "turn") => {
                "Name one detector per stage with a transcription model (stt)."
            }
            _ if matches!(error.field, "llm" | "tts" | "stt") => {
                "Name each stage once. Use a built-in name, a pin for Desktop preparation or its ID for a check or upgrade."
            }
            _ => "Name each stage once and specify a backend only with its model.",
        };
        self.option_error(client, error.field, error.code, reason)
    }

    pub(super) fn realtime(
        &self,
        mut client: impl Stream,
        query: &str,
        operation: &Operation,
    ) -> Result<()> {
        let fields = form_urlencoded::parse(query.as_bytes())
            .filter(|(key, _)| key != "key" && key != "app_name");
        let selection = match self.desk.runtime.resolve_ids(fields) {
            Ok(selection) => selection,
            Err(error) => return self.unselected(&mut client, error),
        };
        let Some(_working) = self.begin() else {
            return Refusal::ShuttingDown.send(&mut client, self.cors, self.parsed);
        };
        if selection.check_capacity().is_err() {
            return self.stopped(&mut client, Unavailable::Capacity.into());
        }
        // A robot that loses power sends no close frame or FIN. Reclaim
        // the session even when there are no audio frames to write.
        socket2::SockRef::from(self.socket).set_tcp_keepalive(
            &socket2::TcpKeepalive::new()
                .with_time(Duration::from_secs(30))
                .with_interval(Duration::from_secs(5)),
        )?;
        let accept = derive_accept_key(
            self.field("Sec-WebSocket-Key")
                .unwrap_or_default()
                .as_bytes(),
        );
        let protocol = if protocols(self.parsed.headers).any(|name| name == "realtime") {
            "Sec-WebSocket-Protocol: realtime\r\n"
        } else {
            ""
        };
        let head = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
             Sec-WebSocket-Accept: {accept}\r\n{protocol}{}\r\n",
            self.cors
        );
        client.write_all(head.as_bytes())?;
        client.flush()?;
        self.socket.set_nodelay(true)?;
        self.socket.set_nonblocking(true)?;
        let mut page = page(client, self.early.to_vec());

        // A standard client expects the upgrade before a cold model download
        // can finish. Keep handling control frames while the runtime prepares.
        let mut early = VecDeque::new();
        let cancelled = AtomicBool::new(false);
        let runtime = &self.desk.runtime;
        let closing = &self.desk.closing;
        let transcription = selection.stt.is_some();
        let opened = thread::scope(|scope| -> Result<_> {
            let load = thread::Builder::new().spawn_scoped(scope, || {
                operation.run(|| {
                    runtime.open(selection, &|| {
                        boubou_runtime::check_cancel(closing)?;
                        boubou_runtime::check_cancel(&cancelled)
                    })
                })
            })?;
            if let Err(code) = preparing(&mut page, &mut early, closing, || load.is_finished()) {
                cancelled.store(true, Ordering::Release);
                // A failed opening stays protected during teardown, without a row.
                operation.retire();
                if let Some(code) = code {
                    let _ = leave(&mut page, self.socket, code);
                }
                return Ok(None);
            }
            load.join()
                .ok()
                .context("Session preparation stopped")?
                .map(Some)
        });
        let session = match opened {
            Ok(Some(session)) => session,
            Ok(None) => return Ok(()),
            Err(error) => {
                operation.retire();
                let (_, detail) = self.problem(&error);
                sent(page.send(error_event(detail)))?;
                return leave(&mut page, self.socket, CloseCode::Error);
            }
        };
        let created = session.read()?.context("Missing session opening")?;
        sent(page.send(wire::opened(created)?))?;
        let code = exchange(
            &mut page,
            early,
            transcription,
            &self.desk.closing,
            operation,
            |input| session.send_sized(input.request, input.command, input.bytes),
            |ready| session.poll(ready),
        );
        operation.retire();
        drop(session);
        if let Some(code) = code {
            let _ = leave(&mut page, self.socket, code);
        }
        Ok(())
    }
}

/// `frames` arrived before the handshake was answered.
fn page<S: Read + Write>(stream: S, frames: Vec<u8>) -> WebSocket<S> {
    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE))
        .max_frame_size(Some(MAX_MESSAGE))
        .max_write_buffer_size(MAX_UNSENT);
    WebSocket::from_partially_read(stream, frames, Role::Server, Some(config))
}

fn incoming<S: Read + Write>(
    page: &mut WebSocket<S>,
) -> Result<Option<Message>, Option<CloseCode>> {
    match page.read() {
        Ok(message @ (Message::Text(_) | Message::Binary(_))) => Ok(Some(message)),
        Ok(Message::Close(_)) => {
            let _ = page.flush();
            Err(None)
        }
        // The next flush answers a ping.
        Ok(_) => Ok(None),
        Err(Error::Io(error)) if error.kind() == ErrorKind::WouldBlock => Ok(None),
        Err(Error::Capacity(_)) => Err(Some(CloseCode::Size)),
        Err(Error::Utf8(_)) => Err(Some(CloseCode::Invalid)),
        Err(Error::Protocol(_)) => Err(Some(CloseCode::Protocol)),
        Err(_) => Err(None),
    }
}

fn preparing<S: Read + Write>(
    page: &mut WebSocket<S>,
    early: &mut VecDeque<Message>,
    closing: &AtomicBool,
    ready: impl Fn() -> bool,
) -> Result<(), Option<CloseCode>> {
    let mut bytes = 0;
    let mut blocked = None;
    while !ready() {
        if closing.load(Ordering::Acquire) {
            return Err(Some(CloseCode::Away));
        }
        let message = incoming(page)?;
        if sent(page.flush()).map_err(|_| None)? {
            blocked = None;
        } else if blocked.get_or_insert_with(Instant::now).elapsed() > STALLED {
            return Err(None);
        }
        if let Some(message) = message {
            bytes += message.len();
            if bytes > MAX_MESSAGE || early.len() == MAX_EARLY {
                return Err(Some(CloseCode::Size));
            }
            early.push_back(message);
        } else {
            thread::sleep(ADMITTING);
        }
    }
    Ok(())
}

/// Carries events both ways over a nonblocking socket. Returns the code to close with, or none if
/// the client is gone. An event waits in the session until the one before it has left, while the
/// client's own events still get through, so a slow reader can interrupt. The operation is
/// connected once everything written before this call has left, and active while a result leaves.
fn exchange<S: Read + Write>(
    page: &mut WebSocket<S>,
    mut early: VecDeque<Message>,
    accepts_audio: bool,
    closing: &AtomicBool,
    operation: &Operation,
    mut accept: impl FnMut(Input) -> Result<()>,
    mut next: impl FnMut(bool) -> Result<Option<Event>>,
) -> Option<CloseCode> {
    page.set_config(|config| {
        config.max_message_size = Some(MAX_READY_MESSAGE);
        config.max_frame_size = Some(MAX_READY_MESSAGE);
    });
    // A single typed event may expand into several wire messages. Drain
    // them in order while continuing to read controls from the client.
    let mut outgoing = VecDeque::new();
    let mut blocked = None;
    let mut refusal_bytes = 0;
    let mut connected = false;
    let mut delivering = false;
    while !closing.load(Ordering::SeqCst) {
        // Handle interruption before taking another frame from the session.
        let message = early
            .pop_front()
            .map_or_else(|| incoming(page), |msg| Ok(Some(msg)));
        let input = match message {
            Ok(Some(Message::Text(text))) => Some(parse(&text, accepts_audio)),
            Ok(Some(_)) => Some(Err(wire::invalid(None, "type", "Send events as text."))),
            Ok(None) => None,
            Err(code) => return code,
        };
        let mut idle = input.is_none();
        match input {
            Some(Ok(input)) => {
                if accept(input).is_err() {
                    return Some(CloseCode::Error);
                }
            }
            Some(Err(error)) => {
                // Parse errors bypass the session. Keep them behind the
                // current event, with a bounded backlog on a slow socket.
                refusal_bytes += error.len();
                if refusal_bytes > MAX_UNSENT {
                    return None;
                }
                outgoing.push_back(error);
            }
            None => {}
        }
        let ready = sent(page.flush()).ok()?;
        if ready {
            blocked = None;
        } else if blocked.get_or_insert_with(Instant::now).elapsed() > STALLED {
            return None;
        }
        if ready && !connected {
            connected = true;
            operation.set_connected(true);
        }
        let drained = ready && outgoing.is_empty();
        if delivering && drained {
            operation.set_active(false);
            delivering = false;
        }
        match next(drained) {
            Ok(Some(event)) => {
                if !delivering
                    && matches!(
                        event.kind,
                        Output::Transcript { .. }
                            | Output::Delta { .. }
                            | Output::Audio { .. }
                            | Output::Done { .. }
                    )
                {
                    operation.set_active(true);
                    delivering = true;
                }
                encode(event, &mut outgoing);
                idle = false;
            }
            Ok(None) => {}
            Err(_) => return Some(CloseCode::Error),
        }
        if ready && let Some(message) = outgoing.pop_front() {
            sent(page.send(message)).ok()?;
            if outgoing.is_empty() {
                refusal_bytes = 0;
            }
            idle = false;
        }
        if idle {
            thread::sleep(ADMITTING);
        }
    }
    Some(CloseCode::Away)
}

/// Whether everything has left. A full socket keeps the rest for the next flush.
fn sent(result: tungstenite::Result<()>) -> tungstenite::Result<bool> {
    match result {
        Err(Error::Io(error)) if error.kind() == ErrorKind::WouldBlock => Ok(false),
        result => result.map(|()| true),
    }
}

/// Finishes the event that has begun, says why the conversation ends and waits for the client.
fn leave<S: Read + Write>(
    page: &mut WebSocket<S>,
    socket: &TcpStream,
    code: CloseCode,
) -> Result<()> {
    let until = Instant::now() + LEAVING;
    let mut flushed = sent(page.close(Some(CloseFrame {
        code,
        reason: "".into(),
    })))?;
    while !flushed {
        if Instant::now() >= until {
            return Ok(());
        }
        thread::sleep(ADMITTING);
        flushed = sent(page.flush())?;
    }
    // Closing with unread input can reset the socket before the caller reads the last frame.
    socket.shutdown(Shutdown::Write)?;
    socket.set_nonblocking(false)?;
    socket.set_read_timeout(Some(WAITING))?;
    let mut buffer = [0; 1024];
    while Instant::now() < until && receive(page.get_mut(), &mut buffer)?.is_some() {}
    Ok(())
}

#[cfg(test)]
mod tests;
