//! The public HTTP and WebSocket gateway. Apps and robots that speak the OpenAI Realtime API, or
//! send text to read aloud and files to transcribe as they would to OpenAI, connect to one door.
//! This computer connects over loopback. Other devices on the local network use HTTPS, by a name
//! browsers trust, from [`names`], or by address with a certificate Boubou issues to itself.
//! Unless the owner requires a key, the API also admits local apps.
//!
//! [`Service::Local`] selects a model for each request and is all that Apple silicon serves. On
//! other computers a fixed service can instead carry everyone to the one model server it started.
//! It gives one visitor at a time the model, serves the phone page, and admits Realtime robots
//! that the person approves through the caller.

use self::access::Access;
use crate::library::registry::Registered;
use crate::{
    MAX_HEADERS, MAX_HTTP_HEAD, MAX_INPUT_CHARS, MAX_REQUESTS, MODEL, Stream, receive, same,
};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use boubou_runtime::workers::unix::{Endpoint, Server};
use rustls::{
    ServerConfig, ServerConnection, StreamOwned,
    pki_types::PrivatePkcs8KeyDer,
    server::{ClientHello, ResolvesServerCert},
    sign::CertifiedKey,
};
use std::{
    cell::RefCell,
    collections::HashSet,
    fs::{self, File},
    io::{self, ErrorKind, Read, Write},
    net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime},
};
use tungstenite::http::{HeaderName, uri::Authority};

#[cfg(any(test, not(all(target_os = "macos", target_arch = "aarch64"))))]
use std::sync::mpsc;
#[cfg(test)]
use std::sync::mpsc::Receiver;

mod access;
#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
mod approval;
#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
mod fixed;
mod form;
mod names;
mod requests;
mod response;
mod upload;
#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
mod websocket;

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
use self::{
    approval::{Approval, Approvals},
    fixed::*,
    websocket::*,
};
#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
pub use self::{
    approval::{Decision, Key, MANAGE, Protocol, Robot},
    fixed::Ask,
};
#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
pub(crate) use fixed::{Fixed, Profile};
use response::*;

/// Lets a web page from any site read an answer.
const ANY_SITE: &str = "Access-Control-Allow-Origin: *\r\n";
const API_CORS: &str = "Access-Control-Allow-Origin: *\r\n\
                        Access-Control-Expose-Headers: Allow, Retry-After, Boubou-Backend, Boubou-Voice, WWW-Authenticate\r\n";
/// The largest incoming WebSocket message on /v1/realtime. Far above a 20 ms
/// frame or a playback report.
const MAX_MESSAGE: usize = 1 << 16;
const DAY: Duration = Duration::from_secs(24 * 60 * 60);
/// Apple's browsers reject server certificates valid for more than 398 days. The first of
/// these days is yesterday, for devices whose clocks run behind.
const CERTIFICATE_DAYS: u32 = 397;
/// How often to recheck a connection waiting for approval or for its turn to read aloud.
const WAITING: Duration = Duration::from_millis(20);
/// Every holder of a cache lock writes a few small files and lets go, so a longer
/// hold means another process has stalled with it.
const HOLDING: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 10 });
/// How often the listener looks for a new connection, and so the most it delays one.
const ADMITTING: Duration = Duration::from_millis(5);
/// How long stopping gives admitted requests to answer before the runner stops and Boubou
/// exits. Each notices the stop within `WAITING`.
const LEAVING: Duration = Duration::from_secs(1);
/// Allow the gateway to finish draining and send its last responses on desktop quit.
pub const SHUTDOWN_WAIT: Duration = Duration::from_secs(DRAIN.as_secs() + LEAVING.as_secs() + 1);
/// How long stopping lets audio POSTs and leased workers finish before cancelling them. With
/// `LEAVING` and the runner's own 10 seconds, Boubou stops within launchd's 20.
const DRAIN: Duration = Duration::from_millis(if cfg!(test) { 500 } else { 5000 });
/// How long the runner has to say whether it is idle. It waits up to ten seconds before it says no.
const CONFIRMING: Duration = Duration::from_millis(if cfg!(test) { 4000 } else { 15_000 });
// The runner enforces these. Discovery publishes them, and a test keeps them equal.
const MAX_FILE_BYTES: u64 = 25 * 1024 * 1024;
const MAX_SECONDS: u64 = 600;

/// What answering a request takes.
struct Desk {
    key: String,
    require_key: bool,
    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    queue: Queue,
    /// Proves the network address to browsers.
    identity: Option<Arc<ServerConfig>>,
    /// A request uses the service it found when it arrived, so one that waits while the runner
    /// is replaced fails instead of moving to the new one.
    service: Mutex<Arc<Service>>,
    /// An unattended service offers the API only. The phone page needs someone to approve robots.
    headless: bool,
    /// Set once Boubou is stopping: nothing new reaches the model.
    closing: Arc<AtomicBool>,
    /// Connections being answered, each counted by its [`Connection`].
    connections: AtomicUsize,
    /// Local workers have independent leases and never take the shared seat.
    working: AtomicUsize,
    /// Set once stopping has waited long enough for running requests.
    cancelled: AtomicBool,
    /// Styles for what the gateway reports on stderr.
    ink: Ink,
}

impl Desk {
    fn closing(&self) -> bool {
        self.closing.load(Ordering::SeqCst)
    }

    fn service(&self) -> Arc<Service> {
        Arc::clone(&self.service.lock().unwrap())
    }

    /// Whether an admitted request still uses a model.
    fn occupied(&self) -> bool {
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        if self.posting() {
            return true;
        }
        self.working.load(Ordering::SeqCst) != 0
    }
}

/// The runners behind the public API and the operations each offers.
pub(crate) enum Service {
    Local(Arc<boubou_runtime::Runtime>, Option<Beside>),
    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    Modular(Fixed),
    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    Transcription(Fixed),
}

