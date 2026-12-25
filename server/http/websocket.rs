//! Relay a session without splitting frames on shutdown or forwarding client credentials.
use super::*;
/// The gateway owns authentication, subprotocols and the message limit. Pass only the
/// WebSocket handshake to the runner. Without an extension such as permessage-deflate,
/// each frame carries its message bytes as sent.
pub(super) fn realtime_request(
    api: &Api,
    query: &str,
    headers: &[httparse::Header<'_>],
) -> Vec<u8> {
    let mut request = b"GET /v1/realtime".to_vec();
    let mut separator = b'?';
    for pair in query.split('&') {
        if form_urlencoded::parse(pair.as_bytes()).any(|(name, _)| name != "key") {
            request.push(separator);
            request.extend_from_slice(pair.as_bytes());
            separator = b'&';
        }
    }
    request.extend_from_slice(b" HTTP/1.1\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n");
    api.authorize(&mut request);
    for h in headers {
        if matches!(
            h.name.to_ascii_lowercase().as_str(),
            "host" | "sec-websocket-key" | "sec-websocket-version"
        ) {
            append_header(&mut request, h);
        }
    }
    request.extend_from_slice(b"\r\n");
    request
}

pub(super) fn append_header(output: &mut Vec<u8>, h: &httparse::Header<'_>) {
    output.extend_from_slice(h.name.as_bytes());
    output.extend_from_slice(b": ");
    output.extend_from_slice(h.value);
    output.extend_from_slice(b"\r\n");
}

/// Carry a Realtime connection until either side closes.
#[allow(clippy::too_many_arguments)]
pub(super) fn relay(
    visitor: Stamped<impl Stream>,
    socket: &TcpStream,
    server: TcpStream,
    request: Vec<u8>,
    frames: Vec<u8>,
    robot: Option<(&Approval, &Approvals)>,
    closing: &AtomicBool,
    ink: &Ink,
) -> Result<()> {
    let run = || {
        let _session = robot.map(|(a, _)| a.attach(socket, &server)).transpose()?;
        forward(visitor, socket, server, &request, &frames, closing, ink)
    };
    let Some((_, approvals)) = robot.filter(|(a, _)| a.decision == Decision::Remember) else {
        return run();
    };
    // Either stream can block inside a read or a write. Check the cache
    // independently, only while the single remembered session holds the seat.
    thread::scope(|scope| {
        let (_active, closed) = mpsc::channel::<()>();
        thread::Builder::new().spawn_scoped(scope, move || {
            while let Err(mpsc::RecvTimeoutError::Timeout) =
                closed.recv_timeout(Duration::from_millis(250))
            {
                let _ = approvals.refresh();
            }
        })?;
        // A removal during admission must stop even the initial upgrade.
        approvals.refresh()?;
        run()
    })
}

/// What the gateway sends the runner in place of a message over [`MAX_MESSAGE`]: a masked
/// close frame with code 1009. The runner echoes it to the visitor and closes.
pub(super) const TOO_BIG: &[u8] = b"\x88\x82\0\0\0\0\x03\xf1";

/// What the gateway sends a visitor once Boubou stops: a close frame with code 1001, "going
/// away". The runner's own close comes late, with another code or not at all (#508).
pub(super) const GOING_AWAY: &[u8] = b"\x88\x02\x03\xe9";

/// Send the handshake and then the visitor's frames, which [`Inbound`] checks first. Once
/// `closing` is set, tell the visitor and end.
pub(super) fn forward(
    mut visitor: Stamped<impl Stream>,
    socket: &TcpStream,
    mut server: TcpStream,
    request: &[u8],
    frames: &[u8],
    closing: &AtomicBool,
    ink: &Ink,
) -> Result<()> {
    let mut inbound = Inbound::default();
    let mut allowed = request.to_vec();
    let mut open = inbound.pass(frames, &mut allowed);
    if !open {
        allowed.extend_from_slice(TOO_BIG);
    }
    server.write_all(&allowed)?;
    relay_timeouts(socket, &server)?;
    let connected = "A robot or program connected.";
    eprintln!("{}\r", ink.event('●', connected));
    let mut buffer = [0; 16 * 1024];
    let mut leaving = None;
    let mut carry = || -> io::Result<()> {
        loop {
            let mut most = buffer.len();
            if closing.load(Ordering::SeqCst) {
                let until = *leaving.get_or_insert_with(|| Instant::now() + LEAVING);
                if visitor.leave()? {
                    let _ = server.shutdown(Shutdown::Both);
                    return hang_up(&mut visitor, socket, until, &mut buffer);
                }
                // The rest of a frame never came.
                if Instant::now() >= until {
                    return Ok(());
                }
                // A reply can arrive faster than it goes out. Leave the next frame unread.
                if let Some(frames) = &visitor.frames {
                    most = most.min(frames.rest());
                }
            }
            let Some(bytes) = receive(&mut visitor, &mut buffer)? else {
                return Ok(());
            };
            // After an oversized message, drop what follows and wait for the runner's close.
            if open && !bytes.is_empty() {
                allowed.clear();
                open = inbound.pass(bytes, &mut allowed);
                if !open {
                    allowed.extend_from_slice(TOO_BIG);
                }
                server.write_all(&allowed)?;
                server.flush()?;
            }
            if !pass(&mut server, &mut visitor, &mut buffer[..most])? {
                return Ok(());
            }
        }
    };
    let ended = carry();
    let gone = "The robot or program disconnected.";
    eprintln!("{}\r", ink.event('○', gone));
    Ok(ended?)
}

/// Ends the sending side, then drops what the visitor still sends until it hangs up too.
/// Closing with that unread could reset the connection before the visitor reads the last frame.
pub(super) fn hang_up(
    visitor: &mut impl Read,
    socket: &TcpStream,
    until: Instant,
    buffer: &mut [u8],
) -> io::Result<()> {
    socket.shutdown(Shutdown::Write)?;
    while Instant::now() < until && receive(visitor, buffer)?.is_some() {}
    Ok(())
}

/// Each side is read in turn, for a few milliseconds at a time.
pub(super) fn relay_timeouts(socket: &TcpStream, server: &TcpStream) -> io::Result<()> {
    for side in [socket, server] {
        side.set_nodelay(true)?;
        side.set_read_timeout(Some(Duration::from_millis(5)))?;
        side.set_write_timeout(Some(Duration::from_secs(5)))?;
    }
    Ok(())
}

/// Moves what `from` has ready to `to`. False once `from` has closed.
pub(super) fn pass(
    from: &mut impl Read,
    to: &mut impl Write,
    buffer: &mut [u8],
) -> io::Result<bool> {
    let Some(bytes) = receive(from, buffer)? else {
        return Ok(false);
    };
    if !bytes.is_empty() {
        to.write_all(bytes)?;
        to.flush()?;
    }
    Ok(true)
}

/// An empty slice means no data yet. EOF ends the relay.
pub(super) fn receive<'a>(
    from: &mut impl Read,
    buffer: &'a mut [u8],
) -> io::Result<Option<&'a [u8]>> {
    match from.read(buffer) {
        Ok(0) => Ok(None),
        Ok(read) => Ok(Some(&buffer[..read])),
        Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
            Ok(Some(&[]))
        }
        Err(error) => Err(error),
    }
}

