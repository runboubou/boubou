//! One authenticated HTTP and WebSocket gateway for Desktop and the CLI.
//! Runtime resolves each request and owns the selected models and sessions.

use crate::{MAX_HEADERS, MAX_HTTP_HEAD, MAX_INPUT_CHARS, MAX_REQUESTS, Stream, receive, same};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use boubou_runtime::Runtime;
#[cfg(unix)]
use rustls::{ServerConfig, ServerConnection, StreamOwned};
#[cfg(any(unix, test))]
use std::net::Ipv4Addr;
use std::{
    cell::RefCell,
    collections::HashSet,
    io::{self, ErrorKind, Read, Write},
    net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream},
    path::Path,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
#[cfg(test)]
use std::{
    fs,
    sync::mpsc::{self, Receiver},
};
use tungstenite::http::{HeaderName, uri::Authority};

mod access;
#[cfg(unix)]
mod credentials;
mod form;
#[cfg(unix)]
mod names;
mod requests;
mod upload;
#[cfg(windows)]
mod windows;

/// Lets a web page from any site read an answer.
const ANY_SITE: &str = "Access-Control-Allow-Origin: *\r\n";
const API_CORS: &str = "Access-Control-Allow-Origin: *\r\n\
                        Access-Control-Expose-Headers: Allow, Boubou-Backend, Boubou-Voice, WWW-Authenticate, x-should-retry\r\n";
/// The largest incoming WebSocket message on /v1/realtime. Far above a 20 ms
/// frame or a playback report.
const MAX_MESSAGE: usize = 1 << 16;
const WAITING: Duration = Duration::from_millis(20);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// How often the listener looks for a new connection, and so the most it delays one.
const ADMITTING: Duration = Duration::from_millis(5);
/// How long admitted requests have to finish their responses after cancellation.
const LEAVING: Duration = Duration::from_secs(1);
/// Allow the gateway to finish draining and send its last responses on desktop quit.
pub const SHUTDOWN_WAIT: Duration = Duration::from_secs(DRAIN.as_secs() + LEAVING.as_secs() + 1);
/// Time for active uploads and model jobs to finish before cancellation.
const DRAIN: Duration = Duration::from_millis(if cfg!(test) { 500 } else { 5000 });
/// Prepares files with local approval. Only the desktop host offers it.
const PREPARE: &str = "/v1/models/prepare";
const CHECK: &str = "/v1/models/check";
pub(crate) const GENERATE: &str = "/api/generate";
/// Preparations can wait for a long time. Keep most connections for other requests.
const MAX_PREPARATIONS: usize = MAX_REQUESTS / 4;

struct Desk {
    key: String,
    require_key: bool,
    #[cfg(unix)]
    identity: Option<Arc<ServerConfig>>,
    runtime: Arc<Runtime>,
    apis: Apis,
    closing: Arc<AtomicBool>,
    /// One connection per admitted request, including uploads in progress.
    connections: AtomicUsize,
    /// Only jobs already dispatched may drain during shutdown.
    working: AtomicUsize,
    /// At most [`MAX_PREPARATIONS`], including their uploads.
    preparing: AtomicUsize,
    cancelled: AtomicBool,
}

impl Desk {
    fn closing(&self) -> bool {
        self.closing.load(Ordering::SeqCst)
    }

    /// Someone at this computer must be able to approve a download asked for from it.
    fn prepares(&self) -> bool {
        #[cfg(unix)]
        let local = self.identity.is_none();
        #[cfg(windows)]
        let local = true;
        local && self.runtime.is_desktop()
    }

    /// The operation this host registers at `path`, with its method.
    fn route(&self, path: &str) -> Option<(&'static str, Route)> {
        match path {
            "/v1/audio/detections" if self.apis.detection => Some(("POST", Route::Detections)),
            PREPARE if self.prepares() => Some(("POST", Route::Prepare)),
            CHECK if !self.runtime.is_desktop() => Some(("POST", Route::Check)),
            _ => Route::at(path),
        }
    }
}

