//! One audio POST. Only its body and the information needed to read it reach the runner.

#[cfg(unix)]
use super::{Api, MAX_MESSAGE, Registered, Stamped, relay_timeouts};
use crate::{MAX_HTTP_HEAD, Stream, receive};
#[cfg(unix)]
use std::{io, net::Shutdown};
use std::{
    io::Write,
    net::TcpStream,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

/// The most JSON a reading takes.
pub(super) const MAX_SPEECH_BODY: u64 = 64 * 1024;
/// A 25 MiB recording and its multipart framing.
pub(super) const MAX_TRANSCRIPTION_BODY: u64 = 26 * 1024 * 1024;
/// How long an unfinished body may go without a byte from the client. Waiting in line does not count.
pub(super) const UPLOAD_IDLE: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 30 });
/// How long a response the runner has started may go without a byte. Before it starts, a reply
/// that is not streamed sends nothing until the work is done, so only the runner can see progress.
pub(super) const RUNNER_IDLE: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 300 });
/// How long a recognition may take, from the last byte of the recording to the start of the
/// result. The runner shows no progress. After this it stops at the next part of the recording, or
/// at the end if its recognizer takes the whole recording at once.
#[cfg(unix)]
pub(super) const RECOGNITION: Duration = RUNNER_IDLE;
/// How long a runner that stopped taking the request has to answer it. It may already have
/// refused the request without reading it all.
#[cfg(unix)]
const RUNNER_GRACE: Duration = Duration::from_secs(1);

const SPEECH: &str = "/v1/audio/speech";

#[cfg(unix)]
pub(super) struct Post<'a> {
    api: &'a Api,
    /// The private voice that this reading may use.
    share: Option<&'a Registered>,
    expect_continue: bool,
    output: Vec<u8>,
    body: Body,
    /// How long the runner may take to start its response, if the gateway keeps that time.
    patience: Option<Duration>,
}

pub(super) enum End {
    #[cfg(unix)]
    Done,
    #[cfg(unix)]
    EarlyReply,
    BadFraming,
    TooLarge,
    /// The body stopped arriving before it was complete.
    UploadTimeout,
    /// The runner stayed silent partway through its response. Closing shows the reply is cut short.
    #[cfg(unix)]
    Stalled,
    /// The runner had the whole recording and did not start its response in time.
    #[cfg(unix)]
    RunnerTimeout,
    /// The runner could not be reached, or failed before a final status reached the client.
    #[cfg(unix)]
    Unavailable,
    /// The shared voice was withdrawn before the runner's final status reached the client.
    #[cfg(unix)]
    Withdrawn,
    /// Boubou stopped before the runner's final status reached the client.
    ShuttingDown,
}

/// What follows the remaining payload bytes. Never pass chunk metadata through.
enum Next {
    Done,
    Size,
    Delimiter,
    Trailers,
}

/// What a request head says about its body.
struct Head<'r> {
    content_type: Option<&'r [u8]>,
    expect_continue: bool,
    body: Body,
}

/// None if the head frames its body ambiguously or repeats a field it relies on.
fn head<'r>(path: &str, request: &httparse::Request<'_, 'r>, framed: bool) -> Option<Head<'r>> {
    let field = |name: &str| {
        let mut values = request
            .headers
            .iter()
            .filter(|h| h.name.eq_ignore_ascii_case(name));
        let first = values.next().map(|h| h.value);
        values.next().is_none().then_some(first)
    };
    let content_type = field("Content-Type")?;
    let body = match (field("Content-Length")?, field("Transfer-Encoding")?) {
        (length, None) => {
            // Without either field an HTTP request has no body.
            let value = length.unwrap_or(b"0");
            if value.is_empty() || !value.iter().all(u8::is_ascii_digit) {
                return None;
            }
            // A length too large to count is still only too large.
            let n = str::from_utf8(value).ok()?.parse().unwrap_or(u64::MAX);
            Body::new(path, n, Next::Done, framed)
        }
        (None, Some(value))
            if request.version == Some(1) && value.eq_ignore_ascii_case(b"chunked") =>
        {
            Body::new(path, 0, Next::Size, framed)
        }
        _ => return None,
    };
    let expect_continue = match field("Expect")? {
        None => false,
        Some(value) if value.eq_ignore_ascii_case(b"100-continue") => request.version == Some(1),
        _ => return None,
    };
    Some(Head {
        content_type,
        expect_continue,
        body,
    })
}