impl Service {
    fn id(&self) -> &'static str {
        match self {
            Self::Local(..) => "local",
            #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
            Self::Modular(a) | Self::Transcription(a) => a.profile.id,
        }
    }
}

/// The file operations selected with `--apis`.
#[derive(Clone, Copy)]
pub struct Beside {
    pub speech: bool,
    pub transcription: bool,
}

impl Beside {
    pub const ALL: Self = Self {
        speech: true,
        transcription: true,
    };

    fn offers(self, route: &Route) -> bool {
        match route {
            Route::Voices | Route::Speech => self.speech,
            Route::Transcriptions => self.transcription,
            _ => true,
        }
    }
}

/// A private HTTP worker. Its reservation guards against address reuse.
struct Api(Endpoint);

impl Api {
    fn new(server: &Server) -> Result<Self> {
        Ok(Self(server.endpoint()?))
    }

    // Hold the port through connect so a late worker cannot send the key to a new
    // listener. Holding it longer would keep unaccepted connections alive on exit.
    fn connect(&self) -> io::Result<TcpStream> {
        let _port = self
            .0
            .reservation
            .upgrade()
            .ok_or_else(|| io::Error::other("The voice runner stopped"))?;
        TcpStream::connect_timeout(&self.0.address, Duration::from_secs(2))
    }

    fn idle(&self, closing: &AtomicBool, until: Instant) -> io::Result<bool> {
        let mut runner = self.connect()?;
        runner.set_read_timeout(Some(WAITING))?;
        runner.set_write_timeout(Some(Duration::from_secs(1)))?;
        let mut request =
            b"GET /private/idle HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n".to_vec();
        self.authorize(&mut request);
        request.extend_from_slice(b"\r\n");
        runner.write_all(&request)?;
        let (mut status, mut buffer) = (Vec::new(), [0; 64]);
        while status.len() < b"HTTP/1.1 204".len() {
            if closing.load(Ordering::SeqCst) {
                return Ok(false);
            }
            if Instant::now() >= until {
                return Err(ErrorKind::TimedOut.into());
            }
            let bytes = receive(&mut runner, &mut buffer)?.ok_or(ErrorKind::UnexpectedEof)?;
            status.extend_from_slice(bytes);
        }
        Ok(&status[9..12] == b"204")
    }

    fn authorize(&self, request: &mut Vec<u8>) {
        write!(request, "Boubou-Runner-Key: {}\r\n", self.0.key).unwrap();
    }
}