/// Counts each incoming message's payload across its frames, so a message over
/// [`MAX_MESSAGE`] stops before its oversized frame reaches the runner.
#[derive(Default)]
pub(super) struct Inbound {
    /// The header of the frame being read, until it is whole.
    pub(super) head: Vec<u8>,
    /// Payload bytes of the current frame still to pass.
    left: u64,
    /// Payload bytes of the current data message so far.
    message: u64,
}

impl Inbound {
    /// Appends to `out` what may reach the runner. False once a message would exceed
    /// [`MAX_MESSAGE`]; `out` then ends at the last whole frame before it.
    pub(super) fn pass(&mut self, mut bytes: &[u8], out: &mut Vec<u8>) -> bool {
        while !bytes.is_empty() {
            if self.left > 0 {
                let take = bytes
                    .len()
                    .min(usize::try_from(self.left).unwrap_or(usize::MAX));
                out.extend_from_slice(&bytes[..take]);
                self.left -= take as u64;
                bytes = &bytes[take..];
                continue;
            }
            self.head.push(bytes[0]);
            bytes = &bytes[1..];
            let Some(length) = frame_length(&self.head) else {
                continue;
            };
            // Control frames, opcode 8 and up, may come between the fragments of a message.
            if (self.head[0] & 0x0F) < 8 {
                self.message = self.message.saturating_add(length);
                if self.message > MAX_MESSAGE as u64 {
                    return false;
                }
                if self.head[0] & 0x80 != 0 {
                    self.message = 0;
                }
            }
            out.append(&mut self.head);
            self.left = length;
        }
        true
    }
}

