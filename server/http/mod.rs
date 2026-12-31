//! One authenticated HTTP and WebSocket gateway for Desktop and the CLI.
//! Runtime resolves each request and owns the selected models and sessions.

use crate::{
    Apis,
    routes::{GENERATE, Route},
};
use anyhow::{Context, Result, ensure};
use boubou_runtime::Runtime;
use response::content_post;
pub(crate) use response::{Refusal, chunk, finish, record};
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use std::net::Ipv4Addr;
use std::{
    borrow::Cow,
    cell::RefCell,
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
use std::{fs, sync::mpsc};

mod access;
mod credentials;
pub use credentials::reserve_removal;
pub(crate) use credentials::{local_credentials, local_listener, manual_service};
pub(crate) mod form;
#[cfg(unix)]
mod names;
mod response;
mod upload;
pub(crate) mod websocket;
#[cfg(windows)]
mod windows;

/// Bound the initial request.
const MAX_HTTP_HEAD: usize = 8192;
/// Header fields in one request head.
const MAX_HEADERS: usize = 64;
/// Connections answered at once. Beyond this, a new connection is closed unread.
const MAX_REQUESTS: usize = 32;
/// Send a TLS close notification before a TCP half-close, including early upload refusals.
pub(crate) trait Stream: Read + Write + Send {
    fn finish(&mut self) -> io::Result<()> {
        self.flush()
    }
}
#[cfg(test)]
impl Stream for TcpStream {}
impl Stream for StreamOwned<ServerConnection, TcpStream> {
    fn finish(&mut self) -> io::Result<()> {
        self.conn.send_close_notify();
        self.flush()
    }
}
impl<T: Stream> Stream for &mut T {
    fn finish(&mut self) -> io::Result<()> {
        (**self).finish()
    }
}

/// An empty slice means no data yet. EOF ends the request.
fn receive<'a>(from: &mut impl Read, buffer: &'a mut [u8]) -> io::Result<Option<&'a [u8]>> {
    match from.read(buffer) {
        Ok(0) => Ok(None),
        Ok(read) => Ok(Some(&buffer[..read])),
        Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
            Ok(Some(&[]))
        }
        Err(error) => Err(error),
    }
}

/// Lets a web page from any site read an answer.
const ANY_SITE: &str = "Access-Control-Allow-Origin: *\r\n";
const API_CORS: &str = "Access-Control-Allow-Origin: *\r\n\
                        Access-Control-Expose-Headers: Allow, Boubou-Backend, Boubou-Voice, WWW-Authenticate, x-should-retry\r\n";
/// The largest incoming WebSocket message on /v1/realtime. Far above a 20 ms
/// frame or a playback report.
pub(crate) const MAX_MESSAGE: usize = 1 << 16;
pub(crate) const NDJSON: &str = "application/x-ndjson";
pub(crate) const WAITING: Duration = Duration::from_millis(20);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// How often the listener looks for a new connection, and so the most it delays one.
pub(crate) const ADMITTING: Duration = Duration::from_millis(5);
/// How long admitted requests have to finish their responses after cancellation.
const LEAVING: Duration = Duration::from_secs(1);
/// Allow the gateway to finish draining and send its last responses on desktop quit.
pub const SHUTDOWN_WAIT: Duration = Duration::from_secs(DRAIN.as_secs() + LEAVING.as_secs() + 1);
/// Time for active uploads and model jobs to finish before cancellation.
const DRAIN: Duration = Duration::from_millis(if cfg!(test) { 500 } else { 5000 });
/// Preparations can wait for a long time. Keep most connections for other requests.
const MAX_PREPARATIONS: usize = MAX_REQUESTS / 4;

struct Desk {
    // Keep removal out while any listener has this identity, including on custom ports.
    _service: std::fs::File,
    key: String,
    local: Arc<ServerConfig>,
    #[cfg(unix)]
    network: Option<(Ipv4Addr, Arc<ServerConfig>)>,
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
}

pub(crate) struct Request<'a, 'h> {
    desk: &'a Desk,
    socket: &'a TcpStream,
    parsed: &'a httparse::Request<'h, 'h>,
    early: &'a [u8],
    query: &'a str,
    cors: &'static str,
}

pub(crate) struct Working<'a>(&'a AtomicUsize);

impl Drop for Working<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Request<'_, '_> {
    pub(crate) fn runtime(&self) -> &Runtime {
        &self.desk.runtime
    }

    pub(crate) fn apis(&self) -> Apis {
        self.desk.apis
    }

    /// Someone at this computer must be able to approve a download asked for from it.
    pub(crate) fn prepares(&self) -> bool {
        #[cfg(unix)]
        let local = self.desk.network.is_none();
        #[cfg(windows)]
        let local = true;
        local && self.runtime().is_desktop() && self.runtime().activity.controls_available()
    }

