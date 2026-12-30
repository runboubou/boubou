//! Frame HTTP responses. The endpoint chooses when a stream can commit.
use super::*;
use boubou_runtime::activity;
use serde_json::Value;

#[derive(Debug, PartialEq)]
pub(crate) enum Refusal {
    NotFound,
    /// A known API path without its `/v1` prefix.
    NoPrefix,
    Method(&'static str),
    Upgrade,
    Framing,
    ContentType,
    /// The request head is over [`MAX_HTTP_HEAD`] bytes or [`MAX_HEADERS`] fields.
    LongHead,
    TlsRequired,
    LocalOnly,
    KeyInUrl,
    InvalidKey,
    AmbiguousCredentials,
    NotSelected,
    Busy,
    BodyTooLarge,
    UploadTimeout,
    RunnerUnavailable,
    ShuttingDown,
}

impl Refusal {
    pub(crate) fn details(&self) -> (&'static str, serde_json::Value) {
        let (status, code, message) = match self {
            Self::NotFound => (
                "404 Not Found",
                "not_found",
                "Check the API path and access key.",
            ),
            Self::NoPrefix => (
                "404 Not Found",
                "not_found",
                "Start API paths with /v1, as in /v1/capabilities.",
            ),
            Self::Method(_) => (
                "405 Method Not Allowed",
                "method_not_allowed",
                "Use the method in the Allow header.",
            ),
            Self::Upgrade => (
                "400 Bad Request",
                "invalid_request",
                "Use a WebSocket client for /v1/realtime and HTTP for other routes.",
            ),
            Self::LongHead => (
                "400 Bad Request",
                "invalid_request",
                "Send a request head of at most 8 KiB with at most 64 header fields.",
            ),
            Self::ContentType => (
                "400 Bad Request",
                "invalid_request",
                "Use multipart/form-data with a valid boundary for files. Send other requests as application/json.",
            ),
            Self::Framing => (
                "400 Bad Request",
                "invalid_request",
                "Send each upload header once and use Content-Length or a valid HTTP/1.1 chunked body.",
            ),
            Self::TlsRequired => (
                "403 Forbidden",
                "tls_required",
                "Use HTTPS or WSS to connect to BouBou.",
            ),
            Self::LocalOnly => (
                "403 Forbidden",
                "invalid_request",
                "Use the local service address.",
            ),
            Self::KeyInUrl => (
                "400 Bad Request",
                "key_in_url",
                "Remove the key from the URL. Use a Bearer header or a Realtime browser offer.",
            ),
            Self::InvalidKey => (
                "401 Unauthorized",
                "invalid_api_key",
                "Use the API key from the file named by boubou serve.",
            ),
            Self::AmbiguousCredentials => (
                "400 Bad Request",
                "ambiguous_credentials",
                "Send the API key only once.",
            ),
            Self::NotSelected => (
                "400 Bad Request",
                "invalid_request",
                "This service was started without this operation. Restart boubou serve with it in --apis, or without --apis.",
            ),
            Self::Busy => (
                "409 Conflict",
                "busy",
                "Wait for the current request or conversation to finish.",
            ),
            Self::BodyTooLarge => (
                "413 Content Too Large",
                "body_too_large",
                "Send at most 64 KiB of JSON or 26 MiB of multipart data.",
            ),
            Self::UploadTimeout => (
                "408 Request Timeout",
                "upload_timeout",
                "The upload stopped for 30 seconds before it was complete.",
            ),
            Self::RunnerUnavailable => (
                "503 Service Unavailable",
                "runner_unavailable",
                "The model worker is unavailable. Try again later.",
            ),
            Self::ShuttingDown => (
                "503 Service Unavailable",
                "shutting_down",
                "boubou serve is stopping. An inference request may already have been processed. Do not repeat it automatically.",
            ),
        };
        let param = matches!(self, Self::ContentType).then_some("Content-Type");
        let kind = match self {
            Self::TlsRequired | Self::LocalOnly => "permission_error",
            Self::InvalidKey => "authentication_error",
            Self::Busy => "conflict_error",
            Self::RunnerUnavailable | Self::ShuttingDown => "server_error",
            _ => "invalid_request_error",
        };
        (
            status,
            serde_json::json!({
                "message":message, "type":kind, "param":param, "code":code
            }),
        )
    }

