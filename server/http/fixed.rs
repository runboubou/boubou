//! The fixed profile service runs one worker at a time. It alone has a queue,
//! a phone page and an operator who can approve robots at the terminal.
use super::*;
use std::{
    collections::VecDeque,
    sync::{MutexGuard, mpsc::Sender},
    thread::ThreadId,
};

pub(super) const PAGE: &str = include_str!("../phone.html");
/// The layers of the character the page animates, drawn for Boubou, packed into one picture.
pub(super) const CHARACTER: &[u8] = include_bytes!("character.webp");
/// The tab's icon: Boubou's logo, 64 pixels square.
pub(super) const ICON: &[u8] = include_bytes!("icon.png");
/// The pictured steps for connecting a robot or an app.
const GUIDE: &str = "https://runboubou.com/connect/robots/";
/// The steps for any app on the same computer that has an OpenAI-compatible voice setting.
const APPS: &str = "https://runboubou.com/connect/apps/";
const APP_HERE: &str = "Native app on this computer";
const APP_ELSEWHERE: &str = "Web app, proxy or another device";
/// How long a robot or program without the key waits for the person to let it in. Tests wait
/// out an unanswered question.
const ASKING: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 60 });
/// Connections from one address that may wait for approval at once, over WS and WSS together.
const ASKING_PER_ADDRESS: usize = 4;
/// Connections that may wait for approval at once, so that robots waiting up to `ASKING`
/// leave at least half of `MAX_REQUESTS` to other clients. Each counts until it has its
/// answer or leaves, also while the decision is being saved.
const ASKING_IN_ALL: usize = MAX_REQUESTS / 2;
/// How long a new conversation waits for the runner to finish with the last owner, which takes
/// about a second after a conversation.
const HANDOFF: Duration = Duration::from_millis(if cfg!(test) { 500 } else { 2000 });
/// Audio POSTs that can wait behind the active one.
const MAX_WAITING: usize = 8;
/// How long an audio POST can wait for its turn. Tests wait out the limit.
const QUEUE_WAIT: Duration = Duration::from_secs(if cfg!(test) { 3 } else { RELEASE_QUEUE_WAIT });
/// The seconds [`QUEUE_WAIT`] lasts outside tests, which discovery reports.
const RELEASE_QUEUE_WAIT: u64 = 30;
const MAX_TURN_SECONDS: u64 = 60;
const MIN_INPUT_MS: u64 = 32;

pub(crate) struct Profile {
    pub id: &'static str,
    pub tools: bool,
    pub decision_model: bool,
    pub beside: Beside,
}

pub(crate) struct Fixed {
    pub(super) worker: Api,
    pub(super) voices: Option<String>,
    pub(super) profile: Profile,
    confirms_idle: bool,
}

impl Service {
    /// The runner of a fixed service.
    pub(super) fn api(&self) -> Option<&Fixed> {
        match self {
            Self::Local(..) => None,
            Self::Modular(api) | Self::Transcription(api) => Some(api),
        }
    }

    pub(super) fn fixed_api(&self, route: &Route) -> Result<&Fixed, Refusal> {
        match self {
            Self::Local(..) => unreachable!("Local requests select their own model"),
            Self::Modular(api) => {
                if !api.profile.beside.offers(route) {
                    return Err(Refusal::NotSelected);
                }
                if api.voices.is_none()
                    && matches!(route, Route::Voices | Route::Speech | Route::Realtime)
                {
                    return Err(Refusal::VoiceAccessDenied);
                }
                Ok(api)
            }
            Self::Transcription(api) => match route {
                Route::Voices | Route::Speech | Route::Realtime => Err(Refusal::TranscriptionOnly),
                _ => Ok(api),
            },
        }
    }

    pub(super) fn guide(
        &self,
        key: &str,
        require_key: bool,
        network: Option<Ipv4Addr>,
        port: u16,
        headless: bool,
    ) -> Guide {
        let api = self.api();
        let voice = api.and_then(|api| api.voices.as_deref()).map(|list| {
            let catalog: serde_json::Value =
                serde_json::from_str(list).expect("generated voice catalog");
            catalog["voices"][0]["id"]
                .as_str()
                .unwrap_or("default")
                .to_owned()
        });
        Guide {
            key: key.into(),
            require_key,
            bare: network
                .filter(|_| voice.is_some() && !require_key && !headless)
                .map(|address| (address, port)),
            voice,
            reads_aloud: api.is_some_and(|api| api.profile.beside.speech),
        }
    }
}