/// Read through TLS so a close_notify counts even if the TCP socket stays open.
/// Keep any early frames for the conversation, bounding the buffer while it waits to start.
fn connected(stream: &mut impl Read, frames: &mut Vec<u8>) -> bool {
    let mut buffer = [0; 1024];
    loop {
        match stream.read(&mut buffer) {
            Ok(0) => return false,
            Ok(n) if frames.len() + n <= MAX_MESSAGE => frames.extend_from_slice(&buffer[..n]),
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

/// Where the gateway listens and whom it admits. The CLI parses these from `boubou serve`.
pub struct Options {
    pub port: u16,
    /// Accept connections from this computer only.
    pub local: bool,
    /// Require the key on every public API request, even from local apps and approved robots.
    pub require_key: bool,
    /// Offer the network address with Boubou's own certificate only, and ask the names service
    /// for none.
    pub self_signed: bool,
    /// An unattended service: no prompts, phone page or key-bearing links.
    pub headless: bool,
    /// With `headless`, also listen on this computer's private network address.
    pub lan: bool,
    /// Without an explicit filter the local service offers all its operations.
    pub files: Option<Beside>,
    /// Styles for what the gateway reports on stderr.
    pub ink: Ink,
}

impl Options {
    /// The network address to serve besides loopback, if any. A service has one only when asked.
    fn network(&self, headless: bool) -> Result<Option<Ipv4Addr>> {
        if !headless {
            return Ok(network_address().filter(|_| !self.local));
        }
        let found = network_address().filter(|_| self.lan);
        ensure!(
            found.is_some() || !self.lan,
            "--lan found no private IPv4 address on Wi-Fi or Ethernet. Connect this computer \
             to one first."
        );
        Ok(found)
    }

    /// Reports early what [`Door::open`] would refuse once the models are loaded: a missing
    /// network address, a taken port or a bad key file. It keeps nothing: clients of a port held
    /// while the models load would wait without an answer. It also makes no key.
    pub fn check(&self, cache: &Path, headless: bool) -> Result<()> {
        let _api = listen(self.port, self.network(headless)?)?;
        // A folder that this user cannot enter hides whether it has a key. `key` reports that.
        if !matches!(cache.join("serve/key").try_exists(), Ok(false)) {
            key(cache, headless)?;
        }
        Ok(())
    }
}

/// Where to connect. The page's addresses end in the key as a fragment, which browsers never
/// put in a request.
struct Links {
    #[cfg(any(test, not(all(target_os = "macos", target_arch = "aarch64"))))]
    here: String,
    #[cfg(any(test, not(all(target_os = "macos", target_arch = "aarch64"))))]
    network: Option<String>,
    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    guide: Guide,
    /// The address itself if a router blocks a name that points to the local network.
    fallback: Option<String>,
    api_here: String,
    api_elsewhere: String,
}

impl Links {
    /// What a service prints once it is ready: where to connect and where the key is, never
    /// the key itself.
    fn ready(&self, profile: &str, network: Option<Ipv4Addr>, cache: &Path) -> String {
        let serve = cache.join("serve");
        let mut note = format!("Ready. Serving {profile} at {}", self.api_here);
        if let Some(address) = network {
            note.push_str(&format!(" and {}", self.api_elsewhere));
            // Where a router does not let a name point at a local address, apps use the address
            // itself, and trust Boubou's own certificate for it.
            if let Some(fallback) = &self.fallback {
                let base = fallback
                    .split_once("/#")
                    .map_or(fallback.as_str(), |(at, _)| at);
                note.push_str(&format!(" or {base}/v1"));
            }
            let own = serve.join(address.to_string()).join("certificate.der");
            let which = if self.fallback.is_some() {
                "for the address "
            } else {
                ""
            };
            note.push_str(&format!(
                ", with the certificate {which}in {}",
                own.display()
            ));
        }
        let stored = serve.join("key");
        note + &format!(". Apps read the API key from {}.", stored.display())
    }
}

/// The section title of the link on this computer.
pub const HERE: &str = if cfg!(target_os = "macos") {
    "On this Mac"
} else {
    "On this computer"
};

/// Styles for what the gateway reports. All empty by default, so the same lines read well in a
/// log. A terminal caller fills them in.
#[derive(Clone, Default)]
pub struct Ink {
    pub bold: &'static str,
    pub dim: &'static str,
    pub reset: &'static str,
    pub accent: String,
}

impl Ink {
    /// One event in the checklist's shape: a mark, then what happened.
    pub fn event(&self, mark: char, text: &str) -> String {
        let Self { accent, reset, .. } = self;
        format!("  {accent}{mark}{reset}  {text}")
    }
}

/// Listens for visitors until it is dropped.
pub struct Door {
    /// Where to connect, and what a service says once it is ready.
    links: Links,
    ready: String,
    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    console: Console,
    headless: bool,
    /// Tells the desk, and the threads that admit connections, that Boubou is stopping.
    closing: Arc<AtomicBool>,
    admitting: RefCell<Option<thread::JoinHandle<()>>>,
    /// Every admitted request holds the desk, so stopping can wait for them. Also lets tests see
    /// the line without holding a request's place.
    desk: Weak<Desk>,
}

impl Drop for Door {
    fn drop(&mut self) {
        self.stop_admission();
        if let Some(desk) = self.desk.upgrade() {
            let until = Instant::now() + DRAIN;
            #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
            if desk.posting() {
                // Someone may be waiting at the terminal: say why it has not returned yet.
                eprintln!(
                    "Finishing an audio request for up to {} seconds before stopping.\r",
                    DRAIN.as_secs()
                );
            }
            while desk.occupied() && Instant::now() < until {
                thread::sleep(ADMITTING);
            }
            desk.cancelled.store(true, Ordering::SeqCst);
        }
        // Give admitted requests the moment they need to say so, before the runner stops and
        // the process exits. A request already at the runner may take all of it.
        let until = Instant::now() + LEAVING;
        while self.desk.strong_count() > 0 && Instant::now() < until {
            thread::sleep(ADMITTING);
        }
    }
}

impl Door {
    /// Starts serving. `cache` keeps the certificate between starts. The caller tells the person
    /// where to connect, with [`Self::ready`] or a terminal's guide.
    pub(crate) fn open(options: &Options, cache: &Path, service: Service) -> Result<Self> {
        // A service listens on loopback only unless asked, so it needs no certificate or names
        // lookup.
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        let headless = true;
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        let headless = options.headless || !matches!(service, Service::Modular(_));
        let network = options.network(headless)?;
        let profile = service.id();
        let mut door = Self::bind(
            options.port,
            cache,
            network,
            service,
            (!options.self_signed).then_some(names::SERVICE),
            options.require_key,
            headless,
            options.ink.clone(),
        )?;
        door.ready = door.links.ready(profile, network, cache);
        // The conversation that proved the runner ready can still be ending.
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        if let Some(desk) = door.desk.upgrade() {
            drop(desk.seat(true));
            desk.handoff();
        }
        Ok(door)
    }

    /// An unattended service: no one answers questions or opens the phone page.
    pub fn headless(&self) -> bool {
        self.headless
    }

    /// What a service prints once it is ready: where to connect and where the key is, never the
    /// key itself.
    pub fn ready(&self) -> &str {
        &self.ready
    }

    /// A service that only this computer can reach, and its link.
    #[cfg(test)]
    pub(crate) fn here(cache: &Path, service: Service, headless: bool) -> (Self, String) {
        let door = Self::bind(
            0,
            cache,
            None,
            service,
            None,
            true,
            headless,
            Ink::default(),
        )
        .unwrap();
        let here = door.links.here.clone();
        (door, here)
    }

    /// Listens on `network` as well as loopback when this computer has such an address, by a
    /// name certified by the names service when it is given and answers.
    #[allow(clippy::too_many_arguments)]
    fn bind(
        port: u16,
        cache: &Path,
        network: Option<Ipv4Addr>,
        service: Service,
        names_service: Option<&str>,
        require_key: bool,
        headless: bool,
        ink: Ink,
    ) -> Result<Self> {
        let names = match (network, names_service) {
            (Some(_), Some(service)) => Some(names::start(cache, service)?),
            _ => None,
        };
        let identity = network
            .map(|address| identity(cache, address, names.clone()))
            .transpose()
            .map_err(|error| {
                if error.is::<Stalled>() {
                    return error;
                }
                error.context(
                    "Cannot prepare the HTTPS certificate. Delete the cache's serve folder and retry.",
                )
            })?;
        let listener = listen(port, network)?;
        let port = listener.local_addr()?.port();
        let key = key(cache, headless)?;
        let named = network.zip(names.filter(|names| names.certificate().is_some()));
        let named = named.map(|(address, names)| names.name(address));
        let by_address = network.map(|address| format!("https://{address}:{port}/#{key}"));
        let api_here = format!("http://127.0.0.1:{port}/v1");
        let api_elsewhere = match (&named, network) {
            (Some(name), _) => format!("https://{name}:{port}/v1"),
            (None, Some(address)) => format!("https://{address}:{port}/v1"),
            (None, None) => api_here.clone(),
        };
        let links = Links {
            #[cfg(any(test, not(all(target_os = "macos", target_arch = "aarch64"))))]
            here: format!("http://127.0.0.1:{port}/#{key}"),
            #[cfg(any(test, not(all(target_os = "macos", target_arch = "aarch64"))))]
            network: match &named {
                Some(name) => Some(format!("https://{name}:{port}/#{key}")),
                None => by_address.clone(),
            },
            #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
            guide: service.guide(&key, require_key, network, port, headless),
            fallback: named.as_ref().and(by_address),
            api_here,
            api_elsewhere,
        };
        Self::listen(
            listener,
            cache,
            key,
            require_key,
            identity,
            service,
            accept,
            headless,
            links,
            ink,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn listen(
        listener: TcpListener,
        _cache: &Path,
        key: String,
        require_key: bool,
        identity: Option<Arc<ServerConfig>>,
        service: Service,
        accept: fn(TcpStream, &Arc<Desk>) -> Result<()>,
        headless: bool,
        links: Links,
        ink: Ink,
    ) -> Result<Self> {
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        let console = Console::new(
            _cache,
            ink.clone(),
            identity.is_some()
                && service.api().is_some_and(|api| api.voices.is_some())
                && !require_key
                && !headless,
        );
        let desk = Arc::new(Desk {
            key,
            require_key,
            #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
            queue: console.queue(),
            identity,
            service: Mutex::new(Arc::new(service)),
            headless,
            closing: Arc::default(),
            connections: AtomicUsize::new(0),
            working: AtomicUsize::new(0),
            cancelled: AtomicBool::new(false),
            ink: ink.clone(),
        });
        let closing = desk.closing.clone();
        let weak = Arc::downgrade(&desk);
        let admitting = admit("boubou-serve", listener, desk, move |stream, desk| {
            // Dropping the stream closes a connection over the limit.
            let Some(connection) = Connection::count(desk) else {
                return;
            };
            // Browsers open connections they leave idle; each waits on its own thread.
            thread::spawn(move || {
                // A failed request costs only its own connection.
                let _ = accept(stream, &connection.0);
            });
        })?;
        Ok(Self {
            links,
            ready: String::new(),
            #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
            console,
            headless,
            closing,
            admitting: RefCell::new(Some(admitting)),
            desk: weak,
        })
    }

    /// Admits no one new and releases the port. Requests already admitted, and robots still
    /// waiting for an answer, are told that Boubou is stopping.
    pub fn stop_admission(&self) {
        self.closing.store(true, Ordering::SeqCst);
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        self.console.asks.dismiss();
        if let Some(admitting) = self.admitting.take() {
            let _ = admitting.join();
        }
    }

    /// Serves unattended until `stopped` is set, calling `idle` meanwhile. A terminal caller
    /// answers questions about robots instead.
    pub fn wait(&self, stopped: &AtomicBool, mut idle: impl FnMut() -> Result<()>) -> Result<()> {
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
    listener: TcpListener,
    desk: Arc<Desk>,
    answer: impl Fn(TcpStream, &Arc<Desk>) + Send + 'static,
) -> Result<thread::JoinHandle<()>> {
    // Waiting without blocking lets the thread see Boubou stop.
    listener.set_nonblocking(true)?;
    let admitting = thread::Builder::new().name(name.into()).spawn(move || {
        while !desk.closing() {
            let Ok((stream, _)) = listener.accept() else {
                // Also out of file descriptors: try again shortly.
                thread::sleep(ADMITTING);
                continue;
            };
            // macOS gives an accepted socket the listener's nonblocking mode.
            if stream.set_nonblocking(false).is_ok() {
                answer(stream, &desk);
            }
        }
    })?;
    Ok(admitting)
}

fn lock_file(folder: &Path) -> Result<File> {
    fs::create_dir_all(folder)?;
    // A revoke must neither truncate a different cache file nor wait on a pipe.
    let lock = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(folder.join("lock"))?;
    ensure!(lock.metadata()?.is_file(), "Expected a regular lock file");
    Ok(lock)
}

/// Another process kept a cache folder locked past [`HOLDING`]. Its message is the whole
/// repair step, so callers pass it on without adding one of their own.
#[derive(Debug)]
struct Stalled(PathBuf);

impl std::fmt::Display for Stalled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Stop the other Boubou that uses {}, then retry. It has kept that folder locked for {} seconds.",
            self.0.display(),
            HOLDING.as_secs()
        )
    }
}

impl std::error::Error for Stalled {}

/// Makes `folder` and holds it until the returned file is dropped, so that two starts at once
/// do not both write a secret there. A start gives up after [`HOLDING`].
fn hold(folder: &Path) -> Result<File> {
    let lock = lock_file(folder)?;
    let until = Instant::now() + HOLDING;
    while let Err(error) = fs2::FileExt::try_lock_exclusive(&lock) {
        if error.kind() != ErrorKind::WouldBlock {
            return Err(error.into());
        }
        if Instant::now() >= until {
            return Err(Stalled(folder.to_owned()).into());
        }
        std::thread::sleep(WAITING);
    }
    Ok(lock)
}

/// Like [`hold`], but waits as long as it takes, for work in the background that must not
/// lose what it is about to save.
fn hold_until_free(folder: &Path) -> Result<File> {
    let lock = lock_file(folder)?;
    fs2::FileExt::lock_exclusive(&lock)?;
    Ok(lock)
}

/// Listens on loopback, and on every other address too when there is a `network` to serve.
fn listen(port: u16, network: Option<Ipv4Addr>) -> Result<TcpListener> {
    let listen = |address: Ipv4Addr| {
        (if address.is_loopback() && port != 0 && !crate::local::vacant(port) {
            Err(io::Error::from(ErrorKind::AddrInUse))
        } else {
            TcpListener::bind((address, port))
        })
        .with_context(|| format!("Cannot listen on port {port}. Choose another with --port."))
    };
    let mut listener = listen(Ipv4Addr::LOCALHOST)?;
    if network.is_some_and(|address| !address.is_loopback()) {
        // Loopback came first because macOS lets every-address listeners share a port that
        // another program holds on loopback, and the local link would then reach that program.
        drop(listener);
        listener = listen(Ipv4Addr::UNSPECIFIED)?;
    }
    Ok(listener)
}

/// An empty file that only its owner can read, also when it replaces one that others could.
fn private(path: &Path) -> io::Result<File> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true).mode(0o600);
    let file = options.open(path)?;
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

/// The key that lets a visitor talk. It is made once and kept, so a bookmarked link or a
/// robot's settings keep working across starts. Deleting its file replaces it.
fn key(cache: &Path, owner_only: bool) -> Result<String> {
    let folder = cache.join("serve");
    let _held = hold(&folder).map_err(|error| {
        // Such as a folder that one start with sudo made. Its key is fine, so keep it.
        let denied = error
            .downcast_ref::<io::Error>()
            .is_some_and(|error| error.kind() == ErrorKind::PermissionDenied);
        if denied {
            error.context(format!(
                "Boubou cannot use the folder {}. Make sure the user running Boubou owns that \
                 folder and everything in it, then retry.",
                folder.display()
            ))
        } else {
            error
        }
    })?;
    let stored = folder.join("key");
    let damaged = || {
        format!(
            "The key in {} is damaged. Delete that file and retry.",
            stored.display()
        )
    };
    let unreadable = |error: io::Error| {
        // The key itself is fine, and apps may have saved it.
        let step = if error.kind() == ErrorKind::PermissionDenied {
            format!(
                "Boubou cannot read the key in {}. Make sure the user running Boubou owns that \
                 file and has read access to it, then retry.",
                stored.display()
            )
        } else {
            damaged()
        };
        anyhow::Error::new(error).context(step)
    };
    if !stored.exists() {
        let mut fresh = [0; 16];
        File::open("/dev/urandom")?.read_exact(&mut fresh)?;
        private(&stored)?.write_all(crate::assets::hex(&fresh).as_bytes())?;
    }
    // A service points apps at this file instead of printing the key, so it must stay private.
    if owner_only {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&stored)
            .map_err(unreadable)?
            .permissions()
            .mode();
        ensure!(
            mode & 0o077 == 0,
            "Other users can read the key in {0}. Run `chmod 600 {0}` and retry.",
            stored.display()
        );
    }
    // Something that is no file or not text is as damaged as the wrong length.
    let key = fs::read(&stored).map_err(unreadable)?;
    let key = String::from_utf8_lossy(&key).trim().to_owned();
    if key.len() != 32 || !key.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!(damaged());
    }
    Ok(key)
}

