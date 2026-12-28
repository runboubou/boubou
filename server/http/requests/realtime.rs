//! One WebSocket drives one Rust session. Audio is base64 only on this wire.
use super::*;
use boubou_runtime::{
    models::catalog::Selection,
    realtime::{Event, Mode},
};
use std::collections::VecDeque;
use tungstenite::{
    Error, Message, WebSocket,
    handshake::derive_accept_key,
    protocol::{CloseFrame, Role, WebSocketConfig, frame::coding::CloseCode},
};

/// How long a client may leave an event partly unread before it is disconnected.
const STALLED: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 5 });
/// The most that can wait for a client: one event, and replies to what it sends meanwhile.
const MAX_UNSENT: usize = 4 << 20;
/// Before session.created, bound both total payload bytes and empty messages.
const MAX_EARLY: usize = 64;

/// What a client event asks of the session.
#[derive(Debug, PartialEq)]
enum Input {
    Audio(Vec<i16>),
    Event(Value),
    Rejected(Value, String),
}

impl Request<'_, '_> {
    pub(super) fn realtime(&self, mut client: impl Stream, query: &str) -> Result<()> {
        let fields = form_urlencoded::parse(query.as_bytes()).filter(|(key, _)| key != "key");
        let selection = match Selection::resolve(fields) {
            Ok(selection) => selection,
            Err(error) => {
                if let Some(reason) = error.hardware {
                    return self.unsupported(&mut client, Unsupported::Hardware(reason));
                }
                let reason = match error.code {
                    "unsupported_model" => MODEL_ERROR,
                    "unsupported_backend" => BACKEND_ERROR,
                    _ if error.field == "voice" => {
                        "Specify one built-in voice offered by the selected tts backend."
                    }
                    _ if matches!(error.field, "vad" | "turn") => {
                        "Name one detector per stage with a transcription model (stt)."
                    }
                    _ => "Name each stage once and specify a backend only with its model.",
                };
                return self.option_error(&mut client, error.field, error.code, reason);
            }
        };
        let Some(_working) = self.begin() else {
            return Refusal::ShuttingDown.send(&mut client, self.cors, false);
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
        let opened = thread::scope(|scope| -> Result<_> {
            let load = thread::Builder::new().spawn_scoped(scope, || {
                runtime.open(selection, Mode::Public, &|| {
                    boubou_runtime::check_cancel(closing)?;
                    boubou_runtime::check_cancel(&cancelled)
                })
            })?;
            if let Err(code) = preparing(&mut page, &mut early, closing, || load.is_finished()) {
                cancelled.store(true, Ordering::Release);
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
                let (_, detail) = self.problem(&error);
                sent(page.send(Message::Text(error_event(detail).to_string().into())))?;
                return leave(&mut page, self.socket, CloseCode::Error);
            }
        };
        if let Some(created) = session.read()? {
            sent(page.send(wire(created)))?;
        }
        let code = exchange(
            &mut page,
            early,
            selection.stt.is_some(),
            &self.desk.closing,
            |input| match input {
                Input::Audio(samples) => session.append(samples),
                Input::Event(event) => session.send(event),
                Input::Rejected(event, field) => session.reject_input(event, field),
            },
            |ready| session.poll(ready),
        );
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
/// client's own events still get through, so a slow reader can interrupt.
fn exchange<S: Read + Write>(
    page: &mut WebSocket<S>,
    mut early: VecDeque<Message>,
    accepts_audio: bool,
    closing: &AtomicBool,
    mut accept: impl FnMut(Input) -> Result<()>,
    mut next: impl FnMut(bool) -> Result<Option<Event>>,
) -> Option<CloseCode> {
    let mut blocked = None;
    while !closing.load(Ordering::SeqCst) {
        // Handle interruption before taking another frame from the session.
        let message = early
            .pop_front()
            .map_or_else(|| incoming(page), |msg| Ok(Some(msg)));
        let input = match message {
            Ok(Some(Message::Text(text))) => Some(parse(&text, accepts_audio)),
            Ok(Some(_)) => Some(Err(invalid(&Value::Null, "type", "Send events as text."))),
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
                sent(page.write(Message::Text(error.to_string().into()))).ok()?;
            }
            None => {}
        }
        let ready = sent(page.flush()).ok()?;
        if ready {
            blocked = None;
        } else if blocked.get_or_insert_with(Instant::now).elapsed() > STALLED {
            return None;
        }
        match next(ready) {
            Ok(Some(event)) => {
                sent(page.send(wire(event))).ok()?;
                idle = false;
            }
            Ok(None) => {}
            Err(_) => return Some(CloseCode::Error),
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
    socket.set_nonblocking(false)?;
    socket.set_read_timeout(Some(WAITING))?;
    socket.set_write_timeout(Some(LEAVING))?;
    page.close(Some(CloseFrame {
        code,
        reason: "".into(),
    }))?;
    // Closing with unread input can reset the socket before the caller reads the last frame.
    socket.shutdown(Shutdown::Write)?;
    let mut buffer = [0; 1024];
    while Instant::now() < until && receive(page.get_mut(), &mut buffer)?.is_some() {}
    Ok(())
}

fn wire(Event { mut event, pcm }: Event) -> Message {
    if let Some(pcm) = pcm {
        let bytes: Vec<u8> = pcm.iter().flat_map(|sample| sample.to_le_bytes()).collect();
        event["delta"] = STANDARD.encode(bytes).into();
    }
    Message::Text(event.to_string().into())
}

/// The session checks what an event means. This checks only what the wire adds.
fn parse(text: &str, accepts_audio: bool) -> Result<Input, Value> {
    let (event, duplicate) = parse_json(text.as_bytes()).unwrap_or_default();
    let refuse = |field: &str| {
        if matches!(
            event["type"].as_str(),
            Some(
                "conversation.item.create"
                    | "input_audio_buffer.append"
                    | "input_audio_buffer.commit"
            )
        ) {
            // Retain only the identity of a refused input, never its payload.
            let mut rejected = json!({"type":event["type"],"event_id":event["event_id"]});
            if event["type"] == "conversation.item.create" {
                let item = &event["item"];
                rejected["item"] =
                    json!({"type":item["type"],"role":item["role"],"call_id":item["call_id"]});
            }
            Ok(Input::Rejected(rejected, field.into()))
        } else {
            let message = if duplicate.is_some() {
                "Send each field only once."
            } else {
                "Send an event with object options."
            };
            Err(invalid(&event, field, message))
        }
    };
    for key in ["session", "response"] {
        if event.get(key).is_some_and(|value| !value.is_object()) {
            return refuse("type");
        }
    }
    if let Some(key) = &duplicate {
        return refuse(key);
    }
    let Some(kind) = event["type"].as_str() else {
        return Err(invalid(&event, "type", "Send a JSON object with a type."));
    };
    // An option outside the payload must not silently leave old tools or
    // model settings in effect for a request the caller meant to restrict.
    if matches!(kind, "session.update" | "response.create") {
        let payload = if kind == "session.update" {
            "session"
        } else {
            "response"
        };
        for key in event.as_object().unwrap().keys() {
            if key != "type" && key != "event_id" && key != payload {
                return Err(invalid(
                    &event,
                    key,
                    "Put options inside the event payload.",
                ));
            }
        }
    }
    if kind != "input_audio_buffer.append" {
        return Ok(Input::Event(event));
    }
    // Decoded PCM carries no client event ID.
    if !accepts_audio {
        return refuse("stt");
    }
    let audio = event["audio"].as_str();
    match audio.and_then(|audio| STANDARD.decode(audio).ok()) {
        Some(bytes) if bytes.len() % 2 == 0 => Ok(Input::Audio(
            bytes
                .as_chunks::<2>()
                .0
                .iter()
                .copied()
                .map(i16::from_le_bytes)
                .collect(),
        )),
        _ => refuse("audio"),
    }
}

fn invalid(event: &Value, param: &str, message: &str) -> Value {
    error_event(json!({
        "type": "invalid_request_error", "code": "invalid_request", "message": message,
        "param": param, "event_id": event["event_id"]
    }))
}

fn error_event(detail: Value) -> Value {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    json!({"type":"error", "event_id":format!("event_gateway_{id}"), "error":detail})
}

#[cfg(test)]
mod tests;