impl Fixed {
    pub(crate) fn new(server: &Server, voices: Option<String>, profile: Profile) -> Result<Self> {
        Ok(Self {
            worker: Api::new(server)?,
            voices,
            profile,
            confirms_idle: true,
        })
    }

    // A stuck runner keeps the seat until the owner retires it.
    fn settle(&self, closing: &AtomicBool) {
        let until = Instant::now() + CONFIRMING;
        while self.runner_reserved() && !closing.load(Ordering::SeqCst) {
            if !self.worker.0.stuck.load(Ordering::SeqCst) {
                let answer = self.worker.idle(closing, Instant::now() + CONFIRMING);
                if matches!(answer, Ok(true)) {
                    return;
                }
                if !closing.load(Ordering::SeqCst) && (answer.is_ok() || Instant::now() >= until) {
                    self.worker.0.stuck.store(true, Ordering::SeqCst);
                }
            }
            thread::sleep(WAITING);
        }
    }

    pub(super) fn runner_reserved(&self) -> bool {
        self.worker.0.reservation.upgrade().is_some()
    }

    /// No model probes or file I/O on discovery. A private voice hides both playback routes.
    pub(super) fn capabilities(&self, state: &str, transcription_only: bool) -> serde_json::Value {
        use serde_json::json;
        let ready = self.runner_reserved();
        let state = if ready { state } else { "unavailable" };
        let id = self.profile.id;
        let (stt, llm, tts) = if transcription_only {
            (boubou_runtime::models::catalog::RECOGNIZER, None, None)
        } else {
            let (stt, llm, tts) = boubou_runtime::models::catalog::components(id);
            (stt, Some(llm), Some(tts))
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
        let beside = self.profile.beside;
        if !beside.transcription {
            result["transcription"] = serde_json::Value::Null;
        }
        // Only the audio POSTs wait in it.
        if !beside.speech && !beside.transcription {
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
}

/// The owner and waiters of a single legacy runner.
pub(super) struct Queue {
    pub(super) seated: AtomicBool,
    visiting: AtomicBool,
    settling: AtomicBool,
    line: Mutex<VecDeque<ThreadId>>,
    pub(super) approvals: Arc<Approvals>,
    asks: Weak<Prompts>,
}

impl Desk {
    /// Whether an audio POST has the seat. Closing a conversation still leaves its worker to
    /// confirm idle.
    pub(super) fn posting(&self) -> bool {
        self.queue.seated.load(Ordering::SeqCst)
            && !self.queue.visiting.load(Ordering::SeqCst)
            && !self.queue.settling.load(Ordering::SeqCst)
    }

    /// A visit does not go ahead of the texts in line.
    pub(super) fn seat(self: &Arc<Self>, visit: bool) -> Option<Seat> {
        let line = self.queue.line.lock().unwrap();
        if visit && !line.is_empty() {
            return None;
        }
        let seat =
            (!self.queue.seated.swap(true, Ordering::SeqCst)).then(|| Seat(Arc::clone(self)))?;
        self.queue.visiting.store(visit, Ordering::SeqCst);
        Some(seat)
    }

    /// Gives the runner a moment to finish with the last owner, unless a text is next.
    pub(super) fn handoff(&self) {
        let until = Instant::now() + HANDOFF;
        while self.queue.settling.load(Ordering::SeqCst)
            && self.queue.line.lock().unwrap().is_empty()
            && !self.closing()
            && Instant::now() < until
        {
            thread::sleep(ADMITTING);
        }
    }

    fn vacate(&self) {
        self.queue.seated.store(false, Ordering::SeqCst);
        self.queue.settling.store(false, Ordering::SeqCst);
    }

    /// Keep the connection available for a final check when the person answers, even
    /// if the request thread is still waiting for that answer.
    pub(super) fn lets_in<S: Stream + 'static>(
        &self,
        robot: Robot,
        mut stream: S,
        socket: &TcpStream,
        frames: &mut Vec<u8>,
    ) -> Result<(S, Option<Arc<Approval>>)> {
        let until = Instant::now() + ASKING;
        socket.set_nonblocking(true)?;
        let approval = if let Some(known) = self.queue.approvals.lookup(robot) {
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
            let asked = match self.queue.asks.upgrade() {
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
    pub(super) fn turn(
        &self,
        program: &mut impl Read,
        request: &mut Vec<u8>,
    ) -> Result<Result<Turn<'_>, Refusal>> {
        let me = thread::current().id();
        {
            let mut line = self.queue.line.lock().unwrap();
            if self.queue.visiting.load(Ordering::SeqCst) {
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
        while self.queue.line.lock().unwrap().front() != Some(&me)
            || self.queue.settling.load(Ordering::SeqCst)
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
pub(super) struct Turn<'a>(&'a Desk);

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        let me = thread::current().id();
        self.0.queue.line.lock().unwrap().retain(|text| *text != me);
    }
}

/// Held by whoever has the model. Dropping it lets the next visitor in, once the runner has
/// finished.
pub(super) struct Seat(Arc<Desk>);

impl Drop for Seat {
    fn drop(&mut self) {
        let desk = &self.0;
        let service = desk.service();
        let confirms = service.api().is_some_and(|api| api.confirms_idle);
        desk.queue.settling.store(confirms, Ordering::SeqCst);
        desk.queue.visiting.store(false, Ordering::SeqCst);
        if !confirms {
            return desk.vacate();
        }
        // The last owner may still be waiting for the rest of its answer, so wait elsewhere.
        let settling = Arc::clone(desk);
        let waiting = thread::Builder::new()
            .name("runner handoff".into())
            .spawn(move || {
                if let Some(api) = service.api().filter(|api| api.confirms_idle) {
                    api.settle(&settling.closing);
                }
                settling.vacate();
            });
        if waiting.is_err() {
            desk.vacate();
        }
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
pub(super) struct Prompts(Mutex<VecDeque<Prompt>>);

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

    pub(super) fn dismiss(&self) {
        self.0.lock().unwrap().clear();
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.0.lock().unwrap().is_empty()
    }
}

/// A question about a robot that came without the key.
pub type Ask = (ThreadId, Robot);

pub(super) struct Console {
    ink: Ink,
    pub(super) asks: Arc<Prompts>,
    approvals: Arc<Approvals>,
    approvals_active: bool,
    input: RefCell<approval::Input>,
    menu: RefCell<approval::Menu>,
}

impl Console {
    pub(super) fn new(cache: &Path, ink: Ink, approvals_active: bool) -> Self {
        Self {
            ink,
            approvals_active,
            asks: Arc::default(),
            approvals: Arc::new(Approvals::load(cache)),
            input: RefCell::default(),
            menu: RefCell::default(),
        }
    }

    pub(super) fn queue(&self) -> Queue {
        Queue {
            seated: AtomicBool::new(false),
            visiting: AtomicBool::new(false),
            settling: AtomicBool::new(false),
            line: Mutex::default(),
            approvals: self.approvals.clone(),
            asks: Arc::downgrade(&self.asks),
        }
    }
}

/// Only the operator of a fixed profile receives key-bearing links.
#[derive(Default)]
pub(super) struct Guide {
    key: String,
    require_key: bool,
    bare: Option<(Ipv4Addr, u16)>,
    voice: Option<String>,
    reads_aloud: bool,
}

impl Links {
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
        if self.guide.voice.is_some()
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
        if self.guide.voice.is_some() {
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
                    format!("{dim}wss://{lan}/realtime?key={}", self.guide.key),
                ]);
            }
            if let Some((address, port)) = self.guide.bare {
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
        if self.guide.require_key || self.guide.voice.is_none() || !self.guide.reads_aloud {
            let mut body = vec![
                if self.guide.require_key {
                    "Use this key in every API client, even on this computer."
                } else {
                    "Only a native app on this computer can omit the key."
                }
                .into(),
                String::new(),
                format!("   API key   {bold}{accent}{}", self.guide.key),
                format!("   API URL   {bold}{accent}{}", self.api_here),
            ];
            if self.network.is_some() {
                body.push(format!("   LAN URL   {bold}{accent}{}", self.api_elsewhere));
            }
            if let Some(voice) = &self.guide.voice {
                body.push(format!("   Model     {bold}{accent}{MODEL}"));
                if self.guide.reads_aloud {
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
        } else if let Some(voice) = &self.guide.voice {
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
                format!("   API key   {bold}{accent}{}", self.guide.key),
            ];
            body.extend(api_help);
            section(APP_ELSEWHERE, body);
        }
        if self.guide.voice.is_some() {
            section(HERE, vec![self.here.clone()]);
        }
        lines.push(String::new());
        lines
    }
}

/// What the person at the terminal answers and reads.
impl Door {
    /// Serves with a new runner in place of one that is gone, once the new one confirms that it is
    /// idle. `check` fails once the new runner has stopped or `stopped` is set.
    pub(crate) fn replace(
        &self,
        service: Service,
        stopped: &AtomicBool,
        mut check: impl FnMut() -> Result<()>,
    ) -> Result<()> {
        let until = Instant::now() + CONFIRMING;
        if let Some(api) = service.api().filter(|api| api.confirms_idle) {
            while !api.worker.idle(stopped, until).unwrap_or(false) {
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

    /// Runs `work`. If `stopped` is set meanwhile, stops admission at once instead of afterwards.
    pub fn close_on_stop<T>(&self, stopped: &AtomicBool, work: impl FnOnce() -> T) -> T {
        let (closing, asks) = (&self.closing, &self.console.asks);
        thread::scope(|scope| {
            // Dropped when `work` ends, even by a panic, which ends the thread.
            let (_working, ended) = mpsc::channel::<()>();
            scope.spawn(move || {
                while ended.recv_timeout(WAITING) == Err(mpsc::RecvTimeoutError::Timeout) {
                    if stopped.load(Ordering::SeqCst) {
                        closing.store(true, Ordering::SeqCst);
                        asks.dismiss();
                        return;
                    }
                }
            });
            work()
        })
    }

    /// The link a phone on the network opens, which a terminal can show as a QR code.
    pub fn phone_link(&self) -> Option<&str> {
        let links = &self.links;
        links
            .network
            .as_deref()
            .filter(|_| links.guide.voice.is_some())
    }

    /// What to print for the person at the terminal: a section for each way to connect, then the
    /// robot approvals. `code` is the QR code of [`Self::phone_link`].
    pub fn guide(&self, ink: &Ink, columns: usize, code: &[String]) -> Vec<String> {
        let mut lines = self.links.guide(ink, columns, code);
        let approvals = self
            .console
            .approvals
            .startup(self.console.approvals_active)
            .into_iter();
        let notes = approvals.chain([approval::MANAGE.to_owned()]);
        lines.extend(notes.map(|line| format!("  {line}")));
        lines
    }

    /// The robot to ask the person about next, if any is waiting.
    pub fn question(&self) -> Option<Ask> {
        self.console.asks.next()
    }

    /// Whether the robot already has a decision, so the question needs no answer.
    pub fn known(&self, (_, robot): Ask) -> bool {
        self.console.approvals.lookup(robot).is_some()
    }

    /// Whether the list of approvals is open, where Enter and digits select a row.
    pub fn menu_open(&self) -> bool {
        self.console.menu.borrow().open()
    }

    /// Reads keys the person typed: L lists approvals to revoke, and
    /// the rest may answer a question. `say` shows the menu's lines. One reader keeps its state
    /// across questions and menu selections.
    pub fn press(&self, keys: &[u8], mut say: impl FnMut(&str)) -> Key {
        let mut menu = self.console.menu.borrow_mut();
        let mut finished = false;
        let mut state = self.console.input.borrow_mut();
        state.read(keys, |key| {
            if finished {
                return true;
            }
            let managed = menu.key(
                key,
                &self.console.approvals,
                self.console.approvals_active,
                &mut say,
            );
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
        let known = self.console.approvals.lookup(robot);
        let answer = if known.is_none() { decide()? } else { None };
        // The last caller may have left or timed out while the key was being read.
        let waiting = self.console.asks.begin(ask);
        let answer = answer.filter(|_| waiting && !stopped.load(Ordering::SeqCst));
        let approval = if known.is_some() {
            known
        } else {
            let live = || self.console.asks.awaited(ask) && !stopped.load(Ordering::SeqCst);
            let recorded = answer.map(|choice| self.console.approvals.record(robot, choice, live));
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
            eprintln!(
                "{}",
                self.console.ink.event(mark, &format!("{robot} {said}."))
            );
            recorded.and_then(Result::ok)
        };
        // Once Boubou stops, `stop_admission` tells them so instead.
        if !stopped.load(Ordering::SeqCst) {
            self.console
                .asks
                .finish(ask, approval.filter(|a| a.allows()));
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "tests/fixed.rs"]
pub(super) mod tests;