/// This computer's address on a local network such as Wi-Fi or Ethernet, if it has one.
fn network_address() -> Option<Ipv4Addr> {
    let mut list = std::ptr::null_mut();
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        return None;
    }
    let mut found = None;
    let mut next = list;
    while let Some(interface) = unsafe { next.as_ref() } {
        next = interface.ifa_next;
        // Wi-Fi and Ethernet broadcast; VPN tunnels are point-to-point.
        let wanted = libc::IFF_UP | libc::IFF_RUNNING | libc::IFF_BROADCAST;
        let flags = interface.ifa_flags as libc::c_int;
        let address = interface.ifa_addr;
        if flags & (wanted | libc::IFF_LOOPBACK | libc::IFF_POINTOPOINT) != wanted
            || address.is_null()
            || libc::c_int::from(unsafe { (*address).sa_family }) != libc::AF_INET
        {
            continue;
        }
        let address = unsafe { address.cast::<libc::sockaddr_in>().read_unaligned() };
        let address = Ipv4Addr::from(u32::from_be(address.sin_addr.s_addr));
        if address.is_private() {
            found.get_or_insert(address);
        }
    }
    unsafe { libc::freeifaddrs(list) };
    found
}

/// Chooses the certificate a browser is shown: the one for this computer's names when it
/// asked for one of them, and Boubou's own for its address otherwise.
#[derive(Debug)]
struct Certificates {
    own: Arc<CertifiedKey>,
    names: Option<Arc<names::Names>>,
}