/// The public operations selected with `--apis`.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct Apis {
    pub generation: bool,
    pub speech: bool,
    pub transcription: bool,
    pub detection: bool,
    pub realtime: bool,
}

impl Apis {
    pub(crate) const ALL: Self = Self {
        generation: true,
        speech: true,
        transcription: true,
        detection: true,
        realtime: true,
    };

    fn offers(self, route: &Route) -> bool {
        match route {
            Route::Generate => self.generation,
            Route::Voices => self.speech || self.realtime,
            Route::Speech => self.speech,
            Route::Transcriptions => self.transcription,
            Route::Realtime => self.realtime,
            _ => true,
        }
    }
}

/// Read through TLS so a close_notify counts even if the TCP socket stays open.
/// Discard a bounded amount of trailing input on a one-request connection.
fn connected(stream: &mut impl Read) -> bool {
    let mut remaining = MAX_MESSAGE;
    let mut buffer = [0; 1024];
    loop {
        match stream.read(&mut buffer) {
            Ok(0) => return false,
            Ok(n) if n <= remaining => remaining -= n,
            Err(error) if error.kind() == ErrorKind::WouldBlock => return true,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            _ => return false,
        }
    }
}

/// Held by the thread that answers a connection, until it is done with it.
struct Connection(Arc<Desk>);

impl Connection {
    /// `None` once [`MAX_REQUESTS`] connections are being answered. Only the thread that
    /// accepts connections counts them, so the check and the count cannot race.
    fn count(desk: &Arc<Desk>) -> Option<Self> {
        if desk.connections.load(Ordering::SeqCst) >= MAX_REQUESTS {
            return None;
        }
        desk.connections.fetch_add(1, Ordering::SeqCst);
        Some(Self(Arc::clone(desk)))
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.0.connections.fetch_sub(1, Ordering::SeqCst);
    }
}

pub use crate::DEFAULT_PORT;

/// A service listens on loopback unless LAN access was explicitly requested.
pub struct Options {
    pub port: u16,
    pub require_key: bool,
    pub apis: Option<Apis>,
    #[cfg(unix)]
    pub lan: bool,
    #[cfg(unix)]
    pub self_signed: bool,
}

impl Options {
    pub(crate) fn loopback(port: u16) -> Self {
        Self {
            port,
            require_key: cfg!(windows),
            apis: None,
            #[cfg(unix)]
            lan: false,
            #[cfg(unix)]
            self_signed: true,
        }
    }
}

/// Use a key-bearing address only in tests. A service prints just the path to the key.
#[cfg(test)]
struct Links {
    here: String,
    #[cfg(unix)]
    network: Option<String>,
}

/// Listens until the owner drops it, then drains jobs for a bounded time.
pub(crate) struct Door {
    #[cfg(test)]
    links: Links,
    ready: String,
    closing: Arc<AtomicBool>,
    admitting: RefCell<Option<thread::JoinHandle<()>>>,
    desk: Weak<Desk>,
}

impl Drop for Door {
    fn drop(&mut self) {
        self.stop_admission();
        if let Some(desk) = self.desk.upgrade() {
            let until = Instant::now() + DRAIN;
            while desk.working.load(Ordering::SeqCst) != 0 && Instant::now() < until {
                thread::sleep(ADMITTING);
            }
            desk.cancelled.store(true, Ordering::SeqCst);
        }
        let until = Instant::now() + LEAVING;
        while self.desk.strong_count() > 0 && Instant::now() < until {
            thread::sleep(ADMITTING);
        }
    }
}