    pub(super) fn send(
        self,
        stream: &mut impl Write,
        cors: &str,
        request: &httparse::Request<'_, '_>,
    ) -> Result<()> {
        let (status, error) = self.details();
        let headers = match self {
            Self::Method(method) => format!("{cors}Allow: {method}\r\n"),
            Self::InvalidKey => format!("{cors}WWW-Authenticate: Bearer\r\n"),
            _ => cors.into(),
        };
        let body = (request.method != Some("HEAD"))
            .then(|| serde_json::json!({"error":error}).to_string());
        respond(
            stream,
            request,
            status,
            "application/json",
            &headers,
            body.as_deref(),
        )
    }
}

/// Whether a request may upload audio or text, including an audio path missing `/v1`.
/// An oversized POST target may be refused before its path is available.
pub(super) fn content_post(request: &httparse::Request<'_, '_>) -> bool {
    request.method == Some("POST")
        && request.path.is_none_or(|target| {
            let path = target.split('?').next().unwrap();
            let path = path.strip_prefix("/v1").unwrap_or(path);
            path == GENERATE || path.starts_with("/audio/")
        })
}

/// Only an explicit range opts into the additional state. A quoted comma stays in its parameter.
fn accepts_approval(header: &str) -> bool {
    let (mut quoted, mut escaped) = (false, false);
    let ranges = header.split(|c| {
        if c == '"' && !escaped {
            quoted = !quoted;
        }
        escaped = quoted && !escaped && c == '\\';
        c == ',' && !quoted
    });
    ranges.filter_map(form::split).any(|(media, params)| {
        media.eq_ignore_ascii_case(NDJSON)
            && params
                .iter()
                .any(|(name, value)| name == "approval" && *value == "1")
            && params.iter().all(|(name, value)| match name.as_str() {
                "approval" => true,
                "q" => positive_quality(value),
                _ => false,
            })
    })
}

fn positive_quality(value: &str) -> bool {
    let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
    fraction.len() <= 3
        && match whole {
            "0" => {
                fraction.bytes().all(|b| b.is_ascii_digit()) && fraction.bytes().any(|b| b != b'0')
            }
            "1" => fraction.bytes().all(|b| b == b'0'),
            _ => false,
        }
}

fn respond(
    stream: &mut impl Write,
    request: &httparse::Request<'_, '_>,
    status: &str,
    kind: &str,
    headers: &str,
    body: Option<&str>,
) -> Result<()> {
    // Clients can replay the entire upload even before 100 Continue.
    let retry = if !status.starts_with('2') && content_post(request) {
        "x-should-retry: false\r\n"
    } else {
        ""
    };
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: {kind}; charset=utf-8\r\nCache-Control: no-store\r\n{headers}{retry}Connection: close\r\n"
    )?;
    if let Some(body) = body {
        write!(stream, "Content-Length: {}\r\n\r\n{body}", body.len())?;
    } else {
        stream.write_all(b"\r\n")?;
    }
    stream.flush()?;
    Ok(())
}

pub(crate) fn chunk(client: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    write!(client, "{:x}\r\n", bytes.len())?;
    client.write_all(bytes)?;
    client.write_all(b"\r\n")?;
    client.flush()
}

pub(crate) fn record(client: &mut impl Write, value: &Value) -> io::Result<()> {
    chunk(client, format!("{value}\n").as_bytes())
}

/// End a successful chunked response. Drop an interrupted one without this marker.
pub(crate) fn finish(client: &mut impl Write) -> io::Result<()> {
    chunk(client, &[])
}

/// Nonblocking writes let shutdown interrupt a stalled transfer.
pub(crate) struct Output<'a, W> {
    client: &'a RefCell<W>,
    cancelled: &'a AtomicBool,
    pub(crate) started: bool,
}

impl<W: Write> Output<'_, W> {
    fn send<T>(&self, mut write: impl FnMut(&mut W) -> io::Result<T>) -> io::Result<T> {
        let start = Instant::now();
        loop {
            if self.cancelled.load(Ordering::SeqCst) {
                return Err(ErrorKind::ConnectionAborted.into());
            }
            match write(&mut self.client.borrow_mut()) {
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    if start.elapsed() >= WRITE_TIMEOUT {
                        return Err(ErrorKind::TimedOut.into());
                    }
                    thread::sleep(ADMITTING);
                }
                result => return result,
            }
        }
    }
}

impl<W: Write> Write for Output<'_, W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let n = self.send(|client| client.write(&bytes[..bytes.len().min(16 * 1024)]))?;
        self.started |= n > 0;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.send(Write::flush)
    }
}

impl Request<'_, '_> {
    pub(crate) fn refuse(&self, client: &mut impl Write, refusal: Refusal) -> Result<()> {
        refusal.send(client, self.cors, self.parsed)
    }

    /// Start the stream and report whether it can include an approval prompt.
    pub(crate) fn start_preparation(&self, client: &mut impl Write) -> io::Result<bool> {
        let approval = self
            .parsed
            .headers
            .iter()
            .filter(|h| h.name.eq_ignore_ascii_case("Accept"))
            .filter_map(|h| str::from_utf8(h.value).ok())
            .any(accepts_approval);
        let media = if approval {
            "application/x-ndjson;approval=1"
        } else {
            NDJSON
        };
        self.start(client, media, None, None, None)?;
        Ok(approval)
    }

