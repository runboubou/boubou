//! The game link: a game talks with the live conversation of a modular model through two files
//! in a mailbox folder, as protocol v1 says. The game appends its messages to `to_boubou.txt`;
//! BouBou replaces `to_game.json` with every message the game has not acknowledged. The game's
//! character card, world rules and action table arrive in its `hello`; BouBou interprets none
//! of them beyond handing them to the model.

mod protocol;
#[cfg(test)]
mod tests;

use crate::{
    audio::Device,
    live::Speaker,
    modular::{Server, Session},
    talk::Panel,
};
use anyhow::{Context, Result};
use base64::{Engine, engine::general_purpose::STANDARD};
use protocol::*;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
    thread,
    time::{Duration, Instant, SystemTime},
};

const HEARTBEAT: Duration = Duration::from_secs(1);
/// The link closes when the game's status has been missing this long after the welcome.
const SILENT: Duration = Duration::from_secs(5);
/// Only `status` goes out while the game's latest is older than this, or paused.
const STALE: Duration = Duration::from_secs(2);
/// No message but `status` is added while `to_game.json` is this long.
const FULL: usize = 8_192;
/// A reply that has not finished by then fails its turn.
const REPLY_LIMIT: Duration = Duration::from_secs(30);
/// How long after the release the runner may take to report speech it heard in a held turn.
const NO_SPEECH: Duration = Duration::from_secs(2);
/// Memory is consolidated once the player has been quiet this long.
const QUIET: Duration = Duration::from_secs(20);
const TURNS_KEPT: usize = 20;
const LOG_KEPT: usize = 200;
/// Characters of the game's log in a report.
const LOG_TAIL: usize = 4_000;

const STATE_MARK: &str = "[game state, not said by the player]";
const EVENT_MARK: &str = "[game event, not said by the player]";

/// What BouBou answers a `hello` with.
pub(crate) enum Ready {
    /// The modular runner talks: the language model's name, the tier, and the speech engine
    /// whose voice the card may name.
    Talk {
        model: String,
        tier: Tier,
        engine: String,
    },
    Refuse(Refusal),
}

impl Ready {
    /// A modular model: its language model, a tier by that model's size, and its speech engine.
    pub fn modular(id: &str) -> Self {
        let model = crate::profiles::presets()
            .iter()
            .find(|preset| preset.id == id)
            .map_or(id, |preset| preset.llm);
        let tier = if model.contains("27B") {
            Tier::T3
        } else if model.contains("9B") {
            Tier::T2
        } else {
            Tier::T1
        };
        let engine = id.split(':').next().unwrap_or(id).into();
        let model = model.into();
        Self::Talk {
            model,
            tier,
            engine,
        }
    }

    /// Liquid models take no tools.
    pub fn liquid() -> Self {
        Self::Refuse(Refusal {
            code: Code::UnsupportedModel,
            fix: "Choose a modular model in BouBou: Liquid models cannot act in a game.".into(),
        })
    }
}

/// The protocol's state on BouBou's side. Time is passed in, so tests replay it exactly.
pub(crate) struct Link {
    b: String,
    ready: Ready,
    /// The first read of a mailbox applies the start rule.
    started: bool,
    /// The `e` of the last epoch opened: only a `hello` of another opens one, even once it closed.
    opened: String,
    /// The last unreadable line noted while no epoch is open, so it is noted once.
    unreadable: String,
    epoch: Option<Epoch>,
    out: Out,
}

/// What the link asks of the session, the speaker and the terminal, and what it keeps for reports.
#[derive(Default)]
struct Out {
    /// Realtime events for the epoch's session, in order.
    runner: Vec<Value>,
    /// Playback must stop.
    silence: bool,
    shown: Vec<Shown>,
    log: VecDeque<String>,
    turns: VecDeque<Record>,
    report: Option<Report>,
}

enum Shown {
    Note(String),
    Input(String),
    Reply(String, String),
    ReplyDone,
}

/// One turn or event and its answer, for the diagnostics bundle.
struct Record {
    turn: String,
    input: String,
    reply: String,
    act: String,
    result: String,
    began: Instant,
    first_text: Option<Duration>,
    done: Option<Duration>,
}

struct Epoch {
    e: String,
    hello: Hello,
    talking: bool,
    /// The highest `s` handled from the game.
    handled: u64,
    next_s: u64,
    /// Messages with an `s` the game has not acknowledged, in `s` order.
    sent: Vec<Message>,
    /// Messages that wait for room, in order. They get an `s` when added to the file.
    waiting: VecDeque<Body>,
    /// When the welcome went out or the game's latest status arrived.
    heard: Instant,
    game: Option<GameStatus>,
    r#gen: u64,
    /// Responses requested and not done, in request order; at most one is not cancelled.
    responses: Vec<Response>,
    requests: u64,
    next: VecDeque<Next>,
    /// Actions sent to the game and waiting for their result.
    calls: HashMap<String, Call>,
    refusals: HashMap<String, u32>,
    /// The tools the session offers now.
    tools: Vec<String>,
    /// The next fallback lines to use: no answer, refused.
    lines: [usize; 2],
    /// Speech turns so far, the one from key-down until the runner answers it, the runner's
    /// input item of each, and what was heard in each.
    speeches: u64,
    speaking: Option<Speech>,
    items: HashMap<String, String>,
    understood: HashMap<String, String>,
    quiet_since: Instant,
    remembered: bool,
}

/// A speech turn the runner has not answered yet. It answers by itself once the held speech
/// ends, if it heard any.
struct Speech {
    turn: String,
    r#gen: u64,
    tools: Vec<String>,
    heard: bool,
    released: Option<Instant>,
    /// A higher generation came: its answer is cancelled when it starts.
    cancelled: bool,
}

struct GameStatus {
    at: Instant,
    paused: bool,
    state: Flat,
    offered: Vec<String>,
}

struct Response {
    /// The `event_id` of the `response.create`, which an error about it names.
    request: String,
    id: Option<String>,
    turn: String,
    r#gen: u64,
    tools: Vec<String>,
    text: String,
    /// Call id, name and arguments, as the model gave them.
    calls: Vec<(String, String, String)>,
    memory: bool,
    /// When it was asked for or cancelled, or the runner last sent something of it.
    stirred: Instant,
    cancelled: bool,
}