impl ResolvesServerCert for Certificates {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let asked = hello.server_name().zip(self.names.as_ref());
        let named = asked.and_then(|(name, names)| names.certificate_for(name));
        Some(named.unwrap_or_else(|| self.own.clone()))
    }
}

/// HTTPS for this computer's names, through `names`, and for `address`, with a certificate and
/// key Boubou makes for it. Those are made once and kept, so a browser that was told to trust
/// the certificate keeps trusting it.
fn identity(
    cache: &Path,
    address: Ipv4Addr,
    names: Option<Arc<names::Names>>,
) -> Result<Arc<ServerConfig>> {
    let folder = cache.join("serve").join(address.to_string());
    let (certificate, key) = (folder.join("certificate.der"), folder.join("key.der"));
    // Until the pair is read: two starts at once must not mix one's key with the other's
    // certificate.
    let _held = hold(&folder)?;
    let current = key.is_file()
        && fs::metadata(&certificate)
            .and_then(|file| file.modified())
            .is_ok_and(|made| made.elapsed().unwrap_or(Duration::MAX) < DAY * 365);
    if !current {
        let pair = rcgen::KeyPair::generate()?;
        let mut request = rcgen::CertificateParams::new([address.to_string()])?;
        request.distinguished_name = rcgen::DistinguishedName::new();
        request
            .distinguished_name
            .push(rcgen::DnType::CommonName, "Boubou");
        request.not_before = (SystemTime::now() - DAY).into();
        request.not_after = (SystemTime::now() + DAY * (CERTIFICATE_DAYS - 1)).into();
        request.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
        let made = request.self_signed(&pair)?;
        private(&key)?.write_all(&pair.serialize_der())?;
        // Written last: its presence marks a complete pair.
        fs::write(&certificate, made.der())?;
    }
    let key = PrivatePkcs8KeyDer::from(fs::read(key)?);
    let builder = ServerConfig::builder();
    // Checks that the stored key belongs to the stored certificate.
    let own = CertifiedKey::from_der(
        vec![fs::read(certificate)?.into()],
        key.into(),
        builder.crypto_provider(),
    )?;
    let certificates = Certificates {
        own: Arc::new(own),
        names,
    };
    let config = builder
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(certificates));
    Ok(Arc::new(config))
}