impl Door {
    pub(crate) fn open(options: &Options, cache: &Path, runtime: Arc<Runtime>) -> Result<Self> {
        #[cfg(unix)]
        {
            let network = if options.lan {
                Some(
                    credentials::network_address()
                        .context("--lan needs a private IPv4 address on Wi-Fi or Ethernet.")?,
                )
            } else {
                None
            };
            let names = (!options.self_signed).then_some(names::SERVICE);
            Self::bind(options, cache, runtime, network, names)
        }
        #[cfg(windows)]
        {
            Self::bind(options, cache, runtime)
        }
    }

    fn bind(
        options: &Options,
        cache: &Path,
        runtime: Arc<Runtime>,
        #[cfg(unix)] network: Option<Ipv4Addr>,
        #[cfg(unix)] names_service: Option<&str>,
    ) -> Result<Self> {
        #[cfg(unix)]
        let listeners = listen(options.port, network);
        #[cfg(windows)]
        let listeners = windows::listen_local(options.port).map(|local| vec![local]);
        let listeners = listeners.with_context(|| {
            format!(
                "Cannot listen on port {}. Choose another with --port.",
                options.port
            )
        })?;
        let port = listeners[0].local_addr()?.port();
        let mut ready = format!("Ready. Serving local at http://127.0.0.1:{port}/v1");
        #[cfg(unix)]
        let key = credentials::key(cache)?;
        #[cfg(unix)]
        let key_path = cache.join("serve/key");
        #[cfg(windows)]
        let (key_path, key) = {
            std::fs::create_dir_all(cache)?;
            boubou_runtime::platform::files::local(cache)?;
            windows::local_key(cache)?
        };
        #[cfg(unix)]
        let names = match (network, names_service) {
            (Some(_), Some(service)) => Some(names::start(cache, service)?),
            _ => None,
        };
        #[cfg(unix)]
        let identity = network.map(|address| credentials::identity(cache, address, names.clone()))
            .transpose()
            .map_err(|error| {
                if error.is::<credentials::Stalled>() {
                    return error;
                }
                error.context(
                    "Cannot prepare the HTTPS certificate. Delete the cache's serve folder and retry.",
                )
            })?;
        #[cfg(unix)]
        let _network_link = network.map(|address| {
            let own = cache
                .join("serve")
                .join(address.to_string())
                .join("certificate.der");
            let fallback = format!("https://{address}:{port}");
            let link = names
                .as_ref()
                .filter(|n| n.certificate().is_some())
                .map(|n| format!("https://{}:{port}", n.name(address)));
            if let Some(link) = &link {
                ready.push_str(&format!(
                    " and {link}/v1 or {fallback}/v1, with the certificate for the address in {}",
                    own.display()
                ));
            } else {
                ready.push_str(&format!(
                    " and {fallback}/v1, with the certificate in {}",
                    own.display()
                ));
            }
            link.unwrap_or(fallback)
        });
        ready.push_str(&format!(
            ". Apps read the API key from {}.",
            key_path.display()
        ));
        let desk = Arc::new(Desk {
            key,
            require_key: cfg!(windows) || options.require_key,
            #[cfg(unix)]
            identity,
            runtime,
            apis: options.apis.unwrap_or(Apis::ALL),
            closing: Arc::default(),
            connections: AtomicUsize::new(0),
            working: AtomicUsize::new(0),
            preparing: AtomicUsize::new(0),
            cancelled: AtomicBool::new(false),
        });
        Self::listen(
            listeners,
            desk,
            ready,
            accept,
            #[cfg(all(test, unix))]
            _network_link,
        )
    }

    fn listen(
        listeners: Vec<TcpListener>,
        desk: Arc<Desk>,
        ready: String,
        accept: fn(TcpStream, &Arc<Desk>) -> Result<()>,
        #[cfg(all(test, unix))] network: Option<String>,
    ) -> Result<Self> {
        #[cfg(test)]
        let links = Links {
            here: format!(
                "http://127.0.0.1:{}/#{}",
                listeners[0].local_addr()?.port(),
                desk.key
            ),
            #[cfg(unix)]
            network: network.map(|url| format!("{url}/#{}", desk.key)),
        };
        let closing = desk.closing.clone();
        let weak = Arc::downgrade(&desk);
        let admitting = admit("boubou-serve", listeners, desk, move |stream, desk| {
            let Some(connection) = Connection::count(desk) else {
                return;
            };
            // If a thread cannot be created, drop this connection only.
            let _ = thread::Builder::new().spawn(move || {
                let _ = accept(stream, &connection.0);
            });
        })?;
        Ok(Self {
            #[cfg(test)]
            links,
            ready,
            closing,
            admitting: RefCell::new(Some(admitting)),
            desk: weak,
        })
    }