/// Reads one whole body without its framing, before a runner is chosen. A client that fails or
/// leaves before its body is complete has framed it badly. [`Post::relay`] later sets the socket
/// timeouts it needs.
pub(super) fn collect(
    path: &str,
    request: &httparse::Request<'_, '_>,
    stream: &mut impl Stream,
    socket: &TcpStream,
    early: &[u8],
    cancelled: &AtomicBool,
) -> Result<Vec<u8>, End> {
    let lost = |_| End::BadFraming;
    let Head {
        expect_continue,
        mut body,
        content_type: _kind,
    } = head(path, request, false).ok_or(End::BadFraming)?;
    if body.too_large() {
        return Err(End::TooLarge);
    }
    let mut payload = Vec::new();
    body.append(early, &mut payload)
        .ok_or_else(|| body.failure())?;
    if body.complete() {
        return Ok(payload);
    }
    // Short reads let a stop and the idle time show promptly.
    socket
        .set_read_timeout(Some(Duration::from_millis(5)))
        .map_err(lost)?;
    if expect_continue {
        stream
            .write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
            .and_then(|()| stream.flush())
            .map_err(lost)?;
    }
    let mut buffer = [0; 16 * 1024];
    let mut uploaded = Instant::now();
    while !body.complete() {
        if cancelled.load(Ordering::SeqCst) {
            return Err(End::ShuttingDown);
        }
        if uploaded.elapsed() > UPLOAD_IDLE {
            return Err(End::UploadTimeout);
        }
        match receive(stream, &mut buffer).map_err(lost)? {
            None => return Err(body.failure()),
            Some([]) => {}
            Some(bytes) => {
                body.append(bytes, &mut payload)
                    .ok_or_else(|| body.failure())?;
                uploaded = Instant::now();
            }
        }
    }
    Ok(payload)
}

#[cfg(unix)]
impl<'a> Post<'a> {
    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    pub(super) fn new(
        api: &'a Api,
        path: &str,
        request: &httparse::Request<'_, '_>,
    ) -> Option<Self> {
        let head = head(path, request, true)?;
        Some(Self::open(
            api,
            path,
            head.content_type,
            head.expect_continue,
            head.body,
            None,
        ))
    }

    /// A body that [`collect`] read whole. Relay it as the early bytes.
    pub(super) fn buffered(
        api: &'a Api,
        path: &str,
        content_type: &str,
        length: usize,
        share: Option<&'a Registered>,
    ) -> Self {
        let body = Body::new(path, length as u64, Next::Done, false);
        Self::open(api, path, Some(content_type.as_bytes()), false, body, share)
    }

    fn open(
        api: &'a Api,
        path: &str,
        content_type: Option<&[u8]>,
        expect_continue: bool,
        body: Body,
        share: Option<&'a Registered>,
    ) -> Self {
        let address = api.0.address;
        let mut output =
            format!("POST {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n")
                .into_bytes();
        api.authorize(&mut output);
        let speech = path == SPEECH;
        let share = share.filter(|_| speech);
        if share.is_some() {
            output.extend_from_slice(b"Boubou-Shared-Voice: live\r\n");
        }
        if let Some(value) = content_type {
            output.extend_from_slice(b"Content-Type: ");
            output.extend_from_slice(value);
            output.extend_from_slice(b"\r\n");
        }
        if matches!(body.next, Next::Size) {
            output.extend_from_slice(b"Transfer-Encoding: chunked\r\n\r\n");
        } else {
            write!(output, "Content-Length: {}\r\n\r\n", body.remaining).unwrap();
        }
        Self {
            api,
            share,
            expect_continue,
            output,
            body,
            patience: (!speech).then_some(RECOGNITION),
        }
    }

    /// A length or chunk size already announced more than the route accepts.
    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    pub(super) fn too_large(&self) -> bool {
        self.body.too_large()
    }

