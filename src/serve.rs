//! `boubou serve`: a page in a browser is the conversation's microphone and speaker. This
//! computer opens it over loopback. Other devices on the local network open it over HTTPS,
//! which browsers require before they share a microphone: by a name browsers trust, from
//! [`names`], or by address with a certificate Boubou issues to itself. Robots and programs
//! that speak the OpenAI Realtime API, or send text to read aloud as they would to OpenAI,
//! connect to the same door and are carried to the model server's own implementation. One
//! visitor at a time has the model. Unless the owner requires a key, the API also admits
//! local apps and Realtime robots approved in the terminal.

use self::{
    access::Access,
    approval::{Approval, Approvals, Decision, Key, Robot},
};
use crate::{
    audio::{CaptureFrame, Remote},
    progress, tui,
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
    cell::{Cell, RefCell},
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
use tungstenite::{
    WebSocket,
    handshake::derive_accept_key,
    http::{HeaderName, uri::Authority},
    protocol::{Role, WebSocketConfig},
};

mod access;
mod approval;
mod names;
mod share;
mod upload;
mod wyoming;

use share::Sharing;
pub(crate) use share::{Share, Temporary};

const PAGE: &str = include_str!("serve.html");
/// The layers of the character the page animates, drawn for Boubou, packed into one picture.
const CHARACTER: &[u8] = include_bytes!("serve/character.webp");
/// The tab's icon: Boubou's logo, 64 pixels square.
const ICON: &[u8] = include_bytes!("serve/icon.png");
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
/// The largest incoming WebSocket message on /talk and /v1/realtime. Far above a 20 ms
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
/// What the runner decodes at most.
const MAX_RATE: u32 = 192_000;
const MAX_CHANNELS: u32 = 8;
const MAX_TURN_SECONDS: u64 = 60;
const MIN_INPUT_MS: u64 = 32;

/// A plain or TLS connection.
trait Stream: Read + Write + Send {}
impl<T: Read + Write + Send> Stream for T {}

type Socket = WebSocket<Box<dyn Stream>>;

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
    /// An unattended service offers the API only. The phone page needs someone at the terminal.
    headless: bool,
    /// Set once Boubou is stopping: nothing new reaches the model.
    closing: Arc<AtomicBool>,
    /// Connections being answered, each counted by its [`Connection`].
    connections: AtomicUsize,
    /// Set once stopping has waited long enough for the audio POST at the runner.
    cancelled: AtomicBool,
}

/// How long this process keeps a question open.
fn asking_time() -> Duration {
    // Keys in a terminal test come from another process, which can pause for over a second.
    #[cfg(test)]
    if std::env::var_os(crate::tests::TERMINAL_CHILD).is_some() {
        return Duration::from_secs(60);
    }
    ASKING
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
        let seat =
            (!self.seated.swap(true, Ordering::SeqCst)).then(|| Seat(Arc::clone(self), None))?;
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
        let until = Instant::now() + asking_time();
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
        let codes = crate::modular::LANGUAGES.map(|(code, _)| code);
        capabilities["transcription"]["language_hint"] = true.into();
        capabilities["transcription"]["language_codes"] = codes.as_slice().into();
    }
}

#[derive(Clone, Copy)]
pub enum TranscriptionBackend {
    Whisper,
    Parakeet,
}

/// Liquid exposes only its catalog ID. Modular profiles also serve voice requests.
pub enum Service {
    Liquid(&'static str),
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
            Self::Liquid(_) => None,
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
            Self::Liquid(id) => id,
            Self::Modular(api) | Self::Transcription(api, _) | Self::Speech(api) => api.profile.id,
            Self::SpeechTranscription { speech, .. } => speech.profile.id,
        }
    }
}

/// The file operations that a service with Realtime offers beside it.
#[derive(Clone, Copy)]
pub struct Beside {
    speech: bool,
    transcription: bool,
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
pub struct Profile {
    pub id: &'static str,
    pub tools: bool,
    pub decision_model: bool,
    pub beside: Beside,
}

/// A model server's own API for robots and programs.
pub struct Api {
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
        let (stt, llm, tts) = if id == "custom" {
            ("custom", "custom", "custom")
        } else if cfg!(target_os = "linux") {
            ("parakeet-tdt-0.6b-v3", "Qwen3.5-4B-Q4_K_M", id)
        } else if let Some(preset) = crate::profiles::presets().iter().find(|p| p.id == id) {
            (preset.stt, preset.llm, preset.tts)
        } else {
            let stt = if crate::modular::whisper(id) {
                "whisper-large-v3-turbo"
            } else {
                "parakeet-tdt-0.6b-v3"
            };
            (stt, "Qwen3.5-4B-4bit", id)
        };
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
            "stt": null, "llm": null, "tts": crate::modular::POCKET_SPEECH_PROFILE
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
    fn settle(&self, closing: &AtomicBool) {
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
                        eprintln!("{}\r", Ink::detect().event('○', note));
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
/// finished. A phone call keeps its connection counted here once the thread that answered it is
/// done.
struct Seat(Arc<Desk>, Option<Connection>);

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
                    api.settle(&settling.closing);
                }
                settling.vacate();
            });
        if waiting.is_err() {
            desk.vacate();
        }
    }
}

const DEFAULT_PORT: u16 = 2682;

/// Where `boubou serve` listens.
#[derive(clap::Args)]
pub struct Options {
    /// The port that serves the page.
    #[arg(long, default_value_t = DEFAULT_PORT)]
    port: u16,
    /// Accept connections from this computer only.
    #[arg(long)]
    local: bool,
    /// Require the printed key on every public API request, even from local apps and
    /// approved robots. Send it as a Bearer token.
    #[arg(long)]
    require_key: bool,
    /// Offer the network address with Boubou's own certificate only, which phones warn about
    /// once, and ask lan.runboubou.com for no certificate.
    #[arg(long)]
    self_signed: bool,
    /// Run as an unattended service for apps on this computer, and the network with --lan: no
    /// terminal, prompts, phone page or key-bearing links. Keeps running with stdin closed.
    #[arg(long)]
    headless: bool,
    /// With --headless, also listen on this computer's private network address. Apps there need
    /// the key over HTTPS or WSS.
    #[arg(long, requires = "headless", conflicts_with = "local")]
    lan: bool,
    /// With --headless, also offer the voices and the speech recognition through the Wyoming
    /// protocol on this port, for Home Assistant on this computer. Wyoming has no key, so nothing
    /// outside this computer can connect.
    #[arg(long, value_name = "PORT", requires = "headless", conflicts_with = "require_key",
          value_parser = wyoming::port)]
    wyoming_port: Option<u16>,
    #[arg(skip = Beside::ALL)]
    beside: Beside,
}

impl Options {
    /// Keep the listener and access policy when someone copies the startup command.
    pub fn command_flags(&self, offline: bool) -> String {
        let mut flags = String::new();
        if self.port != DEFAULT_PORT {
            flags.push_str(&format!(" --port {}", self.port));
        }
        if self.local {
            flags.push_str(" --local");
        }
        if self.require_key {
            flags.push_str(" --require-key");
        }
        if self.headless {
            flags.push_str(" --headless");
        }
        if self.lan {
            flags.push_str(" --lan");
        }
        if let Some(port) = self.wyoming_port {
            flags.push_str(&format!(" --wyoming-port {port}"));
        }
        if offline {
            flags.push_str(" --offline");
        } else if self.self_signed {
            flags.push_str(" --self-signed");
        }
        flags
    }

    pub fn headless(&self) -> bool {
        self.headless
    }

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
    /// network address, a taken port or a bad key file. Refuses a Wyoming port with nothing to
    /// offer. It keeps nothing: clients of a port held while the models load would wait without an
    /// answer. It also makes no key.
    pub fn check(&self, cache: &Path, headless: bool) -> Result<()> {
        // With --lan, macOS would let both listen on the same port.
        ensure!(
            self.port == 0 || self.wyoming_port != Some(self.port),
            "--port and --wyoming-port must differ."
        );
        let _api = listen(self.port, self.network(headless)?)?;
        ensure!(
            self.wyoming_port.is_none() || self.beside.any(),
            "--wyoming-port needs speech or transcription in --apis."
        );
        self.wyoming_port.map(wyoming::listen).transpose()?;
        // A folder that this user cannot enter hides whether it has a key. `key` reports that.
        if !matches!(cache.join("serve/key").try_exists(), Ok(false)) {
            key(cache, headless)?;
        }
        Ok(())
    }

    /// Contacts no names service, as `--offline` promises no network.
    pub fn offline(mut self) -> Self {
        self.self_signed = true;
        self
    }

    /// Offers these beside Realtime, which is what `--apis` with realtime asks for.
    pub fn beside_realtime(mut self, speech: bool, transcription: bool) -> Self {
        self.beside = Beside {
            speech,
            transcription,
        };
        self
    }

    pub fn beside(&self) -> Beside {
        self.beside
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
    /// The public default, absent for Liquid and for a private library voice.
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
            } else if self.private_voice {
                body.extend([
                    format!("   Model     {bold}{accent}{MODEL}"),
                    "The default voice is private. Only model listing and file transcription are available.".into(),
                    "Restart serve with a built-in voice for apps and phones, or use run to talk locally.".into(),
                ]);
            } else {
                body.push("Liquid supports only GET /v1/capabilities and GET /v1/models.".into());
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
            section(progress::HERE, vec![self.here.clone()]);
        }
        lines.push(String::new());
        lines
    }
}

/// The QR code of `link` as lines for a terminal, as small as a phone's camera reads from a
/// screen: the lowest error correction and two light modules around it. A cell holds two
/// modules, the upper one as the color of `▀` and the lower one as the cell's own, so the code
/// stays solid where a terminal spaces its lines.
fn code(paint: tui::Paint, link: &str) -> Result<Vec<String>> {
    let code = qrcode::QrCode::with_error_correction_level(link, qrcode::EcLevel::L)?;
    let (size, modules) = (code.width() as isize, code.to_colors());
    let tone = |x: isize, y: isize| {
        let inside = (0..size).contains(&x) && (0..size).contains(&y);
        match inside && modules[(y * size + x) as usize] == qrcode::Color::Dark {
            true => tui::CODE_DARK,
            false => tui::CODE_LIGHT,
        }
    };
    let cell = |x, y| format!("{}{}▀", paint.fg(tone(x, y)), paint.bg(tone(x, y + 1)));
    Ok((-2..size + 2)
        .step_by(2)
        .map(|y| (-2..size + 2).map(|x| cell(x, y)).collect())
        .collect())
}

/// Styles for what `serve` prints under the checklist. All empty where stderr takes no escape
/// codes, so the same lines read well in a log.
#[derive(Default)]
struct Ink {
    bold: &'static str,
    dim: &'static str,
    reset: &'static str,
    accent: String,
}

impl Ink {
    fn detect() -> Self {
        if !tui::interactive(&io::stderr()) {
            return Self::default();
        }
        Self {
            bold: tui::BOLD,
            dim: tui::DIM,
            reset: tui::RESET,
            accent: tui::Paint::detect().fg(tui::ACCENT),
        }
    }

    /// One event in the checklist's shape: a mark, then what happened.
    fn event(&self, mark: char, text: &str) -> String {
        let Self { accent, reset, .. } = self;
        format!("  {accent}{mark}{reset}  {text}")
    }
}

/// A browser that has taken the seat. Its audio starts when the conversation is ready for it.
pub struct Guest(Socket, Seat);

impl Guest {
    pub fn start(mut self) -> (Remote, Receiver<CaptureFrame>) {
        // The page has been sending since it connected. What piled up while the conversation
        // was being prepared is stale, and would arrive as one burst; reading stops at the
        // first pause, which a live microphone leaves between frames.
        while self.0.read().is_ok() {}
        Remote::start(self.0, self.1)
    }
}

/// Listens for visitors and admits one at a time.
pub struct Door {
    arrivals: Receiver<Guest>,
    returning: Cell<bool>,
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
    admitting: RefCell<Vec<thread::JoinHandle<()>>>,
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
    /// Starts serving and tells the person where to connect. `cache` keeps the certificate
    /// between starts.
    pub fn open(options: &Options, cache: &Path, service: Service) -> Result<Self> {
        // A service listens on loopback only unless asked, so it needs no certificate or names
        // lookup.
        let headless = options.headless
            || matches!(
                service,
                Service::Transcription(_, _)
                    | Service::Speech(_)
                    | Service::SpeechTranscription { .. }
            );
        let network = options.network(headless)?;
        let profile = service.id();
        let share = service.api().and_then(|api| api.share.clone());
        let (door, links) = Self::bind(
            options.port,
            cache,
            network,
            service,
            (!options.self_signed).then_some(names::SERVICE),
            options.require_key,
            headless,
        )?;
        // The conversation that proved the runner ready can still be ending.
        if let Some(desk) = door.desk.upgrade() {
            drop(desk.seat(true));
            desk.handoff();
        }
        if headless {
            let mut note = links.ready(profile, network, cache);
            if let Some(port) = options.wyoming_port {
                let address = door.wyoming(wyoming::listen(port)?)?;
                note.push_str(&format!(
                    " Home Assistant on this computer uses Wyoming at {address}."
                ));
            }
            // End a startup checklist drawn on a terminal, so it does not draw over this.
            if !progress::finish(&note) {
                eprintln!("{note}");
            }
            return Ok(door);
        }
        let note = "Ready. Choose how to connect below.";
        if !progress::finish(note) {
            eprintln!("{note}");
        }
        let ink = Ink::detect();
        // A terminal that shows colors can show the code.
        let code = match &links.network {
            Some(link) if !links.private_voice && !ink.accent.is_empty() => {
                code(tui::Paint::detect(), link)?
            }
            _ => Vec::new(),
        };
        let columns = crossterm::terminal::size().map_or(80, |(columns, _)| columns as usize);
        for line in links.guide(&ink, columns, &code) {
            eprintln!("{line}");
        }
        for line in share.iter().flat_map(|share| share.ready()) {
            eprintln!("  {line}");
        }
        for line in door.approvals.startup(door.approvals_active) {
            eprintln!("  {line}");
        }
        eprintln!("  {}", approval::MANAGE);
        Ok(door)
    }

    /// A service that only this computer can reach, and its link.
    #[cfg(test)]
    pub(crate) fn here(cache: &Path, service: Service, headless: bool) -> (Self, String) {
        let (door, links) = Self::bind(0, cache, None, service, None, true, headless).unwrap();
        (door, links.here)
    }

    /// Listens on `network` as well as loopback when this computer has such an address, by a
    /// name certified by the names service when it is given and answers.
    fn bind(
        port: u16,
        cache: &Path,
        network: Option<Ipv4Addr>,
        service: Service,
        names_service: Option<&str>,
        require_key: bool,
        headless: bool,
    ) -> Result<(Self, Links)> {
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
            reads_aloud: service.api().is_some_and(|api| api.profile.beside.speech),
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
        let door = Self::listen(
            listener,
            cache,
            key,
            require_key,
            identity,
            service,
            accept,
            headless,
        )?;
        Ok((door, links))
    }

    #[allow(clippy::too_many_arguments)]
    fn listen(
        listener: TcpListener,
        cache: &Path,
        key: String,
        require_key: bool,
        identity: Option<Arc<ServerConfig>>,
        service: Service,
        accept: fn(TcpStream, &Arc<Desk>) -> Result<Option<Guest>>,
        headless: bool,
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
        });
        let share = desk.service().api().and_then(|api| api.share.clone());
        let sharing = share.map(|share| Sharing::watch(share, &desk));
        let closing = desk.closing.clone();
        let weak = Arc::downgrade(&desk);
        let (admitted, arrivals) = mpsc::channel();
        let admitting = admit("boubou-serve", listener, desk, move |stream, desk| {
            // Dropping the stream closes a connection over the limit.
            let Some(connection) = Connection::count(desk) else {
                return;
            };
            let admitted = admitted.clone();
            // Browsers open connections they leave idle; each waits on its own thread.
            thread::spawn(move || {
                // A failed request costs only its own connection.
                if let Ok(Some(mut arrival)) = accept(stream, &connection.0) {
                    arrival.1.1 = Some(connection);
                    let _ = admitted.send(arrival);
                }
            });
        })?;
        Ok(Self {
            arrivals,
            returning: Cell::new(false),
            asks,
            approvals,
            approvals_active,
            input: RefCell::default(),
            menu: RefCell::default(),
            sharing,
            headless,
            closing,
            admitting: RefCell::new(vec![admitting]),
            desk: weak,
        })
    }

    /// Also answers Wyoming clients on `listener`, with the same models, queue and limits.
    fn wyoming(&self, listener: TcpListener) -> Result<SocketAddr> {
        let address = listener.local_addr()?;
        let desk = self.desk.upgrade().context("Boubou is stopping")?;
        let clients = Arc::new(());
        let admitting = admit("wyoming", listener, desk, move |stream, desk| {
            // This thread holds one of the count.
            if Arc::strong_count(&clients) > wyoming::MAX_CLIENTS {
                return;
            }
            let (desk, client) = (Arc::clone(desk), Arc::clone(&clients));
            thread::spawn(move || {
                let _client = client;
                wyoming::serve(stream, desk);
            });
        })?;
        self.admitting.borrow_mut().push(admitting);
        Ok(address)
    }

    /// Serves with a new runner in place of one that is gone, once the new one confirms that it is
    /// idle. `check` says whether it still runs.
    pub(crate) fn replace(
        &self,
        service: Service,
        stopped: &AtomicBool,
        mut check: impl FnMut() -> Result<()>,
    ) -> Result<()> {
        let until = Instant::now() + CONFIRMING;
        for api in service.runners().filter(|api| api.confirms_idle) {
            while !api.idle(stopped, until).unwrap_or(false) {
                crate::check_cancel(stopped)?;
                check()?;
                ensure!(
                    Instant::now() < until,
                    "The new voice runner did not confirm that it is ready for requests."
                );
                thread::sleep(WAITING);
            }
        }
        crate::check_cancel(stopped)?;
        check()?;
        let desk = self.desk.upgrade().context("Boubou is stopping")?;
        *desk.service.lock().unwrap() = Arc::new(service);
        Ok(())
    }

    /// Hangs up on the pages that connected but were not served yet.
    pub(crate) fn turn_away(&self) {
        while self.arrivals.try_recv().is_ok() {}
    }

    /// Admits no one new and releases the port. Requests already admitted, and robots still
    /// waiting for an answer, are told that Boubou is stopping.
    fn stop_admission(&self) {
        close(&self.closing, &self.asks);
        for admitting in self.admitting.take() {
            let _ = admitting.join();
        }
    }

    /// Runs `work`. If `stopped` is set meanwhile, stops admission at once instead of afterwards.
    pub(crate) fn close_on_stop<T>(&self, stopped: &AtomicBool, work: impl FnOnce() -> T) -> T {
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

    /// Waits for the next browser, calling `idle` meanwhile so the model's session stays alive.
    /// Asks the person about robots and programs that came without the key. Returns `None` once
    /// `stopped` is set.
    pub fn wait(
        &self,
        stopped: &AtomicBool,
        mut idle: impl FnMut() -> Result<()>,
    ) -> Result<Option<Guest>> {
        if self.headless {
            // No phone can arrive and no one is at a terminal: keep the model alive until stopped.
            while !stopped.load(Ordering::SeqCst) {
                thread::sleep(WAITING);
                idle()?;
            }
            return Ok(None);
        }
        let mut terminal = Some(crate::Terminal::enter()?);
        let mut shown = None;
        self.next_guest(stopped, || {
            let ask = self.asks.next();
            if shown != ask
                && let Some((_, robot)) = shown.take()
            {
                eprintln!("\r\n  {robot} stopped asking. No decision was kept.\r");
            }
            for line in self.news() {
                // Not on the line of a question, which is then shown again and needs a new answer.
                let end = if shown.take().is_some() { "\r\n" } else { "" };
                eprintln!("{end}  {line}\r");
            }
            if let Some(key) = self.read_key(|line| eprintln!("  {line}\r"))? {
                if key == Key::Plain(b'\x03') {
                    stopped.store(true, Ordering::SeqCst);
                } else if key == Key::Menu {
                    shown = None;
                } else if let Some(choice) = key.decision()
                    && let Some(ask) = shown.take()
                {
                    // Let Ctrl+C interrupt a wait for the cache lock as usual.
                    drop(terminal.take());
                    self.settle(ask, stopped, || Ok(Some(choice)))?;
                    terminal = Some(crate::Terminal::enter()?);
                }
                return Ok(());
            }
            // Drain all buffered input before showing a new or resumed question.
            if shown.is_none()
                && !self.menu.borrow().open()
                && let Some(ask) = ask
            {
                if self.approvals.lookup(ask.1).is_some() {
                    self.settle(ask, stopped, || Ok(None))?;
                    return Ok(());
                }
                eprintln!("{}\r", ask.1.question(&Ink::detect()));
                shown = Some(ask);
            }
            idle()
        })
    }

    /// What the person has not been told yet about the shared voice.
    fn news(&self) -> impl Iterator<Item = &'static str> {
        let sharing = self.sharing.iter();
        sharing.flat_map(|(_, news)| news.try_iter())
    }

    /// Keep a single reader across questions, menu selections and phone calls.
    /// Crossterm can queue a late answer behind a cursor report or spin on EOF.
    fn read_key(&self, mut say: impl FnMut(&str)) -> Result<Option<Key>> {
        use std::os::fd::AsFd;
        if !crate::terminal_input(Duration::ZERO)? {
            return Ok(None);
        }
        let mut input = File::from(io::stdin().as_fd().try_clone_to_owned()?);
        let mut keys = [0; 1024];
        let read = input.read(&mut keys)?;
        ensure!(read != 0, "The terminal closed.");
        let mut menu = self.menu.borrow_mut();
        let mut finished = false;
        let sharing = self.sharing.as_ref();
        let mut state = self.input.borrow_mut();
        let key = state.read(&keys[..read], sharing.is_some(), |key| {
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
        });
        Ok(Some(key))
    }

    pub(crate) fn phone_event(
        &self,
        mut say: impl FnMut(&str),
    ) -> Result<Option<crossterm::event::Event>> {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        self.news().for_each(&mut say);
        let key = match self.read_key(say)? {
            Some(Key::Plain(b'\x03')) => KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            // Give the rest of a split terminal report a chance to arrive
            // before treating a lone Esc as a request to pause the phone.
            Some(Key::Plain(b'\x1b'))
                if !self.menu.borrow().open() && !crate::terminal_input(WAITING)? =>
            {
                KeyCode::Esc.into()
            }
            Some(Key::Plain(b'\r' | b'\n')) => KeyCode::Enter.into(),
            _ => return Ok(None),
        };
        Ok(Some(Event::Key(key)))
    }

    fn next_guest(
        &self,
        stopped: &AtomicBool,
        mut idle: impl FnMut() -> Result<()>,
    ) -> Result<Option<Guest>> {
        // Enter changes meaning when the phone takes or leaves the screen.
        let cancel_menu = || {
            if self.menu.take().open() {
                eprintln!("  No approval changed. {}\r", approval::MANAGE);
            }
        };
        if self.returning.take() {
            cancel_menu();
            let gone = "The conversation ended. Open the link again to continue.";
            eprintln!("{}\r", Ink::detect().event('○', gone));
        }
        while !stopped.load(Ordering::SeqCst) {
            crate::update::notice();
            if let Ok(guest) = self.arrivals.recv_timeout(WAITING) {
                cancel_menu();
                self.returning.set(true);
                return Ok(Some(guest));
            }
            idle()?;
        }
        self.stop_admission();
        Ok(None)
    }

    fn settle(
        &self,
        ask @ (_, robot): (ThreadId, Robot),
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
            eprintln!("{}", Ink::detect().event(mark, &format!("{robot} {said}.")));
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

/// Whether a browser asks from Boubou's own page, opened at this computer's address and port,
/// as `ssh -L` or a private network's port forwarding opens it from another computer. Only a
/// page served at that address names it as its origin: another site's page, even one whose
/// name leads here, names its own.
fn own_page(origin: Option<&str>, host: Option<&str>, port: u16) -> bool {
    let (Some(origin), Some(host)) = (origin, host) else {
        return false;
    };
    let Some((name, at)) = host.rsplit_once(':') else {
        return false;
    };
    ["localhost", "127.0.0.1", "[::1]"].contains(&name.to_ascii_lowercase().as_str())
        && at.parse() == Ok(port)
        && origin.eq_ignore_ascii_case(&format!("http://{host}"))
}

/// What the socket and TLS session tell us, independently of any request headers.
struct Transport {
    peer: IpAddr,
    local: SocketAddr,
    encrypted: bool,
}

fn accept(stream: TcpStream, desk: &Arc<Desk>) -> Result<Option<Guest>> {
    let peer = stream.peer_addr()?.ip();
    let local = stream.local_addr()?;
    accept_from(stream, peer, local, desk)
}

/// Takes a new connection as HTTPS or plain HTTP and answers its request.
fn accept_from(
    stream: TcpStream,
    peer: IpAddr,
    local: SocketAddr,
    desk: &Arc<Desk>,
) -> Result<Option<Guest>> {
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
fn preflight(stream: &mut impl Write, method: &str) -> Result<Option<Guest>> {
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
    Ok(None)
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
    UnsupportedProfile {
        require_key: bool,
    },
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
    fn send(self, stream: &mut impl Write, cors: &str, head_only: bool) -> Result<Option<Guest>> {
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
            Self::UnsupportedProfile { require_key } => (
                "400 Bad Request",
                "unsupported_profile",
                if require_key {
                    "This model has no voice API. Try boubou serve kokoro:82m --local --require-key."
                } else {
                    "This model has no voice API. Try boubou serve kokoro:82m --local."
                },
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
) -> Result<Option<Guest>> {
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
    Ok(None)
}

/// Serves the page and phone connection or handles an API request. `socket` is the
/// connection underneath `stream`.
fn answer(
    mut stream: impl Stream + 'static,
    socket: &TcpStream,
    transport: Transport,
    desk: &Arc<Desk>,
) -> Result<Option<Guest>> {
    let peer = transport.peer;
    let trusted = trusted(peer, transport.encrypted).context("Not from here")?;
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut request = Vec::new();
    let mut headers;
    // A body can arrive in the same read as the head, so only the head counts.
    // Without a parsed head, answer any page and any HEAD request as the API would.
    let long = |mut stream, head_only| {
        Refusal::LongHead.send(&mut stream, API_CORS, head_only)?;
        let _ = finish_refused_upload(socket);
        Ok(None)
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
            let reply = reason.send(stream, cors, head_only)?;
            if is_post {
                let _ = finish_refused_upload(socket);
            }
            Ok(reply)
        };
        let Some((expected, route)) = Route::at(path) else {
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
        let shared = service
            .api()
            .and_then(|api| api.share.as_deref())
            .filter(|_| access == Access::Key);
        // Liquid can never answer these, so the lasting refusal comes before the passing one.
        if matches!(*service, Service::Liquid(_))
            && !matches!(route, Route::Capabilities | Route::Models)
        {
            let reason = match access {
                Access::DeviceApproval(_) => Refusal::NotFound,
                _ => Refusal::UnsupportedProfile {
                    require_key: desk.require_key,
                },
            };
            return refuse(reason, &mut stream);
        }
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
                let id = match service {
                    Service::Modular(api) => return json(&api.capabilities(state).to_string()),
                    Service::Transcription(api, backend) => {
                        return json(&api.transcription_capabilities(state, *backend).to_string());
                    }
                    Service::Speech(api) => {
                        return json(&api.speech_capabilities(state).to_string());
                    }
                    Service::SpeechTranscription {
                        speech,
                        transcription,
                        backend,
                    } => {
                        return json(
                            &speech
                                .combined_capabilities(transcription, state, *backend)
                                .to_string(),
                        );
                    }
                    Service::Liquid(id) => id,
                };
                let snapshot = serde_json::json!({
                    "object": "boubou.capabilities", "api_version": 1,
                    "profile": "liquid", "profile_id": id, "state": state,
                    "components": null, "model": null, "queue": null,
                    "speech": null, "transcription": null, "realtime": null,
                });
                return json(&snapshot.to_string());
            }
            (Route::Models, service) => {
                let data = service.api().map(|_| {
                    serde_json::json!({"id": MODEL, "object": "model", "created": 0, "owned_by": "boubou"})
                });
                let models = serde_json::json!({"object": "list", "data": data.as_slice()});
                return json(&models.to_string());
            }
            (_, Service::Liquid(_)) => unreachable!("Refused above"),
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
                return match end {
                    upload::End::Done => Ok(None),
                    upload::End::BadFraming => refuse(Refusal::Framing, &mut stream),
                    upload::End::TooLarge => refuse(Refusal::BodyTooLarge, &mut stream),
                    upload::End::UploadTimeout => refuse(Refusal::UploadTimeout, &mut stream),
                    upload::End::Stalled => Ok(None),
                    upload::End::Unavailable => refuse(Refusal::RunnerUnavailable, &mut stream),
                    upload::End::RunnerTimeout => refuse(Refusal::RunnerTimeout, &mut stream),
                    upload::End::Withdrawn => refuse(Refusal::VoiceUnavailable, &mut stream),
                    upload::End::ShuttingDown => refuse(Refusal::ShuttingDown, &mut stream),
                    upload::End::EarlyReply => {
                        let _ = finish_refused_upload(socket);
                        Ok(None)
                    }
                };
            }
            (Route::Realtime, Service::Modular(api)) => api,
            (_, Service::Transcription(_, _))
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
        )
        .map(|()| None);
    }

    let text = |name| header(name).and_then(|h| std::str::from_utf8(h.value).ok());
    let keyed = || {
        let bearer = text("Authorization").and_then(|value| value.strip_prefix("Bearer "));
        query
            .split('&')
            .filter_map(|pair| pair.strip_prefix("key="))
            .chain(bearer)
            .any(|given| same(given, &desk.key))
    };
    let cors = if page { ANY_SITE } else { "" };
    let home = own_page(text("Origin"), text("Host"), transport.local.port());
    let accept = header("Sec-WebSocket-Key").map(|key| derive_accept_key(key.value));
    let accept = match (method, path, accept) {
        ("GET", "/", None) if trusted && !desk.headless => {
            return respond(&mut stream, "200 OK", "text/html", cors, Some(PAGE));
        }
        ("GET", "/character.webp" | "/icon.png", None) if trusted => {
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
            return Ok(None);
        }
        ("GET", "/talk", Some(accept))
            if trusted && !desk.headless && (keyed() || peer.is_loopback() && home) =>
        {
            if service.private_voice() {
                return Refusal::VoiceAccessDenied.send(&mut stream, cors, false);
            }
            accept
        }
        _ => {
            let prefixed = Route::at(&format!("/v1{path}")).is_some();
            let reason = if prefixed {
                Refusal::NoPrefix
            } else {
                Refusal::NotFound
            };
            return reason.send(&mut stream, cors, method == "HEAD");
        }
    };
    desk.handoff();
    if desk.closing() {
        return Refusal::ShuttingDown.send(&mut stream, cors, false);
    }
    if service.api().is_some_and(|api| !api.runner_reserved()) {
        return Refusal::RunnerUnavailable.send(&mut stream, cors, false);
    }
    let Some(seat) = desk.seat(true) else {
        return Refusal::Busy.send(&mut stream, cors, false);
    };
    // Boubou may have stopped waiting for phones since the check above.
    if desk.closing() {
        return Refusal::ShuttingDown.send(&mut stream, cors, false);
    }
    write!(
        stream,
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
    )?;
    stream.flush()?;
    socket.set_nodelay(true)?;
    // The device sends queued speech between reads.
    socket.set_read_timeout(Some(Duration::from_millis(10)))?;
    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE))
        .max_frame_size(Some(MAX_MESSAGE));
    let stream: Box<dyn Stream> = Box::new(stream);
    let socket =
        WebSocket::from_partially_read(stream, request.split_off(head), Role::Server, Some(config));
    Ok(Some(Guest(socket, seat)))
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

