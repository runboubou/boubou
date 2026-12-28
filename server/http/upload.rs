//! Bound each upload independently of the model's inference deadline.
use crate::{MAX_HTTP_HEAD, Stream, receive};
use std::{
    net::TcpStream,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

/// The most JSON a reading takes.
pub(super) const MAX_SPEECH_BODY: u64 = 64 * 1024;
/// A 25 MiB recording and its multipart framing.
pub(super) const MAX_TRANSCRIPTION_BODY: u64 = 26 * 1024 * 1024;
/// How long an unfinished body may go without a byte from the client.
pub(super) const UPLOAD_IDLE: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 30 });

const SPEECH: &str = "/v1/audio/speech";

pub(super) enum End {
    BadFraming,
    TooLarge,
    UploadTimeout,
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
struct Head {
    expect_continue: bool,
    body: Body,
}

/// None if the head frames its body ambiguously or repeats a field it relies on.
fn head(path: &str, request: &httparse::Request<'_, '_>) -> Option<Head> {
    let field = |name: &str| {
        let mut values = request
            .headers
            .iter()
            .filter(|h| h.name.eq_ignore_ascii_case(name));
        let first = values.next().map(|h| h.value);
        values.next().is_none().then_some(first)
    };
    field("Content-Type")?;
    let body = match (field("Content-Length")?, field("Transfer-Encoding")?) {
        (length, None) => {
            // Without either field an HTTP request has no body.
            let value = length.unwrap_or(b"0");
            if value.is_empty() || !value.iter().all(u8::is_ascii_digit) {
                return None;
            }
            // A length too large to count is still only too large.
            let n = str::from_utf8(value).ok()?.parse().unwrap_or(u64::MAX);
            Body::new(path, n, Next::Done)
        }
        (None, Some(value))
            if request.version == Some(1) && value.eq_ignore_ascii_case(b"chunked") =>
        {
            Body::new(path, 0, Next::Size)
        }
        _ => return None,
    };
    let expect_continue = match field("Expect")? {
        None => false,
        Some(value) if value.eq_ignore_ascii_case(b"100-continue") => request.version == Some(1),
        _ => return None,
    };
    Some(Head {
        expect_continue,
        body,
    })
}

/// Read exactly one unframed body before selecting or preparing models.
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
    } = head(path, request).ok_or(End::BadFraming)?;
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

/// Reads one request body however it is framed.
struct Body {
    remaining: u64,
    next: Next,
    line: Vec<u8>,
    /// Payload bytes this route accepts, and those announced so far.
    limit: u64,
    announced: u64,
}

impl Body {
    fn new(path: &str, remaining: u64, next: Next) -> Self {
        let limit = match path {
            SPEECH | "/speech" => MAX_SPEECH_BODY,
            "/import" => 65 << 20,
            _ => MAX_TRANSCRIPTION_BODY,
        };
        Self {
            remaining,
            next,
            line: Vec::new(),
            limit,
            announced: remaining,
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
                    // Check the size before accepting any bytes of this chunk.
                    self.announced = self.announced.saturating_add(size);
                    if self.too_large() {
                        return None;
                    }
                    if size == 0 {
                        self.next = Next::Trailers;
                    } else {
                        self.remaining = size;
                        self.next = Next::Delimiter;
                    }
                }
                Next::Delimiter => {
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
                    self.next = Next::Done;
                }
                Next::Done => unreachable!(),
            }
            self.line.clear();
        }
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        mem::discriminant,
        net::TcpListener,
        thread,
    };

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

    fn body(fields: &str) -> Body {
        with_head(SPEECH, fields, |request| {
            head(SPEECH, request).unwrap().body
        })
    }

    fn connected() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        (client, listener.accept().unwrap().0)
    }

    #[test]
    fn one_body_ends_at_the_same_byte_across_read_boundaries() {
        let chunked = b"00000000000000002 \t;hint=one\r\nab\r\n1\r\nc\r\n00000000000000000\r\n\
                        X-A: one\r\nX-B: two\r\n\r\nextra";
        for (fields, sent, expected) in [
            (
                "Transfer-Encoding: chunked\r\n",
                chunked.as_slice(),
                b"abc".as_slice(),
            ),
            ("Content-Length: 003\r\n", b"abcextra", b"abc"),
            ("", b"extra", b""),
        ] {
            for width in 1..=sent.len() {
                let mut body = body(fields);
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
            let mut body = body("Transfer-Encoding: chunked\r\n");
            assert!(body.append(input.as_bytes(), &mut Vec::new()).is_none());
            assert!(!body.complete());
        }
    }
}