    /// Check bytes read with the head or while waiting before opening the runner connection.
    pub(super) fn relay(
        mut self,
        stream: &mut impl Stream,
        socket: &TcpStream,
        early: &[u8],
        cors: &'static str,
        cancelled: &AtomicBool,
    ) -> io::Result<End> {
        if self.share.is_some_and(|share| !share.on()) {
            return Ok(End::Withdrawn);
        }
        if self.body.append(early, &mut self.output).is_none() {
            return Ok(self.body.failure());
        }
        let Ok(mut runner) = self.api.connect() else {
            return Ok(End::Unavailable);
        };
        relay_timeouts(socket, &runner)?;
        if self.expect_continue && !self.body.complete() {
            stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
            stream.flush()?;
        }
        // Even a native client with no CORS headers needs the final status identified.
        let mut client = Stamped::new(stream, Some(cors.as_bytes()), None);
        let interrupted = |client: &mut Stamped<_>| {
            let reason = if self.share.is_some_and(|share| !share.on()) {
                End::Withdrawn
            } else if cancelled.load(Ordering::SeqCst) {
                End::ShuttingDown
            } else {
                return None;
            };
            // An unfinished status must not precede our error. Once a final status
            // has reached the client, closing the connection marks a short response.
            client.head.clear();
            Some(if client.final_started() {
                End::Stalled
            } else {
                reason
            })
        };
        let mut early_reply = false;
        let mut buffer = [0; 16 * 1024];
        // When the client last sent body bytes, counting from its turn rather than its arrival,
        // and when the runner last sent part of a response it has started.
        let mut uploaded = Instant::now();
        let mut replied = None;
        // When the runner had the whole request.
        let mut sent = None;
        // The first failed write to the runner and when it happened. Nothing more is sent.
        let mut refused: Option<(io::Error, Instant)> = None;
        // The client's last read had body bytes, so more are likely there already.
        let mut sending = false;
        loop {
            // A pass usually takes a few milliseconds, so a stop is seen promptly. Only a write
            // to a peer that stops reading can hold it, for up to its 5-second timeout.
            if let Some(reason) = interrupted(&mut client) {
                return Ok(reason);
            }
            if refused.is_none() && self.body.complete() && !self.output.is_empty() {
                // A program can send its whole body and leave while waiting for its turn.
                // The bytes it left behind are still readable, so its end shows only after
                // them. Keep the runner one byte short of a request until the client is
                // known to be there.
                let last = self.output.split_off(self.output.len() - 1);
                if let Err(error) = runner.write_all(&self.output) {
                    refused = Some((error, Instant::now()));
                }
                self.output = last;
                // Bytes beyond the body are dropped anyway. Read past a bounded amount
                // of them, so they cannot hide the end.
                let mut extra = 0;
                while extra <= MAX_MESSAGE {
                    // A program that keeps sending must not hold off a stop.
                    if let Some(reason) = interrupted(&mut client) {
                        return Ok(reason);
                    }
                    match receive(&mut client, &mut buffer)? {
                        None => return Ok(End::Done),
                        Some([]) => break,
                        Some(bytes) => extra += bytes.len(),
                    }
                }
            }
            if let Some(reason) = interrupted(&mut client) {
                return Ok(reason);
            }
            if refused.is_none()
                && let Err(error) = runner.write_all(&self.output)
            {
                refused = Some((error, Instant::now()));
            }
            self.output.clear();
            if refused.is_none() && self.body.complete() {
                sent.get_or_insert_with(Instant::now);
            }
            // The runner rarely answers before it has the whole request. Waiting for it after
            // every read would hold a long recording to a few megabytes a second.
            let waits = !sending || self.body.complete();
            if !waits {
                runner.set_nonblocking(true)?;
            }
            let reply = receive(&mut runner, &mut buffer);
            if !waits {
                runner.set_nonblocking(false)?;
            }
            let reply = match reply {
                Ok(Some(reply)) => reply,
                // Closing with unread request bytes can reset the runner connection.
                // Still drain the client after relaying an early final status.
                Ok(None) | Err(_) if early_reply => return Ok(End::EarlyReply),
                Ok(None) if client.final_started() => return Ok(End::Done),
                Ok(None) => return lost(&mut client, io::ErrorKind::UnexpectedEof.into()),
                Err(error) => return lost(&mut client, error),
            };
            if let Some(reason) = interrupted(&mut client) {
                return Ok(reason);
            }
            if !reply.is_empty() {
                client.write_all(reply)?;
                client.flush()?;
                if client.final_started() {
                    replied = Some(Instant::now());
                }
                if client.final_started()
                    && (!self.body.complete() || refused.is_some())
                    && !early_reply
                {
                    // No more request bytes will follow. The runner may wait for EOF
                    // before closing its side of the response.
                    let _ = runner.shutdown(Shutdown::Write);
                    early_reply = true;
                }
            }
            if let Some((_, since)) = &refused
                && !client.final_started()
                && since.elapsed() > RUNNER_GRACE
            {
                let (error, _) = refused.take().unwrap();
                return lost(&mut client, error);
            }
            let bytes = receive(&mut client, &mut buffer)?;
            sending = bytes.is_some_and(|b| !b.is_empty());
            if early_reply || self.body.complete() {
                // After a final reply or the last byte, only watch for a disconnect.
                if bytes.is_none() {
                    return Ok(End::Done);
                }
            } else if bytes
                .and_then(|b| self.body.append(b, &mut self.output))
                .is_none()
            {
                // Never prepend an unfinished runner status line to our error.
                client.head.clear();
                return Ok(self.body.failure());
            } else if sending {
                // Over TLS this counts a record once it is complete, not each byte of it.
                uploaded = Instant::now();
            }
            if let Some(since) = replied {
                if since.elapsed() > RUNNER_IDLE {
                    return Ok(End::Stalled);
                }
            } else if !self.body.complete() && uploaded.elapsed() > UPLOAD_IDLE {
                client.head.clear();
                return Ok(End::UploadTimeout);
            } else if let (Some(sent), Some(patience)) = (sent, self.patience)
                && sent.elapsed() > patience
            {
                // Closing the connection tells the runner that nobody waits for the result.
                client.head.clear();
                return Ok(End::RunnerTimeout);
            }
        }
    }
}

