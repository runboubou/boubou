//! One audio POST. Only its body and the information needed to read it reach the runner.

use super::{
    Api, MAX_HTTP_HEAD, MAX_MESSAGE, Share, Stamped, Stream, VoiceAccess, receive, relay_timeouts,
};
use std::{
    io::{self, Write},
    net::{Shutdown, TcpStream},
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
pub(super) const RECOGNITION: Duration = RUNNER_IDLE;
/// How long a runner that stopped taking the request has to answer it. It may already have
/// refused the request without reading it all.
const RUNNER_GRACE: Duration = Duration::from_secs(1);

pub(super) struct Post<'a> {
    api: &'a Api,
    /// The private voice that this reading may use.
    share: Option<&'a Share>,
    expect_continue: bool,
    output: Vec<u8>,
    remaining: u64,
    next: Next,
    line: Vec<u8>,
    /// Payload bytes this route accepts, and those announced so far.
    limit: u64,
    announced: u64,
    /// How long the runner may take to start its response, if the gateway keeps that time.
    patience: Option<Duration>,
}

pub(super) enum End {
    Done,
    EarlyReply,
    BadFraming,
    TooLarge,
    /// The body stopped arriving before it was complete.
    UploadTimeout,
    /// The runner stayed silent partway through its response. Closing shows the reply is cut short.
    Stalled,
    /// The runner had the whole recording and did not start its response in time.
    RunnerTimeout,
    /// The runner could not be reached, or failed before a final status reached the client.
    Unavailable,
    /// The shared voice was withdrawn before the runner's final status reached the client.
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

impl<'a> Post<'a> {
    pub(super) fn new(
        api: &'a Api,
        path: &str,
        request: &httparse::Request<'_, '_>,
        share: Option<&'a Share>,
    ) -> Option<Self> {
        let field = |name: &str| {
            let mut values = request
                .headers
                .iter()
                .filter(|h| h.name.eq_ignore_ascii_case(name));
            let first = values.next().map(|h| h.value);
            values.next().is_none().then_some(first)
        };
        let address = api.address;
        let mut output =
            format!("POST {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n")
                .into_bytes();
        api.authorize(&mut output);
        if let Some(value) = field("Content-Type")? {
            output.extend_from_slice(b"Content-Type: ");
            output.extend_from_slice(value);
            output.extend_from_slice(b"\r\n");
        }
        let (remaining, next) = match (field("Content-Length")?, field("Transfer-Encoding")?) {
            (length, None) => {
                // Without either field an HTTP request has no body.
                let value = length.unwrap_or(b"0");
                if value.is_empty() || !value.iter().all(u8::is_ascii_digit) {
                    return None;
                }
                // A length too large to count is still only too large.
                let n = str::from_utf8(value).ok()?.parse().unwrap_or(u64::MAX);
                write!(output, "Content-Length: {n}\r\n\r\n").unwrap();
                (n, Next::Done)
            }
            (None, Some(value))
                if request.version == Some(1) && value.eq_ignore_ascii_case(b"chunked") =>
            {
                output.extend_from_slice(b"Transfer-Encoding: chunked\r\n\r\n");
                (0, Next::Size)
            }
            _ => return None,
        };
        let expect_continue = match field("Expect")? {
            None => false,
            Some(value) if value.eq_ignore_ascii_case(b"100-continue") => {
                request.version == Some(1)
            }
            _ => return None,
        };
        // The runner times a reading by its progress.
        let (limit, patience) = if path == "/v1/audio/speech" {
            (MAX_SPEECH_BODY, None)
        } else {
            (MAX_TRANSCRIPTION_BODY, Some(RECOGNITION))
        };
        Some(Self {
            api,
            share: share.filter(|_| path == "/v1/audio/speech"),
            expect_continue,
            output,
            remaining,
            next,
            line: Vec::new(),
            limit,
            announced: remaining,
            patience,
        })
    }

