//! The upgraded connection. Realtime owns the events and their limits.
use super::{ADMITTING, LEAVING, Request, Route, Stream, WAITING, receive};
use anyhow::Result;
use base64::{Engine, engine::general_purpose::STANDARD};
use std::collections::HashSet;
use std::{
    io::{ErrorKind, Read, Write},
    net::{Shutdown, TcpStream},
    thread,
    time::{Duration, Instant},
};
use tungstenite::http::{HeaderName, uri::Authority};
use tungstenite::{
    Error, Message, WebSocket,
    handshake::derive_accept_key,
    protocol::{CloseFrame, Role, WebSocketConfig, frame::coding::CloseCode},
};

impl Route {
    /// Check the handshake before preparing any model.
    pub(super) fn accepts_upgrade(&self, request: &httparse::Request<'_, '_>) -> bool {
        let fields = |name: &'static str| {
            request
                .headers
                .iter()
                .filter(move |h| h.name.eq_ignore_ascii_case(name))
                .map(|h| h.value)
        };
        let connection = fields("Connection")
            .flat_map(|value| value.split(|&byte| byte == b','))
            .any(|token| token.trim_ascii().eq_ignore_ascii_case(b"upgrade"));
        let one = |name| {
            let mut fields = fields(name);
            let value = fields.next()?;
            fields.next().is_none().then_some(value)
        };
        if !matches!(self, Self::Realtime) {
            // Some native clients offer HTTP/2 on every request. Keep using HTTP/1.1.
            let http = match fields("Upgrade").next() {
                None => !connection,
                Some(_) => {
                    connection && one("Upgrade").is_some_and(|v| v.eq_ignore_ascii_case(b"h2c"))
                }
            };
            return http
                && !request
                    .headers
                    .iter()
                    .any(|h| h.name.to_ascii_lowercase().starts_with("sec-websocket-"));
        }
        request.version == Some(1)
            && connection
            && one("Host").is_some_and(|host| {
                Authority::try_from(host).is_ok_and(|address| {
                    !host.contains(&b'@')
                        && !address.host().is_empty()
                        && (address.host() == address.as_str() || address.port_u16().is_some())
                })
            })
            && one("Upgrade").is_some_and(|value| value.eq_ignore_ascii_case(b"websocket"))
            && one("Sec-WebSocket-Version") == Some(b"13")
            && one("Sec-WebSocket-Key").is_some_and(|key| {
                key.len() == 24 && STANDARD.decode(key).is_ok_and(|bytes| bytes.len() == 16)
            })
            && valid_protocols(request.headers)
            && fields("Sec-WebSocket-Extensions").all(valid_extensions)
    }
}

pub(super) const KEY_PROTOCOL: &str = "openai-insecure-api-key.";

pub(super) fn protocols<'a>(headers: &'a [httparse::Header<'_>]) -> impl Iterator<Item = &'a str> {
    headers
        .iter()
        .filter(|h| h.name.eq_ignore_ascii_case("Sec-WebSocket-Protocol"))
        .flat_map(|h| h.value.split(|&byte| byte == b','))
        .map(|name| str::from_utf8(name.trim_ascii()).unwrap_or_default())
}

fn valid_protocols(headers: &[httparse::Header<'_>]) -> bool {
    let mut names = HashSet::new();
    let mut keyed = false;
    for name in protocols(headers) {
        if !token(name.as_bytes()) {
            return false;
        }
        if name.starts_with(KEY_PROTOCOL) {
            // Count repeated key offers with the other credentials after upgrade validation.
            keyed = true;
        } else if name.eq_ignore_ascii_case("openai-insecure-api-key")
            || name.to_ascii_lowercase().starts_with(KEY_PROTOCOL)
            || !names.insert(name)
        {
            return false;
        }
    }
    !keyed || names.contains("realtime")
}

// Field names and WebSocket offers use the same HTTP token grammar.
fn token(value: &[u8]) -> bool {
    HeaderName::from_bytes(value).is_ok()
}

fn valid_extensions(field: &[u8]) -> bool {
    // RFC 6455 §9.1 requires even a quoted value to be a token after unescaping.
    // A comma or semicolon can therefore only separate offers or parameters.
    field.split(|&b| b == b',').all(|offer| {
        let mut parts = offer.split(|&b| b == b';').map(<[u8]>::trim_ascii);
        token(parts.next().unwrap())
            && parts.all(|param| {
                let Some(eq) = param.iter().position(|&b| b == b'=') else {
                    return token(param);
                };
                if !token(param[..eq].trim_ascii()) {
                    return false;
                }
                match param[eq + 1..].trim_ascii() {
                    [b'"', quoted @ .., b'"'] => {
                        let mut bytes = quoted.iter().copied();
                        let mut value = Vec::new();
                        while let Some(byte) = bytes.next() {
                            if byte == b'\\' {
                                let Some(escaped) = bytes.next() else {
                                    return false;
                                };
                                value.push(escaped);
                            } else {
                                value.push(byte);
                            }
                        }
                        token(&value)
                    }
                    value => token(value),
                }
            })
    })
}

impl Request<'_, '_> {
    fn field(&self, name: &str) -> Option<&str> {
        let mut values = self
            .parsed
            .headers
            .iter()
            .filter(|h| h.name.eq_ignore_ascii_case(name));
        let first = str::from_utf8(values.next()?.value).ok()?;
        values.next().is_none().then_some(first)
    }

    /// Accepts the checked handshake and keeps any frames that arrived with it.
    pub(crate) fn upgrade<S: Read + Write>(
        &self,
        mut client: S,
        config: WebSocketConfig,
    ) -> Result<WebSocket<S>> {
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
        Ok(WebSocket::from_partially_read(
            client,
            self.early.to_vec(),
            Role::Server,
            Some(config),
        ))
    }

    /// Finishes the event that has begun, says why the conversation ends and waits for the client.
    pub(crate) fn leave<S: Stream>(&self, page: &mut WebSocket<S>, code: CloseCode) -> Result<()> {
        leave(page, self.socket, code)
    }
}

pub(crate) fn incoming<S: Read + Write>(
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

/// Whether everything has left. A full socket keeps the rest for the next flush.
pub(crate) fn sent(result: tungstenite::Result<()>) -> tungstenite::Result<bool> {
    match result {
        Err(Error::Io(error)) if error.kind() == ErrorKind::WouldBlock => Ok(false),
        result => result.map(|()| true),
    }
}

fn leave<S: Stream>(page: &mut WebSocket<S>, socket: &TcpStream, code: CloseCode) -> Result<()> {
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
    let mut end = page.get_mut().finish();
    while end
        .as_ref()
        .is_err_and(|e| e.kind() == ErrorKind::WouldBlock)
    {
        if Instant::now() >= until {
            return Ok(());
        }
        thread::sleep(ADMITTING);
        end = page.get_mut().flush();
    }
    end?;
    // Closing with unread input can reset the socket before the caller reads the last frame.
    socket.shutdown(Shutdown::Write)?;
    socket.set_nonblocking(false)?;
    socket.set_read_timeout(Some(WAITING))?;
    let mut buffer = [0; 1024];
    while Instant::now() < until && receive(page.get_mut(), &mut buffer)?.is_some() {}
    Ok(())
}

/// Session tests have a socket without an HTTP request.
#[cfg(test)]
pub(crate) fn leave_socket<S: Stream>(
    page: &mut WebSocket<S>,
    socket: &TcpStream,
    code: CloseCode,
) -> Result<()> {
    leave(page, socket, code)
}