/// The gateway owns authentication, subprotocols and the message limit. Pass only the
/// WebSocket handshake to the runner. Without an extension such as permessage-deflate,
/// each frame carries its message bytes as sent.
fn realtime_request(api: &Api, query: &str, headers: &[httparse::Header<'_>]) -> Vec<u8> {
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

fn append_header(output: &mut Vec<u8>, h: &httparse::Header<'_>) {
    output.extend_from_slice(h.name.as_bytes());
    output.extend_from_slice(b": ");
    output.extend_from_slice(h.value);
    output.extend_from_slice(b"\r\n");
}

/// Carry a Realtime connection until either side closes.
fn relay(
    visitor: Stamped<impl Stream>,
    socket: &TcpStream,
    server: TcpStream,
    request: Vec<u8>,
    frames: Vec<u8>,
    robot: Option<(&Approval, &Approvals)>,
    closing: &AtomicBool,
) -> Result<()> {
    let run = || {
        let _session = robot.map(|(a, _)| a.attach(socket, &server)).transpose()?;
        forward(visitor, socket, server, &request, &frames, closing)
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
const TOO_BIG: &[u8] = b"\x88\x82\0\0\0\0\x03\xf1";

/// What the gateway sends a visitor once Boubou stops: a close frame with code 1001, "going
/// away". The runner's own close comes late, with another code or not at all (#508).
const GOING_AWAY: &[u8] = b"\x88\x02\x03\xe9";

/// Send the handshake and then the visitor's frames, which [`Inbound`] checks first. Once
/// `closing` is set, tell the visitor and end.
fn forward(
    mut visitor: Stamped<impl Stream>,
    socket: &TcpStream,
    mut server: TcpStream,
    request: &[u8],
    frames: &[u8],
    closing: &AtomicBool,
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
    eprintln!("{}\r", Ink::detect().event('●', connected));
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
    eprintln!("{}\r", Ink::detect().event('○', gone));
    Ok(ended?)
}

/// Ends the sending side, then drops what the visitor still sends until it hangs up too.
/// Closing with that unread could reset the connection before the visitor reads the last frame.
fn hang_up(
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
fn relay_timeouts(socket: &TcpStream, server: &TcpStream) -> io::Result<()> {
    for side in [socket, server] {
        side.set_nodelay(true)?;
        side.set_read_timeout(Some(Duration::from_millis(5)))?;
        side.set_write_timeout(Some(Duration::from_secs(5)))?;
    }
    Ok(())
}

/// Moves what `from` has ready to `to`. False once `from` has closed.
fn pass(from: &mut impl Read, to: &mut impl Write, buffer: &mut [u8]) -> io::Result<bool> {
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

/// Counts each incoming message's payload across its frames, so a message over
/// [`MAX_MESSAGE`] stops before its oversized frame reaches the runner.
#[derive(Default)]
struct Inbound {
    /// The header of the frame being read, until it is whole.
    head: Vec<u8>,
    /// Payload bytes of the current frame still to pass.
    left: u64,
    /// Payload bytes of the current data message so far.
    message: u64,
}

impl Inbound {
    /// Appends to `out` what may reach the runner. False once a message would exceed
    /// [`MAX_MESSAGE`]; `out` then ends at the last whole frame before it.
    fn pass(&mut self, mut bytes: &[u8], out: &mut Vec<u8>) -> bool {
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
struct Outbound {
    /// The header of the frame being sent, until it is whole.
    head: Vec<u8>,
    /// Payload bytes of the current frame still to come.
    left: u64,
    /// The runner's close frame has begun. No frame may follow it.
    closed: bool,
}

impl Outbound {
    fn pass(&mut self, mut bytes: &[u8]) {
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

    fn between_frames(&self) -> bool {
        self.left == 0 && self.head.is_empty()
    }

    /// How many bytes can surely follow within the current frame: its payload, or one at a time
    /// until its header tells the length.
    fn rest(&self) -> usize {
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
struct Stamped<S: Write> {
    stream: S,
    header: Option<&'static [u8]>,
    /// For WebSockets, whether the client offered the realtime subprotocol.
    realtime: Option<bool>,
    /// Buffer the status line for HTTP or the whole header for a WebSocket handshake.
    head: Vec<u8>,
    /// The frames sent since the runner accepted a WebSocket.
    frames: Option<Outbound>,
}

impl<S: Write> Stamped<S> {
    fn new(stream: S, header: Option<&'static [u8]>, realtime: Option<bool>) -> Self {
        Self {
            stream,
            header,
            realtime,
            head: Vec::new(),
            frames: None,
        }
    }

    /// Tells a Realtime visitor that Boubou is stopping. False while it is in the middle of a
    /// frame, or the runner has ended the conversation itself.
    fn leave(&mut self) -> io::Result<bool> {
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

    fn final_started(&self) -> bool {
        self.header.is_none() && self.realtime.is_none()
    }

    fn reply(&mut self) -> io::Result<Option<Vec<u8>>> {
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
mod tests {
    use super::*;
    use crate::audio::Device;

    mod apis;
    mod openapi;
    mod revocation;
    mod share;
    mod shared;
    mod uploads;
    mod wyoming;

    type Page<S = TcpStream> = WebSocket<S>;

    /// A cache folder of this test's own.
    fn cache() -> std::path::PathBuf {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let next = NEXT.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("boubou-serve-{}-{next}", std::process::id()))
    }

    const LIQUID: Service = Service::Liquid(crate::profiles::DEFAULT.id);

    fn loopback(cache: &Path, api: Option<Api>, require_key: bool) -> (Door, Links) {
        let service = api.map_or(LIQUID, Service::Modular);
        Door::bind(0, cache, None, service, None, require_key, false).unwrap()
    }

    /// A door that only this computer can reach, in front of a model without a Realtime API.
    fn local() -> (Door, String) {
        let cache = cache();
        let (door, links) = loopback(&cache, None, false);
        fs::remove_dir_all(cache).unwrap();
        assert!(links.network.is_none() && links.voice.is_none());
        (door, links.here)
    }

    /// What a model server at `address` offers, with one voice to ask for.
    fn offers(address: SocketAddr) -> Option<Api> {
        static RUNNER: std::sync::LazyLock<Arc<socket2::Socket>> = std::sync::LazyLock::new(|| {
            Arc::new(
                socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap(),
            )
        });
        Some(Api {
            address,
            reservation: Arc::downgrade(&RUNNER),
            runner_key: RUNNER_KEY.into(),
            voices: Some(VOICES.into()),
            share: None,
            profile: Profile {
                id: "kokoro:82m",
                tools: true,
                decision_model: false,
                beside: Beside::ALL,
            },
            confirms_idle: false,
            stuck: None,
        })
    }

    fn private_default(address: SocketAddr) -> Api {
        Api {
            voices: None,
            ..offers(address).unwrap()
        }
    }

    const RUNNER_KEY: &str = "private-runner-only";
    const VOICES: &str = r#"{"voices":[{"id":"default"}]}"#;

    #[test]
    fn gateway_workers_never_send_a_key_after_the_runner_releases_its_port() {
        // Keep a listener on the old address without a race to reclaim the port.
        let other = TcpListener::bind("127.0.0.1:0").unwrap();
        other.set_nonblocking(true).unwrap();
        let reservation = Arc::new(other.try_clone().unwrap().into());
        let mut api = offers(other.local_addr().unwrap()).unwrap();
        api.reservation = Arc::downgrade(&reservation);
        let cache = cache();
        let (door, links) = loopback(&cache, Some(api), true);
        fs::remove_dir_all(cache).unwrap();
        let link = &links.here;
        let host = address(link);
        let discover = || {
            let reply = request(
                link,
                &format!(
                    "GET /v1/capabilities HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {}\r\n\r\n",
                    key(link)
                ),
            );
            assert!(reply.starts_with("HTTP/1.1 200 "), "{reply}");
            serde_json::from_str::<serde_json::Value>(reply.split_once("\r\n\r\n").unwrap().1)
                .unwrap()
        };
        let live = discover();
        assert_eq!(live["state"], "idle");
        for operation in ["speech", "transcription", "realtime"] {
            assert_eq!(live[operation]["ready"], true);
        }
        let desk = door.desk.upgrade().unwrap();
        let _seat = desk.seat(true).unwrap();
        assert_eq!(discover()["state"], "busy");
        drop(reservation);
        let unavailable = discover();
        assert_eq!(unavailable["state"], "unavailable");
        for operation in ["speech", "transcription", "realtime"] {
            assert_eq!(unavailable[operation]["ready"], false);
        }
        let unauthenticated = request(
            link,
            &format!("GET /v1/capabilities HTTP/1.1\r\nHost: {host}\r\n\r\n"),
        );
        api_refusal(&unauthenticated, 401, "invalid_api_key");
        // A terminal shows the key, but a service only the path of its file.
        assert!(
            unauthenticated.contains("prints the key or, as a service, the path of its key file")
        );
        let bad_framing = request(
            link,
            &format!(
                "POST /v1/audio/speech HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {}\r\nContent-Length: invalid\r\n\r\n",
                key(link)
            ),
        );
        api_refusal(&bad_framing, 400, "invalid_request");
        let oversized = request(
            link,
            &format!(
                "POST /v1/audio/speech HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {}\r\nContent-Length: 65537\r\n\r\n",
                key(link)
            ),
        );
        api_refusal(&oversized, 413, "body_too_large");
        let phone = request(
            link,
            &format!(
                "GET /talk HTTP/1.1\r\n{}Authorization: Bearer {}\r\n\r\n",
                UPGRADE.replace("localhost", host),
                key(link)
            ),
        );
        api_refusal(&phone, 503, "runner_unavailable");
        for head in [
            format!("POST /v1/audio/speech HTTP/1.1\r\nHost: {host}\r\nContent-Length: 0\r\n"),
            format!(
                "GET /v1/realtime HTTP/1.1\r\n{}",
                UPGRADE.replace("localhost", host)
            ),
        ] {
            let reply = request(
                link,
                &format!("{head}Authorization: Bearer {}\r\n\r\n", key(link)),
            );
            api_refusal(&reply, 503, "runner_unavailable");
            assert_eq!(other.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
        }
    }

    /// A stand-in for a model server's Realtime API: it greets, then echoes.
    fn model_server() -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                thread::spawn(move || {
                    let mut socket = tungstenite::accept(stream).unwrap();
                    socket.send("created".into()).unwrap();
                    while let Ok(message) = socket.read() {
                        if message.is_text() {
                            socket.send(message).unwrap();
                        }
                    }
                });
            }
        });
        address
    }

    const SITE: Option<&str> = Some("https://page.test");
    const ROBOT: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 7);
    const WS: Robot = Robot::realtime(ROBOT, false);
    const WSS: Robot = Robot::realtime(ROBOT, true);
    const OTHER: Robot = Robot::realtime(Ipv4Addr::new(192, 168, 1, 8), false);
    const LAN: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 20);

    /// Exercise the real prompt, saved addresses and relay over loopback sockets. Only the
    /// two addresses normally reported by the accepted socket stand in for a private LAN.
    fn lan(cache: &Path, api: Option<Api>, require_key: bool) -> (Door, String) {
        lan_door(cache, api, require_key, false)
    }

    fn lan_door(
        cache: &Path,
        api: Option<Api>,
        require_key: bool,
        headless: bool,
    ) -> (Door, String) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let key = super::key(cache, false).unwrap();
        let link = format!("http://{}/#{key}", listener.local_addr().unwrap());
        let accept = |stream: TcpStream, desk: &Arc<Desk>| {
            let local = SocketAddr::from((LAN, stream.local_addr()?.port()));
            accept_from(stream, ROBOT.into(), local, desk)
        };
        let tls = Some(identity(cache, LAN, None).unwrap());
        let service = api.map_or(LIQUID, Service::Modular);
        let door = Door::listen(
            listener,
            cache,
            key,
            require_key,
            tls,
            service,
            accept,
            headless,
        )
        .unwrap();
        (door, link)
    }

    fn lan_tls(cache: &Path, link: &str) -> StreamOwned<rustls::ClientConnection, TcpStream> {
        let root = fs::read(cache.join(format!("serve/{LAN}/certificate.der"))).unwrap();
        let port = address(link).parse::<SocketAddr>().unwrap().port();
        client(&root, IpAddr::from(LAN).into(), port)
    }

    fn robot_stream(cache: &Path, link: &str, encrypted: bool) -> Box<dyn Stream> {
        if encrypted {
            Box::new(lan_tls(cache, link))
        } else {
            let stream = TcpStream::connect(address(link)).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            Box::new(stream)
        }
    }

    fn robot(cache: &Path, link: &str, encrypted: bool) -> tungstenite::Result<Socket> {
        let scheme = if encrypted { "wss" } else { "ws" };
        let url = format!("{scheme}://{}/v1/realtime", address(link));
        handshake(url, robot_stream(cache, link, encrypted))
    }

    fn remember_both(approvals: &Approvals) {
        for robot in [WS, WSS] {
            approvals
                .record(robot, Decision::Remember, || true)
                .unwrap();
        }
    }

    /// Connects as a robot or program would, with the key in the address or as an API key, or
    /// as a web page from `site`.
    fn realtime(
        link: &str,
        query: &str,
        bearer: Option<&str>,
        site: Option<&str>,
    ) -> tungstenite::Result<Page> {
        use tungstenite::client::IntoClientRequest;
        let url = format!("ws://{}/v1/realtime{query}", address(link));
        let mut request = url.into_client_request().unwrap();
        if let Some(bearer) = bearer {
            let value = format!("Bearer {bearer}").parse().unwrap();
            request.headers_mut().insert("Authorization", value);
        }
        if let Some(site) = site {
            request
                .headers_mut()
                .insert("Origin", site.parse().unwrap());
        }
        handshake(request, TcpStream::connect(address(link)).unwrap())
    }

    fn handshake<S: Read + Write>(
        request: impl tungstenite::client::IntoClientRequest,
        stream: S,
    ) -> tungstenite::Result<Page<S>> {
        tungstenite::client(request, stream)
            .map(|(socket, _)| socket)
            .map_err(|error| match error {
                tungstenite::HandshakeError::Failure(error) => error,
                tungstenite::HandshakeError::Interrupted(_) => unreachable!("blocking socket"),
            })
    }

    fn request(link: &str, text: &str) -> String {
        let stream = TcpStream::connect(address(link)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        exchange(stream, text)
    }

    fn exchange(mut stream: impl Stream, text: &str) -> String {
        // A refused request may be cut off while it is still being written.
        let _ = stream.write_all(text.as_bytes());
        let mut response = String::new();
        let _ = stream.read_to_string(&mut response);
        response
    }

    fn address(link: &str) -> &str {
        link.split('/').nth(2).unwrap()
    }

    fn key(link: &str) -> &str {
        link.split('#').nth(1).unwrap()
    }

    fn talk<S: Read + Write>(link: &str, key: &str, stream: S) -> tungstenite::Result<Page<S>> {
        handshake(format!("ws://{}/talk?key={key}", address(link)), stream)
    }

    fn plain(link: &str, key: &str) -> tungstenite::Result<Page> {
        talk(link, key, TcpStream::connect(address(link)).unwrap())
    }

    fn status<S>(result: tungstenite::Result<Page<S>>) -> u16 {
        match result {
            Err(tungstenite::Error::Http(response)) => response.status().as_u16(),
            other => panic!("Expected an HTTP refusal, got {:?}", other.map(drop)),
        }
    }

    /// Visits again until whoever held the seat has left it.
    fn once_free<S>(mut visit: impl FnMut() -> tungstenite::Result<Page<S>>) -> Page<S> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match visit() {
                Ok(visitor) => return visitor,
                refused => assert_eq!(status(refused), 409),
            }
            assert!(Instant::now() < deadline, "The seat was never freed");
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn question(door: &Door) -> (ThreadId, Robot) {
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(ask) = door.asks.next() {
                return ask;
            }
            assert!(Instant::now() < until, "Nobody was asked");
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn queue_robot(door: &Door, robot: Robot) -> Receiver<Option<Arc<Approval>>> {
        let (answer, replies) = mpsc::channel();
        assert!(door.asks.join(
            robot,
            Waiter {
                until: Instant::now() + Duration::from_secs(5),
                connected: Box::new(|| true),
                answer,
            },
        ));
        replies
    }

    /// Adds a connection that waits for `robot` until the returned flag is cleared, if
    /// there is room for it.
    fn hold_question(asks: &Prompts, robot: Robot) -> Option<Arc<AtomicBool>> {
        let (answer, _) = mpsc::channel();
        let connected = Arc::new(AtomicBool::new(true));
        let held = connected.clone();
        let waiter = Waiter {
            until: Instant::now() + Duration::from_secs(5),
            connected: Box::new(move || held.load(Ordering::SeqCst)),
            answer,
        };
        asks.join(robot, waiter).then_some(connected)
    }

    /// Remembers the robot in `ask` while another process has the cache, so that the decision
    /// is still being saved when `meanwhile` runs.
    fn saving<T: Send>(
        door: &Door,
        cache: &Path,
        ask: (ThreadId, Robot),
        stopped: &AtomicBool,
        meanwhile: impl FnOnce(&Prompts) -> T + Send,
    ) -> T {
        let lock = hold(&cache.join("serve")).unwrap();
        let asks = &*door.asks;
        thread::scope(|scope| {
            let others = scope.spawn(move || {
                // An answered question is no longer the next one. Its save waits for the lock.
                let until = Instant::now() + Duration::from_secs(5);
                while asks.next() == Some(ask) {
                    assert!(Instant::now() < until, "The question was not answered");
                    thread::sleep(Duration::from_millis(2));
                }
                let result = meanwhile(asks);
                drop(lock);
                result
            });
            door.settle(ask, stopped, || Ok(Some(Decision::Remember)))
                .unwrap();
            others.join().unwrap()
        })
    }

    /// Visits without the key while the person answers as `decide` says, when asked.
    fn asking<T: Send>(
        door: &Door,
        decide: impl FnOnce() -> Result<Option<Decision>>,
        visit: impl FnOnce() -> T + Send,
    ) -> T {
        thread::scope(|scope| {
            let visitor = scope.spawn(visit);
            let ask = question(door);
            assert_eq!(ask.1.peer(), ROBOT);
            door.settle(ask, &AtomicBool::new(false), decide).unwrap();
            visitor.join().unwrap()
        })
    }

    fn wait(door: &Door) -> Remote {
        door.next_guest(&AtomicBool::new(false), || Ok(()))
            .unwrap()
            .unwrap()
            .start()
            .0
    }

    #[test]
    fn serve_can_require_the_api_key_even_offline() {
        use clap::Parser;
        let parse = |flags: &str| {
            let line = format!("boubou serve {} {flags}", crate::profiles::DEFAULT.id);
            let cli = crate::Cli::try_parse_from(line.split_whitespace()).unwrap();
            let Some(crate::Action::Serve {
                door,
                offline,
                pipeline,
                ..
            }) = cli.command
            else {
                unreachable!()
            };
            assert!(pipeline.is_empty());
            if offline { door.offline() } else { door }
        };
        assert!(!parse("--local").require_key);
        assert!(parse("--local --require-key").require_key);
        let offline = parse("--require-key --offline");
        assert!(offline.require_key && offline.self_signed && !offline.local);
        assert!(!parse("--offline").require_key);
        assert_eq!(parse("").command_flags(false), "");
        for flags in [
            "--local --require-key",
            "--port 4242 --local --require-key --offline",
            "--require-key --self-signed",
            "--headless",
            "--port 4242 --require-key --headless --offline",
            "--headless --lan --self-signed",
        ] {
            let shown = parse(flags).command_flags(flags.contains("--offline"));
            assert_eq!(shown, format!(" {flags}"));
        }
        // The network is opt-in for a service and never for a computer-only one.
        for flags in ["--lan", "--lan --local", "--headless --lan --local"] {
            let line = format!("boubou serve {} {flags}", crate::profiles::DEFAULT.id);
            let error = crate::Cli::try_parse_from(line.split_whitespace()).err();
            assert!(error.is_some(), "{flags}");
        }
    }

    #[test]
    fn transcription_only_gateway_preserves_access_and_relays_uploads() {
        for has_voices in [false, true] {
            let runner = TcpListener::bind("127.0.0.1:0").unwrap();
            runner.set_nonblocking(true).unwrap();
            let reservation = Arc::new(socket2::Socket::from(runner.try_clone().unwrap()));
            let mut api = offers(runner.local_addr().unwrap()).unwrap();
            api.reservation = Arc::downgrade(&reservation);
            api.voices = has_voices.then(|| VOICES.to_owned());
            api.profile.id = "qwen3-tts:0.6b-customvoice-whisper";
            let cache = cache();
            let (door, links) = Door::bind(
                0,
                &cache,
                None,
                Service::Transcription(api, TranscriptionBackend::Whisper),
                None,
                true,
                true,
            )
            .unwrap();
            let link = &links.here;
            let public_key = key(link);
            let host = address(link);
            let get = |path: &str| {
                request(
                    link,
                    &format!(
                        "GET {path} HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {public_key}\r\n\r\n"
                    ),
                )
            };
            let json = |response: &str| -> serde_json::Value {
                assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
                serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap()
            };
            assert_eq!(
                json(&get("/v1/capabilities")),
                serde_json::json!({
                    "object": "boubou.capabilities", "api_version": 1, "state": "idle",
                    "profile": "modular", "profile_id": "qwen3-tts:0.6b-customvoice-whisper",
                    "model": MODEL,
                    "components": {"stt": "whisper-large-v3-turbo", "llm": null, "tts": null},
                    "transcription": {
                        "ready": true, "input_formats": ["wav", "flac", "ogg", "mp3"],
                        "formats": ["json", "text", "verbose_json"], "stream": false,
                        "language_hint": true,
                        "language_codes": crate::modular::LANGUAGES.map(|(code, _)| code).as_slice(),
                        "max_file_bytes": MAX_FILE_BYTES,
                        "max_body_bytes": upload::MAX_TRANSCRIPTION_BODY, "max_seconds": MAX_SECONDS
                    },
                    "queue": {"max_waiters": MAX_WAITING, "max_wait_seconds": QUEUE_WAIT.as_secs()},
                    "speech": null, "realtime": null
                })
            );
            assert_eq!(
                json(&get("/v1/models")),
                serde_json::json!({"object": "list", "data": [
                    {"id": MODEL, "object": "model", "created": 0, "owned_by": "boubou"}
                ]})
            );

            let desk = door.desk.upgrade().unwrap();
            let seat = desk.seat(true).unwrap();
            for (method, path, extra) in [
                ("GET", "/v1/audio/voices", ""),
                ("POST", "/v1/audio/speech", "Content-Length: invalid\r\n"),
                ("GET", "/v1/realtime", UPGRADE),
            ] {
                let headers = if path == "/v1/realtime" {
                    extra.replace("localhost", host)
                } else {
                    format!("Host: {host}\r\n{extra}")
                };
                for (credential, status, code) in [
                    ("wrong", 401, "invalid_api_key"),
                    (public_key, 400, "unsupported_profile"),
                ] {
                    let response = request(
                        link,
                        &format!(
                            "{method} {path} HTTP/1.1\r\n{headers}Authorization: Bearer {credential}\r\n\r\n"
                        ),
                    );
                    api_refusal(&response, status, code);
                    if status == 400 {
                        assert!(
                            response.contains("only supports file transcription"),
                            "{response}"
                        );
                    }
                }
            }
            let malformed = request(
                link,
                &format!(
                    "GET /v1/realtime HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer wrong\r\n\r\n"
                ),
            );
            api_refusal(&malformed, 400, "invalid_request");
            let unauthorized = request(
                link,
                &format!(
                    "POST /v1/audio/transcriptions HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer wrong\r\nContent-Length: 0\r\n\r\n"
                ),
            );
            api_refusal(&unauthorized, 401, "invalid_api_key");
            assert!(request(link, "GET / HTTP/1.1\r\n\r\n").starts_with("HTTP/1.1 404 "));
            let talk = format!("GET /talk?key={public_key} HTTP/1.1\r\n{UPGRADE}\r\n");
            assert!(request(link, &talk).starts_with("HTTP/1.1 404 "));
            assert_eq!(runner.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
            drop(seat);
            drop(desk);

            let (sent, received) = mpsc::channel();
            let worker = thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(5);
                let mut stream = loop {
                    match runner.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error)
                            if error.kind() == ErrorKind::WouldBlock
                                && Instant::now() < deadline =>
                        {
                            thread::sleep(Duration::from_millis(10));
                        }
                        Err(error) => panic!("fake runner accept failed: {error}"),
                    }
                };
                stream.set_nonblocking(false).unwrap();
                sent.send(fixed_post(&stream)).unwrap();
                stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 13\r\nConnection: close\r\n\r\n{\"text\":\"ok\"}").unwrap();
            });
            let body = "--b\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.wav\"\r\n\r\nabc\r\n--b--\r\n";
            let response = request(
                link,
                &format!(
                    "POST /v1/audio/transcriptions HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {public_key}\r\nContent-Type: multipart/form-data; boundary=b\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                ),
            );
            assert_eq!(json(&response), serde_json::json!({"text": "ok"}));
            let upstream =
                String::from_utf8(received.recv_timeout(Duration::from_secs(5)).unwrap()).unwrap();
            assert!(upstream.contains(&format!("Boubou-Runner-Key: {RUNNER_KEY}\r\n")));
            assert!(!upstream.contains(public_key));
            assert!(!upstream.to_ascii_lowercase().contains("authorization:"));
            assert!(upstream.ends_with(body));
            worker.join().unwrap();
            drop(door);
            drop(reservation);
            fs::remove_dir_all(cache).unwrap();
        }
    }

    #[test]
    fn speech_only_gateway_preserves_access_and_relays_speech() {
        let runner = TcpListener::bind("127.0.0.1:0").unwrap();
        runner.set_nonblocking(true).unwrap();
        let reservation = Arc::new(socket2::Socket::from(runner.try_clone().unwrap()));
        let catalog = r#"{"voices":[{"id":"default","name":"Alba","languages":[{"code":"en","title":"English"}]}]}"#;
        let mut api = offers(runner.local_addr().unwrap()).unwrap();
        api.reservation = Arc::downgrade(&reservation);
        api.voices = Some(catalog.into());
        api.profile.id = crate::modular::POCKET_SPEECH_PROFILE;
        let cache = cache();
        let (door, links) =
            Door::bind(0, &cache, None, Service::Speech(api), None, true, true).unwrap();
        let link = &links.here;
        let public_key = key(link);
        let host = address(link);
        let get = |path: &str| {
            request(
                link,
                &format!(
                    "GET {path} HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {public_key}\r\n\r\n"
                ),
            )
        };
        let json = |response: &str| -> serde_json::Value {
            assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
            serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap()
        };
        let capabilities = json(&get("/v1/capabilities"));
        assert_eq!(
            capabilities["components"],
            serde_json::json!({"stt": null, "llm": null, "tts": crate::modular::POCKET_SPEECH_PROFILE})
        );
        assert_eq!(capabilities["transcription"], serde_json::Value::Null);
        assert_eq!(capabilities["realtime"], serde_json::Value::Null);
        assert_eq!(
            capabilities["speech"],
            serde_json::json!({
                "ready": true, "formats": ["wav", "pcm"], "sample_rate_hz": 24000,
                "stream": true, "strict_voice": true, "voice_selection": false,
                "default_voice": "default", "max_input_chars": MAX_INPUT_CHARS,
                "max_body_bytes": upload::MAX_SPEECH_BODY
            })
        );
        assert_eq!(
            capabilities["queue"],
            serde_json::json!({"max_waiters": MAX_WAITING, "max_wait_seconds": QUEUE_WAIT.as_secs()})
        );
        assert_eq!(
            json(&get("/v1/audio/voices")),
            serde_json::from_str::<serde_json::Value>(catalog).unwrap()
        );
        assert_eq!(json(&get("/v1/models"))["data"][0]["id"], MODEL);
        for (method, path, extra) in [
            (
                "POST",
                "/v1/audio/transcriptions",
                "Content-Length: invalid\r\n",
            ),
            ("GET", "/v1/realtime", UPGRADE),
        ] {
            let headers = if path == "/v1/realtime" {
                extra.replace("localhost", host)
            } else {
                format!("Host: {host}\r\n{extra}")
            };
            for (credential, status, code) in [
                ("wrong", 401, "invalid_api_key"),
                (public_key, 400, "unsupported_profile"),
            ] {
                let response = request(
                    link,
                    &format!(
                        "{method} {path} HTTP/1.1\r\n{headers}Authorization: Bearer {credential}\r\n\r\n"
                    ),
                );
                api_refusal(&response, status, code);
            }
        }
        let unauthorized = request(
            link,
            &format!(
                "POST /v1/audio/speech HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer wrong\r\nContent-Length: 0\r\n\r\n"
            ),
        );
        api_refusal(&unauthorized, 401, "invalid_api_key");
        assert!(request(link, "GET / HTTP/1.1\r\n\r\n").starts_with("HTTP/1.1 404 "));
        assert_eq!(runner.accept().unwrap_err().kind(), ErrorKind::WouldBlock);

        let (sent, received) = mpsc::channel();
        let worker = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut stream = loop {
                match runner.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error)
                        if error.kind() == ErrorKind::WouldBlock && Instant::now() < deadline =>
                    {
                        thread::sleep(Duration::from_millis(10))
                    }
                    Err(error) => panic!("fake runner accept failed: {error}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            sent.send(fixed_post(&stream)).unwrap();
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\npcm")
                .unwrap();
        });
        let body = r#"{"input":"Hello.","voice":"default"}"#;
        let response = request(
            link,
            &format!(
                "POST /v1/audio/speech HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {public_key}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ),
        );
        assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
        assert!(response.ends_with("pcm"));
        let upstream =
            String::from_utf8(received.recv_timeout(Duration::from_secs(5)).unwrap()).unwrap();
        assert!(upstream.contains(&format!("Boubou-Runner-Key: {RUNNER_KEY}\r\n")));
        assert!(!upstream.contains(public_key));
        assert!(!upstream.to_ascii_lowercase().contains("authorization:"));
        assert!(upstream.ends_with(body));
        worker.join().unwrap();
        drop(door);
        drop(reservation);
        fs::remove_dir_all(cache).unwrap();
    }

    #[test]
    fn linux_combined_public_discovery_advertises_parakeet() {
        let speech_runner = TcpListener::bind("127.0.0.1:0").unwrap();
        let stt_runner = TcpListener::bind("127.0.0.1:0").unwrap();
        let speech_reservation =
            Arc::new(socket2::Socket::from(speech_runner.try_clone().unwrap()));
        let stt_reservation = Arc::new(socket2::Socket::from(stt_runner.try_clone().unwrap()));
        let mut speech = offers(speech_runner.local_addr().unwrap()).unwrap();
        speech.reservation = Arc::downgrade(&speech_reservation);
        speech.profile.id = crate::modular::POCKET_SPEECH_PROFILE;
        speech.voices = Some(crate::modular::voices(speech.profile.id, None));
        let mut transcription = offers(stt_runner.local_addr().unwrap()).unwrap();
        transcription.reservation = Arc::downgrade(&stt_reservation);
        transcription.profile.id = crate::modular::POCKET_SPEECH_PROFILE;
        let cache = cache();
        let (door, links) = Door::bind(
            0,
            &cache,
            None,
            Service::SpeechTranscription {
                speech,
                transcription,
                backend: TranscriptionBackend::Parakeet,
            },
            None,
            true,
            true,
        )
        .unwrap();
        let link = &links.here;
        let public_key = key(link);
        let response = request(
            link,
            &format!("GET /v1/capabilities HTTP/1.1\r\nAuthorization: Bearer {public_key}\r\n\r\n"),
        );
        assert!(response.starts_with("HTTP/1.1 200 "));
        let result: serde_json::Value =
            serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(result["components"]["stt"], "parakeet-tdt-0.6b-v3");
        assert_eq!(
            result["components"]["tts"],
            crate::modular::POCKET_SPEECH_PROFILE
        );
        assert!(result["components"]["llm"].is_null());
        assert_eq!(result["speech"]["ready"], true);
        assert_eq!(result["transcription"]["ready"], true);
        assert!(result["realtime"].is_null());
        drop(door);
        fs::remove_dir_all(cache).unwrap();
    }

    #[test]
    fn speech_transcription_gateway_routes_to_distinct_private_runners() {
        let speech_runner = TcpListener::bind("127.0.0.1:0").unwrap();
        let transcription_runner = TcpListener::bind("127.0.0.1:0").unwrap();
        let headless_cache = cache();
        let options = Options {
            port: 0,
            local: false,
            require_key: false,
            self_signed: false,
            headless: false,
            lan: false,
            wyoming_port: None,
            beside: Beside::ALL,
        };
        let headless_door = Door::open(
            &options,
            &headless_cache,
            Service::SpeechTranscription {
                speech: offers(speech_runner.local_addr().unwrap()).unwrap(),
                transcription: offers(transcription_runner.local_addr().unwrap()).unwrap(),
                backend: TranscriptionBackend::Whisper,
            },
        )
        .unwrap();
        assert!(headless_door.headless);
        assert!(!headless_door.approvals_active);
        drop(headless_door);
        fs::remove_dir_all(headless_cache).unwrap();
        speech_runner.set_nonblocking(true).unwrap();
        transcription_runner.set_nonblocking(true).unwrap();
        let speech_reservation =
            Arc::new(socket2::Socket::from(speech_runner.try_clone().unwrap()));
        let transcription_reservation = Arc::new(socket2::Socket::from(
            transcription_runner.try_clone().unwrap(),
        ));
        let mut speech = offers(speech_runner.local_addr().unwrap()).unwrap();
        speech.reservation = Arc::downgrade(&speech_reservation);
        speech.runner_key = "speech-private".into();
        speech.profile.id = crate::modular::POCKET_SPEECH_PROFILE;
        speech.voices = Some(crate::modular::voices(speech.profile.id, None));
        let mut transcription = offers(transcription_runner.local_addr().unwrap()).unwrap();
        transcription.reservation = Arc::downgrade(&transcription_reservation);
        transcription.runner_key = "transcription-private".into();
        transcription.profile.id = crate::modular::WHISPER_PROFILE;
        let cache = cache();
        let (door, links) = Door::bind(
            0,
            &cache,
            None,
            Service::SpeechTranscription {
                speech,
                transcription,
                backend: TranscriptionBackend::Whisper,
            },
            None,
            true,
            true,
        )
        .unwrap();
        let link = &links.here;
        let public_key = key(link);
        let host = address(link);
        let discovery = request(
            link,
            &format!(
                "GET /v1/capabilities HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {public_key}\r\n\r\n"
            ),
        );
        assert!(discovery.starts_with("HTTP/1.1 200 "));
        let capabilities: serde_json::Value =
            serde_json::from_str(discovery.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(capabilities["state"], "idle");
        assert_eq!(capabilities["speech"]["ready"], true);
        assert_eq!(capabilities["transcription"]["ready"], true);
        assert_eq!(capabilities["components"]["stt"], "whisper-large-v3-turbo");
        assert_eq!(
            capabilities["components"]["tts"],
            crate::modular::POCKET_SPEECH_PROFILE
        );
        assert!(capabilities["components"]["llm"].is_null());
        assert!(capabilities["realtime"].is_null());
        let voices = request(
            link,
            &format!(
                "GET /v1/audio/voices HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {public_key}\r\n\r\n"
            ),
        );
        assert!(voices.starts_with("HTTP/1.1 200 "));
        let catalog: serde_json::Value =
            serde_json::from_str(voices.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(catalog["voices"][0]["id"], "default");
        let models = request(
            link,
            &format!(
                "GET /v1/models HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {public_key}\r\n\r\n"
            ),
        );
        let models: serde_json::Value =
            serde_json::from_str(models.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(models["data"][0]["id"], MODEL);
        for path in ["/v1/audio/speech", "/v1/audio/transcriptions"] {
            let response = request(
                link,
                &format!(
                    "POST {path} HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer wrong\r\nContent-Length: 0\r\n\r\n"
                ),
            );
            api_refusal(&response, 401, "invalid_api_key");
        }
        let response = request(
            link,
            &format!(
                "GET /v1/realtime HTTP/1.1\r\n{}Authorization: Bearer wrong\r\n\r\n",
                UPGRADE.replace("localhost", host)
            ),
        );
        api_refusal(&response, 401, "invalid_api_key");
        let response = request(
            link,
            &format!(
                "GET /v1/realtime HTTP/1.1\r\n{}Authorization: Bearer {public_key}\r\n\r\n",
                UPGRADE.replace("localhost", host)
            ),
        );
        assert!(request(link, "GET / HTTP/1.1\r\n\r\n").starts_with("HTTP/1.1 404 "));
        let talk = format!("GET /talk?key={public_key} HTTP/1.1\r\n{UPGRADE}\r\n");
        assert!(request(link, &talk).starts_with("HTTP/1.1 404 "));
        api_refusal(&response, 400, "unsupported_profile");
        assert_eq!(
            speech_runner.accept().unwrap_err().kind(),
            ErrorKind::WouldBlock
        );
        assert_eq!(
            transcription_runner.accept().unwrap_err().kind(),
            ErrorKind::WouldBlock
        );

        for (runner, path, body, content_type, private_key) in [
            (
                speech_runner,
                "/v1/audio/speech",
                r#"{"input":"Hello."}"#,
                "application/json",
                "speech-private",
            ),
            (
                transcription_runner,
                "/v1/audio/transcriptions",
                "--b\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.wav\"\r\n\r\nabc\r\n--b--\r\n",
                "multipart/form-data; boundary=b",
                "transcription-private",
            ),
        ] {
            let (sent, received) = mpsc::channel();
            let worker = thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(5);
                let mut stream = loop {
                    match runner.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error)
                            if error.kind() == ErrorKind::WouldBlock
                                && Instant::now() < deadline =>
                        {
                            thread::sleep(Duration::from_millis(10))
                        }
                        Err(error) => panic!("fake runner accept failed: {error}"),
                    }
                };
                stream.set_nonblocking(false).unwrap();
                sent.send(fixed_post(&stream)).unwrap();
                stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .unwrap();
            });
            let response = request(
                link,
                &format!(
                    "POST {path} HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {public_key}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                ),
            );
            assert!(response.starts_with("HTTP/1.1 200 "));
            let upstream =
                String::from_utf8(received.recv_timeout(Duration::from_secs(5)).unwrap()).unwrap();
            assert!(upstream.starts_with(&format!("POST {path} ")));
            assert!(upstream.contains(&format!("Boubou-Runner-Key: {private_key}\r\n")));
            assert!(!upstream.contains(public_key));
            assert!(!upstream.to_ascii_lowercase().contains("authorization:"));
            assert!(upstream.ends_with(body));
            worker.join().unwrap();
        }
        drop(door);
        drop(speech_reservation);
        drop(transcription_reservation);
        fs::remove_dir_all(cache).unwrap();
    }

    #[test]
    fn speech_only_open_uses_headless_lifecycle_without_flag() {
        let runner = TcpListener::bind("127.0.0.1:0").unwrap();
        let cache = cache();
        let options = Options {
            port: 0,
            local: false,
            require_key: false,
            self_signed: false,
            headless: false,
            lan: false,
            wyoming_port: None,
            beside: Beside::ALL,
        };
        let service = Service::Speech(offers(runner.local_addr().unwrap()).unwrap());
        let door = Door::open(&options, &cache, service).unwrap();
        assert!(door.headless);
        assert!(!door.approvals_active);
        drop(door);
        fs::remove_dir_all(cache).unwrap();
    }

    #[test]
    fn transcription_only_open_uses_headless_lifecycle_without_flag() {
        let runner = TcpListener::bind("127.0.0.1:0").unwrap();
        let cache = cache();
        let options = Options {
            port: 0,
            local: false,
            require_key: false,
            self_signed: false,
            headless: false,
            lan: false,
            wyoming_port: None,
            beside: Beside::ALL,
        };
        let service = Service::Transcription(
            offers(runner.local_addr().unwrap()).unwrap(),
            TranscriptionBackend::Whisper,
        );
        let door = Door::open(&options, &cache, service).unwrap();
        assert!(door.headless);
        assert!(!door.approvals_active);
        let stopped = AtomicBool::new(false);
        let result = door.wait(&stopped, || {
            stopped.store(true, Ordering::SeqCst);
            Ok(())
        });
        assert!(result.unwrap().is_none());
        assert!(cache.join("serve/key").is_file());
        drop(door);
        fs::remove_dir_all(cache).unwrap();
    }

    #[test]
    fn a_service_offers_the_api_on_loopback_without_a_terminal_or_the_phone_page() {
        let cache = cache();
        let runner = TcpListener::bind("127.0.0.1:0").unwrap();
        let service = Service::Modular(offers(runner.local_addr().unwrap()).unwrap());
        let (door, links) = Door::bind(0, &cache, None, service, None, false, true).unwrap();
        assert!(links.network.is_none());
        let link = &links.here;
        let key = key(link);
        assert!(request(link, "GET / HTTP/1.1\r\n\r\n").starts_with("HTTP/1.1 404 "));
        let talk = format!("GET /talk?key={key} HTTP/1.1\r\n{UPGRADE}\r\n");
        assert!(request(link, &talk).starts_with("HTTP/1.1 404 "));
        let models = format!("GET /v1/models HTTP/1.1\r\nAuthorization: Bearer {key}\r\n\r\n");
        assert!(request(link, &models).starts_with("HTTP/1.1 200 "));
        // With no terminal to read, the wait keeps the model alive until a stop request.
        let stopped = AtomicBool::new(false);
        let mut ticks = 0;
        let waited = door.wait(&stopped, || {
            ticks += 1;
            stopped.store(ticks == 3, Ordering::SeqCst);
            Ok(())
        });
        assert!(waited.unwrap().is_none() && ticks == 3);
        let stored = cache.join("serve/key");
        let ready = links.ready("kokoro:82m", None, &cache);
        let expected = format!(
            "Ready. Serving kokoro:82m at {}. Apps read the API key from {}.",
            links.api_here,
            stored.display()
        );
        assert_eq!(ready, expected);
        assert!(!ready.contains(key));
        drop(door);

        // On the network it adds the HTTPS address and the certificate that apps there trust.
        let lan = Ipv4Addr::LOCALHOST;
        let service = Service::Modular(offers(runner.local_addr().unwrap()).unwrap());
        let (_door, links) = Door::bind(0, &cache, Some(lan), service, None, false, true).unwrap();
        assert!(links.bare.is_none() && links.fallback.is_none());
        let own = cache.join(format!("serve/{lan}/certificate.der"));
        assert!(own.is_file());
        let ready = links.ready("kokoro:82m", Some(lan), &cache);
        let expected = format!(
            "Ready. Serving kokoro:82m at {} and {}, with the certificate in {}. Apps read the API key from {}.",
            links.api_here,
            links.api_elsewhere,
            own.display(),
            stored.display()
        );
        assert_eq!(ready, expected);
        assert!(links.api_elsewhere.starts_with("https://") && !ready.contains(key));
        fs::remove_dir_all(cache).unwrap();
    }

    #[test]
    fn a_stalled_holder_of_the_key_folder_names_one_step() {
        let cache = cache();
        let folder = cache.join("serve");
        let lock = hold(&folder).unwrap();
        let started = Instant::now();
        let error = super::key(&cache, true).unwrap_err();
        assert!(started.elapsed() >= HOLDING);
        assert!(started.elapsed() < HOLDING + Duration::from_secs(1));
        assert_eq!(
            format!("{error:#}"),
            format!(
                "Stop the other Boubou that uses {}, then retry. It has kept that folder locked for 1 seconds.",
                folder.display()
            )
        );
        // The certificate's folder too, with no second step that would delete a live folder.
        let address = cache.join("serve/127.0.0.1");
        let certificate = hold(&address).unwrap();
        let error = Door::bind(
            0,
            &cache,
            Some(Ipv4Addr::LOCALHOST),
            LIQUID,
            None,
            false,
            false,
        )
        .err()
        .unwrap();
        assert!(
            format!("{error:#}").starts_with(&format!(
                "Stop the other Boubou that uses {}",
                address.display()
            )),
            "{error:#}"
        );
        drop(certificate);
        // A short hold, like another start writing its files, only delays the key.
        let release = std::thread::spawn(move || {
            std::thread::sleep(HOLDING / 4);
            drop(lock);
        });
        super::key(&cache, true).unwrap();
        release.join().unwrap();
        fs::remove_dir_all(cache).unwrap();
    }

    #[test]
    fn a_damaged_key_file_names_one_step() {
        use std::os::unix::fs::PermissionsExt;
        let cache = cache();
        let stored = cache.join("serve/key");
        let step = format!(
            "The key in {} is damaged. Delete that file and retry.",
            stored.display()
        );
        super::key(&cache, true).unwrap();
        let hex = "0123456789abcdef".repeat(2);
        for content in [&b"short"[..], &[b'z'; 32], &[0xff; 32]] {
            fs::write(&stored, content).unwrap();
            for owner_only in [false, true] {
                let error = super::key(&cache, owner_only).unwrap_err();
                assert_eq!(format!("{error:#}"), step);
            }
        }
        fs::write(&stored, format!("{hex}\n")).unwrap();
        assert_eq!(super::key(&cache, true).unwrap(), hex);
        // Something that cannot be read as a file at all.
        fs::remove_file(&stored).unwrap();
        fs::create_dir(&stored).unwrap();
        fs::set_permissions(&stored, fs::Permissions::from_mode(0o700)).unwrap();
        for owner_only in [false, true] {
            let error = super::key(&cache, owner_only).unwrap_err();
            assert!(format!("{error:#}").starts_with(&step), "{error:#}");
        }
        fs::remove_dir_all(cache).unwrap();
    }

    #[test]
    fn a_key_file_without_read_access_is_not_called_damaged() {
        use std::os::unix::fs::PermissionsExt;
        // Root can read every file.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let cache = cache();
        let made = super::key(&cache, true).unwrap();
        let stored = cache.join("serve/key");
        fs::set_permissions(&stored, fs::Permissions::from_mode(0o000)).unwrap();
        for owner_only in [false, true] {
            let error = super::key(&cache, owner_only).unwrap_err();
            assert_eq!(
                error.to_string(),
                format!(
                    "Boubou cannot read the key in {}. Make sure the user running Boubou owns \
                     that file and has read access to it, then retry.",
                    stored.display()
                )
            );
        }
        fs::set_permissions(&stored, fs::Permissions::from_mode(0o600)).unwrap();
        // Another user can own the lock beside the key, or the whole folder. The early check
        // reports both.
        let folder = cache.join("serve");
        let options = Options {
            port: 0,
            local: true,
            require_key: false,
            self_signed: true,
            headless: true,
            lan: false,
            wyoming_port: None,
            beside: Beside::ALL,
        };
        for (path, usual) in [(folder.join("lock"), 0o600), (folder.clone(), 0o700)] {
            fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
            let error = options.check(&cache, true).unwrap_err();
            fs::set_permissions(&path, fs::Permissions::from_mode(usual)).unwrap();
            assert_eq!(
                error.to_string(),
                format!(
                    "Boubou cannot use the folder {}. Make sure the user running Boubou owns \
                     that folder and everything in it, then retry.",
                    folder.display()
                )
            );
        }
        assert_eq!(super::key(&cache, true).unwrap(), made);
        fs::remove_dir_all(cache).unwrap();
    }

    #[test]
    fn a_service_refuses_a_key_file_that_other_users_can_read() {
        use std::os::unix::fs::PermissionsExt;
        let cache = cache();
        let made = super::key(&cache, true).unwrap();
        let stored = cache.join("serve/key");
        assert_eq!(
            fs::metadata(&stored).unwrap().permissions().mode() & 0o777,
            0o600
        );
        fs::set_permissions(&stored, fs::Permissions::from_mode(0o644)).unwrap();
        let error = super::key(&cache, true).unwrap_err().to_string();
        assert!(
            error.contains(&format!("chmod 600 {}", stored.display())),
            "{error}"
        );
        assert!(!error.contains(&made));
        // An interactive start prints the key anyway, so it does not insist.
        assert_eq!(super::key(&cache, false).unwrap(), made);
        fs::remove_dir_all(cache).unwrap();
    }

    #[test]
    fn the_page_is_public_and_everything_else_is_missing() {
        let (_door, link) = local();
        let page = request(&link, "GET / HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(page.starts_with("HTTP/1.1 200 OK\r\n"), "{page}");
        assert!(page.contains("Cache-Control: no-store"));
        assert!(page.ends_with(PAGE));
        assert!(!page.contains(key(&link)), "The key stays in the link");
        let mut picture = TcpStream::connect(address(&link)).unwrap();
        picture
            .write_all(b"GET /character.webp HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let mut answer = Vec::new();
        picture.read_to_end(&mut answer).unwrap();
        let (head, body) = answer.split_at(answer.len() - CHARACTER.len());
        let head = String::from_utf8_lossy(head);
        assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
        assert!(head.contains("Content-Type: image/webp\r\n"), "{head}");
        assert_eq!(body, CHARACTER);
        assert!(CHARACTER.starts_with(b"RIFF") && &CHARACTER[8..12] == b"WEBP");
        assert!(PAGE.contains("'/character.webp'"));
        let mut icon = TcpStream::connect(address(&link)).unwrap();
        icon.write_all(b"GET /icon.png HTTP/1.1\r\n\r\n").unwrap();
        let mut answer = Vec::new();
        icon.read_to_end(&mut answer).unwrap();
        assert!(answer.starts_with(b"HTTP/1.1 200 OK\r\nContent-Type: image/png\r\n"));
        assert!(answer.ends_with(ICON) && ICON.starts_with(b"\x89PNG"));
        assert!(PAGE.contains(r#"<link rel="icon" href="/icon.png">"#));
        for other in [
            "GET /talk HTTP/1.1\r\n\r\n",
            "POST / HTTP/1.1\r\n\r\n",
            "GET /favicon.ico HTTP/1.1\r\n\r\n",
        ] {
            assert!(
                request(&link, other).starts_with("HTTP/1.1 404 "),
                "{other}"
            );
        }
        let unfinished = format!("GET / HTTP/1.1\r\nCookie: {}", "x".repeat(9000));
        api_refusal(&request(&link, &unfinished), 400, "invalid_request");
    }

    #[test]
    fn only_the_key_opens_the_seat_and_one_browser_holds_it() {
        let (door, link) = local();
        let key = key(&link);
        assert_eq!(key.len(), 32);
        assert_ne!(key, self::key(&local().1));
        for wrong in [
            "",
            "0",
            &key[1..],
            &format!("{key}0"),
            &key.replace(&key[..1], "g"),
        ] {
            assert_eq!(status(plain(&link, wrong)), 404, "{wrong:?}");
        }

        let mut first = plain(&link, key).unwrap();
        let mut remote = wait(&door);
        assert_eq!(status(plain(&link, key)), 409);
        remote.enqueue(&[1, 2, 3]).unwrap();
        assert_eq!(
            first.read().unwrap().into_data().as_ref(),
            [1, 0, 2, 0, 3, 0]
        );

        // The seat frees once the first browser's connection has ended.
        first.close(None).unwrap();
        let _second = once_free(|| plain(&link, key));
        assert!(remote.left());
        assert!(!wait(&door).left());
    }

    #[test]
    fn the_page_opened_at_this_computers_address_talks_without_the_key() {
        let (door, link) = local();
        let port = address(&link).rsplit_once(':').unwrap().1;
        let visit = |host: &str, origin: Option<&str>| {
            use tungstenite::client::IntoClientRequest;
            let url = format!("ws://{}/talk", address(&link));
            let mut request = url.into_client_request().unwrap();
            request.headers_mut().insert("Host", host.parse().unwrap());
            if let Some(origin) = origin {
                request
                    .headers_mut()
                    .insert("Origin", origin.parse().unwrap());
            }
            handshake(request, TcpStream::connect(address(&link)).unwrap())
        };
        let here = format!("localhost:{port}");
        for (host, origin) in [
            // A request that names no origin, as programs send, still needs the key here.
            (here.as_str(), None),
            (&here, Some("https://page.test")),
            (&here, Some("http://localhost:1")),
            (&here, Some(&format!("https://{here}")[..])),
            // A site whose name leads here names itself, not this computer.
            (
                &format!("page.test:{port}"),
                Some(&format!("http://page.test:{port}")[..]),
            ),
            ("localhost:1", Some("http://localhost:1")),
        ] {
            assert_eq!(status(visit(host, origin)), 404, "{host} {origin:?}");
        }
        let mut page = visit(&here, Some(&format!("http://{here}"))).unwrap();
        let mut remote = wait(&door);
        remote.enqueue(&[1]).unwrap();
        assert_eq!(page.read().unwrap().into_data().as_ref(), [1, 0]);
        page.close(None).unwrap();
        let address = address(&link);
        let _again = once_free(|| visit(address, Some(&format!("http://{address}"))));
        assert!(PAGE.contains("/talk${key ? `?key=${key}` : ''}"));
    }

    #[test]
    fn audio_sent_before_the_conversation_was_ready_is_dropped() {
        let (door, link) = local();
        let mut page = plain(&link, key(&link)).unwrap();
        // Like a browser. Otherwise the last frames can wait here for longer than the pause below.
        page.get_ref().set_nodelay(true).unwrap();
        let frame =
            |sample: i16| tungstenite::Message::Binary(sample.to_le_bytes().repeat(320).into());
        // Two seconds of microphone pile up while the model prepares the conversation.
        for _ in 0..100 {
            page.send(frame(1)).unwrap();
        }
        let guest = door.next_guest(&AtomicBool::new(false), || Ok(()));
        thread::sleep(Duration::from_millis(50));
        let (remote, captured) = guest.unwrap().unwrap().start();
        page.send(frame(2)).unwrap();
        let heard = captured.recv_timeout(Duration::from_secs(5));
        assert!(matches!(heard, Ok(CaptureFrame::Samples(frame)) if frame.samples == [2; 320]));
        assert!(!remote.left());
    }

    #[test]
    fn a_page_still_waiting_when_the_runner_is_lost_is_hung_up_on() {
        let (door, link) = local();
        let lost = || door.next_guest(&AtomicBool::new(false), || bail!("Lost"));
        assert!(lost().is_err());
        // No page was served, so none has disconnected.
        assert!(!door.returning.get());
        let mut page = plain(&link, key(&link)).unwrap();
        let until = Instant::now() + Duration::from_secs(5);
        page.get_mut()
            .set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        // The page is told that it is connected just before it joins the queue.
        loop {
            door.turn_away();
            match page.read() {
                Err(tungstenite::Error::Io(error))
                    if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                ended => break assert!(ended.is_err(), "{ended:?}"),
            }
            assert!(Instant::now() < until, "The page was kept");
        }
        let _next = once_free(|| plain(&link, key(&link)));
        assert!(
            door.next_guest(&AtomicBool::new(false), || Ok(()))
                .unwrap()
                .is_some()
        );
        assert!(door.returning.get());
    }

    #[test]
    fn waiting_keeps_the_session_alive_until_stopped() {
        let (door, _link) = local();
        let stopped = AtomicBool::new(false);
        let mut ticks = 0;
        let idle = || {
            ticks += 1;
            stopped.store(ticks == 3, Ordering::SeqCst);
            Ok(())
        };
        assert!(door.next_guest(&stopped, idle).unwrap().is_none());
        assert_eq!(ticks, 3);
    }

    #[test]
    fn the_network_talks_over_https_with_a_certificate_that_lasts() {
        let cache = cache();
        // Loopback stands in for the Wi-Fi address.
        let network = Ipv4Addr::LOCALHOST;
        let (door, links) =
            Door::bind(0, &cache, Some(network), LIQUID, None, false, false).unwrap();
        let link = links.network.unwrap();
        assert!(link.starts_with("https://127.0.0.1:"), "{link}");

        // A client that trusts only this certificate checks its address, dates and purpose.
        let stored = cache.join("serve/127.0.0.1/certificate.der");
        let certificate = fs::read(&stored).unwrap();
        let port = address(&link).parse::<SocketAddr>().unwrap().port();
        let stream = client(&certificate, IpAddr::from(network).into(), port);
        let mut page = talk(&link, key(&link), stream).unwrap();
        let (mut remote, captured) = door
            .next_guest(&AtomicBool::new(false), || Ok(()))
            .unwrap()
            .unwrap()
            .start();
        remote.enqueue(&[1, 2]).unwrap();
        assert_eq!(page.read().unwrap().into_data().as_ref(), [1, 0, 2, 0]);
        page.send(tungstenite::Message::Binary(vec![0; 640].into()))
            .unwrap();
        let heard = captured.recv_timeout(Duration::from_secs(5));
        assert!(matches!(heard, Ok(CaptureFrame::Samples(frame)) if frame.samples == [0; 320]));

        // This computer still reaches the same door without encryption.
        assert_eq!(key(&links.here), key(&link));
        assert!(request(&links.here, "GET / HTTP/1.1\r\n\r\n").starts_with("HTTP/1.1 200 "));

        // A later start presents the same certificate and key, so a browser's trust and a
        // saved link carry over.
        let (_, later) = Door::bind(0, &cache, Some(network), LIQUID, None, false, false).unwrap();
        assert_eq!(fs::read(&stored).unwrap(), certificate);
        assert_eq!(key(&later.here), key(&link));
        for secret in ["serve/127.0.0.1/key.der", "serve/key"] {
            let file = fs::metadata(cache.join(secret)).unwrap();
            let mode = std::os::unix::fs::PermissionsExt::mode(&file.permissions());
            assert_eq!(mode & 0o077, 0, "Only the owner may read {secret}");
        }
        fs::write(cache.join("serve/key"), "not a key").unwrap();
        assert!(Door::bind(0, &cache, Some(network), LIQUID, None, false, false).is_err());
        fs::remove_dir_all(cache).unwrap();
    }

    #[test]
    fn starts_at_the_same_time_agree_on_the_key_and_the_certificate() {
        let cache = cache();
        let address = Ipv4Addr::LOCALHOST;
        let start = || -> Result<String> {
            identity(&cache, address, None)?;
            super::key(&cache, false)
        };
        let keys: Vec<_> = thread::scope(|scope| {
            let starts: Vec<_> = (0..8).map(|_| scope.spawn(start)).collect();
            starts
                .into_iter()
                .map(|start| start.join().unwrap().unwrap())
                .collect()
        });
        assert!(keys.iter().all(|key| *key == keys[0]), "{keys:?}");
        // Loading checks that the stored key belongs to the stored certificate.
        identity(&cache, address, None).unwrap();
        let other = rcgen::KeyPair::generate().unwrap();
        fs::write(cache.join("serve/127.0.0.1/key.der"), other.serialize_der()).unwrap();
        assert!(identity(&cache, address, None).is_err());
        fs::remove_dir_all(cache).unwrap();
    }

    /// A stand-in for the names service: `authority` certifies what each request asks for,
    /// once the request is checked the way the service checks it. Counts the requests.
    fn names_service(authority: rcgen::Issuer<'static, rcgen::KeyPair>) -> (String, Receiver<()>) {
        use rcgen::PublicKeyData;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (asked, requests) = mpsc::channel();
        thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut request = Vec::new();
                let body = loop {
                    let mut chunk = [0; 4096];
                    let read = stream.read(&mut chunk).unwrap();
                    request.extend_from_slice(&chunk[..read]);
                    let text = String::from_utf8_lossy(&request).to_lowercase();
                    let Some(head) = text.find("\r\n\r\n") else {
                        continue;
                    };
                    let length = text.split("content-length: ").nth(1).unwrap();
                    let length: usize = length.split("\r\n").next().unwrap().parse().unwrap();
                    if request.len() >= head + 4 + length {
                        break request[head + 4..].to_vec();
                    }
                };
                asked.send(()).unwrap();
                let csr = rcgen::CertificateSigningRequestParams::from_der(&body.into()).unwrap();
                let id = names::id(&csr.public_key.subject_public_key_info());
                let wildcard = format!("*.{id}.{}", names::ZONE).try_into().unwrap();
                assert_eq!(
                    csr.params.subject_alt_names,
                    [rcgen::SanType::DnsName(wildcard)]
                );
                let certificate = csr.signed_by(&authority).unwrap();
                let now = SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap();
                let answer = serde_json::json!({
                    "certificate": certificate.pem(),
                    "renew": now.as_secs() + 60 * DAY.as_secs(),
                    "expires": now.as_secs() + 90 * DAY.as_secs(),
                })
                .to_string();
                let length = answer.len();
                let response =
                    format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\n\r\n{answer}");
                stream.write_all(response.as_bytes()).unwrap();
            }
        });
        (format!("http://{address}/v1/certificate"), requests)
    }

    /// A TLS client that trusts only `root` and asks for `name`.
    fn client(
        root: &[u8],
        name: rustls::pki_types::ServerName<'static>,
        port: u16,
    ) -> StreamOwned<rustls::ClientConnection, TcpStream> {
        let mut trusted = rustls::RootCertStore::empty();
        trusted.add(root.to_vec().into()).unwrap();
        let config = rustls::ClientConfig::builder()
            .with_root_certificates(trusted)
            .with_no_client_auth();
        let session = rustls::ClientConnection::new(Arc::new(config), name).unwrap();
        let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        StreamOwned::new(session, stream)
    }

    #[test]
    fn phones_reach_the_page_by_a_name_browsers_trust() {
        let cache = cache();
        let network = Ipv4Addr::LOCALHOST;
        let authority_key = rcgen::KeyPair::generate().unwrap();
        let mut authority = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        authority.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let root = authority
            .self_signed(&authority_key)
            .unwrap()
            .der()
            .to_vec();
        let (service, requests) = names_service(rcgen::Issuer::new(authority, authority_key));

        let (door, links) = Door::bind(
            0,
            &cache,
            Some(network),
            LIQUID,
            Some(&service),
            false,
            false,
        )
        .unwrap();
        assert!(requests.try_recv().is_ok());
        let link = links.network.unwrap();
        let name = address(&link).split(':').next().unwrap().to_owned();
        let id = name.split('.').nth(1).unwrap();
        assert_eq!(name, format!("127-0-0-1.{id}.{}", names::ZONE));
        let port: u16 = address(&link).split(':').nth(1).unwrap().parse().unwrap();
        // Where the router will not point names at local addresses, the address still works.
        let fallback = links.fallback.unwrap();
        assert_eq!(
            fallback,
            format!("https://127.0.0.1:{port}/#{}", key(&link))
        );

        // A browser that asks for the name gets the certificate for it, and talks.
        let stream = client(&root, name.clone().try_into().unwrap(), port);
        let mut page = talk(&link, key(&link), stream).unwrap();
        let mut remote = wait(&door);
        remote.enqueue(&[1, 2]).unwrap();
        assert_eq!(page.read().unwrap().into_data().as_ref(), [1, 0, 2, 0]);
        drop((page, remote));
        // One that asks for the address gets Boubou's own certificate for it.
        let own = fs::read(cache.join("serve/127.0.0.1/certificate.der")).unwrap();
        let mut stream = client(&own, IpAddr::from(network).into(), port);
        stream.write_all(b"GET / HTTP/1.1\r\n\r\n").unwrap();
        let mut page = String::new();
        let _ = stream.read_to_string(&mut page);
        assert!(page.starts_with("HTTP/1.1 200 "), "{page}");

        // A later start uses the kept certificate without asking again, also when the service
        // is gone.
        let gone = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let gone = format!("http://{gone}/v1/certificate");
        let (_, later) =
            Door::bind(0, &cache, Some(network), LIQUID, Some(&gone), false, false).unwrap();
        assert!(requests.try_recv().is_err());
        assert!(later.network.unwrap().contains(&name));
        let kept = fs::metadata(cache.join("serve/name/key.der")).unwrap();
        assert_eq!(
            std::os::unix::fs::PermissionsExt::mode(&kept.permissions()) & 0o077,
            0
        );

        // Without a certificate, and the service gone, phones are sent to the address.
        fs::remove_file(cache.join("serve/name/certificate.json")).unwrap();
        let (_, alone) =
            Door::bind(0, &cache, Some(network), LIQUID, Some(&gone), false, false).unwrap();
        assert!(alone.network.unwrap().starts_with("https://127.0.0.1:"));
        assert!(alone.fallback.is_none());
        fs::remove_dir_all(cache).unwrap();
    }

    fn api_error(response: &str, status: u16, code: &str) {
        let (head, _) = response.split_once("\r\n\r\n").unwrap();
        assert!(head.contains("Access-Control-Allow-Origin: *"));
        assert!(head.contains(
            "Access-Control-Expose-Headers: Allow, Retry-After, Boubou-Voice, WWW-Authenticate"
        ));
        api_refusal(response, status, code);
    }

    fn api_refusal(response: &str, status: u16, code: &str) {
        assert!(
            response.starts_with(&format!("HTTP/1.1 {status} ")),
            "{response}"
        );
        let (head, body) = response.split_once("\r\n\r\n").unwrap();
        assert!(head.contains("Content-Type: application/json"));
        assert!(head.contains("Cache-Control: no-store"));
        assert_eq!(
            head.contains("\r\nWWW-Authenticate: Bearer\r\n"),
            status == 401
        );
        let body: serde_json::Value = serde_json::from_str(body).unwrap();
        let error = &body["error"];
        assert_eq!(error["code"], code);
        assert_eq!(
            error["type"],
            match status {
                401 => "authentication_error",
                403 => "permission_error",
                409 => "conflict_error",
                429 => "rate_limit_error",
                500.. => "server_error",
                _ => "invalid_request_error",
            }
        );
        assert!(error["message"].as_str().is_some_and(|s| !s.is_empty()));
        assert_eq!(error.get("param"), Some(&serde_json::Value::Null));
    }

    #[test]
    fn api_routes_and_preflights_do_not_need_approval_or_a_free_seat() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = server.local_addr().unwrap();
        for (api, require_key) in [
            (None, false),
            (offers(address), false),
            (None, true),
            (offers(address), true),
        ] {
            let cache = cache();
            let (door, links) = loopback(&cache, api, require_key);
            fs::remove_dir_all(cache).unwrap();
            let link = &links.here;
            let _phone = plain(link, key(link)).unwrap();
            let ask = |method: &str, path: &str, headers: &str| {
                let line = format!("{method} {path}?key=secret HTTP/1.1");
                request(link, &format!("{line}\r\nOrigin: null\r\n{headers}\r\n"))
            };
            for path in ["/", "/talk", "/favicon.ico"] {
                let response = ask("OPTIONS", path, "");
                api_refusal(&response, 404, "not_found");
                assert!(!response.contains("Access-Control-Allow-Methods"));
            }
            // A base URL without /v1 is the likely mistake, so the refusal says so.
            for path in ["/capabilities", "/audio/speech"] {
                let response = ask("GET", path, "");
                api_refusal(&response, 404, "not_found");
                assert!(response.contains("Start API paths with /v1"), "{response}");
            }
            let talk = format!("GET /talk?key={} HTTP/1.1\r\n{UPGRADE}\r\n", key(link));
            api_refusal(&request(link, &talk), 409, "busy");
            for path in ["/v1", "/v1/missing", "/v1/models/", "/v1/capabilities/"] {
                for method in ["GET", "OPTIONS"] {
                    let response = ask(method, path, "");
                    api_error(&response, 404, "not_found");
                    assert!(!response.contains("secret"));
                }
            }
            for (path, status) in [
                ("/v1/missing", 404),
                ("/v1/models", 405),
                ("/v1/capabilities", 405),
            ] {
                let response = ask("HEAD", path, "");
                let (headers, body) = response.split_once("\r\n\r\n").unwrap();
                assert!(headers.starts_with(&format!("HTTP/1.1 {status} ")));
                assert!(!headers.contains("Content-Length:"));
                assert!(body.is_empty());
            }
            for (path, method) in [
                ("/v1/capabilities", "GET"),
                ("/v1/models", "GET"),
                ("/v1/audio/voices", "GET"),
                ("/v1/audio/speech", "POST"),
                ("/v1/audio/transcriptions", "POST"),
                ("/v1/realtime", "GET"),
            ] {
                let wrong_method = if method == "GET" { "POST" } else { "GET" };
                let wrong = ask(wrong_method, path, "Upgrade: websocket\r\n");
                api_error(&wrong, 405, "method_not_allowed");
                assert!(wrong.contains(&format!("\r\nAllow: {method}\r\n")));
                let headers = format!(
                    "Access-Control-Request-Method: {method}\r\nAccess-Control-Request-Headers: authorization\r\n"
                );
                let preflight = ask("OPTIONS", path, &headers);
                assert!(preflight.starts_with("HTTP/1.1 204 No Content\r\n"));
                assert!(preflight.contains(ANY_SITE));
                assert!(preflight.contains(&format!("Access-Control-Allow-Methods: {method}\r\n")));
                assert!(preflight.contains("Authorization"));
                assert!(preflight.contains("Access-Control-Allow-Private-Network: true\r\n"));
                assert!(!preflight.contains("Set-Cookie"));
            }
            let key_only = "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n";
            for request in [
                ask("GET", "/v1/realtime", ""),
                ask("GET", "/v1/realtime", key_only),
                ask("GET", "/v1/capabilities", UPGRADE),
                ask("GET", "/v1/models", UPGRADE),
                ask("POST", "/v1/audio/speech", "Upgrade: websocket\r\n"),
            ] {
                api_error(&request, 400, "invalid_request");
            }
            assert!(door.asks.is_empty());
        }
    }

    const UPGRADE: &str = "Host: localhost\r\nUpgrade: WebSocket\r\nConnection: keep-alive, Upgrade\r\n\
                           Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n";

    #[test]
    fn a_private_default_leaves_transcription_and_model_listing_available() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let cache = cache();
        let api = private_default(server.local_addr().unwrap());
        let (door, links) = Door::bind(
            0,
            &cache,
            Some(Ipv4Addr::LOCALHOST),
            Service::Modular(api),
            None,
            false,
            false,
        )
        .unwrap();
        fs::remove_dir_all(cache).unwrap();
        let link = &links.here;
        let host = address(link);
        let guide = links
            .guide(&Ink::default(), 80, &["<QR>".into()])
            .join("\n");
        assert!(guide.contains("built-in voice") && guide.contains("transcription"));
        for unavailable in ["<QR>", "/#", "/realtime", "DUMMY", "Voice     ", "Liquid"] {
            assert!(!guide.contains(unavailable), "{guide}");
        }
        assert!(!door.approvals_active && links.bare.is_none());
        assert!(request(link, "GET / HTTP/1.1\r\n\r\n").ends_with(PAGE));
        assert_eq!(status(plain(link, "wrong")), 404);
        assert_eq!(status(plain(link, key(link))), 403);
        let upgrade = UPGRADE.replace("localhost", host);
        let home = format!("GET /talk HTTP/1.1\r\n{upgrade}Origin: http://{host}\r\n\r\n");
        api_refusal(&request(link, &home), 403, "voice_access_denied");

        // Hold a transcription open. Denied work cannot wait in line or report busy.
        let mut client = TcpStream::connect(host).unwrap();
        write!(
            client,
            "POST /v1/audio/transcriptions HTTP/1.1\r\nHost: {host}\r\nContent-Length: 3\r\n\r\nwav"
        )
        .unwrap();
        let (ready, arrived) = mpsc::channel();
        let listener = server.try_clone().unwrap();
        thread::spawn(move || ready.send(listener.accept().unwrap().0).unwrap());
        let mut runner = arrived.recv_timeout(Duration::from_secs(5)).unwrap();
        let sent = fixed_post(&runner);
        assert!(sent.starts_with(b"POST /v1/audio/transcriptions ") && sent.ends_with(b"wav"));
        let models = request(
            link,
            &format!("GET /v1/models HTTP/1.1\r\nHost: {host}\r\n\r\n"),
        );
        assert!(models.starts_with("HTTP/1.1 200 ") && models.contains(r#""id":"boubou""#));
        let here = format!("Host: {host}\r\n");
        for (method, path, headers) in [
            ("GET", "/v1/audio/voices", &here),
            ("POST", "/v1/audio/speech", &here),
            ("GET", "/v1/realtime", &upgrade),
        ] {
            let ask = |method, extra| {
                request(
                    link,
                    &format!("{method} {path} HTTP/1.1\r\n{headers}{extra}\r\n"),
                )
            };
            assert!(ask("OPTIONS", "Origin: null\r\n").starts_with("HTTP/1.1 204 "));
            api_error(
                &ask(method, "Origin: null\r\nAuthorization: Bearer wrong\r\n"),
                401,
                "invalid_api_key",
            );
            api_refusal(&ask(method, ""), 403, "voice_access_denied");
            let auth = format!("Origin: null\r\nAuthorization: Bearer {}\r\n", key(link));
            let denied = ask(method, &auth);
            api_error(&denied, 403, "voice_access_denied");
            assert!(denied.contains("built-in voice") && !denied.contains(key(link)));
        }
        let post = format!(
            "POST /v1/audio/speech HTTP/1.1\r\n{here}Content-Length: bad\r\nExpect: 100-continue\r\n\r\n"
        );
        api_refusal(&request(link, &post), 403, "voice_access_denied");
        runner
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK")
            .unwrap();
        drop(runner);
        assert!(exchange(client, "").ends_with("\r\n\r\nOK"));
        server.set_nonblocking(true).unwrap();
        assert_eq!(server.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
        assert!(door.asks.is_empty() && door.arrivals.try_recv().is_err());
    }

    #[test]
    fn robots_cannot_approve_a_private_voice() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let cache = cache();
        let api = private_default(server.local_addr().unwrap());
        let (door, link) = lan(&cache, Some(api), false);
        let head = |auth: &str| format!("GET /v1/realtime HTTP/1.1\r\n{UPGRADE}{auth}\r\n");
        let keyed = head(&format!("Authorization: Bearer {}\r\n", key(&link)));
        api_refusal(&request(&link, &keyed), 403, "tls_required");
        let tls = || lan_tls(&cache, &link);
        api_refusal(
            &exchange(tls(), &head("Authorization: Bearer wrong\r\n")),
            401,
            "invalid_api_key",
        );
        api_refusal(&exchange(tls(), &keyed), 403, "voice_access_denied");
        assert_eq!(status(talk(&link, "", tls())), 404);
        assert_eq!(status(talk(&link, key(&link), tls())), 403);
        for saved in [false, true] {
            if saved {
                remember_both(&door.approvals);
            }
            for encrypted in [false, true] {
                let stream = robot_stream(&cache, &link, encrypted);
                api_refusal(
                    &exchange(stream, &head("Authorization: Bearer DUMMY\r\n")),
                    403,
                    "voice_access_denied",
                );
                assert!(door.asks.is_empty());
            }
        }
        server.set_nonblocking(true).unwrap();
        assert_eq!(server.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
        fs::remove_dir_all(cache).unwrap();
    }

    #[test]
    fn realtime_negotiates_with_the_client_and_keeps_credentials_out_of_the_runner() {
        use std::io::BufRead;
        const FRAME: &[u8] = b"\x81\x82\x01\x02\x03\x04ik"; // Masked "hi".
        const EXT: &str = "Sec-WebSocket-Extensions: permessage-deflate";
        let cache = cache();
        let key = super::key(&cache, false).unwrap();
        let offer = format!("openai-insecure-api-key.{key}");
        let standard = format!("Sec-WebSocket-Protocol: realtime, {offer}\r\n");
        let split = format!(
            "Sec-WebSocket-Protocol: {offer}\r\nsec-websocket-protocol: realtime, openai-insecure-api-keyboard\r\n"
        );
        let bearer = format!("Authorization: Bearer {key}\r\n");
        let other = "sec-websocket-protocol: example\r\n";
        let wait = Some(Duration::from_secs(5));
        for (encrypted, require_key, query, fields, browser, selected) in [
            (false, false, "", standard.clone(), true, ""),
            (false, true, "", split, true, other),
            (false, true, "", bearer, false, other),
            (true, false, "", standard, true, other),
            (true, false, "", String::new(), false, ""),
            (
                true,
                true,
                &format!("&k%65y={key}"),
                String::new(),
                false,
                "",
            ),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let api = offers(listener.local_addr().unwrap());
            let (door, link) = if encrypted {
                lan(&cache, api, require_key)
            } else {
                let (door, links) = loopback(&cache, api, require_key);
                (door, links.here)
            };
            let runner = thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                stream.set_read_timeout(wait).unwrap();
                let mut reader = io::BufReader::new(&stream);
                let mut sent = String::new();
                while !sent.ends_with("\r\n\r\n") {
                    assert_ne!(reader.read_line(&mut sent).unwrap(), 0);
                }
                let mut frame = [0; FRAME.len()];
                reader.read_exact(&mut frame).unwrap();
                assert_eq!(frame, FRAME);
                let reply = format!(
                    "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
                     Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n{selected}\r\n"
                );
                stream
                    .write_all(&[reply.as_bytes(), b"\x81\x02hi"].concat())
                    .unwrap();
                sent
            });
            let mut client: Box<dyn Stream> = if encrypted {
                Box::new(lan_tls(&cache, &link))
            } else {
                let stream = TcpStream::connect(address(&link)).unwrap();
                stream.set_read_timeout(wait).unwrap();
                Box::new(stream)
            };
            let origin = if browser { "Origin: null\r\n" } else { "" };
            let head = format!(
                "GET /v1/realtime?model=boubou{query} HTTP/1.1\r\n{UPGRADE}{origin}{fields}\
                 Cookie: private\r\nBoubou-Runner-Key: client\r\nboubou-runner-key: forged\r\n\
                 {EXT}; client_max_window_bits\r\n\r\n"
            );
            if fields.is_empty() && query.is_empty() {
                // A robot may send its first frame while the approval prompt is open.
                client.write_all(head.as_bytes()).unwrap();
                let ask = question(&door);
                client.write_all(FRAME).unwrap();
                door.settle(ask, &AtomicBool::new(false), || {
                    Ok(Some(Decision::UntilExit))
                })
                .unwrap();
            } else {
                client
                    .write_all(&[head.as_bytes(), FRAME].concat())
                    .unwrap();
            }
            let mut reply = Vec::new();
            if let Err(error) = client.read_to_end(&mut reply) {
                // The relay closes the underlying socket without a TLS close_notify.
                assert!(encrypted && error.kind() == ErrorKind::UnexpectedEof);
            }
            assert!(reply.starts_with(b"HTTP/1.1 101 "));
            let head = str::from_utf8(reply.strip_suffix(b"\r\n\r\n\x81\x02hi").unwrap()).unwrap();
            assert!(!head.contains(&key) && !head.contains("example"));
            assert!(!head.contains(RUNNER_KEY));
            let count = head
                .to_ascii_lowercase()
                .matches("sec-websocket-protocol:")
                .count();
            assert_eq!(count, usize::from(browser));
            assert_eq!(head.contains("Sec-WebSocket-Protocol: realtime"), browser);
            assert_eq!(head.contains(ANY_SITE), browser);
            assert!(head.contains("Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo="));
            assert!(
                !head
                    .to_ascii_lowercase()
                    .contains("sec-websocket-extensions")
            );
            let sent = runner.join().unwrap();
            assert!(sent.starts_with("GET /v1/realtime?model=boubou HTTP/1.1\r\n"));
            // Compressed frames would hide the message size from the gateway.
            assert!(
                !sent
                    .to_ascii_lowercase()
                    .contains("sec-websocket-extensions")
            );
            assert!(sent.contains(&format!("\r\nBoubou-Runner-Key: {RUNNER_KEY}\r\n")));
            assert_eq!(
                sent.to_ascii_lowercase()
                    .matches("boubou-runner-key:")
                    .count(),
                1
            );
            assert!(!sent.contains(&key));
            for name in ["authorization:", "sec-websocket-protocol:", "cookie:"] {
                assert!(!sent.to_ascii_lowercase().contains(name));
            }
            assert!(door.asks.is_empty());
        }
        fs::remove_dir_all(cache).unwrap();
    }

    /// A masked WebSocket frame with `first` as its first byte and `size` payload bytes.
    fn masked_frame(first: u8, size: usize) -> Vec<u8> {
        let mut frame = vec![first];
        if size < 126 {
            frame.push(0x80 | size as u8);
        } else if let Ok(size) = u16::try_from(size) {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&size.to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(size as u64).to_be_bytes());
        }
        frame.extend_from_slice(&[1, 2, 3, 4]);
        frame.resize(frame.len() + size, b'a');
        frame
    }

    /// What reaches the runner when `stream` arrives `step` bytes at a time, and whether
    /// the connection stays open.
    fn feed_inbound(stream: &[u8], step: usize) -> (Vec<u8>, bool) {
        let mut inbound = Inbound::default();
        let mut out = Vec::new();
        let open = stream
            .chunks(step)
            .all(|chunk| inbound.pass(chunk, &mut out));
        (out, open)
    }

    #[test]
    fn realtime_messages_up_to_the_limit_pass_whole() {
        let close = masked_frame(0x88, 2);
        for stream in [
            masked_frame(0x81, 5),
            masked_frame(0x81, 200),
            masked_frame(0x82, MAX_MESSAGE),
            // A control frame between fragments counts toward no message.
            [
                masked_frame(0x01, MAX_MESSAGE - 1),
                close,
                masked_frame(0x80, 1),
            ]
            .concat(),
            // Each final frame ends a message, and the next one counts from zero.
            [
                masked_frame(0x81, MAX_MESSAGE),
                masked_frame(0x81, MAX_MESSAGE),
            ]
            .concat(),
        ] {
            for step in [1, 7, 4096, stream.len()] {
                assert_eq!(feed_inbound(&stream, step), (stream.clone(), true));
            }
        }
    }

    #[test]
    fn realtime_message_over_the_limit_stops_before_its_frame() {
        let first = masked_frame(0x01, MAX_MESSAGE);
        let ping = masked_frame(0x89, 3);
        let stream = [first.clone(), ping.clone(), masked_frame(0x80, 1)].concat();
        let kept = [first, ping].concat();
        for step in [1, 7, 4096, stream.len()] {
            assert_eq!(feed_inbound(&stream, step), (kept.clone(), false));
        }
        let whole = masked_frame(0x81, MAX_MESSAGE + 1);
        for step in [1, whole.len()] {
            assert_eq!(feed_inbound(&whole, step), (Vec::new(), false));
        }
    }

    #[test]
    fn realtime_closes_an_oversized_message_before_it_reaches_the_runner() {
        use std::io::BufRead;
        let first = masked_frame(0x01, MAX_MESSAGE);
        let last = masked_frame(0x80, 1);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let cache = cache();
        let (_door, links) = loopback(&cache, offers(listener.local_addr().unwrap()), true);
        fs::remove_dir_all(cache).unwrap();
        let link = &links.here;
        let key = key(link);
        let wait = Some(Duration::from_secs(5));
        let expected = [first.as_slice(), TOO_BIG].concat();
        let runner = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(wait).unwrap();
            let mut reader = io::BufReader::new(&stream);
            let mut sent = String::new();
            while !sent.ends_with("\r\n\r\n") {
                assert_ne!(reader.read_line(&mut sent).unwrap(), 0);
            }
            let mut frames = vec![0; expected.len()];
            reader.read_exact(&mut frames).unwrap();
            assert!(frames == expected && reader.buffer().is_empty());
            stream
                .write_all(
                    b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
                      Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n\r\n\x88\x02\x03\xf1",
                )
                .unwrap();
            // The frame that broke the limit, and all after it, stays with the gateway.
            stream
                .set_read_timeout(Some(Duration::from_millis(300)))
                .unwrap();
            assert!(matches!(
                stream.read(&mut [0; 1]),
                Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)
            ));
            sent
        });
        let mut client = TcpStream::connect(address(link)).unwrap();
        client.set_read_timeout(wait).unwrap();
        let head = format!(
            "GET /v1/realtime?model=boubou HTTP/1.1\r\n{UPGRADE}Authorization: Bearer {key}\r\n\r\n"
        );
        client
            .write_all(&[head.as_bytes(), &first, &last].concat())
            .unwrap();
        let mut reply = Vec::new();
        client.read_to_end(&mut reply).unwrap();
        assert!(reply.starts_with(b"HTTP/1.1 101 "));
        assert!(reply.ends_with(b"\r\n\r\n\x88\x02\x03\xf1"));
        let sent = runner.join().unwrap();
        assert!(sent.starts_with("GET /v1/realtime?model=boubou HTTP/1.1\r\n"));
    }

    /// A Realtime visitor and the runner's side of its conversation, which the runner has not
    /// accepted yet.
    fn realtime_visit() -> (Door, TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let cache = cache();
        let (door, links) = loopback(&cache, offers(listener.local_addr().unwrap()), true);
        fs::remove_dir_all(cache).unwrap();
        let link = &links.here;
        let wait = Some(Duration::from_secs(5));
        let mut client = TcpStream::connect(address(link)).unwrap();
        client.set_read_timeout(wait).unwrap();
        let head = format!(
            "GET /v1/realtime?model=boubou HTTP/1.1\r\n{UPGRADE}Authorization: Bearer {}\r\n\r\n",
            key(link)
        );
        client.write_all(head.as_bytes()).unwrap();
        let (mut runner, _) = listener.accept().unwrap();
        runner.set_read_timeout(wait).unwrap();
        let mut sent = Vec::new();
        while !sent.ends_with(b"\r\n\r\n") {
            let mut byte = [0];
            runner.read_exact(&mut byte).unwrap();
            sent.push(byte[0]);
        }
        (door, client, runner)
    }

    /// What a visitor reads when Boubou stops after the runner has sent `before`. The runner
    /// sends `after` once it has stopped, and its conversation ends in any case.
    fn read_while_stopping(before: &'static [u8], after: &'static [u8]) -> Vec<u8> {
        let (door, mut client, mut runner) = realtime_visit();
        runner.write_all(before).unwrap();
        let mut reply = vec![0; before.len()];
        if before.windows(4).any(|end| end == b"\r\n\r\n") {
            client.read_exact(&mut reply).unwrap();
        } else {
            reply.clear();
        }
        let closing = Arc::clone(&door.closing);
        let stopping = thread::spawn(move || {
            let started = Instant::now();
            drop(door);
            started.elapsed()
        });
        while !closing.load(Ordering::SeqCst) {
            thread::yield_now();
        }
        // Sent by a visitor that has not read the close yet.
        client.write_all(&masked_frame(0x81, 100)).unwrap();
        runner.write_all(after).unwrap();
        client.read_to_end(&mut reply).unwrap();
        drop(client);
        let mut rest = Vec::new();
        let _ = runner.read_to_end(&mut rest);
        // Nobody waited for the visitor after it left.
        assert!(stopping.join().unwrap() < LEAVING);
        reply
    }

    #[test]
    fn realtime_says_that_boubou_is_going_away() {
        const ACCEPTED: &[u8] = b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n";
        const IDLE: &[u8] = b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n\x81\x02hi";
        // The first half of a frame, as while a reply is speaking.
        const SPEAKING: &[u8] = b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n\x81\x04so";
        for (before, after) in [(ACCEPTED, &b""[..]), (IDLE, b""), (SPEAKING, b"me")] {
            let expected = [before, after, GOING_AWAY].concat();
            assert_eq!(read_while_stopping(before, after), expected);
        }
        // A conversation that the runner had not accepted has not begun.
        for before in [&b""[..], b"HTTP/1.1 101 Swi"] {
            let reply = read_while_stopping(before, b"");
            api_refusal(str::from_utf8(&reply).unwrap(), 503, "shutting_down");
        }
    }

    #[test]
    fn stopping_finishes_only_the_frame_that_has_begun() {
        // The runner has already sent more: the end of the message and part of another.
        const MORE: &[u8] = b"\x80\x02no\x81\x04mo";
        for (begun, rest, end) in [
            (&b"\x81\x04so"[..], &b"me"[..], GOING_AWAY),
            (b"\x81", b"\x02hi", GOING_AWAY),
            (b"\x01\x04so", b"me", GOING_AWAY),
            // No frame follows the runner's own close.
            (b"\x88\x02\x03", b"\xf4", b""),
        ] {
            let pair = || {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let near = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
                (near, listener.accept().unwrap().0)
            };
            let ((mut client, socket), (server, mut runner)) = (pair(), pair());
            let mut visitor = Stamped::new(socket.try_clone().unwrap(), None, Some(false));
            let accepted = b"HTTP/1.1 101 Switching Protocols\r\n\r\n";
            visitor.write_all(&[accepted, begun].concat()).unwrap();
            runner.write_all(rest).unwrap();
            if !end.is_empty() {
                runner.write_all(MORE).unwrap();
            }
            runner.shutdown(Shutdown::Write).unwrap();
            let stopping = thread::spawn(move || {
                forward(visitor, &socket, server, b"", b"", &AtomicBool::new(true))
            });
            let mut reply = Vec::new();
            client.read_to_end(&mut reply).unwrap();
            drop(client);
            stopping.join().unwrap().unwrap();
            assert_eq!(reply, [accepted, begun, rest, end].concat());
        }
    }

    #[test]
    fn realtime_says_that_boubou_is_going_away_during_a_fast_reply() {
        let (door, mut client, mut runner) = realtime_visit();
        runner
            .write_all(b"HTTP/1.1 101 Switching Protocols\r\n\r\n")
            .unwrap();
        // A sound event of a 24 kHz reply. The runner has more of them than Boubou passes on.
        let size: u16 = 8397;
        let mut frame = vec![0x81, 126];
        frame.extend_from_slice(&size.to_be_bytes());
        frame.resize(frame.len() + usize::from(size), b'a');
        let sound = frame.clone();
        let speaking = thread::spawn(move || while runner.write_all(&sound).is_ok() {});
        let mut reply = Vec::new();
        while !reply.ends_with(b"\r\n\r\n") {
            let mut byte = [0];
            client.read_exact(&mut byte).unwrap();
            reply.push(byte[0]);
        }
        client.read_exact(&mut vec![0; 20 * frame.len()]).unwrap();
        let stopping = thread::spawn(move || {
            let started = Instant::now();
            drop(door);
            started.elapsed()
        });
        reply.clear();
        client.read_to_end(&mut reply).unwrap();
        drop(client);
        let sounds = reply.chunks_exact(frame.len());
        assert!(sounds.remainder() == GOING_AWAY, "cut off inside a frame");
        assert!(sounds.into_iter().all(|sound| sound == frame));
        assert!(stopping.join().unwrap() < LEAVING);
        speaking.join().unwrap();
    }

    #[test]
    fn realtime_close_goes_only_between_frames_and_before_any_other_close() {
        let fragments = [&b"\x01\x02so\x89\x00\x80\x7e\x01\x00"[..], &[7; 256]].concat();
        let places = |bytes: &[u8]| {
            let mut frames = Outbound::default();
            let mut places = Vec::new();
            for (at, byte) in bytes.iter().enumerate() {
                frames.pass(&[*byte]);
                if frames.between_frames() && !frames.closed {
                    places.push(at + 1);
                }
            }
            places
        };
        assert_eq!(places(&fragments), [4, 6, 266]);
        let mut whole = Outbound::default();
        whole.pass(&fragments);
        assert!(whole.between_frames());
        assert!(places(b"\x88\x02\x03\xf4").is_empty());
    }

    #[test]
    fn realtime_checks_key_offers_before_profile_and_capacity() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        for require_key in [false, true] {
            for api in [None, offers(server.local_addr().unwrap())] {
                let modular = api.is_some();
                let cache = cache();
                let (door, links) = loopback(&cache, api, require_key);
                fs::remove_dir_all(cache).unwrap();
                let link = &links.here;
                let key = key(link);
                let upgrade = UPGRADE.replace("localhost", address(link));
                let offer = format!("openai-insecure-api-key.{key}");
                let send = |query: &str, headers: &str, protocols: &str| {
                    let head = format!(
                        "GET /v1/realtime{query} HTTP/1.1\r\n{upgrade}{headers}\
                         Sec-WebSocket-Protocol: {protocols}\r\n\r\n"
                    );
                    let reply = request(link, &head);
                    assert!(!reply.contains(key) && !reply.contains("openai-insecure-api-key"));
                    assert!(!reply.contains("Sec-WebSocket-Protocol:"));
                    reply
                };
                let site = "Origin: null\r\n";
                let valid = format!("realtime, {offer}");
                let talk = format!(
                    "GET /talk HTTP/1.1\r\n{upgrade}{site}Sec-WebSocket-Protocol: {valid}\r\n\r\n"
                );
                assert!(request(link, &talk).starts_with("HTTP/1.1 404 "));
                for bad in ["", "wrong", "unused", "DUMMY"] {
                    let offered = format!("realtime, openai-insecure-api-key.{bad}");
                    api_refusal(&send("", "", &offered), 401, "invalid_api_key");
                }
                let _phone = plain(link, key).unwrap();
                for query in [
                    "?key",
                    "?key=",
                    "?model=boubou&%6B%65%79=wrong",
                    &format!("?key={key}"),
                ] {
                    api_error(&send(query, site, "realtime"), 400, "key_in_url");
                }
                for invalid in [
                    &offer,
                    "realtime, openai-insecure-api-key",
                    "realtime, OpenAI-Insecure-API-Key.wrong",
                    "realtime, two words",
                ] {
                    api_error(&send("", site, invalid), 400, "invalid_request");
                }
                let auth = format!("{site}Authorization: Bearer {key}\r\n");
                let wrong = "openai-insecure-api-key.wrong";
                let repeated = format!("{valid}\r\nSec-WebSocket-Protocol: {wrong}");
                for reply in [
                    send("", &auth, &valid),
                    send(&format!("?k%65y={key}"), site, &valid),
                    send("", site, &format!("{valid}, {offer}")),
                    send("", site, &repeated),
                ] {
                    api_error(&reply, 400, "ambiguous_credentials");
                }
                let invalid = send("", site, &format!("realtime, {wrong}"));
                api_error(&invalid, 401, "invalid_api_key");
                api_error(&send("", site, "realtime"), 401, "invalid_api_key");
                let reply = send("", site, &valid);
                if modular {
                    api_error(&reply, 409, "busy");
                } else {
                    api_error(&reply, 400, "unsupported_profile");
                }
                assert!(door.asks.is_empty());
            }
        }
        server.set_nonblocking(true).unwrap();
        assert_eq!(server.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    }

    #[test]
    fn malformed_upgrades_never_reach_the_model_server() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let cache = cache();
        let (door, links) = loopback(&cache, offers(server.local_addr().unwrap()), false);
        fs::remove_dir_all(cache).unwrap();
        let link = &links.here;
        let auth = format!(
            "Origin: https://app.test\r\nAuthorization: Bearer {}\r\n",
            key(link)
        );
        let upgrade = format!("GET /v1/realtime HTTP/1.1\r\n{auth}{UPGRADE}\r\n");
        for (from, to) in [
            ("HTTP/1.1", "HTTP/1.0"),
            ("Host: localhost\r\n", ""),
            ("Host: localhost", "Host: two hosts"),
            ("Host: localhost", "Host: :2682"),
            ("Host: localhost", "Host: localhost:bad"),
            ("Host: localhost", "Host: guest@localhost"),
            ("Upgrade: WebSocket\r\n", ""),
            ("WebSocket\r\n", "something-else\r\n"),
            (", Upgrade", ", not-upgrade"),
            ("Sec-WebSocket-Version: 13\r\n", ""),
            ("Version: 13", "Version: 12"),
            ("Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n", ""),
            ("dGhlIHNhbXBsZSBub25jZQ==", "dGhlIHNhbXBsZSBub25jZQ!?"),
            ("dGhlIHNhbXBsZSBub25jZQ==", "AAAAAAAAAAAAAAAAAAAAAAAA"),
            ("ZQ==", "ZQ==\r\nSec-WebSocket-Key: extra"),
            (
                "ZQ==",
                "ZQ==\r\nSec-WebSocket-Protocol: realtime, two words",
            ),
            ("ZQ==", "ZQ==\r\nSec-WebSocket-Protocol: realtime, realtime"),
            (
                "ZQ==",
                "ZQ==\r\nSec-WebSocket-Extensions: permessage-deflate; =",
            ),
            (
                "ZQ==",
                "ZQ==\r\nSec-WebSocket-Extensions: ext; p=\"two words\"",
            ),
        ] {
            api_error(
                &request(link, &upgrade.replace(from, to)),
                400,
                "invalid_request",
            );
        }
        let speech = format!("POST /v1/audio/speech HTTP/1.1\r\n{auth}");
        let invalid = request(link, &format!("{speech}{UPGRADE}\r\n"));
        api_error(&invalid, 400, "invalid_request");
        let _phone = plain(link, key(link)).unwrap();
        api_error(&request(link, &upgrade), 409, "busy");
        let offered = format!(
            "Sec-WebSocket-Protocol: realtime, example\r\n\
            Sec-WebSocket-Extensions: permessage-deflate; client_max_window_bits, ext; p=\"x\"\r\n{UPGRADE}"
        );
        api_error(
            &request(link, &upgrade.replace(UPGRADE, &offered)),
            409,
            "busy",
        );
        let http2 = format!(
            "GET /v1/models HTTP/1.1\r\n{auth}Host: localhost\r\n\
            Connection: Upgrade, HTTP2-Settings\r\nUpgrade: h2c\r\nHTTP2-Settings: AAMAAABk\r\n\r\n"
        );
        assert!(request(link, &http2).starts_with("HTTP/1.1 200 "));
        api_error(&request(link, &format!("{speech}\r\n")), 409, "busy");
        server.set_nonblocking(true).unwrap();
        assert_eq!(server.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
        assert!(door.asks.is_empty());
    }

    #[test]
    fn a_bad_credential_never_falls_back_to_loopback_access() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let cache = cache();
        // A previous release could remember the local browser's address.
        fs::create_dir_all(cache.join("serve")).unwrap();
        fs::write(cache.join("serve/allowed"), "127.0.0.1\n").unwrap();
        let (door, links) = loopback(&cache, offers(server.local_addr().unwrap()), false);
        fs::remove_dir_all(cache).unwrap();
        let link = &links.here;
        let host = format!("Host: {}\r\n", address(link));
        let read =
            |fields: &str| request(link, &format!("GET /v1/models HTTP/1.1\r\n{fields}\r\n"));
        for fields in [
            "",
            "Host: localhost\r\n",
            &host.repeat(2),
            "Host: app.test:2682\r\n",
        ] {
            api_refusal(&read(fields), 401, "invalid_api_key");
        }
        let post = |query: &str, headers: &str| {
            let line = format!("POST /v1/audio/transcriptions{query} HTTP/1.1");
            let reply = request(link, &format!("{line}\r\n{host}{headers}\r\n"));
            assert!(!reply.contains(key(link)) && !reply.contains("redacted-test-value"));
            reply
        };
        for auth in [
            "",
            "Basic unused",
            "Bearer",
            "bearer unused",
            "Bearer  unused",
            "Bearer Unused",
            "Bearer DUMMY",
            "Bearer redacted-test-value",
        ] {
            let headers = format!("Authorization: {auth}\r\n");
            api_refusal(&post("", &headers), 401, "invalid_api_key");
        }
        for query in ["?key", "?key=", "?key=unused", "?key=DUMMY", "?k%65y=wrong"] {
            api_refusal(&post(query, ""), 400, "key_in_url");
        }
        let key = key(link);
        for scheme in ["bearer", "BeArEr", "Bearer  "] {
            let fields = format!("{host}Origin: null\r\nAuthorization: {scheme} {key}\r\n");
            assert!(read(&fields).starts_with("HTTP/1.1 200 OK"));
        }
        let url = format!("?key={key}");
        let auth = format!("Authorization: Bearer {key}\r\n");
        for reply in [
            post(&url, &auth),
            post("?key=wrong", &auth),
            post(&url, "Authorization: Basic wrong\r\n"),
            post(&format!("{url}&key={key}"), ""),
            post(&format!("{url}&k%65y=wrong"), ""),
            post("", &auth.repeat(2)),
            post("", &format!("{auth}AUTHORIZATION: Bearer unused\r\n")),
            post("", "Authorization: Bearer unused, Bearer wrong\r\n"),
        ] {
            api_refusal(&reply, 400, "ambiguous_credentials");
        }
        let _phone = plain(link, key).unwrap();
        let web = "Origin: null\r\nSec-Fetch-Mode: cors\r\nForwarded: for=unknown\r\n";
        api_error(&post("", web), 401, "invalid_api_key");
        api_error(
            &post(&url, &format!("{web}{auth}")),
            400,
            "ambiguous_credentials",
        );
        api_error(&post(&url, web), 400, "key_in_url");
        api_error(&post("", &format!("{web}{auth}")), 409, "busy");
        api_refusal(&post("", "Authorization: Bearer unused\r\n"), 409, "busy");
        assert!(door.asks.is_empty());
        server.set_nonblocking(true).unwrap();
        assert_eq!(server.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    }

    #[test]
    fn a_sender_already_uploading_receives_the_complete_access_error() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let cache = cache();
        let (door, links) = loopback(&cache, offers(server.local_addr().unwrap()), false);
        let (network, link) = lan(&cache, offers(server.local_addr().unwrap()), false);
        fs::remove_dir_all(cache).unwrap();
        let here = address(&links.here);
        let data = [b'x'; 16 * 1024];
        let auth = "Authorization: Bearer wrong\r\n";
        for (host, query, header, status, code) in [
            (here, "", auth, 401, "invalid_api_key"),
            (here, "?key=wrong", auth, 400, "ambiguous_credentials"),
            (here, "?k%65y=", "", 400, "key_in_url"),
            (address(&link), "", auth, 403, "tls_required"),
        ] {
            let mut upload = TcpStream::connect(host).unwrap();
            upload
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let request = format!(
                "POST /v1/audio/transcriptions{query} HTTP/1.1\r\nHost: {host}\r\n\
                 Origin: null\r\n{header}Content-Length: {}\r\n\r\n",
                data.len()
            );
            upload.write_all(request.as_bytes()).unwrap();
            // Some SDKs finish the whole upload before checking for an early refusal.
            for chunk in data.chunks(2048) {
                upload.write_all(chunk).unwrap();
                thread::sleep(Duration::from_millis(40));
            }
            // Read through EOF so a reset cannot masquerade as a complete HTTP response.
            let mut reply = String::new();
            upload.read_to_string(&mut reply).unwrap();
            api_error(&reply, status, code);
        }
        assert!(door.asks.is_empty());
        assert!(network.asks.is_empty());
        server.set_nonblocking(true).unwrap();
        assert_eq!(server.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    }

    #[test]
    fn require_key_covers_every_api_route_but_leaves_the_phone_page_alone() {
        use tungstenite::client::IntoClientRequest;
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        for api in [None, offers(server.local_addr().unwrap())] {
            let modular = api.is_some();
            let cache = cache();
            let (door, links) = loopback(&cache, api, true);
            fs::remove_dir_all(cache).unwrap();
            let link = &links.here;
            let host = address(link);
            assert!(request(link, "GET / HTTP/1.1\r\n\r\n").ends_with(PAGE));
            assert_eq!(status(plain(link, "")), 404);
            let mut page = format!("ws://{host}/talk").into_client_request().unwrap();
            page.headers_mut()
                .insert("Origin", format!("http://{host}").parse().unwrap());
            let _phone = handshake(page, TcpStream::connect(host).unwrap()).unwrap();

            let host_header = format!("Host: {host}\r\n");
            let upgrade = UPGRADE.replace("localhost", host);
            let auth = format!("Authorization: Bearer {}\r\n", key(link));
            for (route, fields) in [
                ("GET /v1/capabilities", &host_header),
                ("GET /v1/models", &host_header),
                ("GET /v1/audio/voices", &host_header),
                ("POST /v1/audio/speech", &host_header),
                ("POST /v1/audio/transcriptions", &host_header),
                ("GET /v1/realtime", &upgrade),
            ] {
                let send = |headers: &str| {
                    request(link, &format!("{route} HTTP/1.1\r\n{fields}{headers}\r\n"))
                };
                for headers in [
                    "",
                    "Authorization: Bearer unused\r\n",
                    "Authorization: Bearer wrong\r\n",
                    &format!("Boubou-Runner-Key: {RUNNER_KEY}\r\n"),
                ] {
                    api_refusal(&send(headers), 401, "invalid_api_key");
                }
                api_refusal(&send(&auth.repeat(2)), 400, "ambiguous_credentials");
                let reply = send(&auth);
                match route {
                    "GET /v1/capabilities" => assert!(reply.starts_with("HTTP/1.1 200 ")),
                    "GET /v1/models" => {
                        assert!(reply.starts_with("HTTP/1.1 200 "));
                        assert_eq!(reply.contains(r#""data":[]"#), !modular);
                    }
                    _ if !modular => {
                        api_refusal(&reply, 400, "unsupported_profile");
                        assert!(reply.contains("boubou serve kokoro:82m --local --require-key"));
                    }
                    "GET /v1/audio/voices" => assert!(reply.ends_with(VOICES)),
                    _ => api_refusal(&reply, 409, "busy"),
                }
            }
            assert!(door.asks.is_empty());
        }
        server.set_nonblocking(true).unwrap();
        assert_eq!(server.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    }

    #[test]
    fn lan_requests_check_the_route_then_tls_before_keys_profile_or_capacity() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let cache = cache();
        for require_key in [false, true] {
            for api in [None, offers(server.local_addr().unwrap())] {
                let modular = api.is_some();
                let (door, link) = lan(&cache, api, require_key);
                remember_both(&door.approvals);
                let key = key(&link);
                let tls = || lan_tls(&cache, &link);
                let _phone = talk(&link, key, tls()).unwrap();
                let web = "Origin: null\r\n";
                let auth = format!("Authorization: Bearer {key}\r\n");
                let ask = |line: &str, headers: &str| {
                    let head = format!(
                        "{line} HTTP/1.1\r\n{web}X-Forwarded-Proto: https\r\n{headers}\r\n"
                    );
                    let reply = request(&link, &head);
                    assert!(!reply.contains(key) && !reply.contains("kokoro"));
                    reply
                };
                api_error(&ask("GET /v1/missing", &auth), 404, "not_found");
                api_error(
                    &ask("GET /v1/audio/speech", &auth),
                    405,
                    "method_not_allowed",
                );
                api_error(&ask("GET /v1/realtime", &auth), 400, "invalid_request");
                let preflight = ask("OPTIONS /v1/realtime?key=wrong", &auth);
                assert!(preflight.starts_with("HTTP/1.1 204 "));
                assert!(preflight.contains("Access-Control-Allow-Methods: GET\r\n"));
                assert!(preflight.contains("Access-Control-Allow-Private-Network: true\r\n"));

                for (line, fields) in [
                    ("GET /v1/capabilities", ""),
                    ("GET /v1/models", ""),
                    ("GET /v1/audio/voices", ""),
                    ("POST /v1/audio/speech", ""),
                    ("POST /v1/audio/transcriptions", ""),
                    ("GET /v1/realtime", UPGRADE),
                ] {
                    let headers = format!("{fields}{auth}");
                    let with_key = format!("{line}?key={key}");
                    for reply in [
                        ask(line, &headers),
                        ask(&with_key, fields),
                        ask(&with_key, &headers),
                    ] {
                        api_error(&reply, 403, "tls_required");
                    }
                    let encrypted = |route: &str, fields: &str| {
                        exchange(
                            tls(),
                            &format!(
                                "{route} HTTP/1.1\r\n{web}X-Forwarded-Proto: http\r\n{fields}\r\n"
                            ),
                        )
                    };
                    api_error(
                        &encrypted(&with_key, &headers),
                        400,
                        "ambiguous_credentials",
                    );
                    let reply = encrypted(line, &headers);
                    assert_eq!(encrypted(&with_key, fields), reply);
                    match line {
                        "GET /v1/capabilities" | "GET /v1/models" => {
                            assert!(reply.starts_with("HTTP/1.1 200 "))
                        }
                        _ if !modular => api_error(&reply, 400, "unsupported_profile"),
                        "GET /v1/audio/voices" => assert!(reply.ends_with(VOICES)),
                        _ => api_error(&reply, 409, "busy"),
                    }
                }
                let offer =
                    format!("{UPGRADE}Sec-WebSocket-Protocol: realtime, {KEY_PROTOCOL}{key}\r\n");
                api_error(&ask("GET /v1/realtime", &offer), 403, "tls_required");
                assert!(door.asks.is_empty());
            }
        }
        server.set_nonblocking(true).unwrap();
        assert_eq!(server.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
        fs::remove_dir_all(cache).unwrap();
    }

    #[test]
    fn require_key_skips_the_robot_prompt_and_preserves_saved_approvals() {
        let cache = cache();
        let server = model_server();
        for saved in [false, true] {
            if saved {
                remember_both(&Approvals::load(&cache));
            }
            for api in [None, offers(server)] {
                let modular = api.is_some();
                let (door, link) = lan(&cache, api, true);
                let notices = door.approvals.startup(false);
                assert_eq!(notices.len(), if saved { 2 } else { 0 });
                assert!(notices.iter().all(|line| line.contains("inactive")));
                assert_eq!(status(plain(&link, key(&link))), 404);
                for credential in [None, Some("DUMMY"), Some("unused"), Some("wrong")] {
                    assert_eq!(status(realtime(&link, "", credential, None)), 403);
                    let auth = credential
                        .map_or(String::new(), |v| format!("Authorization: Bearer {v}\r\n"));
                    let head = format!("GET /v1/realtime HTTP/1.1\r\n{UPGRADE}{auth}\r\n");
                    api_refusal(
                        &exchange(lan_tls(&cache, &link), &head),
                        401,
                        "invalid_api_key",
                    );
                }
                let query = format!("?key={}", key(&link));
                assert_eq!(status(realtime(&link, &query, Some(key(&link)), None)), 403);
                let url = format!("wss://{}/v1/realtime{query}", address(&link));
                let keyed = handshake(url, lan_tls(&cache, &link));
                if modular {
                    assert_eq!(keyed.unwrap().read().unwrap().to_text().unwrap(), "created");
                } else {
                    assert_eq!(status(keyed), 400);
                }
                assert!(door.asks.is_empty());
            }
        }
        let (door, link) = lan(&cache, offers(server), false);
        let _robot = realtime(&link, "", Some("DUMMY"), None).unwrap();
        assert_eq!(status(robot(&cache, &link, true)), 409);
        assert!(door.asks.is_empty());
        fs::remove_dir_all(cache).unwrap();
    }

    #[test]
    fn a_service_on_the_lan_takes_only_the_key_over_tls_and_ignores_saved_approvals() {
        let cache = cache();
        let server = model_server();
        remember_both(&Approvals::load(&cache));
        let (door, link) = lan_door(&cache, offers(server), false, true);
        assert!(!door.approvals_active);
        for credential in [None, Some("DUMMY"), Some("unused")] {
            let auth =
                credential.map_or(String::new(), |v| format!("Authorization: Bearer {v}\r\n"));
            let head = format!("GET /v1/realtime HTTP/1.1\r\n{UPGRADE}{auth}\r\n");
            api_refusal(&request(&link, &head), 403, "tls_required");
            api_refusal(
                &exchange(lan_tls(&cache, &link), &head),
                401,
                "invalid_api_key",
            );
        }
        let keyed = Some(key(&link));
        assert_eq!(status(realtime(&link, "", keyed, None)), 403);
        let models = format!(
            "GET /v1/models HTTP/1.1\r\nAuthorization: Bearer {}\r\n\r\n",
            key(&link)
        );
        assert!(exchange(lan_tls(&cache, &link), &models).starts_with("HTTP/1.1 200 "));
        let url = format!("wss://{}/v1/realtime?key={}", address(&link), key(&link));
        let mut keyed = handshake(url, lan_tls(&cache, &link)).unwrap();
        assert_eq!(keyed.read().unwrap().to_text().unwrap(), "created");
        assert!(door.asks.is_empty());
        fs::remove_dir_all(cache).unwrap();
    }

    #[test]
    fn only_a_direct_realtime_robot_can_use_device_approval() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let cache = cache();
        let (door, link) = lan(&cache, offers(server.local_addr().unwrap()), false);
        for saved in [false, true] {
            if saved {
                remember_both(&door.approvals);
            }
            assert_eq!(status(talk(&link, "", lan_tls(&cache, &link))), 404);
            for route in [
                "GET /v1/capabilities",
                "GET /v1/models",
                "GET /v1/audio/voices",
                "POST /v1/audio/speech",
                "POST /v1/audio/transcriptions",
            ] {
                for auth in ["", "Authorization: Bearer DUMMY\r\n"] {
                    let head = format!("{route} HTTP/1.1\r\nHost: device\r\n{auth}\r\n");
                    api_refusal(&request(&link, &head), 403, "tls_required");
                    api_refusal(
                        &exchange(lan_tls(&cache, &link), &head),
                        401,
                        "invalid_api_key",
                    );
                }
            }
            for (query, extra) in [
                ("?key", ""),
                ("?k%65y=", ""),
                ("?key=DUMMY", ""),
                ("?key=wrong", ""),
                ("", "Authorization: Bearer unused\r\n"),
                ("", "Authorization: Bearer dummy\r\n"),
                ("", "Authorization: Bearer wrong\r\n"),
                ("", "Origin: null\r\n"),
                ("", "X-Forwarded-Proto: https\r\n"),
                (
                    "",
                    "Sec-WebSocket-Protocol: realtime, openai-insecure-api-key.DUMMY\r\n",
                ),
                ("", "Sec-Fetch-Site: same-origin\r\n"),
                (
                    "",
                    "X-Forwarded-For: 127.0.0.1\r\nAuthorization: Bearer DUMMY\r\n",
                ),
            ] {
                let head = format!("GET /v1/realtime{query} HTTP/1.1\r\n{UPGRADE}{extra}\r\n");
                api_refusal(&request(&link, &head), 403, "tls_required");
                api_refusal(
                    &exchange(lan_tls(&cache, &link), &head),
                    401,
                    "invalid_api_key",
                );
            }
            assert_eq!(status(realtime(&link, "", Some("DUMMY"), SITE)), 403);
            assert_eq!(
                status(realtime(&link, "?key=wrong", Some("DUMMY"), None)),
                403
            );
            assert!(door.asks.is_empty());
        }
        let (liquid, link) = lan(&cache, None, false);
        for auth in ["", "Authorization: Bearer DUMMY\r\n"] {
            let head = format!("GET /v1/capabilities HTTP/1.1\r\nHost: device\r\n{auth}\r\n");
            api_refusal(&request(&link, &head), 403, "tls_required");
            api_refusal(
                &exchange(lan_tls(&cache, &link), &head),
                401,
                "invalid_api_key",
            );
        }
        assert_eq!(status(realtime(&link, "", None, None)), 404);
        assert_eq!(status(realtime(&link, "", Some("wrong"), None)), 403);
        assert!(liquid.asks.is_empty());
        server.set_nonblocking(true).unwrap();
        assert_eq!(server.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
        fs::remove_dir_all(cache).unwrap();
    }

    #[test]
    fn robots_and_programs_are_carried_to_the_realtime_api() {
        let cache = cache();
        let (door, links) = loopback(&cache, offers(model_server()), false);
        fs::remove_dir_all(cache).unwrap();
        let guide = links.guide(&Ink::default(), 80, &[]).join("\n");
        assert!(links.bare.is_none());
        assert!(!guide.contains("DUMMY") && !guide.contains(approval::CHOICES));
        let link = links.here;
        let key = key(&link);
        assert!(guide.contains(&format!("ws://{}/v1/realtime", address(&link))));
        assert!(!guide.contains("?key="));
        // Without a LAN address the web and native apps use the same URL.
        let here = format!("http://{}/v1", address(&link));
        assert_eq!(links.api_here, here);
        assert_eq!(links.api_elsewhere, here);
        assert!(links.key == key);
        assert_eq!(links.voice.as_deref(), Some("default"));
        for credential in [None, Some("wrong"), Some("unused"), Some("DUMMY")] {
            assert_eq!(status(realtime(&link, "", credential, SITE)), 401);
        }
        assert_eq!(status(realtime(&link, "?key=wrong", Some(key), SITE)), 400);
        assert_eq!(status(realtime(&link, "", Some("DUMMY"), None)), 401);
        assert!(door.asks.is_empty());
        // A model without a Realtime API has nothing to offer them.
        let (_other, other) = local();
        assert_eq!(
            status(realtime(&other, "", Some(self::key(&other)), None)),
            400
        );

        // A program on this computer needs neither the key nor a question.
        let mut own = realtime(&link, "", None, None).unwrap();
        assert_eq!(own.read().unwrap().to_text().unwrap(), "created");
        own.close(None).unwrap();
        drop(own);

        let mut sdk = once_free(|| realtime(&link, "", Some("unused"), None));
        assert_eq!(sdk.read().unwrap().to_text().unwrap(), "created");
        drop(sdk);

        let mut robot = once_free(|| realtime(&link, "?model=any", Some(key), None));
        assert_eq!(robot.read().unwrap().to_text().unwrap(), "created");
        robot.send("hello".into()).unwrap();
        assert_eq!(robot.read().unwrap().to_text().unwrap(), "hello");
        assert_eq!(status(plain(&link, key)), 409, "One visitor at a time");
        assert_eq!(status(realtime(&link, "", Some(key), SITE)), 409);
        robot.close(None).unwrap();
        drop(robot);

        // Once it has left, a program that sends the key as its API key takes the seat.
        let mut program = once_free(|| realtime(&link, "", Some(key), None));
        assert_eq!(program.read().unwrap().to_text().unwrap(), "created");
        // Neither took the conversation's audio device.
        let stopped = AtomicBool::new(false);
        let idle = || {
            stopped.store(true, Ordering::SeqCst);
            Ok(())
        };
        assert!(door.next_guest(&stopped, idle).unwrap().is_none());
    }

    #[test]
    fn a_service_with_a_certified_name_also_reports_the_address_and_its_certificate() {
        let links = Links {
            here: "http://127.0.0.1:2682/#key".into(),
            key: "key".into(),
            require_key: false,
            network: Some("https://name:2682/#key".into()),
            fallback: Some("https://192.168.1.20:2682/#key".into()),
            bare: None,
            api_here: "http://127.0.0.1:2682/v1".into(),
            api_elsewhere: "https://name:2682/v1".into(),
            voice: None,
            private_voice: false,
            reads_aloud: true,
        };
        let cache = Path::new("/cache");
        let ready = links.ready("kokoro:82m", Some(Ipv4Addr::new(192, 168, 1, 20)), cache);
        let expected = "Ready. Serving kokoro:82m at http://127.0.0.1:2682/v1 and https://name:2682/v1 or https://192.168.1.20:2682/v1, with the certificate for the address in /cache/serve/192.168.1.20/certificate.der. Apps read the API key from /cache/serve/key.";
        assert_eq!(ready, expected);
    }

    #[test]
    fn the_guide_sets_the_phone_apart_from_what_a_robot_types() {
        let links = Links {
            here: "http://127.0.0.1:2682/#key".into(),
            key: "key".into(),
            require_key: false,
            network: Some("https://name:2682/#key".into()),
            fallback: Some("https://192.168.1.20:2682/#key".into()),
            bare: Some((Ipv4Addr::new(192, 168, 1, 20), 2682)),
            api_here: "http://127.0.0.1:2682/v1".into(),
            api_elsewhere: "https://name:2682/v1".into(),
            voice: Some("serena".into()),
            private_voice: false,
            reads_aloud: true,
        };
        // In a log: the same sections, without escape codes or a code to scan.
        let plain = links.guide(&Ink::default(), 80, &[]).join("\n");
        assert!(!plain.contains('\x1b'));
        let at = |title: &str| plain.find(&format!("\n  {title}\n")).expect(title);
        let order = ["Phone", "Realtime", APP_HERE, APP_ELSEWHERE, progress::HERE];
        assert!(order.map(at).is_sorted(), "{plain}");
        assert!(plain.contains("\n     Address   192.168.1.20\n     Port      2682\n"));
        assert!(plain.contains("API key   leave blank or enter DUMMY"));
        assert!(plain.contains("prefer WSS"));
        assert!(plain.contains("others on the network may hear"));
        assert!(plain.contains(approval::CHOICES));
        assert!(plain.contains("LAN WSS   wss://name:2682/v1/realtime\n"));
        assert!(plain.contains("wss://name:2682/v1/realtime?key=key\n"));
        // An app on this computer gets every value its voice settings ask for, and no question.
        let app = "\n     API URL   http://127.0.0.1:2682/v1\n     Model     boubou\n     Voice     serena\n     API key   leave blank or enter unused\n";
        assert!(plain.contains(app), "{plain}");
        // A web app, or one on another device, gets the address by name and the key.
        let elsewhere = "\n     API URL   https://name:2682/v1\n     API key   key\n";
        assert!(plain.contains(elsewhere), "{plain}");

        // On a terminal the code sits under Phone, and the two values to type stand out.
        let ink = Ink {
            bold: "<b>",
            accent: "<accent>".into(),
            ..Ink::default()
        };
        let styled = links.guide(&ink, 80, &["<code>".into()]).join("\n");
        assert!(at("Phone") < styled.find("\n\n  <code>\n\n").unwrap());
        assert!(styled.contains("Address   <b><accent>192.168.1.20\n"));
        assert!(styled.contains("Port      <b><accent>2682\n"));

        // A model without an API for robots offers them nothing.
        let page = Links {
            bare: None,
            voice: None,
            ..links
        };
        let offered = page.guide(&ink, 80, &[]).concat();
        // Without speech, no app is told to set up a voice that would read nothing aloud.
        let talk_only = Links {
            voice: Some("serena".into()),
            reads_aloud: false,
            ..page
        };
        let only = talk_only.guide(&ink, 80, &[]).concat();
        assert!(only.contains("Local WS") && only.contains("API key"));
        assert!(only.contains("   Model     ") && !only.contains("   Voice     "));
        assert!(!only.contains(APP_HERE) && !only.contains(APP_ELSEWHERE));
        assert!(!offered.contains("Realtime") && !offered.contains(APP_HERE));
        assert!(!offered.contains(APP_ELSEWHERE));
    }

    #[test]
    fn the_guide_keeps_api_keys_off_plaintext_links_and_respects_require_key() {
        let cache = cache();
        let api = model_server();
        let lan = Some(Ipv4Addr::LOCALHOST);
        for (network, api, require_key) in [
            (None, None, true),
            (None, offers(api), true),
            (lan, None, true),
            (lan, offers(api), true),
            (None, None, false),
            (lan, None, false),
            (None, offers(api), false),
            (lan, offers(api), false),
        ] {
            let modular = api.is_some();
            let service = api.map_or(LIQUID, Service::Modular);
            let (_door, links) =
                Door::bind(0, &cache, network, service, None, require_key, false).unwrap();
            let guide = links.guide(&Ink::default(), 80, &[]).join("\n");
            let key = key(&links.here);
            assert!(guide.contains(&format!("API key   {key}")));
            assert!(guide.contains("Bearer"));
            if require_key {
                for hint in [
                    "leave blank",
                    "unused",
                    "DUMMY",
                    approval::CHOICES,
                    GUIDE,
                    APPS,
                ] {
                    assert!(!guide.contains(hint), "{hint}");
                }
            }
            let host = address(&links.here);
            assert!(guide.contains(&format!("API URL   http://{host}/v1")));
            assert_eq!(
                guide.contains(&format!("https://{host}/v1")),
                network.is_some()
            );
            assert_eq!(guide.contains("self-signed certificate"), network.is_some());
            for url in guide.split_whitespace().filter(|url| url.contains("?key=")) {
                assert!(url.starts_with("wss://"));
            }
            if modular {
                assert!(guide.contains(&format!("Local WS  ws://{host}/v1/realtime\n")));
                assert!(guide.contains("realtime and openai-insecure-api-key.<key>"));
                if let Some(address) = network {
                    let url = format!("wss://{host}/v1/realtime?key={key}");
                    assert!(guide.contains(&url));
                    let cert = fs::read(cache.join("serve/127.0.0.1/certificate.der")).unwrap();
                    let port = host.parse::<SocketAddr>().unwrap().port();
                    let tls = client(&cert, IpAddr::from(address).into(), port);
                    let mut socket = handshake(url, tls).unwrap();
                    assert_eq!(socket.read().unwrap().to_text().unwrap(), "created");
                } else {
                    assert!(!guide.contains("?key="));
                    let mut socket = realtime(&links.here, "", Some(key), None).unwrap();
                    assert_eq!(socket.read().unwrap().to_text().unwrap(), "created");
                }
            } else {
                assert!(guide.contains("GET /v1/capabilities"));
                assert!(guide.contains("GET /v1/models"));
                assert!(!guide.contains("Realtime"));
            }
        }
        fs::remove_dir_all(cache).unwrap();
    }

    #[test]
    fn the_code_is_small_and_made_of_whole_cells() {
        let link = "https://192-168-100-120.abcdefghijklmnop.lan.runboubou.com:26820/#00112233445566778899aabbccddeeff";
        let lines = code(tui::Paint(tui::Colors::Basic), link).unwrap();
        // The longest link a network gives still fits 37 modules, with two light ones around.
        assert_eq!(lines.len(), 21);
        let (light, dark) = ("\x1b[97m\x1b[107m▀", "\x1b[30m\x1b[40m▀");
        assert_eq!(lines[0], light.repeat(41));
        // The corner pattern starts dark over dark, after the margin.
        assert!(lines[1].starts_with(&format!("{light}{light}{dark}")));
        assert!(lines.iter().all(|line| line.matches('▀').count() == 41));
    }

    #[test]
    fn concurrent_starts_merge_only_remembered_approvals_in_a_private_file() {
        let cache = cache();
        let first = Approvals::load(&cache);
        let second = Approvals::load(&cache);
        let other = Robot::realtime([10, 0, 0, 9].into(), true);
        first.record(other, Decision::UntilExit, || true).unwrap();
        second.record(other, Decision::Deny, || true).unwrap();
        thread::scope(|scope| {
            scope.spawn(|| first.record(WS, Decision::Remember, || true).unwrap());
            scope.spawn(|| second.record(WSS, Decision::Remember, || true).unwrap());
        });
        let file = cache.join("serve/grants.json");
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let bytes = fs::read(&file).unwrap();
        let mut stored: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        for grant in stored["grants"].as_array_mut().unwrap() {
            let generation = grant.as_object_mut().unwrap().remove("generation").unwrap();
            assert!(generation.as_u64().unwrap() > 0);
        }
        assert_eq!(
            stored,
            serde_json::json!({"version": 2, "grants": [
                {"scope": "realtime", "peer": ROBOT, "transport": "ws"},
                {"scope": "realtime", "peer": ROBOT, "transport": "wss"}
            ]})
        );
        let later = Approvals::load(&cache);
        assert_eq!(later.get(other), None);
        for robot in [WS, WSS] {
            assert_eq!(later.get(robot), Some(Decision::Remember));
        }
        // The last caller can leave while another start holds the cache lock.
        assert!(later.record(other, Decision::Remember, || false).is_err());
        assert_eq!(later.get(other), None);
        assert_eq!(fs::read(file).unwrap(), bytes);
        assert!(!cache.join("serve/grants.partial").exists());
        fs::remove_dir_all(cache).unwrap();
    }

    #[test]
    fn a_robot_that_leaves_while_its_retry_is_checked_gets_no_temporary_decision() {
        let (door, _) = local();
        for choice in [Decision::UntilExit, Decision::Deny] {
            let (answer, replies) = mpsc::channel();
            let join = |connected| {
                door.asks.join(
                    WS,
                    Waiter {
                        until: Instant::now() + ASKING,
                        connected,
                        answer: answer.clone(),
                    },
                );
            };
            let connected = Arc::new(AtomicBool::new(true));
            let first = connected.clone();
            join(Box::new(move || first.load(Ordering::SeqCst)));
            let ask = question(&door);
            // Both connections close after the first passed its individual check.
            join(Box::new(move || {
                connected.store(false, Ordering::SeqCst);
                false
            }));
            door.settle(ask, &AtomicBool::new(false), || Ok(Some(choice)))
                .unwrap();
            assert_eq!(door.approvals.get(WS), None);
            assert!(replies.try_recv().unwrap().is_none());
        }
    }

    #[test]
    fn an_expired_approval_frees_the_terminal_while_the_cache_is_locked() {
        let cache = cache();
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let (door, link) = lan(&cache, offers(server.local_addr().unwrap()), false);
        let mut client = robot_stream(&cache, &link, true);
        write!(client, "GET /v1/realtime HTTP/1.1\r\n{UPGRADE}\r\n").unwrap();
        let ask = question(&door);
        let lock = hold(&cache.join("serve")).unwrap();
        let (done, finished) = mpsc::channel();
        thread::scope(|scope| {
            let other = scope.spawn(move || {
                let result = finished.recv_timeout(ASKING + Duration::from_secs(2));
                drop(lock);
                result
            });
            door.settle(ask, &AtomicBool::new(false), || {
                Ok(Some(Decision::Remember))
            })
            .unwrap();
            let _ = done.send(());
            other
                .join()
                .unwrap()
                .expect("Still waiting on the cache lock");
        });
        api_refusal(&exchange(client, ""), 403, "device_denied");
        assert_eq!(door.approvals.get(WSS), None);
        assert!(!cache.join("serve/grants.json").exists());
        server.set_nonblocking(true).unwrap();
        assert_eq!(server.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
        fs::remove_dir_all(cache).unwrap();
    }

    #[test]
    fn damaged_unknown_or_exposed_approval_files_are_ignored_and_preserved() {
        let cache = cache();
        fs::create_dir_all(cache.join("serve")).unwrap();
        let file = cache.join("serve/grants.json");
        let grant = r#"{"peer":"192.168.1.7","transport":"ws","scope":"realtime"}"#;
        let saved = format!(r#"{{"version":1,"grants":[{grant}]}}"#);
        let mut current = serde_json::json!({"version": 2, "grants": [WS, WS]});
        current["grants"][0]["generation"] = 1.into();
        current["grants"][1]["generation"] = 2.into();
        for body in [
            "broken".into(),
            current.to_string(),
            serde_json::json!({"version": 3, "grants": []}).to_string(),
            format!("[1,[{grant}]]"),
            saved.replace(grant, r#"["realtime","192.168.1.7","ws"]"#),
            saved.replace("version\":1", "version\":2"),
            saved.replace("\"version\"", "\"version\":2,\"version\""),
            saved.replace("realtime", "speech"),
            saved.replace("\"ws\"", "\"other\""),
            saved.replace("\"ws\"", r#"{"ws":null}"#),
            saved.replace("192.168.1.7", "127.0.0.1"),
            saved.replace(grant, &format!("{grant},{{}}")),
            saved.replace("\"scope\"", "\"unknown\":true,\"scope\""),
            saved.clone(),
        ] {
            private(&file).unwrap().write_all(body.as_bytes()).unwrap();
            if body == saved {
                fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
            }
            let approvals = Approvals::load(&cache);
            assert_eq!(approvals.get(WS), None, "{body}");
            assert!(
                approvals
                    .startup(true)
                    .join("\n")
                    .contains("approvals ignored")
            );
            assert!(approvals.record(WSS, Decision::Remember, || true).is_err());
            assert_eq!(approvals.get(WSS), None);
            assert_eq!(fs::read_to_string(&file).unwrap(), body);
        }
        fs::remove_dir_all(cache).unwrap();
    }

    #[test]
    fn robots_waiting_for_approval_are_capped_per_address_and_in_all() {
        let server = model_server();
        let stopped = AtomicBool::new(false);
        let cache = cache();
        let (door, link) = lan(&cache, offers(server), false);
        // Refused at once, without a question, where an asked robot waits out `ASKING`.
        let refused_at_once = |encrypted| {
            let started = Instant::now();
            assert_eq!(status(robot(&cache, &link, encrypted)), 403);
            assert!(
                started.elapsed() < ASKING,
                "The robot waited for a question"
            );
        };
        // One address shares four places over WS and WSS.
        let mut held: Vec<_> = [WS, WS, WSS, WS]
            .into_iter()
            .map(|robot| hold_question(&door.asks, robot).unwrap())
            .collect();
        assert!(hold_question(&door.asks, WSS).is_none());
        refused_at_once(false);
        assert_eq!(door.asks.pending().len(), 2);
        // Another address still gets its own question.
        let other = hold_question(&door.asks, OTHER).unwrap();
        // A place left by a robot that gave up lets the next one be asked.
        held.pop().unwrap().store(false, Ordering::SeqCst);
        thread::scope(|scope| {
            let visit = scope.spawn(|| robot(&cache, &link, false));
            let until = Instant::now() + ASKING;
            while door.asks.pending()[0].waiting.len() != 3 {
                assert!(Instant::now() < until, "The robot was not asked");
                thread::sleep(Duration::from_millis(2));
            }
            let ask = question(&door);
            assert_eq!(ask.1, WS);
            door.settle(ask, &stopped, || Ok(Some(Decision::UntilExit)))
                .unwrap();
            let mut socket = visit.join().unwrap().unwrap();
            assert_eq!(socket.read().unwrap().to_text().unwrap(), "created");
        });
        drop((held, other));
        door.asks.0.lock().unwrap().clear();
        // Robots from many addresses wait in at most half of the 32 connections.
        let many: Vec<_> = (1..=16)
            .map(|n| {
                let robot = Robot::realtime(Ipv4Addr::new(192, 168, 2, n), false);
                hold_question(&door.asks, robot).unwrap()
            })
            .collect();
        assert!(hold_question(&door.asks, OTHER).is_none());
        refused_at_once(true);
        many[0].store(false, Ordering::SeqCst);
        assert!(hold_question(&door.asks, OTHER).is_some());
        drop(many);
        fs::remove_dir_all(cache).unwrap();
    }

    #[test]
    fn robots_keep_their_places_while_their_approval_is_saved() {
        let cache = cache();
        let (door, _) = lan(&cache, offers(model_server()), false);
        let stopped = AtomicBool::new(false);
        let other = |n| Robot::realtime(Ipv4Addr::new(192, 168, 2, n), false);
        // Four connections share the question to answer, and eleven robots wait behind it.
        let held: Vec<_> = (0..3)
            .map(|_| hold_question(&door.asks, WS).unwrap())
            .collect();
        let replies = queue_robot(&door, WS);
        for n in 1..=11 {
            hold_question(&door.asks, other(n)).unwrap();
        }
        let ask = question(&door);
        saving(&door, &cache, ask, &stopped, |asks| {
            // The address has used its four places, over WS and WSS together.
            assert!(hold_question(asks, WSS).is_none());
            // Another address gets the sixteenth place, and then there are none.
            hold_question(asks, other(12)).unwrap();
            assert!(hold_question(asks, other(13)).is_none());
            // A robot that leaves frees its place, and so does one that times out.
            held[0].store(false, Ordering::SeqCst);
            hold_question(asks, WSS).unwrap();
            assert!(hold_question(asks, WSS).is_none());
            asks.0.lock().unwrap()[0].waiting[0].until = Instant::now();
            hold_question(asks, WSS).unwrap();
            assert!(hold_question(asks, WSS).is_none());
        });
        // The other two have their answer, so their places are free too.
        let approval = replies.try_recv().unwrap().unwrap();
        assert_eq!(approval.decision, Decision::Remember);
        for _ in 0..2 {
            hold_question(&door.asks, WSS).unwrap();
        }
        assert!(hold_question(&door.asks, WSS).is_none());
        fs::remove_dir_all(cache).unwrap();
    }

    #[test]
    fn a_robot_that_comes_during_a_save_gets_a_question_of_its_own() {
        let stopped = AtomicBool::new(false);
        for (stays, saves) in [(true, true), (true, false), (false, true)] {
            let cache = cache();
            let (door, _) = lan(&cache, offers(model_server()), false);
            if !saves {
                fs::create_dir(cache.join("serve/grants.partial")).unwrap();
            }
            let first = hold_question(&door.asks, WS).unwrap();
            let ask = question(&door);
            let (late, own) = saving(&door, &cache, ask, &stopped, |asks| {
                let (answer, late) = mpsc::channel();
                let waiter = Waiter {
                    until: Instant::now() + Duration::from_secs(5),
                    connected: Box::new(|| true),
                    answer,
                };
                assert!(asks.join(WS, waiter));
                first.store(stays, Ordering::SeqCst);
                // This also clears away the first question if its robot has left.
                (late, asks.next().unwrap())
            });
            assert!(own.1 == WS && own.0 != ask.0);
            assert!(late.try_recv().is_err(), "Shared an earlier answer");
            // Only a saved decision covers it. Otherwise the person has to answer again.
            let saved = stays && saves;
            door.settle(own, &stopped, || {
                assert!(!saved, "Asked twice");
                Ok(Some(Decision::Deny))
            })
            .unwrap();
            let approval = late.try_recv().unwrap();
            assert_eq!(
                approval.map(|a| a.decision),
                saved.then_some(Decision::Remember)
            );
            assert!(door.asks.is_empty());
            fs::remove_dir_all(cache).unwrap();
        }
    }

    #[test]
    fn stopping_boubou_during_a_save_does_not_deny_the_robot() {
        let cache = cache();
        let (door, _) = lan(&cache, offers(model_server()), false);
        let replies = queue_robot(&door, WS);
        let ask = question(&door);
        let stopped = AtomicBool::new(false);
        saving(&door, &cache, ask, &stopped, |_| {
            stopped.store(true, Ordering::SeqCst)
        });
        // It hears nothing until the door has closed and can say so.
        assert_eq!(replies.try_recv().err(), Some(mpsc::TryRecvError::Empty));
        let guest = door.next_guest(&stopped, || panic!("Kept waiting"));
        assert!(guest.unwrap().is_none());
        let gone = Some(mpsc::TryRecvError::Disconnected);
        assert_eq!(replies.try_recv().err(), gone);
        assert!(!cache.join("serve/grants.json").exists());
        fs::remove_dir_all(cache).unwrap();
    }

    #[test]
    fn robot_prompts_and_decisions_stay_on_the_requested_transport() {
        let server = model_server();
        let stopped = AtomicBool::new(false);
        for encrypted in [false, true] {
            let cache = cache();
            let (door, link) = lan(&cache, offers(server), false);
            let visit = |tls| robot(&cache, &link, tls);
            thread::scope(|scope| {
                let first = scope.spawn(|| visit(encrypted));
                let one = question(&door);
                assert_eq!(one.1, Robot::realtime(ROBOT, encrypted));
                let second = scope.spawn(|| visit(!encrypted));
                let until = Instant::now() + ASKING;
                while door.asks.pending().len() != 2 {
                    assert!(Instant::now() < until, "WS and WSS shared a prompt");
                    thread::sleep(Duration::from_millis(2));
                }
                door.settle(one, &stopped, || Ok(Some(Decision::Deny)))
                    .unwrap();
                assert_eq!(status(first.join().unwrap()), 403);
                let two = question(&door);
                assert_eq!(two.1, Robot::realtime(ROBOT, !encrypted));
                door.settle(two, &stopped, || Ok(Some(Decision::UntilExit)))
                    .unwrap();
                let mut socket = second.join().unwrap().unwrap();
                assert_eq!(socket.read().unwrap().to_text().unwrap(), "created");
                assert_eq!(status(visit(encrypted)), 403);
                assert_eq!(status(visit(!encrypted)), 409);
                assert!(door.asks.is_empty());
            });
            assert!(!cache.join("serve/grants.json").exists());
            let (later, link) = lan(&cache, offers(server), false);
            for tls in [false, true] {
                let denied = asking(
                    &later,
                    || Ok(Some(Decision::Deny)),
                    || robot(&cache, &link, tls),
                );
                assert_eq!(status(denied), 403);
            }
            fs::remove_dir_all(cache).unwrap();
        }
    }

    #[test]
    fn only_remembered_robot_approvals_survive_restart_and_old_addresses_grant_nothing() {
        let server = model_server();
        for encrypted in [false, true] {
            let cache = cache();
            fs::create_dir_all(cache.join("serve")).unwrap();
            fs::write(cache.join("serve/allowed"), format!("{ROBOT}\n")).unwrap();
            let (door, link) = lan(&cache, offers(server), false);
            assert!(
                door.approvals
                    .startup(true)
                    .join("\n")
                    .contains("address-only approvals are ignored")
            );
            let visit = |tls| robot(&cache, &link, tls);
            let temporary = asking(
                &door,
                || Ok(Some(Decision::UntilExit)),
                || visit(!encrypted),
            )
            .unwrap();
            // A second approval is independent of the model being in use.
            let remembered = asking(&door, || Ok(Some(Decision::Remember)), || visit(encrypted));
            assert_eq!(status(remembered), 409);
            drop(temporary);

            let (later, link) = lan(&cache, offers(server), false);
            let saved = Robot::realtime(ROBOT, encrypted);
            assert_eq!(later.approvals.get(saved), Some(Decision::Remember));
            assert_eq!(
                later.approvals.get(Robot::realtime(ROBOT, !encrypted)),
                None
            );
            let startup = later.approvals.startup(true).join("\n");
            let transport = if encrypted { "WSS" } else { "WS" };
            assert!(startup.contains(&format!("{ROBOT} over {transport} (Realtime only)")));
            let mut socket = robot(&cache, &link, encrypted).unwrap();
            assert_eq!(socket.read().unwrap().to_text().unwrap(), "created");
            let denied = asking(
                &later,
                || Ok(Some(Decision::Deny)),
                || robot(&cache, &link, !encrypted),
            );
            assert_eq!(status(denied), 403);
            assert!(later.asks.is_empty());
            fs::remove_dir_all(cache).unwrap();
        }
    }

    #[test]
    fn a_robot_reaches_the_runner_that_serves_when_it_is_allowed() {
        let reserve = || {
            Arc::new(
                socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap(),
            )
        };
        let (old, new) = (reserve(), reserve());
        let (gone, server) = (
            TcpListener::bind("127.0.0.1:0").unwrap(),
            TcpListener::bind("127.0.0.1:0").unwrap(),
        );
        let api = |listener: &TcpListener, held: &Arc<socket2::Socket>| Api {
            reservation: Arc::downgrade(held),
            ..offers(listener.local_addr().unwrap()).unwrap()
        };
        let cache = cache();
        let (door, link) = lan(&cache, Some(api(&gone, &old)), false);
        let visit = || {
            let upgrade = format!("GET /v1/realtime HTTP/1.1\r\n{UPGRADE}\r\n");
            request(&link, &upgrade)
        };
        let replace = {
            let next = api(&server, &new);
            || {
                drop(old);
                let next = Service::Modular(next);
                door.replace(next, &AtomicBool::new(false), || Ok(()))?;
                Ok(Some(Decision::UntilExit))
            }
        };
        let answer = || {
            let until = Instant::now() + Duration::from_secs(5);
            server.set_nonblocking(true).unwrap();
            while Instant::now() < until {
                if let Ok((mut runner, _)) = server.accept() {
                    return runner.write_all(b"HTTP/1.1 418 New\r\n\r\n").unwrap();
                }
                thread::sleep(Duration::from_millis(2));
            }
        };
        let reply = thread::scope(|scope| {
            scope.spawn(answer);
            asking(&door, replace, visit)
        });
        assert!(reply.contains("418"), "{reply}");
        gone.set_nonblocking(true).unwrap();
        assert_eq!(gone.accept().unwrap_err().kind(), ErrorKind::WouldBlock);

        // Without a runner, nobody is asked.
        let (door, link) = lan(&cache, Some(api(&server, &new)), false);
        drop(new);
        let upgrade = format!("GET /v1/realtime HTTP/1.1\r\n{UPGRADE}\r\n");
        api_refusal(&request(&link, &upgrade), 503, "runner_unavailable");
        assert!(door.asks.is_empty());
        fs::remove_dir_all(cache).unwrap();
    }

    #[test]
    fn a_failed_save_denies_the_visit_without_granting_or_stopping_the_server() {
        let cache = cache();
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let (door, link) = lan(&cache, offers(server.local_addr().unwrap()), false);
        fs::create_dir(cache.join("serve/grants.partial")).unwrap();
        let visit = || {
            request(
                &link,
                &format!("GET /v1/realtime HTTP/1.1\r\n{UPGRADE}\r\n"),
            )
        };
        let failed = asking(&door, || Ok(Some(Decision::Remember)), visit);
        api_refusal(&failed, 403, "device_denied");
        assert!(!failed.contains("grants") && !failed.contains(&ROBOT.to_string()));
        assert!(!cache.join("serve/grants.json").exists());
        assert_eq!(door.approvals.get(WS), None);
        let retry = asking(&door, || Ok(Some(Decision::Deny)), visit);
        api_refusal(&retry, 403, "device_denied");
        server.set_nonblocking(true).unwrap();
        assert_eq!(server.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
        fs::remove_dir_all(cache).unwrap();
    }

    #[test]
    fn denied_and_expired_robot_upgrades_never_reach_the_runner() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let cache = cache();
        for encrypted in [false, true] {
            let (door, link) = lan(&cache, offers(server.local_addr().unwrap()), false);
            let visit = || {
                let head = format!("GET /v1/realtime HTTP/1.1\r\n{UPGRADE}\r\n");
                exchange(robot_stream(&cache, &link, encrypted), &head)
            };
            // The request expires even if the person is still answering someone else.
            let replies = queue_robot(&door, OTHER);
            let first = question(&door);
            let started = Instant::now();
            api_refusal(&visit(), 403, "device_denied");
            assert!(started.elapsed() >= ASKING);
            assert_eq!(door.asks.next(), Some(first));
            door.settle(first, &AtomicBool::new(false), || Ok(Some(Decision::Deny)))
                .unwrap();
            assert!(replies.recv().unwrap().is_none());
            assert!(door.asks.is_empty());

            // A key read across the deadline must not count as a decision.
            let expired = asking(
                &door,
                || {
                    thread::sleep(ASKING);
                    Ok(Some(Decision::Remember))
                },
                visit,
            );
            api_refusal(&expired, 403, "device_denied");
            let robot = Robot::realtime(ROBOT, encrypted);
            assert_eq!(door.approvals.get(robot), None);

            let denied = asking(&door, || Ok(Some(Decision::Deny)), visit);
            api_refusal(&denied, 403, "device_denied");
            assert_eq!(door.approvals.get(robot), Some(Decision::Deny));
            api_refusal(&visit(), 403, "device_denied");
            assert!(door.asks.is_empty());
        }
        assert!(!cache.join("serve/grants.json").exists());
        server.set_nonblocking(true).unwrap();
        assert_eq!(server.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
        fs::remove_dir_all(cache).unwrap();
    }

    // A local shutdown can return before the gateway sees the FIN. Wait for the
    // gateway to close its end while the owner is still deciding.
    fn leave_robot(stream: &mut TcpStream) -> io::Result<()> {
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        stream.shutdown(Shutdown::Write)?;
        assert_eq!(stream.read(&mut [0])?, 0);
        Ok(())
    }

    #[test]
    fn a_late_answer_cannot_authorize_or_refuse_a_new_robot_upgrade() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let cache = cache();
        for encrypted in [false, true] {
            for (answer, retry) in [
                (Decision::Remember, false),
                (Decision::Remember, true),
                (Decision::UntilExit, true),
                (Decision::Deny, true),
            ] {
                let (door, link) = lan(&cache, offers(server.local_addr().unwrap()), false);
                let head = format!("GET /v1/realtime HTTP/1.1\r\n{UPGRADE}\r\n");
                let mut leave: Box<dyn FnMut() -> io::Result<()>> = if encrypted {
                    let mut tls = lan_tls(&cache, &link);
                    tls.sock.set_nodelay(true).unwrap();
                    tls.write_all(head.as_bytes()).unwrap();
                    Box::new(move || {
                        // Only the TLS session closes. The TCP connection stays open.
                        tls.conn.send_close_notify();
                        tls.flush()?;
                        // The gateway may close without a reciprocal close_notify.
                        match tls.read(&mut [0]) {
                            Ok(0) => Ok(()),
                            Err(error) if error.kind() == ErrorKind::UnexpectedEof => Ok(()),
                            other => panic!("Expected the gateway to close, got {other:?}"),
                        }
                    })
                } else {
                    let mut plain = TcpStream::connect(address(&link)).unwrap();
                    plain.write_all(head.as_bytes()).unwrap();
                    Box::new(move || leave_robot(&mut plain))
                };
                let old = question(&door);
                let mut back = retry.then(|| robot_stream(&cache, &link, encrypted));
                let stopped = AtomicBool::new(false);
                door.settle(old, &stopped, || {
                    leave()?;
                    if let Some(back) = &mut back {
                        back.write_all(head.as_bytes())?;
                        let until = Instant::now() + Duration::from_secs(5);
                        while door.asks.next().is_none_or(|q| q == old) {
                            assert!(Instant::now() < until, "Reused an abandoned prompt");
                            thread::sleep(Duration::from_millis(2));
                        }
                    }
                    Ok(Some(answer))
                })
                .unwrap();
                assert_eq!(door.approvals.get(old.1), None);
                if let Some(back) = back {
                    let fresh = question(&door);
                    assert_eq!(fresh.1, old.1);
                    assert_ne!(fresh.0, old.0);
                    door.settle(fresh, &stopped, || Ok(Some(Decision::Deny)))
                        .unwrap();
                    api_refusal(&exchange(back, ""), 403, "device_denied");
                }
                assert!(door.asks.is_empty());
            }
        }
        assert!(!cache.join("serve/grants.json").exists());
        server.set_nonblocking(true).unwrap();
        assert_eq!(server.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
        fs::remove_dir_all(cache).unwrap();
    }

    #[test]
    fn a_robot_without_the_key_talks_once_the_person_lets_it_in() {
        let cache = cache();
        let api = model_server();
        let (door, link) = lan(&cache, offers(api), false);
        // A retry starts while the original is still waiting. The original drops out
        // during the decision and must not take the seat from the retry.
        let mut original = TcpStream::connect(address(&link)).unwrap();
        write!(original, "GET /v1/realtime HTTP/1.1\r\n{UPGRADE}\r\n").unwrap();
        let initial = question(&door);
        let mut socket = asking(
            &door,
            || {
                while door.asks.pending().front().unwrap().waiting.len() < 2 {
                    thread::sleep(Duration::from_millis(2));
                }
                assert_eq!(question(&door), initial);
                leave_robot(&mut original)?;
                Ok(Some(Decision::Remember))
            },
            || realtime(&link, "", Some("DUMMY"), None),
        )
        .unwrap();
        assert_eq!(socket.read().unwrap().to_text().unwrap(), "created");
        drop(socket);
        assert_eq!(door.approvals.get(WS), Some(Decision::Remember));

        // A later start lets it in without asking. The page still needs the key.
        let (door, later) = lan(&cache, offers(api), false);
        let mut socket = realtime(&later, "", Some("DUMMY"), None).unwrap();
        assert_eq!(socket.read().unwrap().to_text().unwrap(), "created");
        assert_eq!(status(realtime(&later, "", None, None)), 409);
        assert_eq!(status(realtime(&later, "", None, SITE)), 403);
        assert_eq!(status(plain(&later, "")), 404);
        assert!(door.asks.is_empty());
        fs::remove_dir_all(cache).unwrap();
    }

    #[test]
    fn robot_questions_warn_before_consent_and_ignore_split_cursor_reports() {
        let ws = WS.question(&Ink::default());
        let wss = WSS.question(&Ink::default());
        for (prompt, transport) in [(&ws, "WS"), (&wss, "WSS")] {
            assert!(prompt.contains(&format!("{ROBOT} over {transport} (Realtime only)")));
            assert!(prompt.contains("reassigned"));
            assert!(prompt.contains(approval::MANAGE));
            assert!(
                prompt
                    .ends_with("Deny (Enter)   Allow until exit (Y)   Remember until revoked (R) ")
            );
        }
        assert!(ws.contains("Others on the network may hear") && ws.contains("Prefer WSS"));
        assert!(!wss.contains("unencrypted"));
        let mut input = approval::Input::default();
        let mut read = |keys: &[u8]| input.read(keys, false, |_| false).decision();
        for report in [
            b"\x1b[20;10R".as_slice(),
            b"\x9b20;10R",
            b"\x1bOR",
            b"\x8fR",
        ] {
            for split in 1..report.len() {
                assert_eq!(read(&report[..split]), None);
                assert_eq!(read(&report[split..]), None);
                assert_eq!(read(b"\r"), Some(Decision::Deny));
            }
        }
        assert_eq!(read(b"yR"), Some(Decision::UntilExit));
        assert_eq!(read(b"r"), Some(Decision::Remember));
        assert_eq!(
            input.read(b"LR1\r\x03", true, |_| panic!("Ctrl+C takes precedence")),
            Key::Plain(b'\x03')
        );
    }

    #[test]
    fn an_admission_prompt_ignores_old_keys_and_ends_on_terminal_close() {
        crate::tests::hang_up_with_input(
            "serve::tests::an_admission_prompt_ignores_old_keys_and_ends_on_terminal_close",
            // A terminal cursor report may arrive in the same read as a late key.
            b"ryn\x1b[20;10RyR\x9b20;10",
            &[
                ("waiting for the cursor report", b"R"),
                ("waiting for a fresh key", b"\ryR"),
                ("waiting to allow", b"Yr"),
                ("waiting to remember", b"Ry"),
                ("waiting for the next key", b""),
            ],
            || {
                let cache = cache();
                let (door, link) = lan(&cache, offers(model_server()), false);
                let mut robot = TcpStream::connect(address(&link))?;
                write!(robot, "GET /v1/realtime HTTP/1.1\r\n{UPGRADE}\r\n")?;
                assert_eq!(question(&door).1, WS);
                let temporary = queue_robot(&door, WSS);
                let saved = queue_robot(&door, OTHER);
                let _last = queue_robot(&door, Robot::realtime(OTHER.peer(), true));
                let mut first = true;
                let result = door.wait(&AtomicBool::new(false), || {
                    match door
                        .asks
                        .next()
                        .context("An old key answered the question")?
                        .1
                    {
                        WS if std::mem::take(&mut first) => {
                            eprintln!("waiting for the cursor report")
                        }
                        WS if matches!(*door.input.borrow(), approval::Input::Plain) => {
                            eprintln!("waiting for a fresh key");
                        }
                        WS => {}
                        WSS => eprintln!("waiting to allow"),
                        OTHER => eprintln!("waiting to remember"),
                        _ => eprintln!("waiting for the next key"),
                    }
                    Ok(())
                });
                assert_eq!(door.approvals.get(WS), Some(Decision::Deny));
                assert!(temporary.try_recv()?.is_some() && saved.try_recv()?.is_some());
                let later = Approvals::load(&cache);
                assert_eq!(later.get(WSS), None);
                assert_eq!(later.get(OTHER), Some(Decision::Remember));
                fs::remove_dir_all(cache)?;
                result.map(drop)
            },
        );
    }

    #[test]
    fn closing_the_terminal_ends_an_idle_server() {
        crate::tests::hang_up(
            "serve::tests::closing_the_terminal_ends_an_idle_server",
            "waiting for a visitor",
            || {
                let (door, _) = local();
                let mut ready = false;
                door.wait(&AtomicBool::new(false), || {
                    if !ready {
                        eprintln!("waiting for a visitor");
                        ready = true;
                    }
                    Ok(())
                })
                .map(drop)
            },
        );
    }

    #[test]
    fn thirty_two_connections_are_answered_and_the_next_is_closed_until_one_ends() {
        // Each connection waits for one byte. It answers a "G" with "ok", and a "P" becomes a
        // phone call that outlives the thread that answered it.
        let accept = |mut stream: TcpStream, desk: &Arc<Desk>| {
            let mut first = [0];
            if stream.read(&mut first)? == 1 && first[0] == b'P' {
                let stream: Box<dyn Stream> = Box::new(stream);
                let socket = WebSocket::from_raw_socket(stream, Role::Server, None);
                return Ok(Some(Guest(socket, desk.seat(true).unwrap())));
            }
            if first[0] == b'G' {
                stream.write_all(b"ok")?;
            }
            Ok(None)
        };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let cache = cache();
        let door = Door::listen(
            listener,
            &cache,
            "k".repeat(32),
            false,
            None,
            LIQUID,
            accept,
            false,
        )
        .unwrap();
        // Listening writes nothing to the cache.
        let _ = fs::remove_dir_all(cache);
        let desk = door.desk.upgrade().unwrap();
        let counted = |n: usize| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while desk.connections.load(Ordering::SeqCst) != n {
                assert!(Instant::now() < deadline, "Never {n} connections");
                thread::sleep(Duration::from_millis(2));
            }
        };
        let connect = || {
            let stream = TcpStream::connect(address).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            stream
        };
        let answered = |mut stream: TcpStream| {
            stream.write_all(b"G").unwrap();
            let mut answer = String::new();
            stream.read_to_string(&mut answer).unwrap();
            answer == "ok"
        };
        let mut phone = connect();
        phone.write_all(b"P").unwrap();
        let call = door.arrivals.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(desk.connections.load(Ordering::SeqCst), 1);
        let mut held: Vec<_> = (0..MAX_REQUESTS - 2).map(|_| connect()).collect();
        counted(MAX_REQUESTS - 1);
        held.push(connect());
        counted(MAX_REQUESTS);
        // One over the limit is closed before anything is read from it.
        let mut over = connect();
        let mut nothing = Vec::new();
        assert_eq!(over.read_to_end(&mut nothing).ok(), Some(0));
        assert_eq!(desk.connections.load(Ordering::SeqCst), MAX_REQUESTS);
        // The last one admitted is answered, and its end makes room for the next.
        assert!(answered(held.pop().unwrap()));
        counted(MAX_REQUESTS - 1);
        assert!(answered(connect()));
        drop(held);
        counted(1);
        // The call counts until it ends.
        drop((call, phone));
        counted(0);
    }

    #[test]
    fn a_phone_that_arrives_as_boubou_stops_is_told_to_come_back() {
        let (door, link) = local();
        let early = TcpStream::connect(address(&link)).unwrap();
        // Wait until it holds the desk, so that stopping finds it admitted.
        let desk = door.desk.upgrade().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Arc::strong_count(&desk) < 3 {
            assert!(Instant::now() < deadline, "The phone was never admitted");
            thread::sleep(Duration::from_millis(2));
        }
        drop(desk);
        let stopped = AtomicBool::new(true);
        assert!(door.next_guest(&stopped, || Ok(())).unwrap().is_none());
        let talk = format!("GET /talk?key={} HTTP/1.1\r\n{UPGRADE}\r\n", key(&link));
        let answer = exchange(early, &talk);
        api_refusal(&answer, 503, "shutting_down");
        assert!(door.arrivals.try_recv().is_err());
    }

    #[test]
    fn a_stopping_liquid_server_still_says_which_requests_can_never_work() {
        let (door, link) = local();
        let early: Vec<_> = (0..3)
            .map(|_| TcpStream::connect(address(&link)).unwrap())
            .collect();
        let desk = door.desk.upgrade().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Arc::strong_count(&desk) < 2 + early.len() {
            assert!(
                Instant::now() < deadline,
                "The requests were never admitted"
            );
            thread::sleep(Duration::from_millis(2));
        }
        drop(desk);
        let stopped = AtomicBool::new(true);
        assert!(door.next_guest(&stopped, || Ok(())).unwrap().is_none());
        let key = key(&link);
        let [speech, voices, capabilities] = early.try_into().unwrap();
        let speech = exchange(
            speech,
            &format!(
                "POST /v1/audio/speech HTTP/1.1\r\nAuthorization: Bearer {key}\r\nContent-Length: 2\r\n\r\n{{}}"
            ),
        );
        // Restarting would not help, so the client hears that first.
        api_refusal(&speech, 400, "unsupported_profile");
        let voices = exchange(
            voices,
            &format!("GET /v1/audio/voices HTTP/1.1\r\nAuthorization: Bearer {key}\r\n\r\n"),
        );
        api_refusal(&voices, 400, "unsupported_profile");
        let read = format!("GET /v1/capabilities HTTP/1.1\r\nAuthorization: Bearer {key}\r\n\r\n");
        api_refusal(&exchange(capabilities, &read), 503, "shutting_down");
    }

    #[test]
    fn stopping_boubou_discards_pending_approvals_without_waiting_for_a_key() {
        if crate::test_support::passed_alone() {
            return;
        }
        let cache = cache();
        let (door, link) = lan(&cache, offers(model_server()), false);
        let mut robot = TcpStream::connect(address(&link)).unwrap();
        robot
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        write!(robot, "GET /v1/realtime HTTP/1.1\r\n{UPGRADE}\r\n").unwrap();
        question(&door);
        let stopped = AtomicBool::new(true);
        assert!(
            door.next_guest(&stopped, || panic!("Kept waiting"))
                .unwrap()
                .is_none()
        );
        // Stopping is not a denial, and admits no one new.
        api_refusal(&exchange(robot, ""), 503, "shutting_down");
        assert_eq!(door.approvals.get(WS), None);
        let refused = TcpStream::connect(address(&link)).unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::ConnectionRefused);
        fs::remove_dir_all(cache).unwrap();
    }

    #[test]
    fn stopping_while_the_runner_is_replaced_discards_pending_approvals() {
        let cache = cache();
        let (door, link) = lan(&cache, offers(model_server()), false);
        let began = Instant::now();
        let mut robot = TcpStream::connect(address(&link)).unwrap();
        write!(robot, "GET /v1/realtime HTTP/1.1\r\n{UPGRADE}\r\n").unwrap();
        question(&door);
        let reply = door.close_on_stop(&AtomicBool::new(true), || exchange(robot, ""));
        api_refusal(&reply, 503, "shutting_down");
        assert!(began.elapsed() < ASKING, "The question stayed open");
        assert_eq!(door.approvals.get(WS), None);
        fs::remove_dir_all(cache).unwrap();
    }

    #[test]
    fn discovery_separates_tool_support_from_the_optional_component() {
        let mut api = offers("127.0.0.1:1".parse().unwrap()).unwrap();
        api.profile.decision_model = true;
        let public = api.capabilities("busy");
        assert_eq!(public["state"], "busy");
        assert_eq!(public["realtime"]["decision_model"], true);
        assert_eq!(public["speech"]["default_voice"], "default");
        assert_eq!(public["speech"]["max_input_chars"], 4096);
        assert_eq!(public["speech"]["max_body_bytes"], 65536);
        assert_eq!(public["transcription"]["max_file_bytes"], 26214400);
        assert_eq!(public["transcription"]["max_body_bytes"], 27262976);
        assert_eq!(public["transcription"]["max_seconds"], 600);
        let queue = serde_json::json!({"max_waiters": 8, "max_wait_seconds": QUEUE_WAIT.as_secs()});
        assert_eq!(public["queue"], queue);
        assert_eq!(public["realtime"]["max_message_bytes"], 65536);
        api.voices = Some(r#"{"voices":[{"id":"aiden"}]}"#.into());
        api.profile.id = "kitten-tts:mini-0.8";
        let single = api.capabilities("idle");
        assert_eq!(single["profile_id"], api.profile.id);
        assert_eq!(single["components"]["tts"], api.profile.id);
        assert_eq!(single["speech"]["voice_selection"], false);
        let turns = |value: &serde_json::Value| {
            ["turn_detection", "max_turn_seconds", "min_input_ms"]
                .map(|name| value["realtime"].get(name).cloned())
        };
        let manual = serde_json::json!(["server_vad", "manual"]);
        assert_eq!(
            turns(&single),
            [Some(manual), Some(60.into()), Some(32.into())]
        );
        api.profile.id = "custom";
        let custom = api.capabilities("idle");
        assert_eq!(
            turns(&custom),
            [Some(serde_json::json!(["server_vad"])), None, None]
        );
        api.voices = None;
        let private = api.capabilities("idle");
        assert_eq!(private["profile_id"], "custom");
        assert!(private["realtime"].is_null());
        assert!(private["speech"].is_null());
        assert_eq!(private["transcription"]["ready"], true);
        assert_eq!(private["transcription"]["max_seconds"], 600);
        // Transcription stays permitted, and so does its queue.
        assert_eq!(private["queue"], queue);
        api.reservation = Weak::new();
        let unavailable = api.capabilities("idle");
        assert_eq!(unavailable["state"], "unavailable");
        assert!(unavailable["speech"].is_null());
        assert!(unavailable["realtime"].is_null());
        assert_eq!(unavailable["transcription"]["ready"], false);
    }

    #[test]
    fn discovery_offers_a_language_hint_only_with_the_large_whisper() {
        let api = |id: &'static str| {
            let mut api = offers("127.0.0.1:1".parse().unwrap()).unwrap();
            api.profile.id = id;
            api
        };
        let whisper = crate::modular::WHISPER_PROFILE;
        let pocket = crate::modular::POCKET_SPEECH_PROFILE;
        let (heard, parakeet) = (
            TranscriptionBackend::Whisper,
            TranscriptionBackend::Parakeet,
        );
        let tiny = crate::profiles::presets()
            .iter()
            .find(|preset| preset.stt == "whisper-tiny")
            .unwrap()
            .id;
        let full = |id| api(id).capabilities("idle");
        for (name, capabilities, hint) in [
            // Linux runs Parakeet in every full service.
            ("full", full(whisper), !cfg!(target_os = "linux")),
            ("Parakeet", full("kokoro:82m"), false),
            ("whisper-tiny", full(tiny), false),
            ("pipeline options", full("custom"), false),
            (
                "transcription",
                api(whisper).transcription_capabilities("idle", heard),
                true,
            ),
            (
                "both",
                api(pocket).combined_capabilities(&api(whisper), "idle", heard),
                true,
            ),
            (
                "Linux transcription",
                api(pocket).transcription_capabilities("idle", parakeet),
                false,
            ),
            (
                "Linux both",
                api(pocket).combined_capabilities(&api(pocket), "idle", parakeet),
                false,
            ),
        ] {
            let offer = &capabilities["transcription"];
            assert_eq!(offer["language_hint"], hint, "{name}");
            let codes = crate::modular::LANGUAGES.map(|(code, _)| code);
            let listed = hint.then(|| codes.as_slice().into());
            assert_eq!(offer.get("language_codes"), listed.as_ref(), "{name}");
        }
        // An operation that is not offered stays null.
        let mut api = api(whisper);
        api.profile.beside.transcription = false;
        assert!(api.capabilities("idle")["transcription"].is_null());
    }

    #[test]
    fn discovery_publishes_the_limits_the_runner_enforces() {
        let runner = include_str!("../packaging/qwen/voice.py");
        let value = |name: &str| {
            let line = runner
                .lines()
                .find(|line| line.trim_start().starts_with(&format!("{name} = ")))
                .unwrap_or_else(|| panic!("voice.py sets {name}"));
            line.split('=').nth(1).unwrap().trim().to_string()
        };
        assert_eq!(value("MAX_INPUT_CHARS"), MAX_INPUT_CHARS.to_string());
        assert_eq!(value("MAX_FILE_BYTES"), "25 * 1024 * 1024");
        assert_eq!(MAX_FILE_BYTES, 25 * 1024 * 1024);
        assert_eq!(value("MAX_SECONDS"), MAX_SECONDS.to_string());
    }

    #[test]
    fn discovery_checks_browser_and_proxy_credentials_before_revealing_the_profile() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        for api in [None, offers(server.local_addr().unwrap())] {
            let modular = api.is_some();
            let cache = cache();
            let (door, links) = loopback(&cache, api, false);
            fs::remove_dir_all(cache).unwrap();
            let link = &links.here;
            let get = |fields: &str| {
                let host = address(link);
                let head = format!("GET /v1/capabilities HTTP/1.1\r\nHost: {host}\r\n{fields}\r\n");
                request(link, &head)
            };
            for auth in ["", "Authorization: Bearer unused\r\n"] {
                api_error(
                    &get(&format!("Origin: null\r\n{auth}")),
                    401,
                    "invalid_api_key",
                );
                for marker in ["Sec-Fetch-Mode: cors", "X-Forwarded-For: 127.0.0.1"] {
                    api_refusal(&get(&format!("{marker}\r\n{auth}")), 401, "invalid_api_key");
                }
                let reply = get(auth);
                assert!(reply.starts_with("HTTP/1.1 200 "));
                assert_eq!(reply.contains(r#""tools":true"#), modular);
                assert_eq!(reply.contains(r#""decision_model":false"#), modular);
                assert!(!reply.contains(RUNNER_KEY));
            }
            assert!(door.asks.is_empty());
        }
        server.set_nonblocking(true).unwrap();
        assert_eq!(server.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    }

    #[test]
    fn liquid_discovery_tracks_the_phone_visit_without_taking_its_seat() {
        for profile in crate::profiles::PROFILES {
            let cache = cache();
            let service = Service::Liquid(profile.id);
            let (door, links) = Door::bind(0, &cache, None, service, None, false, false).unwrap();
            fs::remove_dir_all(cache).unwrap();
            let link = &links.here;
            let check = |headers: &str, state: &str| {
                let host = address(link);
                let reply = request(
                    link,
                    &format!(
                        "GET /v1/capabilities?model=ignored HTTP/1.1\r\nHost: {host}\r\n{headers}\r\n"
                    ),
                );
                let (head, body) = reply.split_once("\r\n\r\n").unwrap();
                assert!(head.starts_with("HTTP/1.1 200 OK"));
                assert!(head.contains("Content-Type: application/json"));
                assert!(head.contains("Cache-Control: no-store"));
                assert_eq!(
                    head.contains("Access-Control-Allow-Origin: *"),
                    headers.contains("Origin:")
                );
                assert!(!reply.contains(key(link)));
                assert_eq!(
                    serde_json::from_str::<serde_json::Value>(body).unwrap(),
                    serde_json::json!({
                        "object":"boubou.capabilities", "api_version":1,
                        "profile":"liquid", "profile_id":profile.id, "state":state,
                        "components":null, "model":null, "queue":null,
                        "speech":null, "transcription":null, "realtime":null,
                    })
                );
            };
            let web = format!("Origin: null\r\nAuthorization: Bearer {}\r\n", key(link));
            let wait = Duration::from_secs(5);
            check("", "idle");
            for malformed in [false, true] {
                let mut phone = plain(link, key(link)).unwrap();
                phone.get_ref().set_read_timeout(Some(wait)).unwrap();
                // The upgrade owns the seat even before the conversation is ready.
                check("", "busy");
                let (mut remote, frames) = door.arrivals.recv_timeout(wait).unwrap().start();
                check(&web, "busy");
                assert_eq!(status(plain(link, key(link))), 409);
                remote.enqueue(&[1, 2]).unwrap();
                assert_eq!(phone.read().unwrap().into_data().as_ref(), [1, 0, 2, 0]);
                if malformed {
                    phone
                        .send(tungstenite::Message::Binary(vec![0].into()))
                        .unwrap();
                } else {
                    phone.close(None).unwrap();
                }
                // The audio thread releases the seat before dropping its capture sender.
                assert!(matches!(
                    frames.recv_timeout(wait),
                    Err(mpsc::RecvTimeoutError::Disconnected)
                ));
                assert!(remote.left());
                check("Authorization: Bearer unused\r\n", "idle");
            }
            assert!(door.asks.is_empty());
        }
    }

    #[test]
    fn liquid_lists_no_models_and_rejects_voice_requests_even_during_a_visit() {
        let (door, link) = local();
        let _phone = plain(&link, key(&link)).unwrap();
        let ask = |route: &str, credential: &str| {
            request(
                &link,
                &format!(
                    "{route} HTTP/1.1\r\nOrigin: null\r\nAuthorization: Bearer {credential}\r\n\r\n"
                ),
            )
        };
        let listed = ask("GET /v1/models", key(&link));
        assert!(listed.starts_with("HTTP/1.1 200 OK"));
        assert!(listed.contains("Cache-Control: no-store"));
        let (_, body) = listed.split_once("\r\n\r\n").unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(body).unwrap(),
            serde_json::json!({"object":"list", "data":[]})
        );
        let host = address(&link);
        let local = request(
            &link,
            &format!("GET /v1/models HTTP/1.1\r\nHost: {host}\r\n\r\n"),
        );
        assert!(local.starts_with("HTTP/1.1 200 OK") && local.ends_with(body));
        let sdk = request(
            &link,
            &format!(
                "POST /v1/audio/transcriptions HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer unused\r\n\r\n"
            ),
        );
        api_refusal(&sdk, 400, "unsupported_profile");
        for route in [
            "GET /v1/capabilities",
            "GET /v1/models",
            "POST /v1/audio/speech",
        ] {
            let refused = ask(route, "wrong");
            api_error(&refused, 401, "invalid_api_key");
            assert!(!refused.contains("kokoro"));
            assert!(!refused.contains("liquid") && !refused.contains(crate::profiles::DEFAULT.id));
        }
        for route in [
            "GET /v1/audio/voices",
            "POST /v1/audio/speech",
            "POST /v1/audio/transcriptions",
        ] {
            let unvoiced = ask(route, key(&link));
            api_error(&unvoiced, 400, "unsupported_profile");
            assert!(unvoiced.contains("boubou serve kokoro:82m --local"));
        }
        assert!(door.asks.is_empty());
    }

    /// Read a fixed-length request as bytes, including any surplus in the final read.
    fn fixed_post(mut stream: &TcpStream) -> Vec<u8> {
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut sent = Vec::new();
        let mut buffer = [0; 4096];
        loop {
            let read = stream.read(&mut buffer).unwrap();
            assert_ne!(read, 0);
            sent.extend_from_slice(&buffer[..read]);
            let Some(end) = sent.windows(4).position(|pair| pair == b"\r\n\r\n") else {
                continue;
            };
            let length = str::from_utf8(&sent[..end])
                .unwrap()
                .lines()
                .find_map(|line| line.strip_prefix("Content-Length: ")?.parse::<usize>().ok())
                .unwrap();
            if sent.len() >= end + 4 + length {
                return sent;
            }
        }
    }

    /// A runner that says whether it is idle, and answers every text with "read".
    fn runner_that_confirms(idle: Arc<AtomicBool>) -> Option<Api> {
        use std::io::BufRead;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let idle = Arc::clone(&idle);
                thread::spawn(move || {
                    let mut reader = io::BufReader::new(stream.try_clone().unwrap());
                    let mut head = String::new();
                    while !head.ends_with("\r\n\r\n") {
                        assert_ne!(reader.read_line(&mut head).unwrap(), 0);
                    }
                    assert!(head.contains(RUNNER_KEY));
                    if head.starts_with("GET /private/idle ") {
                        let status = match idle.load(Ordering::SeqCst) {
                            true => "204 No Content",
                            false => "503 Service Unavailable",
                        };
                        write!(stream, "HTTP/1.1 {status}\r\nConnection: close\r\n\r\n").unwrap();
                    } else if head.starts_with("GET /v1/realtime") {
                        stream
                            .write_all(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n")
                            .unwrap();
                        let _ = reader.read_to_end(&mut Vec::new());
                    } else {
                        // Read the whole text, "{}", then close as a runner does.
                        reader.read_exact(&mut [0; 2]).unwrap();
                        stream
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nread")
                            .unwrap();
                    }
                });
            }
        });
        Some(Api {
            confirms_idle: true,
            ..offers(address).unwrap()
        })
    }

    #[test]
    fn nobody_is_admitted_to_a_stuck_runner_before_it_is_replaced() {
        let socket = Arc::new(
            socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap(),
        );
        let stuck = Arc::new(AtomicBool::new(false));
        let api = Api {
            reservation: Arc::downgrade(&socket),
            stuck: Some(Arc::clone(&stuck)),
            ..runner_that_confirms(Arc::default()).unwrap()
        };
        let cache = cache();
        let (door, _links) = loopback(&cache, Some(api), true);
        fs::remove_dir_all(cache).unwrap();
        let desk = door.desk.upgrade().unwrap();
        let until = Instant::now() + Duration::from_secs(5);
        drop(desk.seat(false).unwrap());
        while !stuck.load(Ordering::SeqCst) {
            assert!(Instant::now() < until, "It was never called stuck");
            thread::sleep(Duration::from_millis(2));
        }
        // Longer than the pause between two looks at the runner.
        thread::sleep(WAITING * 3);
        assert!(desk.seat(false).is_none());
        // Replacing a runner starts by releasing its port.
        drop(socket);
        while desk.seat(false).is_none() {
            assert!(Instant::now() < until, "The seat was never freed");
            thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn the_runner_is_busy_until_it_confirms_that_the_last_owner_is_gone() {
        let idle = Arc::new(AtomicBool::new(false));
        let cache = cache();
        let (door, links) = loopback(&cache, runner_that_confirms(Arc::clone(&idle)), true);
        fs::remove_dir_all(cache).unwrap();
        let link = links.here;
        let auth = format!("Authorization: Bearer {}\r\n", key(&link));
        let state = || {
            let reply = request(
                &link,
                &format!("GET /v1/capabilities HTTP/1.1\r\n{auth}\r\n"),
            );
            let (_, body) = reply.split_once("\r\n\r\n").unwrap();
            let body: serde_json::Value = serde_json::from_str(body).unwrap();
            body["state"].as_str().unwrap().to_owned()
        };
        let becomes = |expected: &str| {
            let until = Instant::now() + Duration::from_secs(5);
            while state() != expected {
                assert!(Instant::now() < until, "never {expected}");
                thread::sleep(Duration::from_millis(5));
            }
        };
        // The relay takes a moment to notice that its visitor left.
        let settles = || {
            let desk = door.desk.upgrade().unwrap();
            let until = Instant::now() + Duration::from_secs(5);
            while !desk.settling.load(Ordering::SeqCst) {
                assert!(Instant::now() < until, "The visit never ended");
                thread::sleep(Duration::from_millis(2));
            }
        };
        let visit = || {
            let mut visitor = TcpStream::connect(address(&link)).unwrap();
            visitor
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            write!(
                visitor,
                "GET /v1/realtime?model=boubou HTTP/1.1\r\n{UPGRADE}{auth}\r\n"
            )
            .unwrap();
            let mut status = [0; 12];
            visitor.read_exact(&mut status).unwrap();
            (visitor, str::from_utf8(&status[9..]).unwrap().to_owned())
        };
        let read_aloud = || {
            request(
                &link,
                &format!(
                    "POST /v1/audio/speech HTTP/1.1\r\n{auth}Content-Type: application/json\r\nContent-Length: 2\r\n\r\n{{}}"
                ),
            )
        };
        assert_eq!(state(), "idle");
        let (visitor, status) = visit();
        assert_eq!((status.as_str(), state().as_str()), ("101", "busy"));
        drop(visitor);
        settles();
        // The runner is still busy with the visit, so nobody gets in.
        let started = Instant::now();
        assert_eq!(visit().1, "409");
        assert!(started.elapsed() >= HANDOFF);
        assert_eq!(state(), "busy");
        thread::scope(|scope| {
            // A text waits for it. A conversation that comes later does not go first.
            let text = scope.spawn(read_aloud);
            uploads::line_holds(&door, 1);
            let started = Instant::now();
            assert_eq!(visit().1, "409");
            assert!(started.elapsed() < HANDOFF && !text.is_finished());
            idle.store(true, Ordering::SeqCst);
            assert!(text.join().unwrap().ends_with("read"));
        });
        becomes("idle");
        // One after another, as a program sends the sentences of a reply.
        for _ in 0..5 {
            assert!(read_aloud().ends_with("read"));
        }
        let (visitor, status) = visit();
        assert_eq!(status, "101");
        idle.store(false, Ordering::SeqCst);
        drop(visitor);
        settles();
        // With no text in line, a conversation waits for a moment.
        thread::scope(|scope| {
            let next = scope.spawn(visit);
            thread::sleep(HANDOFF / 5);
            idle.store(true, Ordering::SeqCst);
            assert_eq!(next.join().unwrap().1, "101");
        });
        becomes("idle");
        // A text that has not sat down yet still goes first.
        let desk = door.desk.upgrade().unwrap();
        desk.line.lock().unwrap().push_back(thread::current().id());
        assert!(desk.seat(true).is_none());
        drop(desk.seat(false).unwrap());
        desk.line.lock().unwrap().clear();
        drop(desk);
        becomes("idle");
        // Stopping does not wait for a runner that never confirms.
        idle.store(false, Ordering::SeqCst);
        drop(visit());
        settles();
        let started = Instant::now();
        drop(door);
        assert!(started.elapsed() < LEAVING);
    }

    #[test]
    fn a_text_is_read_aloud_by_the_model_server_while_its_program_holds_the_seat() {
        // A stand-in for the model server's voice. Keep the private request out of the reply.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let api = listener.local_addr().unwrap();
        let (received, arrived) = mpsc::channel();
        let (finish, finished) = mpsc::channel();
        thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let sent = fixed_post(&stream);
                received.send(sent).unwrap();
                // The program, or the test, may have left.
                let _ = finished.recv();
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nRIFF");
            }
        });
        let cache = cache();
        let (door, links) = loopback(&cache, offers(api), false);
        fs::remove_dir_all(cache).unwrap();
        let (link, key) = (links.here.as_str(), key(&links.here));
        // More text than the door reads before it decides.
        let body = format!(r#"{{"input":"{}"}}"#, "word ".repeat(1000));
        let post = |key: &str, body: &str| {
            let length = body.len();
            format!(
                "POST /v1/audio/speech?client=app HTTP/1.1\r\nAuthorization: Bearer {key}\r\nContent-Length: {length}\r\n\r\n{body}"
            )
        };
        let send = |request: &str| {
            let mut program = TcpStream::connect(address(link)).unwrap();
            program.write_all(request.as_bytes()).unwrap();
            program
        };
        let ask = || {
            let program = send(&post(key, &body));
            let asked = arrived.recv_timeout(Duration::from_secs(5));
            let sent = asked.expect("The seat was taken, or the model server never asked");
            assert_eq!(status(plain(link, key)), 409, "The voice is busy");
            (program, sent)
        };

        // The voices a text can name are listed under the same key. A program here needs none.
        let list = |key: &str| {
            format!("GET /v1/audio/voices HTTP/1.1\r\nAuthorization: Bearer {key}\r\n\r\n")
        };
        let page = |asked: String| asked.replacen("\r\n", "\r\nOrigin: https://page.test\r\n", 1);
        for wrong in [post("wrong", ""), list("wrong")] {
            api_error(&request(link, &page(wrong)), 401, "invalid_api_key");
        }
        assert!(door.asks.is_empty());
        let own = request(
            link,
            &format!(
                "GET /v1/audio/voices HTTP/1.1\r\nHost: {}\r\n\r\n",
                address(link)
            ),
        );
        assert!(
            own.starts_with("HTTP/1.1 200 OK\r\n") && own.ends_with(VOICES),
            "{own}"
        );
        let got = format!("GET /v1/audio/speech?key={key} HTTP/1.1\r\n\r\n");
        let wrong = request(link, &got);
        assert!(wrong.starts_with("HTTP/1.1 405 ") && !wrong.contains(ANY_SITE));
        let (program, sent) = ask();
        // A refusal never joins the line behind the active reading.
        api_error(
            &request(link, &page(post("wrong", ""))),
            401,
            "invalid_api_key",
        );
        let invalid = post(key, "").replace("Content-Length: 0", "Content-Length: -1");
        api_error(&request(link, &page(invalid)), 400, "invalid_request");
        // The list needs no seat, so it is there while the voice reads.
        let listed = request(link, &list(key));
        let json = "HTTP/1.1 200 OK\r\nContent-Type: application/json; charset=utf-8\r\n";
        assert!(
            listed.starts_with(json) && listed.ends_with(VOICES),
            "{listed}"
        );
        let read = |mut program: TcpStream| {
            finish.send(()).unwrap();
            let mut answer = String::new();
            program.read_to_string(&mut answer).unwrap();
            answer
        };
        let answer = read(program);
        // The model server was asked to answer once, and its answer came back whole.
        assert_eq!(answer, "HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nRIFF");
        let expected = |route: &str, media: &str, body: &str| {
            format!(
                "POST /v1/audio/{route} HTTP/1.1\r\nHost: {api}\r\nConnection: close\r\nBoubou-Runner-Key: {RUNNER_KEY}\r\n{media}Content-Length: {}\r\n\r\n{body}",
                body.len()
            )
        };
        assert_eq!(sent, expected("speech", "", &body).as_bytes());

        // A reading or a recording waits behind the active text. A program that
        // leaves with most of its text still unread loses its place.
        let second = r#"{"input":"Bearer unused ?key=example"}"#;
        let media = "Content-Type: multipart/form-data; boundary=b\r\n";
        let form = format!(
            "--b\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.wav\"\r\n\
             \r\n{}\r\n--b--\r\n",
            "\0\x01".repeat(3000)
        );
        let upload = format!(
            "POST /v1/audio/transcriptions?client=app HTTP/1.1\r\nAuthorization: Bearer {key}\r\n\
             X-Boubou-Key: private\r\nBoubou-Runner-Key: forged\r\n{media}Content-Length: {}\r\n\r\n{form}",
            form.len()
        );
        let quiet = || arrived.recv_timeout(Duration::from_millis(300)).is_err();
        for (request, wanted) in [
            (post(key, second), expected("speech", "", second)),
            (upload, expected("transcriptions", media, &form)),
        ] {
            let ((reading, _), mut waiting) = (ask(), send(&request));
            waiting.write_all(b"extra bytes outside the body").unwrap();
            drop(send(&post(key, &body)));
            assert!(quiet(), "The second request did not wait for the first");
            assert_eq!(read(reading), answer);
            assert_eq!(
                arrived.recv_timeout(Duration::from_secs(5)).unwrap(),
                wanted.as_bytes()
            );
            assert_eq!(read(waiting), answer);
            assert!(quiet(), "A text nobody waits for was read");
        }

        // The answer freed the seat for the next program, which frees it by leaving early.
        drop(ask());
        once_free(|| plain(link, key));
    }

    #[test]
    fn speech_reaches_the_program_before_completion_and_skipping_closes_the_upstream() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let api = listener.local_addr().unwrap();
        let cache = cache();
        let (_door, links) = loopback(&cache, offers(api), false);
        fs::remove_dir_all(cache).unwrap();
        let link = &links.here;
        let body = r#"{"input":"Hello.","response_format":"pcm","stream":true}"#;
        let post = format!(
            "POST /v1/audio/speech HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            address(link),
            body.len()
        );
        let first = b"HTTP/1.1 200 OK\r\nContent-Type: audio/pcm\r\nTransfer-Encoding: chunked\r\n\r\n4\r\n\x01\x00\x02\x00\r\n";
        let wait = Some(Duration::from_secs(5));
        let model = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let sent = fixed_post(&stream);
            assert!(sent.ends_with(body.as_bytes()));
            stream.write_all(first).unwrap();
            // No more audio or final chunk. Only the program leaving can end the reading.
            assert_eq!(stream.read(&mut [0]).unwrap(), 0);
        });
        let mut program = TcpStream::connect(address(link)).unwrap();
        program.set_read_timeout(wait).unwrap();
        program.write_all(post.as_bytes()).unwrap();
        let mut heard = vec![0; first.len()];
        program.read_exact(&mut heard).unwrap();
        assert_eq!(heard, first);
        drop(program);
        model.join().unwrap();
        once_free(|| plain(link, key(link)));
    }

    #[test]
    fn a_web_app_from_another_site_asks_first_then_reads_what_it_is_answered() {
        // A stand-in for the model server: it answers every text with the same sound, and every
        // recording with the same words.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let api = listener.local_addr().unwrap();
        let (received, requests) = mpsc::channel();
        thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let sent = fixed_post(&stream);
                let answer = match sent.starts_with(b"POST /v1/audio/transcriptions ") {
                    true => {
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 14\r\n\r\n{\"text\":\"Hi.\"}"
                    }
                    false => {
                        "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nBoubou-Voice: default\r\nContent-Length: 4\r\n\r\nRIFF"
                    }
                };
                received.send(sent).unwrap();
                stream.write_all(answer.as_bytes()).unwrap();
            }
        });
        let cache = cache();
        let (door, links) = loopback(&cache, offers(api), false);
        let (strict, keyed) = loopback(&cache, offers(api), true);
        let (network, lan_link) = lan(&cache, offers(api), true);
        let (link, key) = (links.here.as_str(), key(&links.here));
        let site = "Origin: https://app.test\r\n";

        // A preflight permits SDK headers without echoing or repairing unrecognized names.
        let preflight = format!(
            "OPTIONS /v1/audio/speech HTTP/1.1\r\n{site}Access-Control-Request-Method: POST\r\nAccess-Control-Request-Headers: authorization, content-type, X-Stainless-Lang, openai-beta, x-a:b, x-unknown\r\n\r\n"
        );
        let answer = request(link, &preflight);
        assert!(
            answer.starts_with("HTTP/1.1 204 No Content\r\n"),
            "{answer}"
        );
        assert!(answer.contains(ANY_SITE));
        let headers = answer.to_ascii_lowercase();
        let allowed = headers
            .lines()
            .find_map(|s| s.strip_prefix("access-control-allow-headers: "))
            .unwrap();
        for name in [
            "authorization",
            "content-type",
            "x-stainless-lang",
            "openai-beta",
        ] {
            assert!(allowed.split(", ").any(|h| h == name), "{answer}");
        }
        assert!(
            !allowed.contains("x-a:b")
                && !allowed.contains("x-ab")
                && !allowed.contains("x-unknown")
        );
        assert!(answer.contains("Access-Control-Allow-Private-Network: true\r\n"));
        assert!(door.asks.is_empty(), "The person was asked");

        // With the key, the page reads the model it may name, and the sound read for its text.
        let models =
            format!("GET /v1/models HTTP/1.1\r\n{site}Authorization: Bearer {key}\r\n\r\n");
        let listed = request(link, &models);
        assert!(listed.starts_with("HTTP/1.1 200 OK\r\n"), "{listed}");
        assert!(listed.contains(API_CORS));
        let body = listed.split("\r\n\r\n").nth(1).unwrap();
        let body: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(body["data"][0]["id"], MODEL);
        let text = r#"{"model":"tts-1","voice":"alloy","input":"Hello"}"#;
        let check = |route: &str, media: &str, body: &str| {
            let expected = format!(
                "POST /v1/audio/{route} HTTP/1.1\r\nHost: {api}\r\nConnection: close\r\nBoubou-Runner-Key: {RUNNER_KEY}\r\n\
                 Content-Type: {media}\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            assert!(
                requests.try_recv().unwrap() == expected.as_bytes(),
                "Unexpected {route} request"
            );
        };
        let speech = || check("speech", "application/json", text);
        let post = |extra: &str| {
            let length = text.len();
            format!(
                "POST /v1/audio/speech HTTP/1.1\r\n{extra}Authorization: Bearer {key}\r\nContent-Type: application/json\r\nContent-Length: {length}\r\n\r\n{text}"
            )
        };
        let read = request(link, &post(site));
        speech();
        assert!(read.contains("Boubou-Voice: default\r\n"));
        let stamped = format!("HTTP/1.1 200 OK\r\n{API_CORS}Content-Type: audio/wav\r\n");
        assert!(
            read.starts_with(&stamped) && read.ends_with("RIFF"),
            "{read}"
        );

        // A recording is written down the same way, however much of it there is.
        let recording = "x".repeat(200_000);
        let form = format!(
            "--b\r\nContent-Disposition: form-data; name=\"file\"; filename=\"recording.wav\"\r\n\r\n{recording}\r\n--b--\r\n"
        );
        let length = form.len();
        let transcription = || check("transcriptions", "multipart/form-data; boundary=b", &form);
        let upload = format!(
            "POST /v1/audio/transcriptions HTTP/1.1\r\n{site}Authorization: Bearer {key}\r\nContent-Type: multipart/form-data; boundary=b\r\nContent-Length: {length}\r\n\r\n{form}"
        );
        let transcript = r#"{"text":"Hi."}"#;
        let written = format!(
            "HTTP/1.1 200 OK\r\n{API_CORS}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{transcript}",
            transcript.len()
        );
        assert_eq!(request(link, &upload), written);
        transcription();

        // A native SDK can use the loopback address and its placeholder for both POSTs.
        let host = format!("Host: {}\r\n", address(link));
        let sdk = |head: &str| request(link, &head.replace(site, &host).replace(key, "unused"));
        assert!(sdk(&post(site)).ends_with("RIFF"));
        speech();
        assert!(sdk(&upload).ends_with(r#"{"text":"Hi."}"#));
        transcription();

        // The printed key still admits both requests when the owner requires it.
        assert!(request(&keyed.here, &post(site)).ends_with("RIFF"));
        speech();
        assert!(request(&keyed.here, &upload).ends_with(r#"{"text":"Hi."}"#));
        transcription();
        assert!(strict.asks.is_empty());

        // During the HTTPS transition a query key still admits a reading.
        let legacy = post(site)
            .replace(&format!("Authorization: Bearer {key}\r\n"), "")
            .replace("/speech ", &format!("/speech?app=web&k%65y={key} "));
        assert!(exchange(lan_tls(&cache, &lan_link), &legacy).ends_with("RIFF"));
        speech();
        assert_eq!(exchange(lan_tls(&cache, &lan_link), &upload), written);
        transcription();
        assert!(network.asks.is_empty());
        fs::remove_dir_all(cache).unwrap();

        // A program is answered as before, and so is a page whose key is wrong, readably.
        let own = request(link, &post(""));
        speech();
        assert!(
            own.starts_with("HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\n"),
            "{own}"
        );
        let own = request(link, &format!("GET /v1/models HTTP/1.1\r\n{host}\r\n"));
        assert!(own.starts_with("HTTP/1.1 200 OK\r\n") && !own.contains(ANY_SITE));
        let wrong = models.replace(key, "wrong");
        api_error(&request(link, &wrong), 401, "invalid_api_key");
        assert!(door.asks.is_empty());
    }

    #[test]
    fn a_request_head_up_to_the_limits_is_answered_and_a_longer_one_refused() {
        let (_door, link) = local();
        let key = key(&link);
        // A head of exactly `len` bytes, padded in its last field, then `body`. A body
        // goes with a speech POST, which Liquid refuses only after reading the head.
        let head = |len: usize, fields: usize, body: &str| {
            let mut text = if body.is_empty() {
                format!("GET /v1/models HTTP/1.1\r\nAuthorization: Bearer {key}\r\n")
            } else {
                format!(
                    "POST /v1/audio/speech HTTP/1.1\r\nAuthorization: Bearer {key}\r\nContent-Length: {}\r\n",
                    body.len()
                )
            };
            for n in text.matches("\r\n").count()..fields {
                text.push_str(&format!("X-{n}: 1\r\n"));
            }
            let pad = len - text.len() - "X-Pad: \r\n\r\n".len();
            format!("{text}X-Pad: {}\r\n\r\n{body}", "x".repeat(pad))
        };
        // Sent in two parts, so that a read ends past 8 KiB inside a head that fits.
        let split = |text: &str| {
            let mut stream = TcpStream::connect(address(&link)).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            stream.write_all(&text.as_bytes()[..100]).unwrap();
            thread::sleep(Duration::from_millis(50));
            exchange(stream, &text[100..])
        };
        let ok = |text: &str| {
            request(&link, text).starts_with("HTTP/1.1 200 ")
                && split(text).starts_with("HTTP/1.1 200 ")
        };
        assert!(ok(&head(MAX_HTTP_HEAD - 1, 2, "")));
        assert!(ok(&head(MAX_HTTP_HEAD, 2, "")));
        // Body bytes read with the head do not count toward it: the head is answered.
        let posted = head(MAX_HTTP_HEAD - 10, 3, &"b".repeat(3000));
        for answer in [request(&link, &posted), split(&posted)] {
            api_refusal(&answer, 400, "unsupported_profile");
        }
        assert!(ok(&head(1024, MAX_HEADERS, "")));
        for text in [
            head(MAX_HTTP_HEAD + 1, 2, ""),
            head(1024, MAX_HEADERS + 1, ""),
        ] {
            for refused in [request(&link, &text), split(&text)] {
                api_error(&refused, 400, "invalid_request");
                assert!(refused.contains("at most 8 KiB"), "{refused}");
            }
        }
        let quiet = head(1024, MAX_HEADERS + 1, "").replacen("GET", "HEAD", 1);
        let (_, body) = request(&link, &quiet)
            .split_once("\r\n\r\n")
            .map(|(h, b)| (h.to_string(), b.to_string()))
            .unwrap();
        assert!(body.is_empty(), "{body}");
        // A head that never ends is refused once it is too long to be one.
        let endless = format!(
            "GET /v1/models HTTP/1.1\r\nX-Pad: {}",
            "x".repeat(MAX_HTTP_HEAD)
        );
        api_refusal(&request(&link, &endless), 400, "invalid_request");
    }

    #[test]
    fn realtime_limits_the_reply_header_independently_of_frames_and_read_boundaries() {
        let header = |len: usize| {
            let line = "HTTP/1.1 101 Switching Protocols\r\nX-Note: ";
            format!("{line}{}\r\n\r\n", "x".repeat(len - line.len() - 4))
        };
        let limit = MAX_HTTP_HEAD;
        let mut reply = header(limit).into_bytes();
        reply.extend_from_slice(b"\x81\x02hi");
        let mut client = Stamped::new(Vec::new(), None, Some(false));
        client.write_all(&reply).unwrap();
        assert_eq!(client.stream, reply);

        let large = header(limit + 1);
        for split in [0, limit / 2, limit] {
            let mut client = Stamped::new(Vec::new(), None, Some(true));
            let (start, end) = large.as_bytes().split_at(split);
            let error = client
                .write_all(start)
                .and_then(|_| client.write_all(end))
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert!(client.stream.is_empty());
        }
    }

    #[test]
    fn the_header_follows_the_status_line_however_the_answer_arrives() {
        let expected = format!(
            "HTTP/1.1 429 Too Many Requests\r\n{API_CORS}Retry-After: 1\r\nContent-Length: 2\r\n\r\n{{}}"
        );
        for realtime in [None, Some(true)] {
            let mut visitor = Stamped::new(Vec::new(), Some(API_CORS.as_bytes()), realtime);
            for part in [
                "HTTP/1.1 4",
                "29 Too Many Requests\r",
                "\nRetry-After: 1\r\nContent-",
                "Length: 2\r\n\r\n",
                "{}",
            ] {
                visitor.write_all(part.as_bytes()).unwrap();
            }
            assert_eq!(visitor.stream, expected.as_bytes());
        }
        // An answer cut off inside its status line still reaches the visitor.
        let mut cut = Vec::new();
        let mut visitor = Stamped::new(&mut cut, Some(API_CORS.as_bytes()), None);
        visitor.write_all(b"HTTP/1.1 5").unwrap();
        drop(visitor);
        assert_eq!(cut, b"HTTP/1.1 5");
    }

    #[test]
    fn the_network_reaches_the_page_only_encrypted_and_only_from_private_addresses() {
        let trusted = |peer: &str, encrypted| trusted(peer.parse().unwrap(), encrypted);
        assert_eq!(trusted("127.0.0.1", false), Some(true));
        for private in ["192.168.1.7", "10.0.0.9", "172.16.3.4"] {
            assert_eq!(trusted(private, true), Some(true), "{private}");
            // Only a direct robot may request approval in the clear.
            assert_eq!(trusted(private, false), Some(false), "{private}");
        }
        for elsewhere in ["8.8.8.8", "100.100.1.1", "198.18.0.1", "2001:db8::1"] {
            assert_eq!(trusted(elsewhere, true), None, "{elsewhere}");
        }
        if let Some(address) = network_address() {
            assert!(address.is_private());
        }
    }
}
