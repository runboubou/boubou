//! The public HTTP and WebSocket gateway. Apps, robots and the phone page that speak the OpenAI
//! Realtime API, or send text to read aloud and files to transcribe as they would to OpenAI,
//! connect to one door and are carried to the model server's own implementation. This computer
//! connects over loopback. Other devices on the local network use HTTPS, by a name browsers trust,
//! from [`names`], or by address with a certificate Boubou issues to itself. One visitor at a
//! time has the model. Unless the owner requires a key, the API also admits local apps and
//! Realtime robots that the person approves through the caller.

use self::{
    access::Access,
    approval::{Approval, Approvals},
};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use rustls::{
    ServerConfig, ServerConnection, StreamOwned,
    pki_types::PrivatePkcs8KeyDer,
    server::{ClientHello, ResolvesServerCert},
    sign::CertifiedKey,
};
use std::{
    cell::RefCell,
    collections::{HashSet, VecDeque},
    fs::{self, File},
    io::{self, ErrorKind, Read, Write},
    net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, Weak,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread::{self, ThreadId},
    time::{Duration, Instant, SystemTime},
};
use tungstenite::http::{HeaderName, uri::Authority};

mod access;
mod approval;
mod form;
mod names;
mod requests;
mod share;
mod upload;
mod websocket;
use websocket::*;

pub use crate::library::Share;
pub use approval::{Decision, Key, MANAGE, Protocol, Robot};
use share::Sharing;
pub(crate) use share::Temporary;
use share::VoiceAccess;

const PAGE: &str = include_str!("phone.html");
/// The layers of the character the page animates, drawn for Boubou, packed into one picture.
const CHARACTER: &[u8] = include_bytes!("http/character.webp");
/// The tab's icon: Boubou's logo, 64 pixels square.
const ICON: &[u8] = include_bytes!("http/icon.png");
/// The pictured steps for connecting a robot or an app.
const GUIDE: &str = "https://runboubou.com/connect/robots/";
/// The steps for any app on the same computer that has an OpenAI-compatible voice setting.
const APPS: &str = "https://runboubou.com/connect/apps/";
const APP_HERE: &str = if cfg!(target_os = "macos") {
    "Native app on this Mac"
} else {
    "Native app on this computer"
};
const APP_ELSEWHERE: &str = "Web app, proxy or another device";
/// The one model `GET /v1/models` lists. The model server reads with the model it started with,
/// whatever a text names.
const MODEL: &str = "boubou";
/// Lets a web page from any site read an answer.
const ANY_SITE: &str = "Access-Control-Allow-Origin: *\r\n";
const API_CORS: &str = "Access-Control-Allow-Origin: *\r\n\
                        Access-Control-Expose-Headers: Allow, Retry-After, Boubou-Voice, WWW-Authenticate\r\n";
/// The largest incoming WebSocket message on /v1/realtime. Far above a 20 ms
/// frame or a playback report.
const MAX_MESSAGE: usize = 1 << 16;
/// Bound the initial request and the parts of a runner response kept for parsing.
const MAX_HTTP_HEAD: usize = 8192;
/// Header fields in one request head.
const MAX_HEADERS: usize = 64;
/// Connections answered at once. Beyond this, a new connection is closed unread.
const MAX_REQUESTS: usize = 32;
const DAY: Duration = Duration::from_secs(24 * 60 * 60);
/// Apple's browsers reject server certificates valid for more than 398 days. The first of
/// these days is yesterday, for devices whose clocks run behind.
const CERTIFICATE_DAYS: u32 = 397;
/// How long a robot or program without the key waits for the person to let it in. Tests wait
/// out an unanswered question.
const ASKING: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 60 });
/// Connections from one address that may wait for approval at once, over WS and WSS together.
const ASKING_PER_ADDRESS: usize = 4;
/// Connections that may wait for approval at once, so that robots waiting up to `ASKING`
/// leave at least half of `MAX_REQUESTS` to other clients. Each counts until it has its
/// answer or leaves, also while the decision is being saved.
const ASKING_IN_ALL: usize = MAX_REQUESTS / 2;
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
/// How long stopping lets an audio POST at the runner finish before cancelling it. With
/// `LEAVING` and the runner's own 10 seconds, Boubou stops within launchd's 20.
#[cfg(not(test))]
const DRAIN: Duration = Duration::from_secs(5);
#[cfg(test)]
const DRAIN: Duration = Duration::from_millis(500);
/// How long a new conversation waits for the runner to finish with the last owner, which takes
/// about a second after a conversation.
const HANDOFF: Duration = Duration::from_millis(if cfg!(test) { 500 } else { 2000 });
/// How long the runner has to say whether it is idle. It waits up to ten seconds before it says no.
const CONFIRMING: Duration = Duration::from_millis(if cfg!(test) { 4000 } else { 15_000 });
/// Audio POSTs that can wait behind the active one.
const MAX_WAITING: usize = 8;
/// How long an audio POST can wait for its turn. Tests wait out the limit.
const QUEUE_WAIT: Duration = Duration::from_secs(if cfg!(test) { 3 } else { RELEASE_QUEUE_WAIT });
/// The seconds [`QUEUE_WAIT`] lasts outside tests, which discovery reports.
const RELEASE_QUEUE_WAIT: u64 = 30;
// The runner enforces these. Discovery publishes them, and a test keeps them equal.
const MAX_INPUT_CHARS: usize = 4096;
const MAX_FILE_BYTES: u64 = 25 * 1024 * 1024;
const MAX_SECONDS: u64 = 600;
const MAX_TURN_SECONDS: u64 = 60;
const MIN_INPUT_MS: u64 = 32;

/// A plain or TLS connection.
trait Stream: Read + Write + Send {}
impl<T: Read + Write + Send> Stream for T {}