    /// An unknown length selects chunked delivery.
    pub(crate) fn start(
        &self,
        client: &mut impl Write,
        kind: &str,
        backend: Option<&str>,
        voice: Option<&str>,
        length: Option<usize>,
    ) -> io::Result<()> {
        write!(
            client,
            "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nCache-Control: no-store\r\n{}Connection: close\r\n",
            self.cors
        )?;
        if let Some(backend) = backend {
            write!(client, "Boubou-Backend: {backend}\r\n")?;
        }
        if let Some(name) = voice {
            write!(client, "Boubou-Voice: {name}\r\n")?;
        }
        match length {
            Some(size) => write!(client, "Content-Length: {size}\r\n\r\n"),
            None => client.write_all(b"Transfer-Encoding: chunked\r\n\r\n"),
        }
    }

    pub(crate) fn send(&self, stream: &mut impl Write, status: &str, body: Value) -> Result<()> {
        respond(
            stream,
            self.parsed,
            status,
            "application/json",
            self.cors,
            Some(&body.to_string()),
        )
    }

    pub(crate) fn complete(
        &self,
        stream: &mut impl Write,
        kind: &str,
        backend: &str,
        body: &str,
    ) -> Result<()> {
        let _delivery = activity::processing();
        let headers = format!("{}Boubou-Backend: {backend}\r\n", self.cors);
        respond(stream, self.parsed, "200 OK", kind, &headers, Some(body))
    }

    /// Fails once `stop` is set or the client has left.
    pub(crate) fn waiting(&self, client: &mut impl Read, stop: &AtomicBool) -> Result<()> {
        boubou_runtime::check_cancel(stop)?;
        self.socket.set_nonblocking(true)?;
        let connected = connected(client);
        self.socket.set_nonblocking(false)?;
        ensure!(connected, boubou_runtime::Cancelled);
        Ok(())
    }

    /// Delay the HTTP status until the first usable output. Once committed, an
    /// interrupted transfer closes without a final chunk to signal truncation.
    pub(crate) fn transfer<W: Stream>(
        &self,
        client: W,
        send: impl FnOnce(&mut Output<'_, W>, &dyn Fn(&AtomicBool) -> Result<()>) -> Result<()>,
    ) -> Result<()> {
        self.socket.set_nonblocking(true)?;
        let client = RefCell::new(client);
        let mut output = Output {
            client: &client,
            cancelled: &self.desk.cancelled,
            started: false,
        };
        // Discard trailing bytes so they cannot hide EOF on this one-request connection.
        let check = |stop: &AtomicBool| {
            boubou_runtime::check_cancel(stop)?;
            ensure!(
                connected(&mut *client.borrow_mut()),
                boubou_runtime::Cancelled
            );
            Ok(())
        };
        let Err(error) = send(&mut output, &check) else {
            // Allow the final TLS notification to flush after a successful transfer.
            return Ok(self.socket.set_nonblocking(false)?);
        };
        if output.started {
            return Ok(());
        }
        self.socket.set_nonblocking(false)?;
        self.stopped(&mut client.into_inner(), error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn shutdown_interrupts_a_blocked_transfer() -> Result<()> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let mut visitor = TcpStream::connect(listener.local_addr()?)?;
        visitor.set_read_timeout(Some(WRITE_TIMEOUT))?;
        let sending = listener.accept()?.0;
        socket2::SockRef::from(&sending).set_send_buffer_size(4096)?;
        sending.set_nonblocking(true)?;
        let (result, done) = mpsc::channel();
        let cache = crate::http::tests::cache();
        let door = Door::open(
            &Options::loopback(0),
            &cache,
            Arc::new(Runtime::new(&cache, true)),
        )?;
        let desk = door.desk.upgrade().unwrap();
        let owner = desk.clone();
        let writer = thread::spawn(move || {
            let writer = RefCell::new(sending);
            let mut output = Output {
                client: &writer,
                cancelled: &owner.cancelled,
                started: false,
            };
            let bytes = vec![1; 8 << 20];
            result.send(output.write_all(&bytes)).unwrap();
            assert!(output.started);
            let mut fresh = Output {
                started: false,
                ..output
            };
            let error = fresh.write(b"HTTP/1.1 200 OK").unwrap_err();
            assert!(!fresh.started);
            error
        });
        let mut prefix = [0; 64];
        visitor.read_exact(&mut prefix)?;
        assert_eq!(prefix, [1; 64]);
        assert!(matches!(
            done.recv_timeout(Duration::from_millis(100)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        door.stop_admission();
        desk.cancelled.store(true, Ordering::SeqCst);
        assert_eq!(
            done.recv_timeout(Duration::from_secs(1))?
                .unwrap_err()
                .kind(),
            ErrorKind::ConnectionAborted
        );
        let before_headers = writer.join().unwrap();
        let mut response = Vec::new();
        Request {
            desk: &desk,
            socket: &visitor,
            parsed: &httparse::Request::new(&mut []),
            early: &[],
            query: "",
            cors: "",
        }
        .stopped(&mut response, before_headers.into())?;
        let response = String::from_utf8(response)?;
        assert!(
            response.starts_with("HTTP/1.1 503 ") && response.contains("shutting_down"),
            "{response}"
        );
        drop(desk);
        drop(door);
        fs::remove_dir_all(cache)?;
        Ok(())
    }
}