/// Follows the frames that go to the visitor, to tell where one of its own may go.
#[derive(Default)]
pub(super) struct Outbound {
    /// The header of the frame being sent, until it is whole.
    pub(super) head: Vec<u8>,
    /// Payload bytes of the current frame still to come.
    left: u64,
    /// The runner's close frame has begun. No frame may follow it.
    pub(super) closed: bool,
}

impl Outbound {
    pub(super) fn pass(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            let skip = usize::try_from(self.left).map_or(bytes.len(), |left| left.min(bytes.len()));
            self.left -= skip as u64;
            bytes = &bytes[skip..];
            let Some((&next, rest)) = bytes.split_first() else {
                return;
            };
            self.head.push(next);
            bytes = rest;
            if let Some(length) = frame_length(&self.head) {
                self.closed |= self.head[0] & 0x0F == 8;
                self.left = length;
                self.head.clear();
            }
        }
    }

    pub(super) fn between_frames(&self) -> bool {
        self.left == 0 && self.head.is_empty()
    }

    /// How many bytes can surely follow within the current frame: its payload, or one at a time
    /// until its header tells the length.
    pub(super) fn rest(&self) -> usize {
        usize::try_from(self.left.max(1)).unwrap_or(usize::MAX)
    }
}

/// The payload length, once `head` holds a whole frame header.
fn frame_length(head: &[u8]) -> Option<u64> {
    let [_, second, rest @ ..] = head else {
        return None;
    };
    let extended = match second & 0x7F {
        126 => 2,
        127 => 8,
        _ => 0,
    };
    let mask = if second & 0x80 == 0 { 0 } else { 4 };
    if rest.len() < extended + mask {
        return None;
    }
    Some(match extended {
        0 => u64::from(second & 0x7F),
        _ => rest[..extended]
            .iter()
            .fold(0, |n, &b| (n << 8) | u64::from(b)),
    })
}

/// Add CORS after the status line and negotiate the public WebSocket subprotocol once.
pub(super) struct Stamped<S: Write> {
    pub(super) stream: S,
    pub(super) model: Option<&'static str>,
    header: Option<&'static [u8]>,
    /// For WebSockets, whether the client offered the realtime subprotocol.
    realtime: Option<bool>,
    /// Buffer the status line for HTTP or the whole header for a WebSocket handshake.
    pub(super) head: Vec<u8>,
    /// The frames sent since the runner accepted a WebSocket.
    frames: Option<Outbound>,
}

impl<S: Write> Stamped<S> {
    pub(super) fn new(stream: S, header: Option<&'static [u8]>, realtime: Option<bool>) -> Self {
        Self {
            stream,
            model: None,
            header,
            realtime,
            head: Vec::new(),
            frames: None,
        }
    }

