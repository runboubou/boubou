//! Forward an HTTP response from a worker, keeping the public headers at the gateway.
use super::*;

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

/// Add CORS after the status line and negotiate the public WebSocket subprotocol once.
pub(super) struct Stamped<S: Write> {
    pub(super) stream: S,
    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    pub(super) model: Option<&'static str>,
    header: Option<&'static [u8]>,
    /// For WebSockets, whether the client offered the realtime subprotocol.
    realtime: Option<bool>,
    /// Buffer the status line for HTTP or the whole header for a WebSocket handshake.
    pub(super) head: Vec<u8>,
    /// The frames sent since the runner accepted a WebSocket.
    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    pub(super) frames: Option<Outbound>,
}

impl<S: Write> Stamped<S> {
    pub(super) fn new(stream: S, header: Option<&'static [u8]>, realtime: Option<bool>) -> Self {
        Self {
            stream,
            #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
            model: None,
            header,
            realtime,
            head: Vec::new(),
            #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
            frames: None,
        }
    }

    /// Tells a Realtime visitor that Boubou is stopping. False while it is in the middle of a
    /// frame, or the runner has ended the conversation itself.
    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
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
        let (status, rest) = self.head.split_at(end + 2);
        let mut reply = status.to_vec();
        reply.extend_from_slice(self.header.unwrap_or_default());
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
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
            reply.extend_from_slice(&self.head[head..]);
            return Ok(Some(reply));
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
            #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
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