/// Reads one request body however it is framed.
struct Body {
    remaining: u64,
    next: Next,
    line: Vec<u8>,
    /// Payload bytes this route accepts, and those announced so far.
    limit: u64,
    announced: u64,
    /// Whether chunk framing is passed on with the payload.
    framed: bool,
}

impl Body {
    fn new(path: &str, remaining: u64, next: Next, framed: bool) -> Self {
        let limit = if path == SPEECH {
            MAX_SPEECH_BODY
        } else {
            MAX_TRANSCRIPTION_BODY
        };
        Self {
            remaining,
            next,
            line: Vec::new(),
            limit,
            announced: remaining,
            framed,
        }
    }

    fn too_large(&self) -> bool {
        self.announced > self.limit
    }

    fn failure(&self) -> End {
        if self.too_large() {
            End::TooLarge
        } else {
            End::BadFraming
        }
    }

    fn complete(&self) -> bool {
        self.remaining == 0 && matches!(self.next, Next::Done)
    }

    /// Adds to `output` what passes on, up to the end of the body.
    fn append(&mut self, mut bytes: &[u8], output: &mut Vec<u8>) -> Option<()> {
        while !bytes.is_empty() && !self.complete() {
            if self.remaining != 0 {
                let n = self.remaining.min(bytes.len() as u64) as usize;
                output.extend_from_slice(&bytes[..n]);
                self.remaining -= n as u64;
                bytes = &bytes[n..];
                continue;
            }
            // Only chunk size lines and the final trailer section need buffering.
            if self.line.len() == MAX_HTTP_HEAD {
                return None;
            }
            let (&byte, rest) = bytes.split_first()?;
            bytes = rest;
            self.line.push(byte);
            if matches!(self.next, Next::Delimiter) && !b"\r\n".starts_with(&self.line) {
                return None;
            }
            if byte != b'\n' {
                continue;
            }
            let line = self.line.strip_suffix(b"\r\n")?;
            match self.next {
                Next::Size => {
                    // Bound the line above and the numeric value here. A sender can pad
                    // the size with zeroes, including on the last chunk.
                    let digits = line.split(|&b| b == b';').next()?.trim_ascii_end();
                    if !digits.first()?.is_ascii_hexdigit()
                        || line.iter().any(|&b| b.is_ascii_control() && b != b'\t')
                    {
                        return None;
                    }
                    if !digits.iter().all(u8::is_ascii_hexdigit) {
                        return None;
                    }
                    let digits = str::from_utf8(digits).ok()?;
                    let size = u64::from_str_radix(digits, 16).unwrap_or(u64::MAX);
                    // Refuse before forwarding any of a chunk that passes the limit.
                    self.announced = self.announced.saturating_add(size);
                    if self.too_large() {
                        return None;
                    }
                    if size == 0 {
                        self.next = Next::Trailers;
                    } else {
                        if self.framed {
                            write!(output, "{size:x}\r\n").unwrap();
                        }
                        self.remaining = size;
                        self.next = Next::Delimiter;
                    }
                }
                Next::Delimiter => {
                    if self.framed {
                        output.extend_from_slice(b"\r\n");
                    }
                    self.next = Next::Size;
                }
                Next::Trailers => {
                    if !line.is_empty() && !line.ends_with(b"\r\n") {
                        continue;
                    }
                    let mut headers = [httparse::EMPTY_HEADER; 64];
                    if !httparse::parse_headers(&self.line, &mut headers)
                        .ok()?
                        .is_complete()
                    {
                        return None;
                    }
                    if self.framed {
                        output.extend_from_slice(b"0\r\n\r\n");
                    }
                    self.next = Next::Done;
                }
                Next::Done => unreachable!(),
            }
            self.line.clear();
        }
        Some(())
    }
}