    pub(crate) fn closing(&self) -> &AtomicBool {
        &self.desk.closing
    }

    pub(crate) fn cancelled(&self) -> &AtomicBool {
        &self.desk.cancelled
    }

    /// A LAN request can authenticate in the URL. Never forward that credential.
    pub(crate) fn options(&self) -> impl Iterator<Item = (Cow<'_, str>, Cow<'_, str>)> {
        form_urlencoded::parse(self.query.as_bytes()).filter(|(key, _)| key != "key")
    }

    // Register before checking admission so shutdown either waits for us or refuses us.
    pub(crate) fn begin(&self) -> Option<Working<'_>> {
        self.desk.working.fetch_add(1, Ordering::SeqCst);
        (!self.desk.closing()).then_some(Working(&self.desk.working))
    }

    /// Counts a preparation, or refuses one more than the limit.
    pub(crate) fn reserve(&self) -> Option<Working<'_>> {
        let before = self.desk.preparing.fetch_add(1, Ordering::SeqCst);
        let slot = Working(&self.desk.preparing);
        (before < MAX_PREPARATIONS).then_some(slot)
    }

    pub(crate) fn upload(
        &self,
        client: &mut impl Stream,
        route: Route,
    ) -> Result<(form::Content<'_>, Vec<u8>), Refusal> {
        upload::collect(
            route,
            self.parsed,
            client,
            self.socket,
            self.early,
            self.closing(),
        )
    }

    pub(crate) fn finish_refusal(&self, stream: &mut impl Stream) {
        if self.parsed.method == Some("POST") {
            let _ = finish_refused_upload(stream, self.socket);
        }
    }

    /// Reject before upload. Saturated setup slots must release connections promptly.
    pub(crate) fn reject(&self, stream: &mut impl Stream, reason: Refusal) -> Result<()> {
        let busy = reason == Refusal::Busy;
        self.refuse(stream, reason)?;
        if busy {
            let _ = stream.finish();
            let _ = discard_upload(self.socket, LEAVING);
        } else {
            self.finish_refusal(stream);
        }
        Ok(())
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

/// A service listens on loopback unless LAN access was explicitly requested.
pub struct Options {
    pub port: u16,
    pub offline: bool,
    pub apis: Option<Apis>,
    #[cfg(unix)]
    pub lan: bool,
    #[cfg(unix)]
    pub self_signed: bool,
}

impl Options {
    /// Only an unrestricted local listener can satisfy a plain `boubou serve`.
    pub(crate) fn default_serve(&self) -> bool {
        #[cfg(unix)]
        if self.lan {
            return false;
        }
        self.port == crate::DEFAULT_PORT
            && !self.offline
            && self.apis.is_none_or(|apis| apis == Apis::ALL)
    }

    pub(crate) fn loopback(port: u16) -> Self {
        Self {
            port,
            offline: false,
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
        let folder = cache.join("serve");
        let start = credentials::start(&folder)?;
        #[cfg(unix)]
        let service = {
            use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
            let dir = std::fs::File::options()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
                .open(&folder)?;
            dir.try_lock_shared()?;
            // If removal won the race while this start waited for the key,
            // an open descriptor can refer to a folder that no longer exists.
            let here = folder.join("lock").symlink_metadata()?;
            let held = start.metadata()?;
            ensure!(
                (here.dev(), here.ino()) == (held.dev(), held.ino()),
                "The service folder changed."
            );
            dir
        };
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
        let mut ready = format!("Ready. Serving local at https://127.0.0.1:{port}/v1");
        let key = credentials::load_key(cache)?;
        let local = credentials::identity(
            cache,
            Ipv4Addr::LOCALHOST,
            #[cfg(unix)]
            None,
        )?;
        if port == crate::DEFAULT_PORT {
            credentials::publish_connection(&folder, options.default_serve())?;
        }
        // The optional LAN names service may be slow. Other local ports can start now.
        #[cfg(windows)]
        start.unlock()?;
        #[cfg(unix)]
        drop(start);
        #[cfg(unix)]
        let names = match (network, names_service) {
            (Some(_), Some(service)) => Some(names::start(cache, service)?),
            _ => None,
        };
        #[cfg(unix)]
        let identity = network.map(|address| credentials::identity(cache, address, names.clone()).map(|tls| (address, tls)))
            .transpose()
            .map_err(|error| {
                if error.is::<credentials::Stalled>() {
                    return error;
                }
                error.context(
                    "Cannot prepare the LAN certificate. Check this address's service files and retry.",
                )
            })?;
        #[cfg(unix)]
        let _network_link = network.map(|address| {
            let own = cache
                .join("serve")
                .join(address.to_string())
                .join(credentials::certificate_name(address));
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
            ". Apps read the API key from {} and trust the certificate in {}.",
            folder.join("key").display(),
            folder.join(credentials::PEM).display()
        ));
        let desk = Arc::new(Desk {
            #[cfg(windows)]
            _service: start,
            #[cfg(unix)]
            _service: service,
            key,
            local,
            #[cfg(unix)]
            network: identity,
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
            #[cfg(test)]
            &credentials::certificate(&folder.join(credentials::PEM), Ipv4Addr::LOCALHOST)?,
        )
    }

    fn listen(
        listeners: Vec<TcpListener>,
        desk: Arc<Desk>,
        ready: String,
        accept: fn(TcpStream, &Arc<Desk>) -> Result<()>,
        #[cfg(all(test, unix))] network: Option<String>,
        #[cfg(test)] certificate: &[u8],
    ) -> Result<Self> {
        #[cfg(test)]
        let links = Links {
            here: format!(
                "https://127.0.0.1:{}/{}#{}",
                listeners[0].local_addr()?.port(),
                base64::Engine::encode(&base64::prelude::BASE64_URL_SAFE_NO_PAD, certificate),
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
    if port != 0 && !crate::host::vacant(port) {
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

/// Socket addresses are independent of request headers.
struct Transport {
    peer: IpAddr,
    local: SocketAddr,
}

fn accept(stream: TcpStream, desk: &Arc<Desk>) -> Result<()> {
    let peer = stream.peer_addr()?.ip();
    let local = stream.local_addr()?;
    accept_from(stream, peer, local, desk)
}

/// Only the TLS stream can reach the HTTP parser.
fn accept_from(stream: TcpStream, peer: IpAddr, local: SocketAddr, desk: &Arc<Desk>) -> Result<()> {
    ensure!(trusted(peer), "Not from here");
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
    let socket = stream.try_clone()?;
    let transport = Transport { peer, local };
    let identity = &desk.local;
    #[cfg(unix)]
    let identity = desk
        .network
        .as_ref()
        .filter(|(address, _)| local.ip() == *address)
        .map_or(identity, |(_, tls)| tls);
    let session = ServerConnection::new(identity.clone())?;
    let mut client = StreamOwned::new(session, stream);
    let result = answer(&mut client, &socket, transport, desk);
    if !client.conn.is_handshaking() {
        let _ = client.finish();
    }
    // Windows can reset an upload after a complete reply if the last socket
    // handle closes without FIN. A WebSocket may already have sent it.
    #[cfg(windows)]
    let _ = socket.shutdown(Shutdown::Write);
    result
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

/// Handles one request. `socket` is the TCP connection underneath `stream`.
fn answer(
    mut stream: &mut StreamOwned<ServerConnection, TcpStream>,
    socket: &TcpStream,
    transport: Transport,
    desk: &Desk,
) -> Result<()> {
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
                let _ = finish_refused_upload(&mut stream, socket);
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
    let request = Request {
        desk,
        socket,
        parsed: &parsed,
        early: &request[head..],
        query,
        cors: if page { API_CORS } else { "" },
    };
    if path == GENERATE || path == "/v1" || path.starts_with("/v1/") {
        if transport.local.ip().is_loopback() && !transport.peer.is_loopback()
            || cfg!(windows) && !access::local_address(parsed.headers, &transport)
        {
            return request.reject(&mut stream, Refusal::LocalOnly);
        }
        let Some((expected, route)) = request.route(path) else {
            return request.reject(&mut stream, Refusal::NotFound);
        };
        if method == "OPTIONS" {
            return preflight(&mut stream, expected);
        }
        if method != expected {
            return request.reject(&mut stream, Refusal::Method(expected));
        }
        if !route.accepts_upgrade(&parsed) {
            return request.reject(&mut stream, Refusal::Upgrade);
        }

        if let Err(reason) = access::authorize(parsed.headers, query, &transport, &desk.key) {
            return request.reject(&mut stream, reason);
        }
        if !desk.apis.offers(route) {
            return request.reject(&mut stream, Refusal::NotSelected);
        }
        if desk.closing() {
            return request.reject(&mut stream, Refusal::ShuttingDown);
        }
        return request.handle(stream, route);
    }

    let known = request.route(&format!("/v1{path}")).is_some();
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
        let _ = finish_refused_upload(&mut stream, socket);
    }
    Ok(())
}

/// A client may finish sending before it reads the refusal. Send EOF immediately and
/// discard in-flight bytes without parsing them. Bound both idle and total drain time.
fn finish_refused_upload(stream: &mut impl Stream, socket: &TcpStream) -> io::Result<()> {
    stream.finish()?;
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