    /// A length or chunk size already announced more than the route accepts.
    pub(super) fn too_large(&self) -> bool {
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

    /// Check bytes read with the head or while waiting before opening the runner connection.
    pub(super) fn relay(
        mut self,
        stream: &mut impl Stream,
        socket: &TcpStream,
        early: &[u8],
        cors: &'static str,
        cancelled: &AtomicBool,
    ) -> io::Result<End> {
        if let Some(share) = self.share {
            // The runner reads the shared voice only with this. A client's own header is left out.
            // The voice may have been withdrawn while this request waited for its turn.
            self.output.truncate(self.output.len() - b"\r\n".len());
            write!(self.output, "{}\r\n", share.header())?;
        }
        if self.append(early).is_none() {
            return Ok(self.failure());
        }
        let Ok(mut runner) = self.api.connect() else {
            return Ok(End::Unavailable);
        };
        relay_timeouts(socket, &runner)?;
        if self.expect_continue && !self.complete() {
            stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
            stream.flush()?;
        }
        // Even a native client with no CORS headers needs the final status identified.
        let mut client = Stamped::new(stream, Some(cors.as_bytes()), None);
        let mut early_reply = false;
        // The start of the runner's reply, whose head names the voice.
        let mut reply_head = Vec::new();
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
            if cancelled.load(Ordering::SeqCst) {
                if client.final_started() {
                    // Closing shows the reply is cut short.
                    return Ok(End::Stalled);
                }
                client.head.clear();
                return Ok(End::ShuttingDown);
            }
            if refused.is_none() && self.complete() && !self.output.is_empty() {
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
                    if cancelled.load(Ordering::SeqCst) {
                        client.head.clear();
                        return Ok(End::ShuttingDown);
                    }
                    match receive(&mut client, &mut buffer)? {
                        None => return Ok(End::Done),
                        Some([]) => break,
                        Some(bytes) => extra += bytes.len(),
                    }
                }
            }
            if refused.is_none()
                && let Err(error) = runner.write_all(&self.output)
            {
                refused = Some((error, Instant::now()));
            }
            self.output.clear();
            if refused.is_none() && self.complete() {
                sent.get_or_insert_with(Instant::now);
            }
            // The runner rarely answers before it has the whole request. Waiting for it after
            // every read would hold a long recording to a few megabytes a second.
            let waits = !sending || self.complete();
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
            if let Some(share) = self.share {
                if reply_head.len() < MAX_HTTP_HEAD {
                    reply_head.extend_from_slice(reply);
                }
                share.note_refusal(&reply_head);
                // Checked before each write. Much audio can still be between the runner and a slow
                // client. Closing keeps it back, and shows the reading is cut short.
                if share.withdrawn_from(&reply_head) {
                    if client.final_started() {
                        return Ok(End::Stalled);
                    }
                    client.head.clear();
                    return Ok(End::Withdrawn);
                }
            }
            if !reply.is_empty() {
                client.write_all(reply)?;
                client.flush()?;
                if client.final_started() {
                    replied = Some(Instant::now());
                }
                if client.final_started() && (!self.complete() || refused.is_some()) && !early_reply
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
            if early_reply || self.complete() {
                // After a final reply or the last byte, only watch for a disconnect.
                if bytes.is_none() {
                    return Ok(End::Done);
                }
            } else if bytes.and_then(|b| self.append(b)).is_none() {
                // Never prepend an unfinished runner status line to our error.
                client.head.clear();
                return Ok(self.failure());
            } else if sending {
                // Over TLS this counts a record once it is complete, not each byte of it.
                uploaded = Instant::now();
            }
            if let Some(since) = replied {
                if since.elapsed() > RUNNER_IDLE {
                    return Ok(End::Stalled);
                }
            } else if !self.complete() && uploaded.elapsed() > UPLOAD_IDLE {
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

    fn append(&mut self, mut bytes: &[u8]) -> Option<()> {
        while !bytes.is_empty() && !self.complete() {
            if self.remaining != 0 {
                let n = self.remaining.min(bytes.len() as u64) as usize;
                self.output.extend_from_slice(&bytes[..n]);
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
                        write!(self.output, "{size:x}\r\n").unwrap();
                        self.remaining = size;
                        self.next = Next::Delimiter;
                    }
                }
                Next::Delimiter => {
                    self.output.extend_from_slice(b"\r\n");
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
                    self.output.extend_from_slice(b"0\r\n\r\n");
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

    fn body(fields: &str) -> Post<'static> {
        static API: std::sync::LazyLock<Api> = std::sync::LazyLock::new(|| Api {
            address: "127.0.0.1:0".parse().unwrap(),
            reservation: std::sync::Weak::new(),
            runner_key: "test".into(),
            voices: None,
            share: None,
            profile: crate::http::Profile {
                id: "custom",
                tools: false,
                decision_model: false,
                beside: crate::http::Beside::ALL,
            },
            confirms_idle: false,
            stuck: None,
        });
        let head = format!("POST /v1/audio/speech HTTP/1.1\r\n{fields}\r\n");
        let mut headers = [httparse::EMPTY_HEADER; 2];
        let mut request = httparse::Request::new(&mut headers);
        request.parse(head.as_bytes()).unwrap().unwrap();
        let mut post = Post::new(&API, request.path.unwrap(), &request, None).unwrap();
        post.output.clear();
        post
    }

    #[test]
    fn one_body_ends_at_the_same_byte_across_read_boundaries() {
        let chunked = b"00000000000000002 \t;hint=one\r\nab\r\n1\r\nc\r\n00000000000000000\r\n\
                        X-A: one\r\nX-B: two\r\n\r\nextra";
        for (fields, sent, expected) in [
            (
                "Transfer-Encoding: chunked\r\n",
                chunked.as_slice(),
                b"2\r\nab\r\n1\r\nc\r\n0\r\n\r\n".as_slice(),
            ),
            ("Content-Length: 003\r\n", b"abcextra", b"abc"),
            ("", b"extra", b""),
        ] {
            for width in 1..=sent.len() {
                let mut post = body(fields);
                for block in sent.chunks(width) {
                    post.append(block).unwrap();
                }
                assert!(post.complete());
                assert_eq!(post.output, expected);
            }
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
            let mut post = body("Transfer-Encoding: chunked\r\n");
            assert!(post.append(input.as_bytes()).is_none());
            assert!(!post.complete());
        }
    }
}