/// What answering a request takes.
struct Desk {
    key: String,
    require_key: bool,
    /// Set while someone is talking, or a text is being read aloud.
    seated: AtomicBool,
    /// Set while the seat belongs to a conversation, which no audio POST waits behind.
    visiting: AtomicBool,
    /// Set while the seat has no owner, but the runner may still be busy with the last one's
    /// work. Whoever comes next waits for it.
    settling: AtomicBool,
    /// The texts to read aloud, by the thread that answers each, in the order they came. The
    /// first is being read. A program sends the sentences of a reply together.
    line: Mutex<VecDeque<ThreadId>>,
    /// Proves the network address to browsers.
    identity: Option<Arc<ServerConfig>>,
    /// A request uses the service it found when it arrived, so one that waits while the runner
    /// is replaced fails instead of moving to the new one.
    service: Mutex<Arc<Service>>,
    approvals: Arc<Approvals>,
    /// Dropping the door releases anyone still waiting for a terminal answer.
    asks: Weak<Prompts>,
    /// An unattended service offers the API only. The phone page needs someone to approve robots.
    headless: bool,
    /// Set once Boubou is stopping: nothing new reaches the model.
    closing: Arc<AtomicBool>,
    /// Connections being answered, each counted by its [`Connection`].
    connections: AtomicUsize,
    /// Set once stopping has waited long enough for the audio POST at the runner.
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

    /// A visit does not go ahead of the texts in line.
    fn seat(self: &Arc<Self>, visit: bool) -> Option<Seat> {
        let line = self.line.lock().unwrap();
        if visit && !line.is_empty() {
            return None;
        }
        let seat = (!self.seated.swap(true, Ordering::SeqCst)).then(|| Seat(Arc::clone(self)))?;
        self.visiting.store(visit, Ordering::SeqCst);
        Some(seat)
    }

    /// Gives the runner a moment to finish with the last owner, unless a text is next.
    fn handoff(&self) {
        let until = Instant::now() + HANDOFF;
        while self.settling.load(Ordering::SeqCst)
            && self.line.lock().unwrap().is_empty()
            && !self.closing()
            && Instant::now() < until
        {
            thread::sleep(ADMITTING);
        }
    }

    fn vacate(&self) {
        self.seated.store(false, Ordering::SeqCst);
        self.settling.store(false, Ordering::SeqCst);
    }

    /// Keep the connection available for a final check when the person answers, even
    /// if the request thread is still waiting for that answer.
    fn lets_in<S: Stream + 'static>(
        &self,
        robot: Robot,
        mut stream: S,
        socket: &TcpStream,
        frames: &mut Vec<u8>,
    ) -> Result<(S, Option<Arc<Approval>>)> {
        let until = Instant::now() + ASKING;
        socket.set_nonblocking(true)?;
        let approval = if let Some(known) = self.approvals.lookup(robot) {
            Some(known)
        } else {
            let client = Arc::new(Mutex::new(Some((stream, Vec::new()))));
            let live = {
                let client = client.clone();
                move || {
                    let mut client = client.lock().unwrap();
                    client.take_if(|(stream, frames)| !connected(stream, frames));
                    client.is_some()
                }
            };
            let (answer, replies) = mpsc::channel();
            let waiter = Waiter {
                until,
                connected: Box::new(live.clone()),
                answer,
            };
            // Once Boubou stops, nobody asks: the caller says that it is stopping. Too many
            // connections already waiting are denied without a question.
            let asked = match self.asks.upgrade() {
                Some(asks) if !self.closing() => asks.join(robot, waiter),
                _ => false,
            };
            if !asked {
                let (stream, _) = client.lock().unwrap().take().context("The robot left")?;
                socket.set_nonblocking(false)?;
                return Ok((stream, None));
            }
            let allowed = loop {
                let left = until.saturating_duration_since(Instant::now());
                if left.is_zero() || !live() {
                    break None;
                }
                match replies.recv_timeout(left.min(WAITING)) {
                    Ok(answer) => break answer,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break None,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
            };
            (stream, *frames) = client.lock().unwrap().take().context("The robot left")?;
            allowed
        };
        ensure!(connected(&mut stream, frames), "The robot left");
        socket.set_nonblocking(false)?;
        Ok((
            stream,
            approval.filter(|a| a.allows() && Instant::now() < until),
        ))
    }

    /// Waits until the texts that came before this one are read, keeping in `request` what
    /// its program still sends. Fails once the program stops waiting. A full line or a long
    /// wait refuses the request.
    fn turn(
        &self,
        program: &mut impl Read,
        request: &mut Vec<u8>,
    ) -> Result<Result<Turn<'_>, Refusal>> {
        let me = thread::current().id();
        {
            let mut line = self.line.lock().unwrap();
            if self.visiting.load(Ordering::SeqCst) {
                return Ok(Err(Refusal::Busy));
            }
            if line.len() > MAX_WAITING {
                return Ok(Err(Refusal::QueueFull));
            }
            line.push_back(me);
        }
        let turn = Turn(self);
        let until = Instant::now() + QUEUE_WAIT;
        let mut buffer = [0; 1024];
        while self.line.lock().unwrap().front() != Some(&me) || self.settling.load(Ordering::SeqCst)
        {
            if self.closing() {
                return Ok(Err(Refusal::ShuttingDown));
            }
            if Instant::now() >= until {
                return Ok(Err(Refusal::QueueTimeout));
            }
            if request.len() > MAX_MESSAGE {
                // Longer than any text. The rest stays unread, and so does a goodbye.
                thread::sleep(WAITING);
            } else {
                ensure!(pass(program, request, &mut buffer)?, "The program left");
            }
        }
        if self.closing() {
            return Ok(Err(Refusal::ShuttingDown));
        }
        Ok(Ok(turn))
    }
}

/// A text's place in the line. Dropping it lets the next text be read.
struct Turn<'a>(&'a Desk);

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        let me = thread::current().id();
        self.0.line.lock().unwrap().retain(|text| *text != me);
    }
}

/// Whisper Large V3 Turbo is the only packaged recognizer that can be told the language of a file.
/// `modular::allow_language_hint` gives its runner the same codes.
fn allow_language_hint(capabilities: &mut serde_json::Value) {
    if capabilities["components"]["stt"] == "whisper-large-v3-turbo" {
        let codes = crate::host::LANGUAGES.map(|(code, _)| code);
        capabilities["transcription"]["language_hint"] = true.into();
        capabilities["transcription"]["language_codes"] = codes.as_slice().into();
    }
}

pub use boubou_runtime::models::install::TranscriptionBackend;

/// The runners behind the public API and the operations each offers.
pub(crate) enum Service {
    Local(Arc<boubou_runtime::Runtime>),
    Modular(Api),
    Transcription(Api, TranscriptionBackend),
    Speech(Api),
    SpeechTranscription {
        speech: Api,
        transcription: Api,
        backend: TranscriptionBackend,
    },
}