/// Whether a connection may use the page: any from this computer, and encrypted ones from the
/// network. Plain HTTP would carry a browser's key and voice across the network in the clear.
/// `None` for peers that get no answer at all: only private addresses are on the local network.
fn trusted(peer: IpAddr, encrypted: bool) -> Option<bool> {
    let private = matches!(peer, IpAddr::V4(peer) if peer.is_private());
    (peer.is_loopback() || private).then_some(peer.is_loopback() || encrypted)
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
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut first = [0];
    ensure!(stream.peek(&mut first)? == 1, "The connection closed");
    // A TLS connection opens with a handshake record, type 22.
    let identity = desk.identity.clone().filter(|_| first[0] == 22);
    let transport = Transport {
        peer,
        local,
        encrypted: identity.is_some(),
    };
    let socket = stream.try_clone()?;
    match identity {
        Some(identity) => {
            let session = ServerConnection::new(identity)?;
            answer(StreamOwned::new(session, stream), &socket, transport, desk)
        }
        None => answer(stream, &socket, transport, desk),
    }
}

/// The public routes are the same even on a model without its own API.
enum Route {
    Capabilities,
    Models,
    Voices,
    Speech,
    Transcriptions,
    Realtime,
}

impl Route {
    fn at(path: &str) -> Option<(&'static str, Self)> {
        match path {
            "/v1/capabilities" => Some(("GET", Self::Capabilities)),
            "/v1/models" => Some(("GET", Self::Models)),
            "/v1/audio/voices" => Some(("GET", Self::Voices)),
            "/v1/audio/speech" => Some(("POST", Self::Speech)),
            "/v1/audio/transcriptions" => Some(("POST", Self::Transcriptions)),
            "/v1/realtime" => Some(("GET", Self::Realtime)),
            _ => None,
        }
    }

    /// Only Realtime takes an upgrade. Check the handshake before asking about a device
    /// or preparing a model, whoever then sends the handshake response.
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
         Access-Control-Allow-Headers: Authorization, Boubou-Voice-Key, Content-Type, Accept, OpenAI-Beta, \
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

// `openapi.json` documents every code. A fixed service alone queues, asks about a robot or offers
// transcription only.
#[cfg_attr(all(target_os = "macos", target_arch = "aarch64"), allow(dead_code))]
#[derive(Debug, PartialEq)]
enum Refusal {
    NotFound,
    /// A known API path without its `/v1` prefix.
    NoPrefix,
    Method(&'static str),
    Upgrade,
    Framing,
    /// The request head is over [`MAX_HTTP_HEAD`] bytes or [`MAX_HEADERS`] fields.
    LongHead,
    TlsRequired,
    DeviceDenied,
    VoiceAccessDenied,
    KeyInUrl,
    InvalidKey,
    AmbiguousCredentials,
    TranscriptionOnly,
    NotSelected,
    Busy,
    VoiceUnavailable,
    QueueFull,
    QueueTimeout,
    BodyTooLarge,
    UploadTimeout,
    RunnerUnavailable,
    RunnerTimeout,
    ShuttingDown,
}

impl Refusal {
    fn send(self, stream: &mut impl Write, cors: &str, head_only: bool) -> Result<()> {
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
            Self::DeviceDenied => (
                "403 Forbidden",
                "device_denied",
                "Ask the person running Boubou for approval or use WSS with the API key.",
            ),
            Self::VoiceAccessDenied => (
                "403 Forbidden",
                "voice_access_denied",
                "Ask the person running Boubou to restart serve with a built-in voice.",
            ),
            Self::KeyInUrl => (
                "400 Bad Request",
                "key_in_url",
                "Remove the key from the URL. Use a Bearer header or a Realtime browser offer.",
            ),
            Self::InvalidKey => (
                "401 Unauthorized",
                "invalid_api_key",
                "Use the API key from boubou serve. It prints the key or, as a service, the path of its key file.",
            ),
            Self::AmbiguousCredentials => (
                "400 Bad Request",
                "ambiguous_credentials",
                "Send the API key only once.",
            ),
            Self::TranscriptionOnly => (
                "400 Bad Request",
                "unsupported_profile",
                "This service only supports file transcription. Restart boubou serve without --apis transcription to use speech or Realtime.",
            ),
            Self::NotSelected => (
                "400 Bad Request",
                "unsupported_profile",
                "This service was started without this operation. Restart boubou serve with it in --apis, or without --apis.",
            ),
            Self::Busy => (
                "409 Conflict",
                "busy",
                "Wait for the current request or conversation to finish.",
            ),
            Self::VoiceUnavailable => (
                "409 Conflict",
                "voice_unavailable",
                "This voice is no longer available. Choose another from /v1/audio/voices.",
            ),
            Self::BodyTooLarge => (
                "413 Content Too Large",
                "body_too_large",
                "Send at most 64 KiB to /audio/speech and 26 MiB to /audio/transcriptions.",
            ),
            Self::QueueFull => (
                "429 Too Many Requests",
                "queue_full",
                "Too many requests are waiting. Retry after the time in Retry-After.",
            ),
            Self::QueueTimeout => (
                "503 Service Unavailable",
                "queue_timeout",
                "The request waited too long for its turn. Try again later.",
            ),
            Self::UploadTimeout => (
                "408 Request Timeout",
                "upload_timeout",
                "The upload stopped for 30 seconds before it was complete. Send it again.",
            ),
            Self::RunnerUnavailable => (
                "503 Service Unavailable",
                "runner_unavailable",
                "The voice runner is not answering. Try again later, or ask the owner to restart boubou serve.",
            ),
            Self::RunnerTimeout => (
                "504 Gateway Timeout",
                "runner_timeout",
                "The recording took over 300 seconds to transcribe, so there is no result. Try a shorter recording, or ask the owner to check the recognition model.",
            ),
            Self::ShuttingDown => (
                "503 Service Unavailable",
                "shutting_down",
                "boubou serve is stopping. After it restarts, do not repeat an audio POST automatically: it may already have been processed.",
            ),
        };
        let kind = match self {
            Self::TlsRequired | Self::DeviceDenied | Self::VoiceAccessDenied => "permission_error",
            Self::InvalidKey => "authentication_error",
            Self::Busy | Self::VoiceUnavailable => "conflict_error",
            Self::QueueFull => "rate_limit_error",
            Self::QueueTimeout
            | Self::RunnerUnavailable
            | Self::RunnerTimeout
            | Self::ShuttingDown => "server_error",
            _ => "invalid_request_error",
        };
        let headers = match self {
            Self::Method(method) => format!("{cors}Allow: {method}\r\n"),
            Self::InvalidKey => format!("{cors}WWW-Authenticate: Bearer\r\n"),
            Self::QueueFull => format!("{cors}Retry-After: 1\r\n"),
            _ => cors.into(),
        };
        let body = (!head_only).then(|| {
            serde_json::json!({"error": {
                "message": message, "type": kind, "param": null, "code": code,
            }})
            .to_string()
        });
        respond(
            stream,
            status,
            "application/json",
            &headers,
            body.as_deref(),
        )
    }
}

fn respond(
    stream: &mut impl Write,
    status: &str,
    kind: &str,
    headers: &str,
    body: Option<&str>,
) -> Result<()> {
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: {kind}; charset=utf-8\r\nCache-Control: no-store\r\n{headers}Connection: close\r\n"
    )?;
    if let Some(body) = body {
        write!(stream, "Content-Length: {}\r\n\r\n{body}", body.len())?;
    } else {
        stream.write_all(b"\r\n")?;
    }
    stream.flush()?;
    Ok(())
}