    pub(crate) fn ready(&self) -> &str {
        &self.ready
    }

    pub(crate) fn stop_admission(&self) {
        self.closing.store(true, Ordering::SeqCst);
        if let Some(admitting) = self.admitting.take() {
            let _ = admitting.join();
        }
    }

    pub(crate) fn wait(
        &self,
        stopped: &AtomicBool,
        mut idle: impl FnMut() -> Result<()>,
    ) -> Result<()> {
        while !stopped.load(Ordering::SeqCst) {
            thread::sleep(WAITING);
            idle()?;
        }
        self.stop_admission();
        Ok(())
    }
}

/// Hands each connection to `answer` until Boubou stops, then closes the listener.
fn admit(
    name: &str,
    listeners: Vec<TcpListener>,
    desk: Arc<Desk>,
    answer: impl Fn(TcpStream, &Arc<Desk>) + Send + 'static,
) -> Result<thread::JoinHandle<()>> {
    // Waiting without blocking lets the thread see Boubou stop.
    for listener in &listeners {
        listener.set_nonblocking(true)?;
    }
    let admitting = thread::Builder::new().name(name.into()).spawn(move || {
        while !desk.closing() {
            let mut idle = true;
            for listener in &listeners {
                if let Ok((stream, _)) = listener.accept() {
                    idle = false;
                    // macOS inherits the listener's nonblocking mode.
                    if stream.set_nonblocking(false).is_ok() {
                        answer(stream, &desk);
                    }
                }
            }
            if idle {
                thread::sleep(ADMITTING);
            }
        }
    })?;
    Ok(admitting)
}

/// Keep the loopback socket open. On macOS a later specific bind can take local
/// traffic away from a wildcard listener, even after it has started serving.
#[cfg(unix)]
fn listen(port: u16, network: Option<Ipv4Addr>) -> io::Result<Vec<TcpListener>> {
    if port != 0 && !crate::local::vacant(port) {
        return Err(ErrorKind::AddrInUse.into());
    }
    let mut listeners = vec![TcpListener::bind((Ipv4Addr::LOCALHOST, port))?];
    if let Some(address) = network.filter(|address| !address.is_loopback()) {
        let bound = listeners[0].local_addr()?.port();
        listeners.push(TcpListener::bind((address, bound))?);
    }
    Ok(listeners)
}

/// Only a loopback or a private IPv4 peer receives any reply.
fn trusted(peer: IpAddr) -> bool {
    peer.is_loopback() || matches!(peer, IpAddr::V4(ip) if ip.is_private())
}

/// What the socket and TLS session tell us, independently of any request headers.
struct Transport {
    peer: IpAddr,
    local: SocketAddr,
    encrypted: bool,
}

fn accept(stream: TcpStream, desk: &Arc<Desk>) -> Result<()> {
    let peer = stream.peer_addr()?.ip();
    let local = stream.local_addr()?;
    accept_from(stream, peer, local, desk)
}

