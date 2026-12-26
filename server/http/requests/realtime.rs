//! One WebSocket drives one Rust session. Audio is base64 only on this wire.
use super::*;
use boubou_runtime::{
    models::catalog::Selection,
    realtime::{Event, Mode},
};
use tungstenite::{
    Error, Message, WebSocket,
    handshake::derive_accept_key,
    protocol::{CloseFrame, Role, WebSocketConfig, frame::coding::CloseCode},
};

/// How long a client may leave an event partly unread before it is disconnected.
const STALLED: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 5 });
/// The most that can wait for a client: one event, and replies to what it sends meanwhile.
const MAX_UNSENT: usize = 4 << 20;

/// What a client event asks of the session.
#[derive(Debug, PartialEq)]
enum Input {
    Audio(Vec<i16>),
    Event(Value),
}

impl Request<'_, '_> {
    pub(super) fn realtime(&self, mut client: impl Stream, query: &str) -> Result<()> {
        let fields = form_urlencoded::parse(query.as_bytes()).filter(|(key, _)| key != "key");
        let selection = match Selection::resolve(fields) {
            Ok(selection) => selection,
            Err(error) => {
                let reason = match error.code {
                    "unsupported_model" => MODEL_ERROR.1,
                    "unsupported_backend" => BACKEND_ERROR,
                    _ => "Name stt, llm or tts once each, and a backend only beside its model.",
                };
                return self.option_error(&mut client, error.field, error.code, reason);
            }
        };
        let Some(_working) = self.begin() else {
            return Refusal::ShuttingDown.send(&mut client, self.cors, false);
        };
        // A robot that loses power sends no close frame or FIN. Reclaim
        // the session even when there are no audio frames to write.
        socket2::SockRef::from(self.socket).set_tcp_keepalive(
            &socket2::TcpKeepalive::new()
                .with_time(Duration::from_secs(30))
                .with_interval(Duration::from_secs(5)),
        )?;
        let visitor = RefCell::new((&mut client, self.early.to_vec()));
        let opened = self.runtime.open(selection, Mode::Public, &|| {
            let (client, frames) = &mut *visitor.borrow_mut();
            self.waiting(client, frames, &self.desk.closing)
        });
        let (_, frames) = visitor.into_inner();
        let session = match opened {
            Ok(session) => session,
            Err(error) => return self.stopped(&mut client, error),
        };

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
        let mut page = page(client, frames);
        let ink = &self.desk.ink;
        eprintln!("{}\r", ink.event('●', "A robot or program connected."));
        let code = exchange(
            &mut page,
            &self.desk.closing,
            |input| match input {
                Input::Audio(samples) => session.append(samples),
                Input::Event(event) => session.send(event),
            },
            || session.read(),
        );
        drop(session);
        if let Some(code) = code {
            let _ = leave(&mut page, self.socket, code);
        }
        let gone = "The robot or program disconnected.";
        eprintln!("{}\r", ink.event('○', gone));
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

/// Carries events both ways over a nonblocking socket. Returns the code to close with, or none if
/// the client is gone. An event waits in the session until the one before it has left, while the
/// client's own events still get through, so a slow reader can interrupt.
fn exchange<S: Read + Write>(
    page: &mut WebSocket<S>,
    closing: &AtomicBool,
    mut accept: impl FnMut(Input) -> Result<()>,
    mut next: impl FnMut() -> Result<Option<Event>>,
) -> Option<CloseCode> {
    let mut blocked = None;
    while !closing.load(Ordering::SeqCst) {
        // Handle interruption before taking another frame from the session.
        let input = match page.read() {
            Ok(Message::Text(text)) => Some(parse(&text)),
            Ok(Message::Binary(_)) => {
                Some(Err(invalid(&Value::Null, "type", "Send events as text.")))
            }
            Ok(Message::Close(_)) => {
                let _ = page.flush();
                return None;
            }
            // The next flush answers a ping.
            Ok(_) => None,
            Err(Error::Io(error)) if error.kind() == ErrorKind::WouldBlock => None,
            Err(Error::Capacity(_)) => return Some(CloseCode::Size),
            Err(Error::Utf8(_)) => return Some(CloseCode::Invalid),
            Err(Error::Protocol(_)) => return Some(CloseCode::Protocol),
            Err(_) => return None,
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
        if sent(page.flush()).ok()? {
            blocked = None;
            match next() {
                Ok(Some(event)) => {
                    sent(page.send(wire(event))).ok()?;
                    idle = false;
                }
                Ok(None) => {}
                Err(_) => return Some(CloseCode::Error),
            }
        } else if blocked.get_or_insert_with(Instant::now).elapsed() > STALLED {
            return None;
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
    hang_up(page.get_mut(), socket, until, &mut [0; 1024])?;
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
fn parse(text: &str) -> Result<Input, Value> {
    let (event, duplicate) = fields(text.as_bytes()).map_err(|_| {
        // A malformed options object may still have a valid envelope.
        let event = serde_json::from_str(text).unwrap_or_default();
        invalid(&event, "type", "Send an event with object options.")
    })?;
    if let Some(key) = duplicate {
        return Err(invalid(&event, &key, "Send each field only once."));
    }
    let Some(kind) = event["type"].as_str() else {
        return Err(invalid(&event, "type", "Send a JSON object with a type."));
    };
    if kind != "input_audio_buffer.append" {
        return Ok(Input::Event(event));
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
        _ => Err(invalid(
            &event,
            "audio",
            "Send whole 16-bit little-endian PCM samples in base64.",
        )),
    }
}

fn invalid(event: &Value, param: &str, message: &str) -> Value {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    json!({
        "type": "error", "event_id": format!("event_gateway_{id}"),
        "error": {
            "type": "invalid_request_error", "code": "invalid_request", "message": message,
            "param": param, "event_id": event["event_id"]
        }
    })
}

#[cfg(test)]
mod tests;