/// A runner failure before the final status leaves room to tell the client. After it, closing
/// shows the reply is incomplete.
#[cfg(unix)]
fn lost<S: Write>(client: &mut Stamped<S>, error: io::Error) -> io::Result<End> {
    if client.final_started() {
        return Err(error);
    }
    // Never prepend an unfinished runner status line to our error.
    client.head.clear();
    Ok(End::Unavailable)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Read, mem::discriminant, net::TcpListener, thread};

    const TRANSCRIPTIONS: &str = "/v1/audio/transcriptions";

    fn with_head<T>(
        path: &str,
        fields: &str,
        f: impl FnOnce(&httparse::Request<'_, '_>) -> T,
    ) -> T {
        let head = format!("POST {path} HTTP/1.1\r\n{fields}\r\n");
        let mut headers = [httparse::EMPTY_HEADER; 4];
        let mut request = httparse::Request::new(&mut headers);
        request.parse(head.as_bytes()).unwrap().unwrap();
        f(&request)
    }

    fn body(fields: &str, framed: bool) -> Body {
        with_head(SPEECH, fields, |request| {
            head(SPEECH, request, framed).unwrap().body
        })
    }

    fn connected() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        (client, listener.accept().unwrap().0)
    }

    #[cfg(unix)]
    #[test]
    fn revoking_a_registered_voice_stops_the_next_audio_bytes() {
        use boubou_runtime::{
            voices::{keep, registry::Registry},
            workers::unix::Endpoint,
        };
        use std::{fs, sync::Arc};

        let folder = crate::http::tests::cache();
        keep(&folder, "tone", "en");
        let registry = Registry::default();
        let registration = registry
            .enroll(&fs::read(folder.join("tone.wav")).unwrap(), "Hello.", "en")
            .unwrap();
        fs::remove_dir_all(folder).unwrap();
        let held = registry.get(&registration.id, &registration.token).unwrap();

        let worker = TcpListener::bind("127.0.0.1:0").unwrap();
        let reservation = Arc::new(socket2::Socket::from(worker.try_clone().unwrap()));
        let api = Api(Endpoint {
            address: worker.local_addr().unwrap(),
            reservation: Arc::downgrade(&reservation),
            key: "only-the-gateway".into(),
            stuck: Arc::default(),
        });
        let (mut client, socket) = connected();
        client.set_read_timeout(Some(RUNNER_IDLE)).unwrap();
        let post = || Post::buffered(&api, SPEECH, "application/json", 2, Some(&held));
        let send = || {
            post()
                .relay(
                    &mut socket.try_clone().unwrap(),
                    &socket,
                    b"{}",
                    "",
                    &AtomicBool::new(false),
                )
                .unwrap()
        };
        thread::scope(|scope| {
            let response = scope.spawn(send);
            let mut stream = worker.accept().unwrap().0;
            stream.set_read_timeout(Some(RUNNER_IDLE)).unwrap();
            let mut request = String::new();
            let mut reader = io::BufReader::new(&stream);
            while !request.ends_with("\r\n\r\n") {
                assert_ne!(
                    io::BufRead::read_line(&mut reader, &mut request).unwrap(),
                    0
                );
            }
            reader.read_exact(&mut [0; 2]).unwrap();
            assert!(request.contains("\r\nBoubou-Shared-Voice: live\r\n"));
            let start = b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\n\r\nheard";
            stream.write_all(start).unwrap();
            let mut bytes = vec![0; start.len()];
            client.read_exact(&mut bytes).unwrap();
            assert_eq!(&bytes, start);
            assert!(registry.revoke(&registration.id, &registration.token));
            let _ = stream.write_all(b"old");
            assert!(matches!(response.join().unwrap(), End::Stalled));
        });
        assert!(matches!(send(), End::Withdrawn));
        drop(socket);
        assert_eq!(client.read(&mut [0]).unwrap(), 0);
    }

    #[test]
    fn one_body_ends_at_the_same_byte_across_read_boundaries() {
        let chunked = b"00000000000000002 \t;hint=one\r\nab\r\n1\r\nc\r\n00000000000000000\r\n\
                        X-A: one\r\nX-B: two\r\n\r\nextra";
        for (fields, sent, framed, expected) in [
            (
                "Transfer-Encoding: chunked\r\n",
                chunked.as_slice(),
                true,
                b"2\r\nab\r\n1\r\nc\r\n0\r\n\r\n".as_slice(),
            ),
            ("Transfer-Encoding: chunked\r\n", chunked, false, b"abc"),
            ("Content-Length: 003\r\n", b"abcextra", true, b"abc"),
            ("", b"extra", true, b""),
        ] {
            for width in 1..=sent.len() {
                let mut body = body(fields, framed);
                let mut output = Vec::new();
                for block in sent.chunks(width) {
                    body.append(block, &mut output).unwrap();
                }
                assert!(body.complete());
                assert_eq!(output, expected);
            }
        }
    }

    #[test]
    fn collect_answers_expect_continue_and_returns_only_the_payload() {
        let (mut client, socket) = connected();
        let sender = thread::spawn(move || {
            let mut reply = [0; 25];
            client.read_exact(&mut reply).unwrap();
            assert_eq!(&reply, b"HTTP/1.1 100 Continue\r\n\r\n");
            client.write_all(b"c\r\n0\r\n\r\nextra").unwrap();
        });
        let fields = "Transfer-Encoding: chunked\r\nExpect: 100-continue\r\n";
        let payload = with_head(TRANSCRIPTIONS, fields, |request| {
            let mut stream = socket.try_clone().unwrap();
            let early = b"2\r\nab\r\n1\r\n";
            collect(
                TRANSCRIPTIONS,
                request,
                &mut stream,
                &socket,
                early,
                &AtomicBool::new(false),
            )
        });
        sender.join().unwrap();
        assert_eq!(payload.ok(), Some(b"abc".to_vec()));
    }

    #[test]
    fn collect_refuses_what_it_cannot_complete() {
        for (path, fields, early, cancelled, expected) in [
            (
                SPEECH,
                "Content-Length: 1\r\nTransfer-Encoding: chunked\r\n",
                "",
                false,
                End::BadFraming,
            ),
            (
                SPEECH,
                "Content-Length: 1\r\nContent-Length: 1\r\n",
                "",
                false,
                End::BadFraming,
            ),
            (
                SPEECH,
                "Content-Length: 65537\r\n",
                "",
                false,
                End::TooLarge,
            ),
            (
                TRANSCRIPTIONS,
                "Transfer-Encoding: chunked\r\n",
                "1A00001\r\n",
                false,
                End::TooLarge,
            ),
            // The client left one byte short.
            (SPEECH, "Content-Length: 2\r\n", "a", false, End::BadFraming),
            (
                SPEECH,
                "Content-Length: 2\r\n",
                "a",
                true,
                End::ShuttingDown,
            ),
        ] {
            let (_, socket) = connected();
            let end = with_head(path, fields, |request| {
                let mut stream = socket.try_clone().unwrap();
                let cancelled = AtomicBool::new(cancelled);
                collect(
                    path,
                    request,
                    &mut stream,
                    &socket,
                    early.as_bytes(),
                    &cancelled,
                )
            });
            assert_eq!(
                end.err().map(|end| discriminant(&end)),
                Some(discriminant(&expected)),
                "{fields}"
            );
        }
    }

    #[test]
    fn invalid_or_oversized_chunk_metadata_never_completes_the_body() {
        for input in [
            "\r\n",
            ";ext\r\n",
            "g\r\n",
            "+1\r\n",
            "1 0\r\n",
            "1\na\r\n",
            "1\r\na!",
            "1;ext=\0\r\n",
            "10000000000000000\r\n",
            &format!("1;{}", "x".repeat(MAX_HTTP_HEAD)),
            &format!("0\r\nX: {}", "x".repeat(MAX_HTTP_HEAD)),
        ] {
            let mut body = body("Transfer-Encoding: chunked\r\n", true);
            assert!(body.append(input.as_bytes(), &mut Vec::new()).is_none());
            assert!(!body.complete());
        }
    }
}