/// Takes a new connection as HTTPS or plain HTTP and answers its request.
fn accept_from(stream: TcpStream, peer: IpAddr, local: SocketAddr, desk: &Arc<Desk>) -> Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
    let mut first = [0];
    ensure!(stream.peek(&mut first)? == 1, "The connection closed");
    // A TLS connection opens with a handshake record, type 22.
    #[cfg(unix)]
    let identity = desk.identity.clone().filter(|_| first[0] == 22);
    let transport = Transport {
        peer,
        local,
        #[cfg(unix)]
        encrypted: identity.is_some(),
        #[cfg(windows)]
        encrypted: false,
    };
    let socket = stream.try_clone()?;
    #[cfg(unix)]
    if let Some(identity) = identity {
        let session = ServerConnection::new(identity)?;
        return answer(StreamOwned::new(session, stream), &socket, transport, desk);
    }
    answer(stream, &socket, transport, desk)?;
    // Windows can reset an upload after a complete reply if the last socket
    // handle closes without FIN. A WebSocket may already have sent it.
    #[cfg(windows)]
    let _ = socket.shutdown(Shutdown::Write);
    Ok(())
}

/// Every API operation. [`Route::at`] lists those that every host offers.
enum Route {
    Capabilities,
    Models,
    Prepare,
    Check,
    Generate,
    Voices,
    Speech,
    Transcriptions,
    Detections,
    Realtime,
}

impl Route {
    fn at(path: &str) -> Option<(&'static str, Self)> {
        match path {
            "/v1/capabilities" => Some(("GET", Self::Capabilities)),
            "/v1/models" => Some(("GET", Self::Models)),
            GENERATE => Some(("POST", Self::Generate)),
            "/v1/audio/voices" => Some(("GET", Self::Voices)),
            "/v1/audio/speech" => Some(("POST", Self::Speech)),
            "/v1/audio/transcriptions" => Some(("POST", Self::Transcriptions)),
            "/v1/realtime" => Some(("GET", Self::Realtime)),
            _ => None,
        }
    }