/// Handles an API request, or serves the phone page of a fixed service. `socket` is the connection
/// underneath `stream`.
fn answer(
    mut stream: impl Stream + 'static,
    socket: &TcpStream,
    transport: Transport,
    desk: &Arc<Desk>,
) -> Result<()> {
    let trusted = trusted(transport.peer, transport.encrypted);
    ensure!(trusted.is_some(), "Not from here");
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut request = Vec::new();
    let mut headers;
    // A body can arrive in the same read as the head, so only the head counts.
    // Without a parsed head, answer any page and any HEAD request as the API would.
    let long = |mut stream, head_only| {
        Refusal::LongHead.send(&mut stream, API_CORS, head_only)?;
        let _ = finish_refused_upload(socket);
        Ok(())
    };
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
                return long(stream, request.starts_with(b"HEAD "));
            }
            Err(error) => return Err(error.into()),
        }
    };
    // Taken once the request is here, so that a connection opened earlier finds the current runner.
    let service = desk.service();
    let method = parsed.method.unwrap_or_default();
    let target = parsed.path.unwrap_or_default();
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let header = |name: &str| {
        parsed
            .headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case(name))
    };
    let page = header("Origin").is_some();

    if path == "/v1" || path.starts_with("/v1/") {
        let cors = if page { API_CORS } else { "" };
        let head_only = method == "HEAD";
        let is_post = method == "POST";
        let refuse = |reason: Refusal, stream| {
            reason.send(stream, cors, head_only)?;
            if is_post {
                let _ = finish_refused_upload(socket);
            }
            Ok(())
        };
        let extra = matches!(&*service, Service::Local(_, None));
        let selected = match (extra, path, method) {
            (true, "/v1/audio/voices", "GET") => Some(("GET", Route::Voices)),
            (true, "/v1/audio/voices", "POST") => Some(("POST", Route::Speech)),
            (true, "/v1/audio/voices", _) => Some(("GET, POST", Route::Voices)),
            (true, "/v1/audio/detections", _) => Some(("POST", Route::Speech)),
            (true, path, _) if path.starts_with("/v1/audio/voices/") => {
                Some(("DELETE", Route::Speech))
            }
            _ => Route::at(path),
        };
        let Some((expected, route)) = selected else {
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

        let access = match route.access(
            parsed.headers,
            query,
            &transport,
            &desk.key,
            desk.require_key,
            !desk.headless,
        ) {
            Err(reason) => return refuse(reason, &mut stream),
            Ok(access) => access,
        };
        match &*service {
            Service::Local(runtime, files) => {
                if files.is_some_and(|allowed| {
                    !allowed.offers(&route) || matches!(route, Route::Realtime)
                }) {
                    return refuse(Refusal::NotSelected, &mut stream);
                }
                if desk.closing() {
                    return refuse(Refusal::ShuttingDown, &mut stream);
                }
                let response = requests::Request {
                    runtime,
                    files: *files,
                    desk,
                    socket,
                    parsed: &parsed,
                    early: &request[head..],
                    cors,
                    access,
                };
                return response.handle(stream, path, query, route);
            }
            #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
            _ => {
                let api = match service.fixed_api(&route) {
                    Ok(api) => api,
                    Err(reason) => return refuse(reason, &mut stream),
                };
                if desk.closing() {
                    return refuse(Refusal::ShuttingDown, &mut stream);
                }
                // Reads need no seat. A text waits for the texts before it. A visitor never waits.
                let mut json = |body: &str| {
                    respond(&mut stream, "200 OK", "application/json", cors, Some(body))
                };
                match route {
                    Route::Capabilities => {
                        let state = if desk.queue.seated.load(Ordering::SeqCst) {
                            "busy"
                        } else {
                            "idle"
                        };
                        let capabilities =
                            api.capabilities(state, matches!(&*service, Service::Transcription(_)));
                        return json(&capabilities.to_string());
                    }
                    Route::Models => {
                        let model = serde_json::json!({"id": MODEL, "object": "model", "created": 0, "owned_by": "boubou"});
                        let models = serde_json::json!({"object": "list", "data": [model]});
                        return json(&models.to_string());
                    }
                    Route::Voices => {
                        let list = api.voices.as_deref().expect("public speech has a catalog");
                        return json(list);
                    }
                    Route::Speech | Route::Transcriptions => {
                        let end = if let Some(post) = upload::Post::new(&api.worker, path, &parsed)
                        {
                            if post.too_large() {
                                return refuse(Refusal::BodyTooLarge, &mut stream);
                            }
                            if !api.runner_reserved() {
                                return refuse(Refusal::RunnerUnavailable, &mut stream);
                            }
                            socket.set_read_timeout(Some(WAITING))?;
                            let turn = match desk.turn(&mut stream, &mut request)? {
                                Ok(turn) => turn,
                                Err(reason) => return refuse(reason, &mut stream),
                            };
                            if !api.runner_reserved() {
                                drop(turn);
                                return refuse(Refusal::RunnerUnavailable, &mut stream);
                            }
                            let Some(_seat) = desk.seat(false) else {
                                drop(turn);
                                return refuse(Refusal::Busy, &mut stream);
                            };
                            post.relay(
                                &mut stream,
                                socket,
                                &request[head..],
                                cors,
                                &desk.cancelled,
                            )?
                        } else {
                            upload::End::BadFraming
                        };
                        // The turn and seat are free even if the client is still writing.
                        return requests::finish(end, &mut stream, socket, cors);
                    }
                    Route::Realtime => {}
                }
                // Only ask about a robot that can use this run's Realtime voice.
                let mut early = Vec::new();
                let approval = match access {
                    Access::Key | Access::Keyless => None,
                    Access::DeviceApproval(_) if !api.runner_reserved() => {
                        return refuse(Refusal::RunnerUnavailable, &mut stream);
                    }
                    Access::DeviceApproval(robot) => {
                        let allowed;
                        (stream, allowed) = desk.lets_in(robot, stream, socket, &mut early)?;
                        // Stopping discards the question, which is not a denial.
                        if desk.closing() {
                            return refuse(Refusal::ShuttingDown, &mut stream);
                        }
                        if allowed.is_none() {
                            return refuse(Refusal::DeviceDenied, &mut stream);
                        }
                        allowed
                    }
                };
                let realtime = protocols(parsed.headers).any(|name| name == "realtime");
                let frames = [&request[head..], &early[..]].concat();
                if approval.as_ref().is_some_and(|a| !a.allows()) {
                    return refuse(Refusal::DeviceDenied, &mut stream);
                }
                desk.handoff();
                // Boubou may have stopped while the robot waited.
                if desk.closing() {
                    return refuse(Refusal::ShuttingDown, &mut stream);
                }
                // The runner may have been replaced meanwhile.
                let service = desk.service();
                let Some(api) = service.api().filter(|api| api.runner_reserved()) else {
                    return refuse(Refusal::RunnerUnavailable, &mut stream);
                };
                let Some(_seat) = desk.seat(true) else {
                    return refuse(Refusal::Busy, &mut stream);
                };
                request = realtime_request(&api.worker, query, parsed.headers);
                let Ok(runner) = api.worker.connect() else {
                    return refuse(Refusal::RunnerUnavailable, &mut stream);
                };
                let visitor =
                    Stamped::new(stream, page.then_some(API_CORS.as_bytes()), Some(realtime));
                let robot = approval
                    .as_deref()
                    .map(|a| (a, desk.queue.approvals.as_ref()));
                return relay(
                    visitor,
                    socket,
                    runner,
                    request,
                    frames,
                    robot,
                    &desk.closing,
                    &desk.ink,
                );
            }
        }
    }

    let cors = if page { ANY_SITE } else { "" };
    match (method, path) {
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        ("GET", "/") if trusted == Some(true) && !desk.headless => {
            respond(&mut stream, "200 OK", "text/html", cors, Some(PAGE))
        }
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        ("GET", "/character.webp" | "/icon.png") if trusted == Some(true) => {
            let (kind, picture) = match path {
                "/icon.png" => ("image/png", ICON),
                _ => ("image/webp", CHARACTER),
            };
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
                picture.len()
            )?;
            stream.write_all(picture)?;
            stream.flush()?;
            Ok(())
        }
        _ => {
            let prefixed = Route::at(&format!("/v1{path}")).is_some();
            let reason = if prefixed {
                Refusal::NoPrefix
            } else {
                Refusal::NotFound
            };
            reason.send(&mut stream, cors, method == "HEAD")
        }
    }
}

/// A client may finish sending before it reads the refusal. Send EOF immediately and
/// discard in-flight bytes without parsing them. Bound both idle and total drain time.
fn finish_refused_upload(mut socket: &TcpStream) -> io::Result<()> {
    socket.shutdown(Shutdown::Write)?;
    let until = Instant::now() + Duration::from_secs(30);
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