    /// Tells a Realtime visitor that Boubou is stopping. False while it is in the middle of a
    /// frame, or the runner has ended the conversation itself.
    pub(super) fn leave(&mut self) -> io::Result<bool> {
        if self.realtime.take().is_some() {
            // The runner has not accepted it yet.
            let cors = if self.header.take().is_some() {
                API_CORS
            } else {
                ""
            };
            self.head.clear();
            Refusal::ShuttingDown
                .send(&mut self.stream, cors, false)
                .map_err(io::Error::other)?;
            return Ok(true);
        }
        if !matches!(&self.frames, Some(frames) if frames.between_frames() && !frames.closed) {
            return Ok(false);
        }
        self.stream.write_all(GOING_AWAY)?;
        self.stream.flush()?;
        Ok(true)
    }

    pub(super) fn final_started(&self) -> bool {
        self.header.is_none() && self.realtime.is_none()
    }

    pub(super) fn reply(&mut self) -> io::Result<Option<Vec<u8>>> {
        // An informational response has no body. Keep the upload open and save
        // the CORS headers for the final status, which may be in the same read.
        while self.realtime.is_none() && self.head.starts_with(b"HTTP/1.1 1") {
            let header = &self.head[..self.head.len().min(MAX_HTTP_HEAD)];
            let Some(end) = header.windows(4).position(|part| part == b"\r\n\r\n") else {
                return Ok(None);
            };
            self.stream.write_all(&header[..end + 4])?;
            self.head.drain(..end + 4);
        }
        let Some(end) = self.head.windows(2).position(|pair| pair == b"\r\n") else {
            return Ok(None);
        };
        let (status, mut rest) = self.head.split_at(end + 2);
        let mut reply = status.to_vec();
        reply.extend_from_slice(self.header.unwrap_or_default());
        if let Some(realtime) = self.realtime {
            let mut fields = [httparse::EMPTY_HEADER; 64];
            let mut response = httparse::Response::new(&mut fields);
            // The first frames may arrive in the same read as the end of the handshake.
            let header = &self.head[..self.head.len().min(MAX_HTTP_HEAD)];
            let parsed = response.parse(header).map_err(io::Error::other)?;
            let httparse::Status::Complete(head) = parsed else {
                return Ok(None);
            };
            if response.code == Some(101) {
                if let Some(model) = self.model {
                    write!(reply, "Boubou-Model: {model}\r\n")?;
                }
                if realtime {
                    reply.extend_from_slice(b"Sec-WebSocket-Protocol: realtime\r\n");
                }
                let mut frames = Outbound::default();
                frames.pass(&self.head[head..]);
                self.frames = Some(frames);
            }
            for h in response.headers {
                if !h.name.eq_ignore_ascii_case("Sec-WebSocket-Protocol") {
                    append_header(&mut reply, h);
                }
            }
            reply.extend_from_slice(b"\r\n");
            rest = &self.head[head..];
        }
        reply.extend_from_slice(rest);
        Ok(Some(reply))
    }
}

impl<S: Read + Write> Read for Stamped<S> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.stream.read(buffer)
    }
}

impl<S: Write> Write for Stamped<S> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.final_started() {
            let sent = self.stream.write(bytes)?;
            if let Some(frames) = &mut self.frames {
                frames.pass(&bytes[..sent]);
            }
            return Ok(sent);
        }
        self.head.extend_from_slice(bytes);
        if let Some(reply) = self.reply()? {
            self.header = None;
            self.realtime = None;
            self.head.clear();
            self.stream.write_all(&reply)?;
        } else if self.head.len() >= MAX_HTTP_HEAD {
            return Err(ErrorKind::InvalidData.into());
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

impl<S: Write> Drop for Stamped<S> {
    /// An answer that ended inside its status line still reaches the visitor as it was.
    fn drop(&mut self) {
        if self.header.is_some() && self.realtime.is_none() && !self.head.is_empty() {
            let _ = self.stream.write_all(&self.head);
            let _ = self.stream.flush();
        }
    }
}