    /// Check the handshake before preparing any model.
    fn accepts_upgrade(&self, request: &httparse::Request<'_, '_>) -> bool {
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

const KEY_PROTOCOL: &str = "openai-insecure-api-key.";

fn protocols<'a>(headers: &'a [httparse::Header<'_>]) -> impl Iterator<Item = &'a str> {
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

/// Permit known SDK headers without reflecting arbitrary names from a preflight.
fn preflight(stream: &mut impl Write, method: &str) -> Result<()> {
    write!(
        stream,
        "HTTP/1.1 204 No Content\r\n{API_CORS}\
         Access-Control-Allow-Methods: {method}\r\n\
         Access-Control-Allow-Headers: Authorization, Content-Type, Accept, OpenAI-Beta, \
         OpenAI-Organization, OpenAI-Project, X-Client-Request-Id, X-Stainless-Lang, \
         X-Stainless-Package-Version, X-Stainless-OS, X-Stainless-Arch, X-Stainless-Runtime, \
         X-Stainless-Runtime-Version, X-Stainless-Retry-Count, X-Stainless-Timeout, \
         X-Stainless-Helper-Method, X-Stainless-Async\r\n\
         Access-Control-Allow-Private-Network: true\r\n\
         Access-Control-Max-Age: 600\r\nConnection: close\r\n\r\n"
    )?;
    stream.flush()?;
    Ok(())
}

#[derive(Debug, PartialEq)]
enum Refusal {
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
    fn details(&self) -> (&'static str, serde_json::Value) {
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
                "Use HTTPS or WSS to connect over the network.",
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

    fn send(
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
fn content_post(request: &httparse::Request<'_, '_>) -> bool {
    request.method == Some("POST")
        && request.path.is_none_or(|target| {
            let path = target.split('?').next().unwrap();
            let path = path.strip_prefix("/v1").unwrap_or(path);
            path == GENERATE || path.starts_with("/audio/")
        })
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

/// Handles one request. `socket` is the TCP connection underneath `stream`.
fn answer(
    mut stream: impl Stream + 'static,
    socket: &TcpStream,
    transport: Transport,
    desk: &Arc<Desk>,
) -> Result<()> {
    ensure!(trusted(transport.peer), "Not from here");
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut request = Vec::new();
    let mut headers;
    // A body can arrive in the same read as the head, so only the head counts.
    // A HEAD refusal has no body even if the request was too large to parse.
    let (parsed, head) = loop {
        let mut chunk = [0; 1024];
        let read = stream.read(&mut chunk)?;
        ensure!(read > 0 && Instant::now() < deadline, "Not an HTTP request");
        request.extend_from_slice(&chunk[..read]);
        headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
        let mut parsed = httparse::Request::new(&mut headers);
        match parsed.parse(&request) {
            Ok(httparse::Status::Complete(head)) if head <= MAX_HTTP_HEAD => break (parsed, head),
            Ok(httparse::Status::Partial) if request.len() < MAX_HTTP_HEAD => {}
            Ok(_) | Err(httparse::Error::TooManyHeaders) => {
                Refusal::LongHead.send(&mut stream, API_CORS, &parsed)?;
                let _ = finish_refused_upload(socket);
                return Ok(());
            }
            Err(error) => return Err(error.into()),
        }
    };
    let method = parsed.method.unwrap_or_default();
    let target = parsed.path.unwrap_or_default();
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let page = parsed
        .headers
        .iter()
        .any(|h| h.name.eq_ignore_ascii_case("Origin"));
    if path == GENERATE || path == "/v1" || path.starts_with("/v1/") {
        let cors = if page { API_CORS } else { "" };
        let is_post = method == "POST";
        let refuse = |reason: Refusal, stream| {
            reason.send(stream, cors, &parsed)?;
            if is_post {
                let _ = finish_refused_upload(socket);
            }
            Ok(())
        };
        if cfg!(windows) && !access::local_address(parsed.headers, &transport) {
            return refuse(Refusal::LocalOnly, &mut stream);
        }
        let Some((expected, route)) = desk.route(path) else {
            return refuse(Refusal::NotFound, &mut stream);
        };
        if method == "OPTIONS" {
            return preflight(&mut stream, expected);
        }
        if method != expected {
            return refuse(Refusal::Method(expected), &mut stream);
        }
        if !route.accepts_upgrade(&parsed) {
            return refuse(Refusal::Upgrade, &mut stream);
        }

        if let Err(reason) = access::authorize(
            parsed.headers,
            query,
            &transport,
            &desk.key,
            desk.require_key,
        ) {
            return refuse(reason, &mut stream);
        }
        if !desk.apis.offers(&route) {
            return refuse(Refusal::NotSelected, &mut stream);
        }
        if desk.closing() {
            return refuse(Refusal::ShuttingDown, &mut stream);
        }
        return requests::Request {
            desk,
            socket,
            parsed: &parsed,
            early: &request[head..],
            cors,
        }
        .handle(stream, path, query, route);
    }

    let known = desk.route(&format!("/v1{path}")).is_some();
    let content = content_post(&parsed);
    let cors = match page {
        true if known && content => API_CORS,
        true => ANY_SITE,
        false => "",
    };
    let reason = if known {
        Refusal::NoPrefix
    } else {
        Refusal::NotFound
    };
    reason.send(&mut stream, cors, &parsed)?;
    if content {
        let _ = finish_refused_upload(socket);
    }
    Ok(())
}

/// A client may finish sending before it reads the refusal. Send EOF immediately and
/// discard in-flight bytes without parsing them. Bound both idle and total drain time.
fn finish_refused_upload(socket: &TcpStream) -> io::Result<()> {
    discard_upload(socket, Duration::from_secs(30))
}

fn discard_upload(mut socket: &TcpStream, limit: Duration) -> io::Result<()> {
    socket.shutdown(Shutdown::Write)?;
    let until = Instant::now() + limit;
    let mut discard = [0; 16 * 1024];
    while let Some(left) = until.checked_duration_since(Instant::now()) {
        socket.set_read_timeout(Some(left.min(Duration::from_secs(2))))?;
        if socket.read(&mut discard)? == 0 {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