impl Service {
    fn api(&self) -> Option<&Api> {
        match self {
            Self::Local(_) => None,
            Self::Modular(api) | Self::Transcription(api, _) | Self::Speech(api) => Some(api),
            Self::SpeechTranscription { speech, .. } => Some(speech),
        }
    }
    fn runners(&self) -> impl Iterator<Item = &Api> {
        let second = match self {
            Self::SpeechTranscription { transcription, .. } => Some(transcription),
            _ => None,
        };
        self.api().into_iter().chain(second)
    }

    fn private_voice(&self) -> bool {
        matches!(self, Self::Modular(api) if api.voices.is_none())
    }

    fn id(&self) -> &'static str {
        match self {
            Self::Modular(api) | Self::Transcription(api, _) | Self::Speech(api) => api.profile.id,
            Self::SpeechTranscription { speech, .. } => speech.profile.id,
            Self::Local(_) => "local",
        }
    }
}

/// The file operations that a service with Realtime offers beside it.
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

    fn any(self) -> bool {
        self.speech || self.transcription
    }
}

/// Report only built-in identifiers. Custom pipelines can include private paths.
pub(crate) struct Profile {
    pub id: &'static str,
    pub tools: bool,
    pub decision_model: bool,
    pub beside: Beside,
}

/// A model server's own API for robots and programs.
pub(crate) struct Api {
    pub address: SocketAddr,
    pub reservation: Weak<socket2::Socket>,
    pub runner_key: String,
    /// The public list, default first. A private default disables every visitor's speech.
    pub voices: Option<String>,
    /// A private voice that only clients with the key see and use.
    pub share: Option<Arc<Share>>,
    pub profile: Profile,
    /// The runner says when the last owner's work is over.
    pub confirms_idle: bool,
    /// Set once it does not say so in time, for an owner that then replaces the runner.
    pub stuck: Option<Arc<AtomicBool>>,
}

impl Api {
    fn runner_reserved(&self) -> bool {
        self.reservation.upgrade().is_some()
    }

    /// No model probes or file I/O on discovery. A private voice hides both playback routes.
    fn capabilities(&self, state: &str) -> serde_json::Value {
        self.capabilities_for(state, false)
    }

    fn capabilities_for(&self, state: &str, transcription_only: bool) -> serde_json::Value {
        use serde_json::json;
        let ready = self.runner_reserved();
        let state = if ready { state } else { "unavailable" };
        let id = self.profile.id;
        let (stt, llm, tts) = boubou_runtime::models::catalog::components(id);
        let mut result = json!({
            "object": "boubou.capabilities", "api_version": 1, "state": state,
            "profile": "modular", "profile_id": id, "model": MODEL,
            "components": {"stt": stt, "llm": llm, "tts": tts},
            "transcription": {
                "ready": ready, "input_formats": ["wav", "flac", "ogg", "mp3"],
                "formats": ["json", "text", "verbose_json"], "stream": false, "language_hint": false,
                "max_file_bytes": MAX_FILE_BYTES, "max_body_bytes": upload::MAX_TRANSCRIPTION_BODY,
                "max_seconds": MAX_SECONDS
            },
            "queue": {"max_waiters": MAX_WAITING, "max_wait_seconds": QUEUE_WAIT.as_secs()},
            "speech": null, "realtime": null
        });
        allow_language_hint(&mut result);
        let beside = self.profile.beside;
        if !beside.transcription {
            result["transcription"] = serde_json::Value::Null;
        }
        // Only the audio POSTs wait in it.
        if !beside.any() {
            result["queue"] = serde_json::Value::Null;
        }
        if !transcription_only && let Some(list) = &self.voices {
            if beside.speech {
                let catalog = serde_json::from_str::<serde_json::Value>(list)
                    .expect("generated voice catalog");
                let first = &catalog["voices"][0]["id"];
                result["speech"] = json!({
                    "ready": ready, "formats": ["wav", "pcm"], "sample_rate_hz": 24000,
                    "stream": true, "strict_voice": true, "voice_selection": catalog["voices"].as_array().is_some_and(|v| v.len() > 1),
                    "default_voice": first, "max_input_chars": MAX_INPUT_CHARS,
                    "max_body_bytes": upload::MAX_SPEECH_BODY
                });
            }
            result["realtime"] = json!({
                "ready": ready, "sample_rate_hz": 24000, "default_sample_rate_hz": 16000,
                "tools": self.profile.tools,
                "decision_model": self.profile.decision_model, "turn_detection": ["server_vad"],
                "item_retrieve": false, "item_truncate": true,
                "max_message_bytes": MAX_MESSAGE
            });
            // Turns that the client ends are tested with the packaged pipelines only.
            if id != "custom" {
                let realtime = &mut result["realtime"];
                realtime["turn_detection"] = json!(["server_vad", "manual"]);
                realtime["max_turn_seconds"] = MAX_TURN_SECONDS.into();
                realtime["min_input_ms"] = MIN_INPUT_MS.into();
            }
        }
        result
    }

    fn speech_capabilities(&self, state: &str) -> serde_json::Value {
        let mut result = self.capabilities(state);
        result["components"] = serde_json::json!({
            "stt": null, "llm": null, "tts": crate::host::POCKET_SPEECH_PROFILE
        });
        result["transcription"] = serde_json::Value::Null;
        result["realtime"] = serde_json::Value::Null;
        result
    }

    fn transcription_capabilities(
        &self,
        state: &str,
        backend: TranscriptionBackend,
    ) -> serde_json::Value {
        let mut result = self.capabilities_for(state, true);
        let stt = match backend {
            TranscriptionBackend::Whisper => "whisper-large-v3-turbo",
            TranscriptionBackend::Parakeet => "parakeet-tdt-0.6b-v3",
        };
        result["components"] = serde_json::json!({
            "stt": stt, "llm": null, "tts": null
        });
        allow_language_hint(&mut result);
        result["speech"] = serde_json::Value::Null;
        result["realtime"] = serde_json::Value::Null;
        result
    }