enum Next {
    Event(Event),
    /// A reply to a turn, or a follow-up to a result, offering these tools.
    Reply {
        turn: String,
        r#gen: u64,
        tools: Vec<String>,
    },
}

struct Call {
    turn: String,
    r#gen: u64,
    tools: Vec<String>,
}

impl Link {
    pub fn new(b: String, ready: Ready) -> Self {
        Self {
            b,
            ready,
            started: false,
            opened: String::new(),
            unreadable: String::new(),
            epoch: None,
            out: Out::default(),
        }
    }

    /// The epoch whose Realtime session should be open, if one talks.
    pub fn session(&self) -> Option<&str> {
        self.epoch
            .as_ref()
            .filter(|epoch| epoch.talking)
            .map(|epoch| epoch.e.as_str())
    }

    /// Handles the complete lines of `to_boubou.txt` not handled yet, in file order, and
    /// returns the `s` of each message it acted on.
    pub fn read(&mut self, contents: &str, now: Instant) -> Vec<u64> {
        let lines = lines(contents);
        if !std::mem::replace(&mut self.started, true) {
            // On start, open the epoch of the last hello and count every line as handled.
            let Some(hello) = last_hello(&lines) else {
                return Vec::new();
            };
            let e = hello.e.clone();
            self.open(hello, now);
            let epoch = self.epoch.as_mut().expect("opened");
            epoch.handled = lines
                .iter()
                .filter_map(|line| envelope(line).filter(|(of, _)| *of == e))
                .map(|(_, s)| s)
                .fold(1, u64::max);
            return vec![1];
        }
        let mut acted = Vec::new();
        for line in lines {
            let message = match Message::parse(line) {
                Ok(message) => message,
                Err(rule) => {
                    // Dropped, logged and counted as handled.
                    if let (Some(epoch), Some((e, s))) = (&mut self.epoch, envelope(line))
                        && e == epoch.e
                        && s > epoch.handled
                    {
                        epoch.handled = s;
                        self.out.note(format!("Dropped the game's s {s}: {rule}"));
                    } else if self.epoch.is_none() && self.unreadable != *line {
                        // Such as a hello that cannot open an epoch.
                        self.unreadable = line.to_string();
                        self.out
                            .note(format!("Could not read the game's line: {rule}"));
                    }
                    continue;
                }
            };
            if matches!(message.body, Body::Hello(_)) {
                if message.e != self.opened {
                    acted.push(message.s);
                    self.open(message, now);
                }
                continue;
            }
            let Some(epoch) = &mut self.epoch else {
                continue;
            };
            if message.e != epoch.e || message.s <= epoch.handled {
                continue;
            }
            epoch.handled = message.s;
            acted.push(message.s);
            self.handle(message, now);
        }
        acted
    }

    /// Starts on a file no game has written to lately, left by a game that has quit: the epoch
    /// of its last hello stays closed.
    pub fn start_closed(&mut self, contents: &str) {
        self.started = true;
        if let Some(hello) = last_hello(&lines(contents)) {
            self.opened = hello.e;
        }
    }

    fn open(&mut self, message: Message, now: Instant) {
        self.close("a new epoch started");
        self.opened.clone_from(&message.e);
        // Memory and reports keep to the turns of one load.
        self.out.turns.clear();
        let Body::Hello(hello) = message.body else {
            unreachable!("only a hello opens an epoch")
        };
        // This side reads its version and the one before; the game reads its own and the one before.
        let refusal = if message.v > VERSION + 1 {
            Some(Refusal {
                code: Code::UpdateBoubou,
                fix: "Update BouBou: this version of the game's mod needs a newer one.".into(),
            })
        } else {
            match &self.ready {
                Ready::Refuse(refusal) => Some(refusal.clone()),
                Ready::Talk { .. } => None,
            }
        };
        let mut welcome = Welcome {
            b: self.b.clone(),
            boubou: env!("CARGO_PKG_VERSION").into(),
            voice: None,
            text: None,
            tier: None,
            model: None,
            error: refusal.clone(),
        };
        if let (
            Ready::Talk {
                model,
                tier,
                engine,
            },
            None,
        ) = (&self.ready, &refusal)
        {
            (welcome.voice, welcome.text) = (Some(true), Some(true));
            (welcome.tier, welcome.model) = (Some(*tier), Some(model.clone()));
            let mut session = json!({
                "type": "realtime",
                "instructions": instructions(&hello),
                "tools": [],
            });
            if let Some(voice) = hello.card.voices.get(engine) {
                session["audio"] = json!({"output": {"voice": voice}});
            }
            self.out
                .runner
                .push(json!({"type": "session.update", "session": session}));
        }
        self.out.note(format!(
            "Epoch {} opened: {} {}, mod {}{}",
            message.e,
            hello.game,
            hello.game_version,
            hello.mod_version,
            refusal
                .as_ref()
                .map_or(String::new(), |r| format!(", refused: {}", r.fix)),
        ));
        self.out.shown.push(Shown::Note(match &refusal {
            None => format!(
                "Linked with {} {} · {}",
                hello.game, hello.game_version, hello.card.name
            ),
            Some(refusal) => format!(
                "Cannot link with {} {}. {}",
                hello.game, hello.game_version, refusal.fix
            ),
        }));
        let mut epoch = Epoch {
            e: message.e,
            talking: welcome.error.is_none(),
            hello: *hello,
            handled: 1,
            next_s: 1,
            sent: Vec::new(),
            waiting: VecDeque::new(),
            heard: now,
            game: None,
            r#gen: 0,
            responses: Vec::new(),
            requests: 0,
            next: VecDeque::new(),
            calls: HashMap::new(),
            refusals: HashMap::new(),
            tools: Vec::new(),
            lines: [0; 2],
            speeches: 0,
            speaking: None,
            items: HashMap::new(),
            understood: HashMap::new(),
            quiet_since: now,
            remembered: true,
        };
        epoch.queue(Body::Welcome(welcome));
        self.epoch = Some(epoch);
    }

    /// Ends the epoch: its session closes, playback stops and `to_game.json` empties.
    fn close(&mut self, why: &str) {
        if let Some(epoch) = self.epoch.take() {
            if epoch.handled == 1 {
                // The game sends its hello again until it reads a welcome: one that missed the
                // welcome may open this epoch again, which repeats nothing but the hello.
                self.opened.clear();
            }
            self.out.runner.clear();
            self.out.silence = true;
            self.out.note(format!("Epoch {} closed: {why}", epoch.e));
            self.out.shown.push(Shown::Note(format!("Unlinked: {why}")));
        }
    }