    fn combined_capabilities(
        &self,
        transcription: &Api,
        state: &str,
        backend: TranscriptionBackend,
    ) -> serde_json::Value {
        let mut result = self.speech_capabilities(state);
        let transcription = transcription.transcription_capabilities(state, backend);
        result["components"]["stt"] = transcription["components"]["stt"].clone();
        result["transcription"] = transcription["transcription"].clone();
        if result["speech"]["ready"] != true || result["transcription"]["ready"] != true {
            result["state"] = "unavailable".into();
        }
        result
    }

    // Hold the port through connect so a late worker cannot send the key to a new
    // listener. Holding it longer would keep unaccepted connections alive on exit.
    fn connect(&self) -> io::Result<TcpStream> {
        let _port = self
            .reservation
            .upgrade()
            .ok_or_else(|| io::Error::other("The voice runner stopped"))?;
        TcpStream::connect_timeout(&self.address, Duration::from_secs(2))
    }

    /// Waits until the runner has nothing left of the last owner's work, which no client waits
    /// for any more. A runner that does not say so in time stays busy until it is replaced, or
    /// until it stops or Boubou does if nothing replaces it.
    fn settle(&self, closing: &AtomicBool, ink: &Ink) {
        let until = Instant::now() + CONFIRMING;
        let mut late = false;
        while self.runner_reserved() && !closing.load(Ordering::SeqCst) {
            // A stuck runner is about to be replaced, so there is nothing left to ask it.
            if !late || self.stuck.is_none() {
                let answer = self.idle(closing, Instant::now() + CONFIRMING);
                if matches!(answer, Ok(true)) {
                    return;
                }
                let refused = answer.is_ok() || Instant::now() >= until;
                if refused && !late && !closing.load(Ordering::SeqCst) {
                    late = true;
                    if let Some(stuck) = &self.stuck {
                        stuck.store(true, Ordering::SeqCst);
                    } else {
                        let note =
                            "The voice runner is still finishing earlier work. New requests wait.";
                        eprintln!("{}\r", ink.event('○', note));
                    }
                }
            }
            thread::sleep(WAITING);
        }
    }

    fn idle(&self, closing: &AtomicBool, until: Instant) -> io::Result<bool> {
        self.ask("GET /private/idle", closing, until)
    }

    /// Asks the runner to confirm something, which takes up to ten seconds to say no.
    fn ask(&self, what: &str, closing: &AtomicBool, until: Instant) -> io::Result<bool> {
        let mut runner = self.connect()?;
        runner.set_read_timeout(Some(WAITING))?;
        runner.set_write_timeout(Some(Duration::from_secs(1)))?;
        let mut request =
            format!("{what} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n").into_bytes();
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
        write!(request, "Boubou-Runner-Key: {}\r\n", self.runner_key).unwrap();
    }
}

/// Each upgrade has its own deadline, including time spent behind another question.
struct Waiter {
    until: Instant,
    connected: Box<dyn Fn() -> bool + Send>,
    answer: Sender<Option<Arc<Approval>>>,
}

impl Waiter {
    fn live(&self) -> bool {
        (self.connected)() && Instant::now() < self.until
    }
}

struct Prompt {
    robot: Robot,
    /// The first request identifies this question even if a retry outlives it.
    id: ThreadId,
    /// Set once it is answered. Its robots keep their places while the decision is saved, but
    /// no one can join them.
    settling: bool,
    waiting: Vec<Waiter>,
}

#[derive(Default)]
struct Prompts(Mutex<VecDeque<Prompt>>);

impl Prompts {
    fn pending(&self) -> MutexGuard<'_, VecDeque<Prompt>> {
        let mut prompts = self.0.lock().unwrap();
        prompts.retain_mut(|prompt| {
            prompt.waiting.retain(Waiter::live);
            !prompt.waiting.is_empty()
        });
        prompts
    }

    /// Adds a connection to the question about its robot. Returns false, adding nothing, if
    /// too many connections from its address or in all are already waiting.
    fn join(&self, robot: Robot, waiter: Waiter) -> bool {
        // Only overlapping retries share an answer. Once it is given or the last caller
        // has left, even the same address must get a new question.
        let mut prompts = self.pending();
        let waiting = |same: &dyn Fn(&Prompt) -> bool| -> usize {
            prompts
                .iter()
                .filter(|p| same(p))
                .map(|p| p.waiting.len())
                .sum()
        };
        if waiting(&|p| p.robot.peer() == robot.peer()) >= ASKING_PER_ADDRESS
            || waiting(&|_| true) >= ASKING_IN_ALL
        {
            return false;
        }
        if let Some(prompt) = prompts
            .iter_mut()
            .find(|prompt| prompt.robot == robot && !prompt.settling)
        {
            prompt.waiting.push(waiter);
        } else {
            prompts.push_back(Prompt {
                robot,
                id: thread::current().id(),
                settling: false,
                waiting: vec![waiter],
            });
        }
        true
    }

    fn next(&self) -> Option<(ThreadId, Robot)> {
        self.pending()
            .iter()
            .find(|p| !p.settling)
            .map(|p| (p.id, p.robot))
    }

    /// Closes an answered question to later robots. Returns false if everyone it was for has
    /// left. The others keep their places until [`Self::finish`].
    fn begin(&self, ask: (ThreadId, Robot)) -> bool {
        let mut prompts = self.pending();
        let prompt = prompts.iter_mut().find(|p| (p.id, p.robot) == ask);
        prompt.map(|p| p.settling = true).is_some()
    }

    /// Whether anyone still waits for the answer.
    fn awaited(&self, ask: (ThreadId, Robot)) -> bool {
        let prompts = self.0.lock().unwrap();
        let prompt = prompts.iter().find(|p| (p.id, p.robot) == ask);
        prompt.is_some_and(|p| p.waiting.iter().any(Waiter::live))
    }

    /// Sends the answer and frees the places under one lock, so that a robot never waits
    /// uncounted and can ask again as soon as it has its answer.
    fn finish(&self, ask: (ThreadId, Robot), approval: Option<Arc<Approval>>) {
        let mut prompts = self.0.lock().unwrap();
        let at = prompts.iter().position(|p| (p.id, p.robot) == ask);
        if let Some(prompt) = at.and_then(|at| prompts.remove(at)) {
            for waiter in prompt.waiting {
                let _ = waiter.answer.send(approval.clone());
            }
        }
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.0.lock().unwrap().is_empty()
    }
}