    fn handle(&mut self, message: Message, now: Instant) {
        let (Some(epoch), out) = (&mut self.epoch, &mut self.out) else {
            return;
        };
        let talking = epoch.talking;
        match message.body {
            Body::Status(status) if status.b.is_none() => {
                epoch.see(status.r#gen.unwrap_or_default(), out, now);
                epoch.heard = now;
                epoch.game = Some(GameStatus {
                    at: now,
                    paused: status.paused == Some(true),
                    state: status.state.unwrap_or_default(),
                    offered: status.offered.unwrap_or_default(),
                });
                epoch.sent.retain(|message| message.s > status.ack);
            }
            Body::Cancel(cancel) => epoch.see(cancel.r#gen, out, now),
            Body::Turn(turn) if talking => epoch.turn(turn, out, now),
            Body::Event(event) if talking => {
                epoch.see(event.r#gen, out, now);
                let facts = serde_json::to_string(&event.facts).expect("facts serialize");
                let kind = serde_json::to_value(event.kind).expect("kinds serialize");
                let input = format!("[{}] {facts}", kind.as_str().unwrap_or_default());
                out.shown.push(Shown::Input(input.clone()));
                out.record(&event.id, input, now);
                epoch.next.push_back(Next::Event(event));
            }
            Body::Result(outcome) if talking => epoch.result(outcome, out),
            Body::Report(report) => self.out.report = Some(report),
            body => out.note(format!(
                "Ignored the game's s {}: {}",
                message.s,
                serde_json::to_value(&body).expect("bodies serialize")["t"]
            )),
        }
    }

    /// Starts what may start now, and closes the link once the game has gone silent.
    pub fn tick(&mut self, now: Instant) {
        let (Some(epoch), out) = (&mut self.epoch, &mut self.out) else {
            return;
        };
        if now.duration_since(epoch.heard) > SILENT {
            return self.close("the game stopped sending its status");
        }
        if epoch.talking {
            epoch.expire(out, now);
            epoch.start_next(out, now);
            epoch.consolidate(out, now);
        }
    }

    /// Push to talk began: the reply stops, and the answer to the speech gets the game's latest
    /// state and actions, as a typed turn does.
    pub fn speech(&mut self, now: Instant) {
        if let (Some(epoch), out) = (&mut self.epoch, &mut self.out)
            && epoch.talking
        {
            epoch.speech(out, now);
        }
    }

    /// The held speech went to the runner, which answers it if it heard speech.
    pub fn spoken(&mut self, now: Instant) {
        if let (Some(epoch), out) = (&mut self.epoch, &mut self.out)
            && let Some(speech) = &mut epoch.speaking
            && speech.released.is_none()
        {
            speech.released = Some(now);
            out.record(&speech.turn, String::new(), now);
            epoch.understood.insert(speech.turn.clone(), String::new());
        }
    }

    /// Adds BouBou's status, which replaces the last one.
    pub fn heartbeat(&mut self, playing: bool, listening: bool) {
        let Some(epoch) = &mut self.epoch else {
            return;
        };
        let mode = if listening {
            Mode::Listening
        } else if playing {
            Mode::Speaking
        } else if epoch.responses.iter().any(|r| !r.cancelled && !r.memory)
            || (epoch.speaking.as_ref()).is_some_and(|s| s.released.is_some() && !s.cancelled)
        {
            Mode::Thinking
        } else {
            Mode::Idle
        };
        epoch.queue(Body::Status(Status {
            ack: epoch.handled,
            b: Some(self.b.clone()),
            mode: Some(mode),
            r#gen: None,
            paused: None,
            state: None,
            offered: None,
        }));
    }

    /// Handles one event from the runner, and returns the speech to play.
    pub fn runner_event(&mut self, event: &Value, now: Instant) -> Option<Vec<i16>> {
        let (Some(epoch), out) = (&mut self.epoch, &mut self.out) else {
            return None;
        };
        epoch.runner_event(event, out, now)
    }

    /// The whole of `to_game.json`, after adding the waiting messages that may go now.
    pub fn file(&mut self, now: Instant) -> String {
        match &mut self.epoch {
            Some(epoch) => epoch.file(now),
            None => "[]\n".into(),
        }
    }

    /// The diagnostics bundle: what the player wrote, this BouBou, the game and its mods, the
    /// last turns, the link's log and the end of the game's log, read from the mailbox folder,
    /// without the computer's home folder and user name.
    fn bundle(&self, report: &Report, mailbox: &Path) -> String {
        let mut text = format!(
            "Report: {}\nAbout turns: {}\nBouBou {} on {} {}\n",
            report.note,
            report.turns.join(", "),
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS,
            std::env::consts::ARCH,
        );
        if let Ready::Talk { model, tier, .. } = &self.ready {
            text += &format!("Model: {model} · tier {tier:?}\n");
        }
        if let Some(epoch) = &self.epoch {
            let hello = &epoch.hello;
            text += &format!(
                "Game: {} {} · mod {} · save {} · card {} v{}\n",
                hello.game,
                hello.game_version,
                hello.mod_version,
                hello.save,
                hello.card.id,
                hello.card.v
            );
        }
        text += &format!("Mods ({}): {}\n", report.mods.len(), report.mods.join(", "));
        text += "\nLast turns:\n";
        let ms =
            |time: Option<Duration>| time.map_or("-".into(), |t| format!("{} ms", t.as_millis()));
        for record in &self.out.turns {
            text += &format!(
                "{}: {}\n  reply: {}\n  action: {}\n  result: {}\n  first text {}, done {}\n",
                record.turn,
                record.input,
                record.reply,
                record.act,
                record.result,
                ms(record.first_text),
                ms(record.done),
            );
        }
        text += "\nLog:\n";
        for line in &self.out.log {
            text += line;
            text += "\n";
        }
        // A game without its log still gets its report.
        if let Ok(log) = tail(&mailbox.join(&report.log)) {
            text += &format!("\nGame log {}, end:\n{log}\n", report.log);
        }
        anonymous(&text)
    }
}

impl Out {
    fn note(&mut self, line: String) {
        crate::trace("link", format_args!("{line}"));
        if self.log.len() == LOG_KEPT {
            self.log.pop_front();
        }
        let time = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default();
        self.log.push_back(format!(
            "{}.{:03} {line}",
            time.as_secs(),
            time.subsec_millis()
        ));
    }

    fn record(&mut self, turn: &str, input: String, now: Instant) {
        if self.turns.len() == TURNS_KEPT {
            self.turns.pop_front();
        }
        self.turns.push_back(Record {
            turn: turn.into(),
            input,
            reply: String::new(),
            act: String::new(),
            result: String::new(),
            began: now,
            first_text: None,
            done: None,
        });
    }

    fn turn(&mut self, turn: &str) -> Option<&mut Record> {
        self.turns
            .iter_mut()
            .rev()
            .find(|record| record.turn == turn)
    }

    /// Adds a message as the player's.
    fn item(&mut self, text: &str) {
        self.runner.push(json!({
            "type": "conversation.item.create",
            "item": {"type": "message", "role": "user", "content": [{"type": "input_text", "text": text}]},
        }));
    }

    fn output(&mut self, call: &str, output: &str) {
        self.runner.push(json!({
            "type": "conversation.item.create",
            "item": {"type": "function_call_output", "call_id": call, "output": output},
        }));
    }
}

impl Epoch {
    /// Adds a message to send. A new `say` replaces any unacknowledged one of its turn, and a
    /// new `status` the last one.
    fn queue(&mut self, body: Body) {
        let replaces = |old: &Body| match (old, &body) {
            (Body::Say(old), Body::Say(new)) => old.turn == new.turn,
            (Body::Status(_), Body::Status(_)) => true,
            _ => false,
        };
        self.sent.retain(|message| !replaces(&message.body));
        self.waiting.retain(|old| !replaces(old));
        self.waiting.push_back(body);
    }

    fn file(&mut self, now: Instant) -> String {
        let held = self
            .game
            .as_ref()
            .is_some_and(|game| game.paused || now.duration_since(game.at) > STALE);
        let mut line = ascii(&self.sent);
        let mut kept = VecDeque::new();
        while let Some(body) = self.waiting.pop_front() {
            let status = matches!(body, Body::Status(_));
            if status || (kept.is_empty() && !held && line.len() < FULL) {
                // v1 has no earlier version, so every message goes out in v1.
                let (v, e, s) = (VERSION, self.e.clone(), self.next_s);
                if s == 1 {
                    // The game answers the welcome, which may wait for the session to open.
                    self.heard = now;
                }
                self.sent.push(Message { v, e, s, body });
                self.next_s += 1;
                line = ascii(&self.sent);
            } else {
                kept.push_back(body);
            }
        }
        self.waiting = kept;
        line + "\n"
    }

    /// Keeps the highest generation seen; a higher one cancels the active response and stops
    /// playback.
    fn see(&mut self, r#gen: u64, out: &mut Out, now: Instant) {
        if r#gen > self.r#gen {
            self.r#gen = r#gen;
            out.silence = true;
            self.cancel(out, now);
            if let Some(speech) = &mut self.speaking {
                speech.cancelled = true;
            }
        }
    }

    fn cancel(&mut self, out: &mut Out, now: Instant) {
        if let Some(response) = self.responses.iter_mut().find(|r| !r.cancelled) {
            response.cancelled = true;
            response.stirred = now;
            out.runner.push(json!({"type": "response.cancel"}));
        }
    }

    fn offered(&self, names: &[String]) -> Vec<String> {
        let table = &self.hello.actions;
        names
            .iter()
            .filter(|name| table.iter().any(|action| &action.name == *name))
            .cloned()
            .collect()
    }

    fn turn(&mut self, turn: Turn, out: &mut Out, now: Instant) {
        self.see(turn.r#gen, out, now);
        out.shown.push(Shown::Input(turn.input.clone()));
        out.record(&turn.id, turn.input.clone(), now);
        let state = serde_json::to_string(&turn.state).expect("state serializes");
        out.item(&format!("{STATE_MARK} {state}"));
        out.item(&turn.input);
        let tools = self.offered(&turn.offered);
        let (turn, r#gen) = (turn.id, turn.r#gen);
        self.next.push_back(Next::Reply { turn, r#gen, tools });
    }

    /// A speech turn: the runner creates its response by itself once the held speech ends.
    fn speech(&mut self, out: &mut Out, now: Instant) {
        out.silence = true;
        self.cancel(out, now);
        // The runner may still be preparing its answer to the last speech, which this one replaces.
        if self.speaking.as_ref().is_some_and(|s| s.released.is_some()) {
            out.runner.push(json!({"type": "response.cancel"}));
        }
        self.speeches += 1;
        let turn = format!("b{}", self.speeches);
        let (state, offered) = self
            .game
            .as_ref()
            .map_or((Flat::new(), Vec::new()), |game| {
                (game.state.clone(), game.offered.clone())
            });
        let state = serde_json::to_string(&state).expect("state serializes");
        out.item(&format!("{STATE_MARK} {state}"));
        let tools = self.offered(&offered);
        self.offer(&tools, out);
        self.speaking = Some(Speech {
            turn,
            r#gen: self.r#gen,
            tools,
            heard: false,
            released: None,
            cancelled: false,
        });
    }

    fn offer(&mut self, tools: &[String], out: &mut Out) {
        if self.tools != tools {
            let entries: Vec<Value> = tools
                .iter()
                .filter_map(|name| self.hello.actions.iter().find(|a| &a.name == name))
                .map(|action| {
                    json!({
                        "type": "function",
                        "name": action.name,
                        "description": action.description,
                        "parameters": action.args,
                    })
                })
                .collect();
            out.runner.push(json!({
                "type": "session.update",
                "session": {"type": "realtime", "tools": entries},
            }));
            self.tools = tools.to_vec();
        }
    }

    fn request(
        &mut self,
        turn: String,
        tools: Vec<String>,
        response: Value,
        memory: bool,
        out: &mut Out,
        now: Instant,
    ) {
        self.requests += 1;
        let request = format!("boubou_response_{}", self.requests);
        out.runner
            .push(json!({"type": "response.create", "event_id": request, "response": response}));
        self.responses.push(Response {
            request,
            id: None,
            turn,
            r#gen: self.r#gen,
            tools,
            text: String::new(),
            calls: Vec::new(),
            memory,
            stirred: now,
            cancelled: false,
        });
    }

    fn result(&mut self, outcome: Outcome, out: &mut Out) {
        let Some(call) = self.calls.remove(&outcome.call) else {
            return out.note(format!("A result for an unknown call {}", outcome.call));
        };
        let status = serde_json::to_value(outcome.status).expect("statuses serialize");
        let status = status.as_str().expect("a status is a string");
        let output = match &outcome.reason {
            Some(reason) => format!("{status}: {reason}"),
            None => status.to_owned(),
        };
        out.output(&outcome.call, &output);
        if let Some(record) = out.turn(&call.turn) {
            record.result = output;
        }
        let Call { turn, r#gen, tools } = call;
        match outcome.status {
            Ending::Started | Ending::Cancelled => {}
            Ending::Done | Ending::Failed => self.next.push_back(Next::Reply {
                turn,
                r#gen,
                tools: Vec::new(),
            }),
            Ending::Refused => self.refused(turn, r#gen, tools),
        }
    }

    /// The first refusal of a turn asks for another try with the same tools; the second ends
    /// the turn with one of the card's refused lines.
    fn refused(&mut self, turn: String, r#gen: u64, tools: Vec<String>) {
        let count = self.refusals.entry(turn.clone()).or_default();
        *count += 1;
        if *count == 1 {
            self.next.push_back(Next::Reply { turn, r#gen, tools });
        } else {
            let text = self.fallback(1);
            self.say(turn, r#gen, text, true);
        }
    }

    /// The next line of the card's `no_answer` (0) or `refused` (1) lines, in turn.
    fn fallback(&mut self, which: usize) -> String {
        let fallback = &self.hello.card.fallback;
        let lines = [&fallback.no_answer, &fallback.refused][which];
        let line = lines[self.lines[which] % lines.len()].clone();
        self.lines[which] += 1;
        line
    }

    /// A `say` of a speech turn carries what was heard.
    fn say(&mut self, turn: String, r#gen: u64, text: String, done: bool) {
        let heard = self.understood.get(&turn).cloned();
        self.queue(Body::Say(Say {
            turn,
            r#gen,
            text,
            done,
            heard,
        }));
    }

    /// Starts the next reply once no response is active and no action waits for the game's first
    /// result, so the conversation holds each action's result before the next reply. A reply
    /// whose generation has passed is dropped.
    fn start_next(&mut self, out: &mut Out, now: Instant) {
        // The runner answers a speech turn by itself, so nothing else may start meanwhile.
        if self.speaking.is_some()
            || self.responses.iter().any(|r| !r.cancelled)
            || !self.calls.is_empty()
        {
            return;
        }
        while let Some(next) = self.next.pop_front() {
            let (turn, tools) = match next {
                // The player asked for nothing, so the reply is words.
                Next::Event(event) if event.r#gen >= self.r#gen => {
                    let facts = serde_json::to_string(&event.facts).expect("facts serialize");
                    let kind = serde_json::to_value(event.kind).expect("kinds serialize");
                    let mut item =
                        format!("{EVENT_MARK} {} {facts}", kind.as_str().unwrap_or_default());
                    if let Some(call) = &event.call {
                        item += &format!(" (call {call})");
                    }
                    out.item(&item);
                    (event.id, Vec::new())
                }
                Next::Reply { turn, r#gen, tools } if r#gen >= self.r#gen => (turn, tools),
                Next::Event(Event { id: turn, .. }) | Next::Reply { turn, .. } => {
                    out.note(format!("Dropped the stale reply to {turn}"));
                    continue;
                }
            };
            self.offer(&tools, out);
            return self.request(turn, tools, json!({}), false, out, now);
        }
    }

    /// A reply that does not come, or stops coming, fails its turn. A held turn in which the
    /// runner heard nothing gets no answer.
    fn expire(&mut self, out: &mut Out, now: Instant) {
        if let Some(Speech {
            heard,
            released: Some(released),
            ..
        }) = self.speaking
            && now.duration_since(released) > if heard { REPLY_LIMIT } else { NO_SPEECH }
        {
            let Speech {
                turn,
                r#gen,
                cancelled,
                ..
            } = self.speaking.take().expect("speaking");
            if heard && !cancelled {
                out.note(format!("The reply to {turn} timed out"));
                let text = self.fallback(0);
                self.say(turn, r#gen, text, true);
            } else if !heard {
                out.note(format!("Heard nothing in {turn}"));
            }
        }
        let Some(index) = self
            .responses
            .iter()
            .position(|r| now.duration_since(r.stirred) > REPLY_LIMIT)
        else {
            return;
        };
        let response = &self.responses[index];
        let (turn, r#gen, memory) = (response.turn.clone(), response.r#gen, response.memory);
        out.note(format!("The reply to {turn} timed out"));
        if response.cancelled || response.id.is_none() {
            // The runner never started it or already dropped it: no response.done will come.
            let response = self.responses.remove(index);
            if !response.cancelled {
                self.fail(response, out);
            }
            return;
        }
        self.cancel(out, now);
        if !memory {
            let text = self.fallback(0);
            self.say(turn, r#gen, text, true);
        }
    }

    /// While the player is quiet, asks the model out of band for the memory to keep.
    fn consolidate(&mut self, out: &mut Out, now: Instant) {
        if self.remembered
            || self.speaking.is_some()
            || !self.responses.is_empty()
            || !self.next.is_empty()
            || now.duration_since(self.quiet_since) < QUIET
        {
            return;
        }
        self.remembered = true;
        // The request carries what happened, so the model reads it apart from the conversation.
        let name = &self.hello.card.name;
        let memory = serde_json::to_string(&self.hello.memory).expect("memory serializes");
        let mut request = format!(
            "{name}'s memory: {memory}\nWhat happened lately; > marks what the player typed or \
             what happened in the game:\n"
        );
        for record in &out.turns {
            request += &format!("> {}\n{name}: {}\n", record.input, record.reply);
            if !record.act.is_empty() {
                request += &format!("{name} did {}: {}\n", record.act, record.result);
            }
        }
        let instructions = format!(
            "You keep the long-term memory of {name}, a companion in a game. Update it with what \
             happened: keep what the player confirmed, what {name} said and the actions that \
             completed. Reply with JSON only: {{\"summary\": \"at most 500 characters\", \
             \"facts\": [\"at most 50 facts of at most 160 characters each\"]}}."
        );
        let response = json!({
            "conversation": "none",
            "output_modalities": ["text"],
            "instructions": instructions,
            "tools": [],
            "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": request}]}],
        });
        let turn = String::new();
        self.request(turn, Vec::new(), response, true, out, now);
    }

    fn runner_event(&mut self, event: &Value, out: &mut Out, now: Instant) -> Option<Vec<i16>> {
        let id = event["response_id"]
            .as_str()
            .or_else(|| event["response"]["id"].as_str());
        let kind = event["type"].as_str().unwrap_or_default();
        let item = event["item_id"].as_str();
        if kind == "input_audio_buffer.speech_started" {
            if let (Some(speech), Some(item)) = (&mut self.speaking, item) {
                speech.heard = true;
                self.items.insert(item.into(), speech.turn.clone());
            }
            return None;
        }
        if let Some(end) = kind.strip_prefix("conversation.item.input_audio_transcription.")
            && (end == "completed" || end == "failed")
        {
            let turn = item.and_then(|item| self.items.remove(item))?;
            let heard = event["transcript"].as_str().unwrap_or_default().trim();
            // The runner answers no speech it could not put into words.
            if heard.is_empty() {
                if self.speaking.take_if(|s| s.turn == turn).is_some() {
                    out.note(format!("Heard nothing in {turn}"));
                }
                return None;
            }
            if let Some(record) = out.turn(&turn) {
                record.input = heard.into();
            }
            out.shown.push(Shown::Input(heard.into()));
            self.understood.insert(turn, heard.into());
            return None;
        }
        if kind == "response.created" {
            let id = id.map(str::to_owned);
            // Responses BouBou asked for come first, in order; then the runner's own answer to a
            // released speech turn. The runner creates a response as it takes its
            // response.create, so a cancel sent after that has already reached it; another
            // would cancel whatever runs now.
            if let Some(response) = self.responses.iter_mut().find(|r| r.id.is_none()) {
                response.id = id;
                response.stirred = now;
            } else if let Some(speech) = self.speaking.take_if(|s| s.released.is_some() && s.heard)
            {
                if speech.cancelled {
                    out.runner.push(json!({"type": "response.cancel"}));
                }
                self.responses.push(Response {
                    request: String::new(),
                    id,
                    turn: speech.turn,
                    r#gen: speech.r#gen,
                    tools: speech.tools,
                    text: String::new(),
                    calls: Vec::new(),
                    memory: false,
                    stirred: now,
                    cancelled: speech.cancelled,
                });
            } else {
                // An answer to speech the player has moved on from, such as while a key is held.
                out.runner.push(json!({"type": "response.cancel"}));
            }
            return None;
        }
        if kind == "error" {
            let error = &event["error"];
            out.note(format!("Runner error: {}", error["message"]));
            // A response.create the runner refused gets no reply: it fails its turn, unless the
            // player has moved on.
            let request = error["event_id"].as_str();
            if let Some(index) = self
                .responses
                .iter()
                .position(|r| r.id.is_none() && Some(r.request.as_str()) == request)
            {
                let response = self.responses.remove(index);
                if !response.cancelled {
                    self.fail(response, out);
                }
            }
            return None;
        }
        let index = self
            .responses
            .iter()
            .position(|r| id.is_some() && r.id.as_deref() == id)?;
        let response = &mut self.responses[index];
        response.stirred = now;
        match kind {
            "response.output_audio_transcript.delta" | "response.output_text.delta"
                if !response.cancelled =>
            {
                response.text += event["delta"].as_str().unwrap_or_default();
                if !response.memory {
                    let (turn, r#gen, text) =
                        (response.turn.clone(), response.r#gen, response.text.clone());
                    let delta = event["delta"].as_str().unwrap_or_default().to_owned();
                    if let Some(record) = out.turn(&turn) {
                        record.first_text.get_or_insert(now - record.began);
                    }
                    out.shown
                        .push(Shown::Reply(self.hello.card.name.clone(), delta));
                    self.say(turn, r#gen, text, false);
                }
                None
            }
            "response.output_audio.delta" if !response.cancelled && !response.memory => {
                let bytes = STANDARD.decode(event["delta"].as_str()?).ok()?;
                let samples = bytes.as_chunks::<2>().0.iter();
                Some(samples.copied().map(i16::from_le_bytes).collect())
            }
            "response.function_call_arguments.done" => {
                let text = |key: &str| event[key].as_str().unwrap_or_default().to_owned();
                response
                    .calls
                    .push((text("call_id"), text("name"), text("arguments")));
                None
            }
            "response.done" => {
                let response = self.responses.remove(index);
                let status = event["response"]["status"].as_str().unwrap_or_default();
                self.done(response, status, out, now);
                None
            }
            _ => None,
        }
    }

    fn done(&mut self, response: Response, status: &str, out: &mut Out, now: Instant) {
        let cancelled = response.cancelled || status == "cancelled";
        if cancelled || status != "completed" {
            // The runner keeps the calls of an unfinished response until each gets an output.
            let output = match cancelled {
                true => "cancelled: the player moved on",
                false => "failed: the reply did not finish",
            };
            for (call, ..) in &response.calls {
                out.output(call, output);
            }
            if cancelled {
                return;
            }
            out.note(format!("The reply to {} ended {status}", response.turn));
            return self.fail(response, out);
        }
        if response.memory {
            return self.remember(&response.text, out);
        }
        self.quiet_since = now;
        self.remembered = false;
        let Response {
            turn,
            r#gen,
            tools,
            text,
            calls,
            ..
        } = response;
        if let Some(record) = out.turn(&turn) {
            record.done = Some(now - record.began);
            record.reply.clone_from(&text);
        }
        out.shown.push(Shown::ReplyDone);
        if !text.is_empty() {
            self.say(turn.clone(), r#gen, text, true);
        }
        let mut calls = calls.into_iter();
        if let Some((call, name, arguments)) = calls.next() {
            match serde_json::from_str(&arguments) {
                Ok(Value::Object(args)) => {
                    if let Some(record) = out.turn(&turn) {
                        record.act = format!("{name} {arguments}");
                    }
                    let act = Act {
                        call,
                        turn: turn.clone(),
                        r#gen,
                        name,
                        args,
                    };
                    self.calls.insert(
                        act.call.clone(),
                        Call {
                            turn,
                            r#gen,
                            tools: tools.clone(),
                        },
                    );
                    self.queue(Body::Act(act));
                }
                _ => {
                    out.output(&call, "refused: arguments are not a JSON object");
                    self.refused(turn, r#gen, tools);
                }
            }
        }
        for (call, ..) in calls {
            out.output(&call, "refused: one action at a time");
        }
    }

    /// A runner error or a reply that does not come fails the turn, not the link.
    fn fail(&mut self, response: Response, out: &mut Out) {
        if !response.memory {
            out.shown.push(Shown::ReplyDone);
            let text = self.fallback(0);
            self.say(response.turn, response.r#gen, text, true);
        }
    }

    fn remember(&mut self, reply: &str, out: &mut Out) {
        let json = reply
            .find('{')
            .zip(reply.rfind('}'))
            .and_then(|(start, end)| reply.get(start..=end));
        let memory: Value = json
            .and_then(|json| serde_json::from_str(json).ok())
            .unwrap_or_default();
        // A reply without both keeps the memory as it was.
        let (Some(summary), Some(facts)) = (memory["summary"].as_str(), memory["facts"].as_array())
        else {
            return out.note("The memory reply had no summary and facts".into());
        };
        let cut = |text: &str, length| text.trim().chars().take(length).collect::<String>();
        let memory = Memory {
            summary: cut(summary, 500),
            facts: facts
                .iter()
                .filter_map(Value::as_str)
                .map(|fact| cut(fact, 160))
                .filter(|fact| !fact.is_empty())
                .take(50)
                .collect(),
        };
        out.note(format!("Memory kept: {} facts", memory.facts.len()));
        self.hello.memory = memory.clone();
        self.queue(Body::Memory(memory));
    }
}

/// The card, the world rules and the saved memory, as the session's instructions.
fn instructions(hello: &Hello) -> String {
    let card = &hello.card;
    let mut text = format!(
        "You are {}. {}\nHow you speak: {}\nBoundaries: {}\nThe world: {}\nThe player's \
         character is {}.\n",
        card.name, card.background, card.style, card.boundaries, hello.world, hello.player
    );
    if !hello.memory.summary.is_empty() {
        text += &format!("What you remember: {}\n", hello.memory.summary);
    }
    for fact in &hello.memory.facts {
        text += &format!("- {fact}\n");
    }
    text + &format!(
        "Messages that start with {STATE_MARK} or {EVENT_MARK} come from the game: use them, \
         never read them out. Call a tool only when the player asks you, in their latest words, \
         to do something it does that you are not already doing, and you agree. Otherwise just \
         talk. If unsure whether a tool is needed, just speak. coming_home means the player came \
         back to you after that many game hours away: welcome them back, in other words than \
         last_line. action_done tells how an action you started ended."
    )
}

/// The `e` and `s` of a line, read leniently, so a message that breaks a rule still counts.
/// The complete lines of `to_boubou.txt`.
fn lines(contents: &str) -> Vec<&str> {
    contents
        .split_inclusive('\n')
        .filter_map(|line| line.strip_suffix('\n'))
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect()
}

fn last_hello(lines: &[&str]) -> Option<Message> {
    lines.iter().rev().find_map(|line| {
        Message::parse(line)
            .ok()
            .filter(|message| matches!(message.body, Body::Hello(_)))
    })
}

fn envelope(line: &str) -> Option<(String, u64)> {
    let value: Value = serde_json::from_str(line).ok()?;
    Some((value["e"].as_str()?.to_owned(), value["s"].as_u64()?))
}

/// The last `LOG_TAIL` characters of a file.
fn tail(path: &Path) -> std::io::Result<String> {
    use std::io::{Seek, SeekFrom};
    let mut file = fs::File::open(path)?;
    // Four bytes hold any character, so the read covers the tail even if a cut splits one.
    let length = file.metadata()?.len();
    file.seek(SeekFrom::Start(length.saturating_sub(4 * LOG_TAIL as u64)))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes);
    let skip = text.chars().count().saturating_sub(LOG_TAIL);
    Ok(text.chars().skip(skip).collect())
}

/// Replaces the home folder and the user name in `text`.
fn anonymous(text: &str) -> String {
    let Some(home) = dirs::home_dir() else {
        return text.into();
    };
    let text = text.replace(&*home.to_string_lossy(), "~");
    let Some(user) = home
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
    else {
        return text;
    };
    // Whole words in any case, so a short name does not cut into other words. ASCII case
    // changes keep byte offsets, so positions in `lower` hold in `text`.
    let (lower, user) = (text.to_ascii_lowercase(), user.to_ascii_lowercase());
    let word = |c: Option<char>| c.is_some_and(char::is_alphanumeric);
    let mut out = String::new();
    let mut from = 0;
    while let Some(at) = lower[from..].find(&user).map(|at| from + at) {
        let end = at + user.len();
        let whole = !word(text[..at].chars().next_back()) && !word(text[end..].chars().next());
        out += &text[from..at];
        out += if whole { "<user>" } else { &text[at..end] };
        from = end;
    }
    out + &text[from..]
}

/// A fresh random token, as `b` is.
fn token() -> Result<String> {
    let mut bytes = [0; 6];
    fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(crate::assets::hex(&bytes))
}

/// The places a game keeps its mailbox: each mailbox path of `mailboxes.json` in each of its
/// game folders, under the home folder, then in each of `given`.
pub(crate) fn folders(given: Vec<PathBuf>) -> Vec<PathBuf> {
    #[derive(serde::Deserialize)]
    struct Shipped {
        folders: Vec<String>,
        mailboxes: Vec<String>,
    }
    let shipped: Shipped =
        serde_json::from_str(include_str!("link/mailboxes.json")).expect("valid mailbox list");
    let home = dirs::home_dir();
    let games = shipped
        .folders
        .iter()
        .filter_map(|folder| Some(home.as_ref()?.join(folder.trim_start_matches("~/"))))
        .chain(given);
    games
        .flat_map(|game| {
            shipped
                .mailboxes
                .iter()
                .map(move |mailbox| game.join(mailbox))
        })
        .collect()
}

/// A game linked through the first of `folders` whose `to_boubou.txt` changed last. While an
/// epoch talks, it holds the runner's one conversation, with push to talk.
pub(crate) struct Game {
    folders: Vec<PathBuf>,
    link: Link,
    mailbox: Option<(PathBuf, Option<(u64, SystemTime)>)>,
    written: String,
    beat: Instant,
    /// The epoch whose session holds the runner.
    linked: Option<String>,
}

impl Game {
    pub fn new(folders: Vec<PathBuf>, ready: Ready) -> Result<Self> {
        let mut link = Link::new(token()?, ready);
        let names: Vec<_> = folders.iter().map(|f| f.display().to_string()).collect();
        link.out.shown.push(Shown::Note(format!(
            "Watching for a game in {}",
            names.join(" or ")
        )));
        Ok(Self {
            folders,
            link,
            mailbox: None,
            written: String::new(),
            beat: Instant::now(),
            linked: None,
        })
    }

    pub fn linked(&self) -> bool {
        self.linked.is_some()
    }

    /// Push to talk began.
    pub fn speech(&mut self, now: Instant) {
        self.link.speech(now);
    }

    /// The held speech went to the runner, which answers it by itself.
    pub fn spoken(&mut self, now: Instant) {
        self.link.spoken(now);
    }

    /// Reads and writes the mailbox, and hands the runner's conversation to the epoch that talks
    /// or back to the microphone. Returns whether it changed hands.
    #[allow(clippy::too_many_arguments)]
    pub fn tick(
        &mut self,
        talk: Option<(&mut Server, &mut Session)>,
        manual: bool,
        held: bool,
        speaker: &mut Speaker,
        audio: &mut dyn Device,
        panel: &mut Panel,
        stopped: &AtomicBool,
    ) -> Result<bool> {
        let now = Instant::now();
        let (link, mailbox) = (&mut self.link, &mut self.mailbox);
        // The mailbox is the folder whose `to_boubou.txt` changed last.
        let newest = self
            .folders
            .iter()
            .filter_map(|folder| {
                let changed = fs::metadata(folder.join("to_boubou.txt"))
                    .ok()?
                    .modified()
                    .ok()?;
                Some((changed, folder))
            })
            .max();
        if let Some((_, folder)) = newest
            && mailbox
                .as_ref()
                .is_none_or(|(current, _)| current != folder)
        {
            link.close("the game moved to another folder");
            link.started = false;
            *mailbox = Some((folder.clone(), None));
            self.written.clear();
        }
        if let Some((folder, seen)) = mailbox {
            let path = folder.join("to_boubou.txt");
            if let Ok(meta) = fs::metadata(&path) {
                let stamp = (meta.len(), meta.modified()?);
                // A line may be written as this reads it; the reader skips an incomplete last line.
                // A failed read is tried again, since an empty file would use up the start rule.
                if *seen != Some(stamp)
                    && let Ok(contents) = fs::read(&path)
                {
                    *seen = Some(stamp);
                    let contents = String::from_utf8_lossy(&contents);
                    // A running game writes every second, even while paused.
                    if !link.started && stamp.1.elapsed().is_ok_and(|age| age > SILENT) {
                        link.start_closed(&contents);
                    } else {
                        link.read(&contents, now);
                    }
                }
            }
        }
        link.tick(now);
        if now >= self.beat {
            link.heartbeat(speaker.playing(audio), held);
            self.beat = now + HEARTBEAT;
        }
        let wanted = link.session().map(str::to_owned);
        let mut changed = false;
        if let Some((server, session)) = talk {
            if wanted != self.linked {
                session.restart(server, wanted.is_some() || manual, stopped)?;
                changed = true;
                self.linked = wanted;
                speaker.clear(audio, panel)?;
                if self.linked.is_some() {
                    note(
                        panel,
                        "Press Enter to talk to the game, and Enter again to send.",
                    );
                }
            }
            if self.linked.is_some() {
                for event in link.out.runner.drain(..) {
                    session.send_event(event)?;
                }
                while let Some(event) = session.read()? {
                    if let Some(pcm) = link.runner_event(&event, Instant::now()) {
                        speaker.chunks.push_back(pcm);
                    }
                }
            }
        }
        if self.linked.is_none() {
            link.out.runner.clear();
        }
        // Only a linked game's replies play; a refused one leaves the conversation alone.
        if std::mem::take(&mut link.out.silence) && self.linked.is_some() {
            speaker.clear(audio, panel)?;
        }
        show(panel, &mut link.out.shown);
        if let Some((folder, _)) = mailbox {
            if let Some(report) = link.out.report.take() {
                let bundle = link.bundle(&report, folder);
                match save_report(&bundle) {
                    Ok(path) => note(panel, &format!("Report saved to {}", path.display())),
                    Err(error) => link.out.note(format!("Could not save the report: {error}")),
                }
            }
            let contents = link.file(Instant::now());
            // A failed write is tried again with the next change: each second's status is one.
            if contents != self.written {
                if let Err(error) = replace(folder, &contents) {
                    link.out
                        .note(format!("Could not write to_game.json: {error}"));
                }
                self.written = contents;
            }
        }
        Ok(changed)
    }
}

fn note(panel: &mut Panel, text: &str) {
    panel.reply_close();
    panel.reply("Game link", text);
    panel.reply_done();
}

fn show(panel: &mut Panel, shown: &mut Vec<Shown>) {
    for item in shown.drain(..) {
        match item {
            Shown::Note(text) => note(panel, &text),
            Shown::Input(text) => panel.heard(&text),
            Shown::Reply(who, text) => panel.reply(&who, &text),
            Shown::ReplyDone => panel.reply_close(),
        }
    }
}

/// Writes `to_game.json.tmp`, then replaces `to_game.json` with it. A reader holding the file
/// open makes the replace fail on Windows, so it is retried every 20 ms for up to 500 ms.
fn replace(folder: &Path, contents: &str) -> std::io::Result<()> {
    let temporary = folder.join("to_game.json.tmp");
    fs::write(&temporary, contents)?;
    let deadline = Instant::now() + Duration::from_millis(500);
    loop {
        match fs::rename(&temporary, folder.join("to_game.json")) {
            Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            result => return result,
        }
    }
}

fn save_report(report: &str) -> Result<PathBuf> {
    let folder = dirs::data_dir()
        .context("Cannot find a folder for reports")?
        .join("boubou/reports");
    fs::create_dir_all(&folder)?;
    let time = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let path = folder.join(format!("game-link-{time}.txt"));
    fs::write(&path, report)?;
    Ok(path)
}