/// Read through TLS so a close_notify counts even if the TCP socket stays open.
/// Keep any early frames for the relay, bounding the buffer while approval is pending.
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

/// Held by whoever has the model. Dropping it lets the next visitor in, once the runner has
/// finished.
struct Seat(Arc<Desk>);

impl Drop for Seat {
    fn drop(&mut self) {
        let desk = &self.0;
        let service = desk.service();
        let confirms = service.runners().any(|api| api.confirms_idle);
        desk.settling.store(confirms, Ordering::SeqCst);
        desk.visiting.store(false, Ordering::SeqCst);
        if !confirms {
            return desk.vacate();
        }
        // The last owner may still be waiting for the rest of its answer, so wait elsewhere.
        let settling = Arc::clone(desk);
        let waiting = thread::Builder::new()
            .name("runner handoff".into())
            .spawn(move || {
                for api in service.runners().filter(|api| api.confirms_idle) {
                    api.settle(&settling.closing, &settling.ink);
                }
                settling.vacate();
            });
        if waiting.is_err() {
            desk.vacate();
        }
    }
}

/// The port the gateway listens on unless told otherwise.
pub const DEFAULT_PORT: u16 = 2682;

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
    /// The file operations offered beside Realtime.
    pub beside: Beside,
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
    here: String,
    network: Option<String>,
    key: String,
    require_key: bool,
    /// The network address itself, when `network` is a name: for networks whose router does
    /// not let names point at local addresses.
    fallback: Option<String>,
    /// Where a LAN robot that takes only an address and a port connects, in the clear.
    bare: Option<(Ipv4Addr, u16)>,
    /// The API's address for a program on this computer.
    api_here: String,
    /// Its address for a web app or another device, by name where there is one.
    api_elsewhere: String,
    /// The public default, absent for a private library voice.
    voice: Option<String>,
    private_voice: bool,
    /// An app can have texts read aloud, not only hold a Realtime conversation.
    reads_aloud: bool,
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

    /// What is printed under the checklist: a section for each way to connect. What a person
    /// scans or types stands out and the long links stay dim. `code` is the QR code of the
    /// network link, empty where the terminal cannot show one.
    fn guide(&self, ink: &Ink, columns: usize, code: &[String]) -> Vec<String> {
        let Ink {
            bold,
            dim,
            reset,
            accent,
        } = ink;
        let rule = "─".repeat(columns.saturating_sub(4).min(56));
        let mut lines = Vec::new();
        let mut section = |title: &str, body: Vec<String>| {
            lines.extend([
                String::new(),
                format!("  {dim}{rule}{reset}"),
                format!("  {bold}{title}{reset}"),
            ]);
            lines.extend(body.into_iter().map(|line| match line.is_empty() {
                true => line,
                false => format!("  {line}{reset}"),
            }));
        };
        if !self.private_voice
            && let Some(link) = &self.network
        {
            let mut body = match code {
                [] => vec![
                    "Open this link on the phone, on the same Wi-Fi:".into(),
                    link.clone(),
                ],
                // On a dark terminal the code is a light card: a line apart from the text.
                code => {
                    let scan = "Scan with the phone's camera, on the same Wi-Fi.";
                    let mut body = vec![scan.to_owned(), String::new()];
                    body.extend_from_slice(code);
                    body.extend([String::new(), format!("{dim}Or open {link}")]);
                    body
                }
            };
            body.push(match &self.fallback {
                Some(address) => format!(
                    "{dim}If the page does not open, use {address} and continue past the browser's warning."
                ),
                None => format!(
                    "{dim}A phone's browser warns once that it does not know Boubou's certificate. Continue to the page."
                ),
            });
            section("Phone", body);
        }
        if self.voice.is_some() {
            let here = self.api_here.replacen("http:", "ws:", 1);
            let mut body = vec![format!("   Local WS  {bold}{accent}{here}/realtime")];
            let lan = self.api_elsewhere.strip_prefix("https://");
            if let Some(lan) = lan {
                body.push(format!("   LAN WSS   {bold}{accent}wss://{lan}/realtime"));
            }
            body.extend([
                format!("{dim}To send the key, use Authorization: Bearer <key>."),
                format!("{dim}Browsers offer realtime and openai-insecure-api-key.<key>."),
            ]);
            if let Some(lan) = lan {
                body.extend([
                    String::new(),
                    "For URL-only devices, use this private link without a key header.".into(),
                    format!("{dim}wss://{lan}/realtime?key={}", self.key),
                ]);
            }
            if let Some((address, port)) = self.bare {
                body.extend([
                    String::new(),
                    "For an address-only LAN robot, prefer WSS for Realtime.".into(),
                    "With plaintext WS, others on the network may hear the conversation.".into(),
                    String::new(),
                    format!("   Address   {bold}{accent}{address}"),
                    format!("   Port      {bold}{accent}{port}"),
                    "   API key   leave blank or enter DUMMY".into(),
                    String::new(),
                    "Check the address and transport in the terminal before approving.".into(),
                    approval::CHOICES.into(),
                    format!("{dim}Guide with pictures: {GUIDE}"),
                ]);
            }
            section("Realtime", body);
        }
        let mut api_help = vec![format!("{dim}For REST, send Authorization: Bearer <key>.")];
        if self.network.is_some() && self.fallback.is_none() {
            api_help.extend([
                format!(
                    "{dim}For HTTPS and WSS, trust Boubou's self-signed certificate in your client."
                ),
                format!("{dim}Use serve/<LAN IP>/certificate.der in Boubou's cache."),
            ]);
        }
        if self.require_key || self.voice.is_none() || !self.reads_aloud {
            let mut body = vec![
                if self.require_key {
                    "Use this key in every API client, even on this computer."
                } else {
                    "Only a native app on this computer can omit the key."
                }
                .into(),
                String::new(),
                format!("   API key   {bold}{accent}{}", self.key),
                format!("   API URL   {bold}{accent}{}", self.api_here),
            ];
            if self.network.is_some() {
                body.push(format!("   LAN URL   {bold}{accent}{}", self.api_elsewhere));
            }
            if let Some(voice) = &self.voice {
                body.push(format!("   Model     {bold}{accent}{MODEL}"));
                if self.reads_aloud {
                    body.push(format!("   Voice     {bold}{accent}{voice}"));
                }
            } else {
                body.extend([
                    format!("   Model     {bold}{accent}{MODEL}"),
                    "The default voice is private. Only model listing and file transcription are available.".into(),
                    "Restart serve with a built-in voice for apps and phones.".into(),
                ]);
            }
            body.extend(api_help);
            section("API", body);
        } else if let Some(voice) = &self.voice {
            section(
                APP_HERE,
                vec![
                    "In its voice settings, choose OpenAI-compatible, then type:".into(),
                    String::new(),
                    format!("   API URL   {bold}{accent}{}", self.api_here),
                    format!("   Model     {bold}{accent}{MODEL}"),
                    format!("   Voice     {bold}{accent}{voice}"),
                    "   API key   leave blank or enter unused".into(),
                    String::new(),
                    format!("{dim}Step by step: {APPS}"),
                ],
            );
            // A web page is not the person's own program, even on this computer.
            let mut body = vec![
                "Type the same, with this address and the key:".into(),
                String::new(),
                format!("   API URL   {bold}{accent}{}", self.api_elsewhere),
                format!("   API key   {bold}{accent}{}", self.key),
            ];
            body.extend(api_help);
            section(APP_ELSEWHERE, body);
        }
        if !self.private_voice {
            section(HERE, vec![self.here.clone()]);
        }
        lines.push(String::new());
        lines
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

/// A question about a robot that came without the key.
pub type Ask = (ThreadId, Robot);

/// Listens for visitors and admits one at a time.
pub struct Door {
    /// Where to connect, and what a service says once it is ready.
    links: Links,
    ready: String,
    ink: Ink,
    asks: Arc<Prompts>,
    approvals: Arc<Approvals>,
    approvals_active: bool,
    input: RefCell<approval::Input>,
    menu: RefCell<approval::Menu>,
    /// Ends the sharing of a private voice, and what to tell the person about it.
    sharing: Option<(Sharing, Receiver<&'static str>)>,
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
        // Let the audio POST at the runner finish, but not for long: then tell its program.
        if let Some(desk) = self.desk.upgrade() {
            let until = Instant::now() + DRAIN;
            let posting = || {
                desk.seated.load(Ordering::SeqCst)
                    && !desk.visiting.load(Ordering::SeqCst)
                    && !desk.settling.load(Ordering::SeqCst)
            };
            if posting() {
                // Someone may be waiting at the terminal: say why it has not returned yet.
                eprintln!(
                    "Finishing an audio request for up to {} seconds before stopping.\r",
                    DRAIN.as_secs()
                );
            }
            while posting() && Instant::now() < until {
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
    /// where to connect, with [`Self::ready`] or [`Self::guide`].
    pub(crate) fn open(options: &Options, cache: &Path, service: Service) -> Result<Self> {
        // A service listens on loopback only unless asked, so it needs no certificate or names
        // lookup.
        let headless = options.headless
            || matches!(
                service,
                Service::Local(_)
                    | Service::Transcription(_, _)
                    | Service::Speech(_)
                    | Service::SpeechTranscription { .. }
            );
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

    /// The link a phone on the network opens, which a terminal can show as a QR code.
    pub fn phone_link(&self) -> Option<&str> {
        let links = &self.links;
        links.network.as_deref().filter(|_| !links.private_voice)
    }

    /// What to print for the person at the terminal: a section for each way to connect, then the
    /// shared voice and the robot approvals. `code` is the QR code of [`Self::phone_link`].
    pub fn guide(&self, ink: &Ink, columns: usize, code: &[String]) -> Vec<String> {
        let mut lines = self.links.guide(ink, columns, code);
        let share = self
            .desk
            .upgrade()
            .and_then(|desk| desk.service().api().and_then(|api| api.share.clone()));
        let share = share.iter().flat_map(|share| share.ready());
        let approvals = self.approvals.startup(self.approvals_active).into_iter();
        let notes = share.chain(approvals).chain([approval::MANAGE.to_owned()]);
        lines.extend(notes.map(|line| format!("  {line}")));
        lines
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
            here: format!("http://127.0.0.1:{port}/#{key}"),
            key: key.clone(),
            require_key,
            network: match &named {
                Some(name) => Some(format!("https://{name}:{port}/#{key}")),
                None => by_address.clone(),
            },
            fallback: named.as_ref().and(by_address),
            bare: service
                .api()
                .filter(|api| api.voices.is_some())
                .and(network)
                .filter(|_| !require_key && !headless)
                .map(|address| (address, port)),
            api_here,
            api_elsewhere,
            private_voice: service.private_voice(),
            reads_aloud: service.api().is_none_or(|api| api.profile.beside.speech),
            voice: service
                .api()
                .and_then(|api| api.voices.as_ref())
                .map(|list| {
                    // The list offers the voice that reads when a text names none first.
                    let voices = serde_json::from_str::<serde_json::Value>(list);
                    voices
                        .ok()
                        .and_then(|list| Some(list["voices"][0]["id"].as_str()?.into()))
                        .unwrap_or("default".into())
                }),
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
        cache: &Path,
        key: String,
        require_key: bool,
        identity: Option<Arc<ServerConfig>>,
        service: Service,
        accept: fn(TcpStream, &Arc<Desk>) -> Result<()>,
        headless: bool,
        links: Links,
        ink: Ink,
    ) -> Result<Self> {
        let approvals = Arc::new(Approvals::load(cache));
        let approvals_active = identity.is_some()
            && service.api().is_some_and(|api| api.voices.is_some())
            && !require_key
            && !headless;
        let asks = Arc::new(Prompts::default());
        let desk = Arc::new(Desk {
            key,
            require_key,
            seated: AtomicBool::new(false),
            visiting: AtomicBool::new(false),
            settling: AtomicBool::new(false),
            line: Mutex::default(),
            identity,
            service: Mutex::new(Arc::new(service)),
            approvals: approvals.clone(),
            asks: Arc::downgrade(&asks),
            headless,
            closing: Arc::default(),
            connections: AtomicUsize::new(0),
            cancelled: AtomicBool::new(false),
            ink: ink.clone(),
        });
        let share = desk.service().api().and_then(|api| api.share.clone());
        let sharing = share.map(|share| Sharing::watch(share, &desk));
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
            ink,
            asks,
            approvals,
            approvals_active,
            input: RefCell::default(),
            menu: RefCell::default(),
            sharing,
            headless,
            closing,
            admitting: RefCell::new(Some(admitting)),
            desk: weak,
        })
    }

    /// Serves with a new runner in place of one that is gone, once the new one confirms that it is
    /// idle. `check` fails once the new runner has stopped or `stopped` is set.
    pub(crate) fn replace(
        &self,
        service: Service,
        stopped: &AtomicBool,
        mut check: impl FnMut() -> Result<()>,
    ) -> Result<()> {
        let until = Instant::now() + CONFIRMING;
        for api in service.runners().filter(|api| api.confirms_idle) {
            while !api.idle(stopped, until).unwrap_or(false) {
                check()?;
                ensure!(
                    Instant::now() < until,
                    "The new voice runner did not confirm that it is ready for requests."
                );
                thread::sleep(WAITING);
            }
        }
        check()?;
        let desk = self.desk.upgrade().context("Boubou is stopping")?;
        *desk.service.lock().unwrap() = Arc::new(service);
        Ok(())
    }

    /// Admits no one new and releases the port. Requests already admitted, and robots still
    /// waiting for an answer, are told that Boubou is stopping.
    pub fn stop_admission(&self) {
        close(&self.closing, &self.asks);
        if let Some(admitting) = self.admitting.take() {
            let _ = admitting.join();
        }
    }

    /// Runs `work`. If `stopped` is set meanwhile, stops admission at once instead of afterwards.
    pub fn close_on_stop<T>(&self, stopped: &AtomicBool, work: impl FnOnce() -> T) -> T {
        let (closing, asks) = (&self.closing, &self.asks);
        thread::scope(|scope| {
            // Dropped when `work` ends, even by a panic, which ends the thread.
            let (_working, ended) = mpsc::channel::<()>();
            scope.spawn(move || {
                while ended.recv_timeout(WAITING) == Err(mpsc::RecvTimeoutError::Timeout) {
                    if stopped.load(Ordering::SeqCst) {
                        return close(closing, asks);
                    }
                }
            });
            work()
        })
    }

    /// Serves unattended until `stopped` is set, calling `idle` meanwhile so the model's session
    /// stays alive. A terminal caller answers [`Self::question`] instead.
    pub fn wait(&self, stopped: &AtomicBool, mut idle: impl FnMut() -> Result<()>) -> Result<()> {
        while !stopped.load(Ordering::SeqCst) {
            thread::sleep(WAITING);
            idle()?;
        }
        self.stop_admission();
        Ok(())
    }

    /// The robot to ask the person about next, if any is waiting.
    pub fn question(&self) -> Option<Ask> {
        self.asks.next()
    }

    /// Whether the robot already has a decision, so the question needs no answer.
    pub fn known(&self, (_, robot): Ask) -> bool {
        self.approvals.lookup(robot).is_some()
    }

    /// What the person has not been told yet about the shared voice.
    pub fn news(&self) -> impl Iterator<Item = &'static str> {
        let sharing = self.sharing.iter();
        sharing.flat_map(|(_, news)| news.try_iter())
    }

    /// Whether the list of approvals is open, where Enter and digits select a row.
    pub fn menu_open(&self) -> bool {
        self.menu.borrow().open()
    }

    /// Reads keys the person typed: W stops sharing a voice, L lists approvals to revoke, and
    /// the rest may answer a question. `say` shows the menu's lines. One reader keeps its state
    /// across questions and menu selections.
    pub fn press(&self, keys: &[u8], mut say: impl FnMut(&str)) -> Key {
        let mut menu = self.menu.borrow_mut();
        let mut finished = false;
        let sharing = self.sharing.as_ref();
        let mut state = self.input.borrow_mut();
        state.read(keys, sharing.is_some(), |key| {
            if let Some((sharing, _)) = sharing
                && matches!(key, b'w' | b'W')
            {
                sharing.stop();
                return true;
            }
            if finished {
                return true;
            }
            let managed = menu.key(key, &self.approvals, self.approvals_active, &mut say);
            finished = managed && !menu.open();
            managed
        })
    }

    /// Answers a question with what `decide` returns, unless the robot already has a decision,
    /// and tells everyone waiting for it.
    pub fn settle(
        &self,
        ask @ (_, robot): Ask,
        stopped: &AtomicBool,
        decide: impl FnOnce() -> Result<Option<Decision>>,
    ) -> Result<()> {
        let known = self.approvals.lookup(robot);
        let answer = if known.is_none() { decide()? } else { None };
        // The last caller may have left or timed out while the key was being read.
        let waiting = self.asks.begin(ask);
        let answer = answer.filter(|_| waiting && !stopped.load(Ordering::SeqCst));
        let approval = if known.is_some() {
            known
        } else {
            let live = || self.asks.awaited(ask) && !stopped.load(Ordering::SeqCst);
            let recorded = answer.map(|choice| self.approvals.record(robot, choice, live));
            let (mark, said) = match &recorded {
                Some(Ok(approval)) => match approval.decision {
                    Decision::Deny => ('✗', "was denied until exit"),
                    Decision::UntilExit => ('✓', "is allowed until exit"),
                    Decision::Remember => ('✓', "is remembered until revoked"),
                },
                Some(Err(_)) if live() => (
                    '✗',
                    "was denied. Could not save approval. Check serve/grants.json",
                ),
                _ => ('○', "stopped asking. No decision was kept"),
            };
            eprintln!("{}", self.ink.event(mark, &format!("{robot} {said}.")));
            recorded.and_then(Result::ok)
        };
        // Once Boubou stops, `stop_admission` tells them so instead.
        if !stopped.load(Ordering::SeqCst) {
            self.asks.finish(ask, approval.filter(|a| a.allows()));
        }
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

/// Tells the threads that admit connections to release their ports, and drops the open questions.
fn close(closing: &AtomicBool, asks: &Prompts) {
    // Before the questions go, so that a waiting robot is not told it was denied.
    closing.store(true, Ordering::SeqCst);
    asks.0.lock().unwrap().clear();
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
        TcpListener::bind((address, port))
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
    /// or giving it the seat, even though the model server sends the handshake response.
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
    SpeechOnly,
    SpeechTranscriptionOnly,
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
            Self::SpeechOnly => (
                "400 Bad Request",
                "unsupported_profile",
                "This service only supports speech. Restart boubou serve without --apis speech to use transcription or Realtime.",
            ),
            Self::SpeechTranscriptionOnly => (
                "400 Bad Request",
                "unsupported_profile",
                "This service only supports speech and file transcription. Restart boubou serve without --apis to use Realtime.",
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

/// Serves the page or handles an API request. `socket` is the
/// connection underneath `stream`.
fn answer(
    mut stream: impl Stream + 'static,
    socket: &TcpStream,
    transport: Transport,
    desk: &Arc<Desk>,
) -> Result<()> {
    let trusted = trusted(transport.peer, transport.encrypted).context("Not from here")?;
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
        let extra = matches!(&*service, Service::Local(_));
        let selected = match (extra, path, method) {
            (true, "/v1/audio/voices", "OPTIONS") => return preflight(&mut stream, "GET, POST"),
            (true, "/v1/audio/voices", "POST") => Some(("POST", Route::Speech)),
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
        if let Service::Local(runtime) = &*service {
            if desk.closing() {
                return refuse(Refusal::ShuttingDown, &mut stream);
            }
            let response = requests::Request {
                runtime,
                desk,
                socket,
                parsed: &parsed,
                early: &request[head..],
                cors,
                access,
            };
            return response.handle(stream, path, query, route);
        }
        let shared = service
            .api()
            .and_then(|api| api.share.as_deref())
            .filter(|_| access == Access::Key);
        if matches!(*service, Service::Transcription(_, _))
            && matches!(route, Route::Voices | Route::Speech | Route::Realtime)
        {
            return refuse(Refusal::TranscriptionOnly, &mut stream);
        }
        if matches!(*service, Service::Speech(_))
            && matches!(route, Route::Transcriptions | Route::Realtime)
        {
            return refuse(Refusal::SpeechOnly, &mut stream);
        }
        if matches!(*service, Service::SpeechTranscription { .. })
            && matches!(route, Route::Realtime)
        {
            return refuse(Refusal::SpeechTranscriptionOnly, &mut stream);
        }
        if let Service::Modular(api) = &*service
            && !api.profile.beside.offers(&route)
        {
            return refuse(Refusal::NotSelected, &mut stream);
        }
        if service.private_voice()
            && matches!(route, Route::Voices | Route::Speech | Route::Realtime)
        {
            return refuse(Refusal::VoiceAccessDenied, &mut stream);
        }
        if desk.closing() {
            return refuse(Refusal::ShuttingDown, &mut stream);
        }
        // Reads need no seat. A text waits for the texts before it. A visitor never waits.
        let mut json =
            |body: &str| respond(&mut stream, "200 OK", "application/json", cors, Some(body));
        let api = match (route, &*service) {
            (Route::Capabilities, service) => {
                let state = if desk.seated.load(Ordering::SeqCst) {
                    "busy"
                } else {
                    "idle"
                };
                let capabilities = match service {
                    Service::Local(_) => unreachable!(),
                    Service::Modular(api) => api.capabilities(state),
                    Service::Transcription(api, backend) => {
                        api.transcription_capabilities(state, *backend)
                    }
                    Service::Speech(api) => api.speech_capabilities(state),
                    Service::SpeechTranscription {
                        speech,
                        transcription,
                        backend,
                    } => speech.combined_capabilities(transcription, state, *backend),
                };
                return json(&capabilities.to_string());
            }
            (Route::Models, _) => {
                let model = serde_json::json!({"id": MODEL, "object": "model", "created": 0, "owned_by": "boubou"});
                let models = serde_json::json!({"object": "list", "data": [model]});
                return json(&models.to_string());
            }
            (
                Route::Voices,
                Service::Modular(Api {
                    voices: Some(list), ..
                })
                | Service::Speech(Api {
                    voices: Some(list), ..
                })
                | Service::SpeechTranscription {
                    speech:
                        Api {
                            voices: Some(list), ..
                        },
                    ..
                },
            ) => {
                return match shared.filter(|voice| voice.on()) {
                    Some(voice) => json(&voice.listed(list)),
                    None => json(list),
                };
            }
            (
                Route::Voices | Route::Speech | Route::Realtime,
                Service::Modular(Api { voices: None, .. }),
            ) => unreachable!("Refused above"),
            (Route::Speech | Route::Transcriptions, Service::Modular(api))
            | (Route::Transcriptions, Service::Transcription(api, _))
            | (Route::Speech, Service::Speech(api))
            | (Route::Speech, Service::SpeechTranscription { speech: api, .. })
            | (
                Route::Transcriptions,
                Service::SpeechTranscription {
                    transcription: api, ..
                },
            ) => {
                let end = if let Some(post) = upload::Post::new(api, path, &parsed, shared) {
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
                    post.relay(&mut stream, socket, &request[head..], cors, &desk.cancelled)?
                } else {
                    upload::End::BadFraming
                };
                // The turn and seat are free even if the client is still writing.
                return requests::finish(end, &mut stream, socket, cors);
            }
            (Route::Realtime, Service::Modular(api)) => api,
            (_, Service::Transcription(_, _))
            | (_, Service::Local(_))
            | (_, Service::Speech(_))
            | (_, Service::SpeechTranscription { .. }) => {
                unreachable!("Refused above or voice catalog missing")
            }
        };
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
        request = realtime_request(api, query, parsed.headers);
        let Ok(runner) = api.connect() else {
            return refuse(Refusal::RunnerUnavailable, &mut stream);
        };
        let visitor = Stamped::new(stream, page.then_some(API_CORS.as_bytes()), Some(realtime));
        let robot = approval.as_deref().map(|a| (a, desk.approvals.as_ref()));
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

    let cors = if page { ANY_SITE } else { "" };
    match (method, path) {
        ("GET", "/") if trusted && !desk.headless => {
            respond(&mut stream, "200 OK", "text/html", cors, Some(PAGE))
        }
        ("GET", "/character.webp" | "/icon.png") if trusted => {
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

/// Compares without stopping at the first difference.
fn same(given: &str, key: &str) -> bool {
    given.len() == key.len()
        && given
            .bytes()
            .zip(key.bytes())
            .fold(0, |difference, (a, b)| difference | (a ^ b))
            == 0
}

#[cfg(test)]
mod tests;
