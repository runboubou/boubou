//! The game link: a game talks with the live conversation of a modular model through two files
//! in a mailbox folder. The game appends its messages to `to_boubou.txt`;
//! BouBou replaces `to_game.json` with every message the game has not acknowledged. The app
//! supplies the instructions and tools. See <https://runboubou.com/docs/mailbox-reference/> for the wire format.

pub(crate) mod app;
pub(crate) mod desktop;
mod finder;
#[cfg(test)]
mod host_tests;
#[cfg(test)]
pub(crate) use host_tests::DesktopKeyFixture;
mod protocol;
#[cfg(all(test, unix))]
mod tests;
mod writer;

use crate::gaps::{self, HEARD};
use anyhow::{Context, Result};
use app::{App, Button};
use base64::{Engine, engine::general_purpose::STANDARD};
use boubou_runtime::models::catalog::Selection;
#[cfg(windows)]
use boubou_runtime::platform::random_hex as token;
use finder::MailboxKind;
pub(crate) use finder::Mailboxes;
pub use protocol::DeliveryStatus;
use protocol::*;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs,
    io::Read,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime},
};
use writer::Writer;

const HEARTBEAT: Duration = Duration::from_secs(1);
/// The link closes when the game's status has been missing this long after the welcome.
const SILENT: Duration = Duration::from_secs(5);
/// Only status, a rejected status and welcome go out while the game's latest is older than
/// this, or paused.
const STALE: Duration = Duration::from_secs(2);
/// Only status, a rejected status and welcome are added while `to_game.json` is this long.
const FULL: usize = 8_192;
/// Limit an entire incoming snapshot, allowing a large greeting and pending messages
/// past the game's 16 KiB compaction threshold.
const MAX_MAILBOX_BYTES: u64 = 4 << 20;
/// Default deadline for an ask or the transcript of a held turn.
const REPLY_LIMIT: Duration = Duration::from_secs(30);
/// An ask has the default in total, unless it sets its own time.
const ASK_TIMEOUT: AskTimeout = AskTimeout {
    default_ms: REPLY_LIMIT.as_millis() as u64,
    maximum_ms: i32::MAX as u64,
};
/// End a session that cannot confirm its inputs, settings or cancellation.
const ACK_LIMIT: Duration = Duration::from_secs(10);
/// Maximum delay from manual commit to the session's receipt.
const NO_SPEECH: Duration = Duration::from_secs(5);
/// A missing review is not permission to answer.
const REVIEW_LIMIT: Duration = Duration::from_secs(5);
/// Keep only small epoch IDs, never the greetings or actions from earlier loads.
const EPOCHS_KEPT: usize = 256;
const TURNS_KEPT: usize = 20;
const LOG_KEPT: usize = 200;
/// Characters of the game's log in a report.
const LOG_TAIL: usize = 4_000;

const GETTING_READY: &str =
    "Wait for BouBou to finish getting ready. The first start can take a few minutes.";
const STATE_MARK: &str = "[context, not said by the user]";
const EVENT_MARK: &str = "[event, not said by the user]";
const UNCONFIRMED: &str = "send this only while the latest welcome confirms it";
const SPEAK: &str = "boubou.link.speak";
#[cfg(any(windows, all(target_os = "macos", target_arch = "aarch64"), test))]
const HOLD: &str = "boubou.link.hold";
/// Puts a held turn's transcript into the history. Until then no reply can read it.
const ACCEPT: &str = "boubou.link.accept";
/// Drops the held turn that was not accepted.
const DISCARD: &str = "boubou.link.discard";
const NEEDS_LLM: &str = "without an llm, only the app's own reply can answer";
const NO_MEMORY: &str = "Not enough memory is available. Free some memory and try again.";

/// The protocol's state on BouBou's side. Time is passed in, so tests replay it exactly.
pub(crate) struct Link {
    b: String,
    waiting: (Code, &'static str),
    origin: MailboxKind,
    /// The first read of a mailbox applies the start rule.
    started: bool,
    /// The startup epoch whose app messages belong to the previous boot.
    inherited: Option<String>,
    /// Used epochs of this mailbox cannot reopen from delayed snapshots.
    retired: VecDeque<String>,
    /// A missed welcome may be retried until a different greeting wins.
    unanswered: Option<String>,
    /// The program of the game ended, so its status will not come back.
    ended: bool,
    /// The last unreadable line noted while no epoch is open, so it is noted once.
    unreadable: String,
    epoch: Option<Epoch>,
    out: Out,
}

/// What the link asks of the session, the speaker and the captions, and what it keeps for reports.
#[derive(Default)]
struct Out {
    /// Realtime events for the epoch's session, in order.
    runner: Vec<Value>,
    /// The samples that came with the event being handled. The next event replaces them, so
    /// those of a stale reply never play.
    pcm: Option<Vec<i16>>,
    /// Playback must stop.
    silence: bool,
    /// See `Host::asked`.
    asked: bool,
    shown: Vec<Shown>,
    log: VecDeque<String>,
    turns: VecDeque<Record>,
    report: Option<Report>,
}

/// A presentation event for a host that displays the conversation.
pub enum Shown {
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
    choice: Option<Selection>,
    hello: Hello,
    catalogue: HashMap<String, usize>,
    welcome: Box<Welcome>,
    runner_session: Option<String>,
    talking: bool,
    /// An app that was told to wait must see a new welcome after the initial session update.
    promoting: bool,
    guarded_promotion: bool,
    provisional_welcome: Option<Message>,
    promotion_ticket: Option<writer::Ticket>,
    key_matcher: desktop::key::Matcher,
    /// None means no hard fence; Some(None) awaits a new host status.
    key_fence: Option<Option<u64>>,
    key_welcome: Option<u64>,
    staged_key_sample: Option<desktop::key::Sample>,
    /// The `s` of the key message behind the press that is held.
    mic_key: Option<u64>,
    mic: Option<Mic>,
    /// What the last status said of it.
    told_mic: Option<Mic>,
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
    /// The successful welcome sequence still awaiting its first usable status reply.
    awaiting_state: Option<u64>,
    r#gen: u64,
    /// Keep a cancelled request here until the runner acknowledges it.
    response: Option<Response>,
    /// A runner loss can end another turn before a paused game receives the first line.
    deliveries: VecDeque<PendingLine>,
    requests: u64,
    receipts: Vec<Receipt>,
    next: VecDeque<Next>,
    /// An app request waiting for speech, replies and tool results, with its deadline.
    ask: Option<(Ask, Instant)>,
    /// The `s` of the newest `ask` that BouBou took on.
    asked: u64,
    /// What each prompt and its reply can use together, if the runner told.
    context_tokens: Option<u64>,
    /// Game Link forwards one action and waits for its result receipt.
    action: Option<Action>,
    /// Every call the app got, so that a repeated result is no error.
    acted: HashSet<String>,
    /// The next fallback lines to use: no answer, refused.
    lines: [usize; 2],
    speeches: u64,
    speaking: Option<Speech>,
    /// Recognized words for subtitles, including follow-ups to an action.
    understood: Option<(String, String)>,
}

struct Action {
    id: String,
    reply: ReplyTo,
    speeches: u64,
}

/// Playback can finish before a pause or backpressure lets the subtitle out.
struct PendingLine {
    turn: String,
    r#gen: u64,
    say: u64,
    status: Option<DeliveryStatus>,
}

/// One physical press, from key-down until its own transcript and release arrive.
struct Speech {
    turn: String,
    hold: String,
    item: Option<String>,
    /// A native hold writes its context only when its words are accepted.
    state: Option<Flat>,
    r#gen: u64,
    tools: Vec<Offer>,
    released: Option<Instant>,
    /// Sequence and deadline of this hold's published transcript.
    review: Option<(u64, Instant)>,
}

struct GameStatus {
    r#gen: u64,
    at: Instant,
    ack: u64,
    paused: bool,
    state: Flat,
    #[cfg(any(windows, all(target_os = "macos", target_arch = "aarch64"), test))]
    offered: Vec<Offer>,
    talk_key: Option<Button>,
}

/// Items echo their ID. Session updates are acknowledged in order without a client ID.
struct Receipt {
    id: String,
    kind: Write,
    deadline: Instant,
}

#[derive(PartialEq)]
enum Write {
    Session,
    Item,
    ToolResult,
    Result {
        message: u64,
        status: Ending,
        reply: Option<String>,
    },
    AcceptedSpeech,
    Delete,
    DiscardedCall,
}

struct Response {
    /// Every create carries this as event_id for errors and in metadata for success.
    request: String,
    id: Option<String>,
    target: Target,
    text: String,
    /// Until the first sample, queued playback belongs to an earlier reply.
    audio_started: bool,
    audio: Audio,
    /// Call id, name and arguments, as the model gave them.
    calls: Vec<(String, String, String)>,
    deadline: Instant,
}

#[derive(Clone, Copy, PartialEq)]
enum Audio {
    None,
    Streaming,
    Finished,
    Invalid,
}

enum Target {
    Reply(ReplyTo),
    Ask(String),
    /// Only play the audio. The game already has the final subtitle.
    Reading,
    /// A spoken reply may already have completed a call before cancellation arrived.
    Cancelled {
        settle_calls: bool,
    },
}

impl Target {
    fn purpose(&self) -> &'static str {
        match self {
            Self::Reply(reply) if reply.after_action => "action follow-up",
            Self::Reply(reply) if reply.event => "event reply",
            Self::Reply(_) => "player reply",
            Self::Reading => "reading",
            Self::Ask(_) => "app query",
            Self::Cancelled { .. } => "cancelled request",
        }
    }
}

enum Next {
    /// With its `s`.
    Event(u64, Event),
    /// A reply to a turn, or a follow-up to a result, offering these tools.
    Reply(ReplyTo),
    Reading {
        /// Fallbacks already have a subtitle. App lines wait for the input or result receipt.
        subtitle_for: Option<String>,
        /// The app message and the context item that must fit before it plays.
        source: Option<LineSource>,
        r#gen: u64,
        text: String,
    },
}

enum LineSource {
    Context(u64, Flat),
    Item(u64, String),
}

impl Next {
    fn reading(subtitle_for: Option<String>, r#gen: u64, text: String) -> Self {
        Self::Reading {
            subtitle_for,
            source: None,
            r#gen,
            text,
        }
    }

    fn has_item(&self, id: &str) -> bool {
        match self {
            Self::Reply(reply) => reply.items.iter().any(|item| item == id),
            Self::Reading {
                source: Some(LineSource::Item(_, item)),
                ..
            } => item == id,
            _ => false,
        }
    }
}

/// What a `rejected` is about.
enum Origin {
    Message(u64),
    /// Repeats every second, so only the newest one counts.
    Status(u64),
    Speech(String),
}

struct ReplyTo {
    turn: String,
    /// The `s` of the app's `turn` or `event`. Held speech has none.
    message: Option<u64>,
    r#gen: u64,
    /// State and words waiting for the preceding action's result.
    pending_input: Option<(Flat, String)>,
    /// These items form one input. A refused turn must leave none of them behind.
    items: Vec<String>,
    tools: Vec<Offer>,
    choice: Option<ToolChoice>,
    /// The token limit that the app's message set, also for a correction and a follow-up.
    max_output_tokens: Option<u64>,
    correction: bool,
    /// Whether this answers an event the app reported rather than the player.
    event: bool,
    /// Whether this follows the result of an action, which already answered the turn.
    after_action: bool,
    /// A tool may arrive with a spoken line. A silent result cannot undo that line.
    spoke: bool,
}

impl ReplyTo {
    fn origin(&self) -> Origin {
        self.message
            .map_or_else(|| Origin::Speech(self.turn.clone()), Origin::Message)
    }
}

fn linked_note(hello: &Hello) -> String {
    format!(
        "Linked with {} {} · {}",
        hello.game, hello.game_version, hello.name
    )
}

fn session_settings(hello: &Hello) -> Value {
    let mut session = json!({
        "type": "realtime",
        "instructions": hello.instructions,
        "tools": [],
    });
    if hello.decision_turns.is_some() {
        session["decision_turns"] = json!(true);
    }
    if hello.exact_instructions.is_some() {
        session["exact_instructions"] = json!(true);
    }
    if hello.app_reply_length.is_some() {
        session["app_reply_length"] = json!(true);
    }
    if hello.rejections.is_some() {
        // Learn the default for a turn that does not fit unless the app
        // supplies its own budget below.
        session["context_budget"] = json!({});
    }
    for (name, value) in &hello.settings {
        if name != "language" {
            session[name] = value.clone();
        }
    }
    session
}

impl Link {
    fn new(b: String) -> Self {
        Self {
            b,
            waiting: (Code::NotReady, GETTING_READY),
            origin: MailboxKind::Fixed,
            started: false,
            inherited: None,
            retired: VecDeque::new(),
            unanswered: None,
            ended: false,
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

    // The game cannot answer a welcome, or the runner acknowledge the
    // initial update, while the previous session is still being replaced.
    fn session_ready(&mut self, now: Instant) {
        if let Some(epoch) = &mut self.epoch
            && epoch.talking
        {
            epoch.heard = now;
            if let Some(first) = epoch.receipts.first_mut()
                && first.kind == Write::Session
            {
                first.deadline = now + ACK_LIMIT;
            }
        }
    }

    /// Handles the complete lines of `to_boubou.txt` not handled yet, in file order, and
    /// returns the `s` of each message it acted on.
    pub fn read(&mut self, contents: &str, now: Instant) -> Vec<u64> {
        let lines = lines(contents);
        if !self.started {
            let hello = greetings(&lines).next();
            // Until it reads a welcome, the app only sends hello at s:1.
            let mut handled = 1;
            for (e, s) in lines.iter().filter_map(|line| envelope(line)) {
                if hello.as_ref().is_some_and(|h| h.e == e) {
                    handled = handled.max(s);
                } else if (s > 1 || hello.is_some()) && protocol::token(&e) {
                    self.retire(e);
                }
            }
            let Some(hello) = hello else {
                // A compacted mailbox can contain earlier work without its greeting.
                if let Some(&line) = lines.iter().rev().find(|line| {
                    Message::parse(line).is_err() && envelope(line).is_none_or(|(_, s)| s <= 1)
                }) && self.unreadable != line
                {
                    self.unreadable = line.to_owned();
                    self.out.note(
                        "Could not read the game's line. Expected a valid hello at s 1.".into(),
                    );
                }
                return Vec::new();
            };
            if handled == 1 && !contents.ends_with('\n') {
                return Vec::new();
            }
            self.started = true;
            self.inherited =
                (handled > 1 || self.retired.contains(&hello.e)).then(|| hello.e.clone());
            self.open(hello, now, handled);
            return vec![1];
        }
        let mut acted = Vec::new();
        for (index, &line) in lines.iter().enumerate() {
            let epoch = self.epoch.as_ref();
            let longest = epoch
                .and_then(|epoch| epoch.welcome.long_reply)
                .map_or(REPLY_CHARACTERS, |long| long.maximum_characters);
            let message = match Message::parse_in_epoch(line, longest) {
                Ok(message) => message,
                Err(fault) => {
                    let from = envelope(line);
                    let inherited = from
                        .as_ref()
                        .is_some_and(|(e, _)| self.inherited.as_ref() == Some(e));
                    if let (Some(epoch), Some((e, s))) = (&mut self.epoch, from)
                        && e == epoch.e
                        && s > epoch.handled
                    {
                        epoch.handled = s;
                        if !inherited {
                            self.out.note(format!("Dropped the game's s {s}: {fault}"));
                            let status = serde_json::from_str::<Value>(line)
                                .is_ok_and(|message| message["t"] == "status");
                            let origin = if status {
                                Origin::Status
                            } else {
                                Origin::Message
                            };
                            epoch.reject(origin(s), fault);
                        }
                    } else if !inherited && self.epoch.is_none() && self.unreadable != *line {
                        // Such as a hello that cannot open an epoch.
                        self.unreadable = line.to_string();
                        self.out
                            .note(format!("Could not read the game's line: {fault}"));
                    }
                    continue;
                }
            };
            if matches!(message.body, Body::Hello(_)) {
                // Only the last live greeting can replace the current session.
                if epoch.is_some_and(|current| current.e == message.e) || self.retired(&message.e) {
                    continue;
                }
                if let Some(last) = greetings(&lines[index + 1..]).find(|h| !self.retired(&h.e)) {
                    if last.e != message.e {
                        self.retire(message.e);
                    }
                    continue;
                }
                // With incomplete history, require the same handshake as at
                // startup. A game sends only its greeting until it gets a welcome.
                if self.inherited.is_some() || self.retired.len() == EPOCHS_KEPT {
                    if lines
                        .iter()
                        .filter_map(|line| envelope(line))
                        .any(|(e, s)| e == message.e && s > 1)
                    {
                        self.retire(message.e);
                        continue;
                    }
                    if !contents.ends_with('\n') {
                        continue;
                    }
                }
                acted.push(message.s);
                self.open(message, now, 1);
                continue;
            }
            let Some(epoch) = &mut self.epoch else {
                continue;
            };
            if message.e != epoch.e || message.s <= epoch.handled {
                continue;
            }
            epoch.handled = message.s;
            if self.inherited.as_ref() == Some(&epoch.e) {
                continue;
            }
            acted.push(message.s);
            self.handle(message, now);
        }
        acted
    }

    fn open(&mut self, message: Message, now: Instant, handled: u64) {
        self.close("a new epoch started");
        if let Some(old) = self.unanswered.take()
            && old != message.e
        {
            self.retire(old);
        }
        self.ended = false;
        // A report covers only the turns of one load.
        self.out.turns.clear();
        self.out.report = None;
        let inherited = self.inherited.as_ref() == Some(&message.e);
        let Body::Hello(hello) = message.body else {
            unreachable!("only a hello opens an epoch")
        };
        let choice = if message.v > VERSION {
            Err(Refusal::new(
                Code::UpdateBoubou,
                "Update BouBou to read this app's messages.",
            ))
        } else if message.v < VERSION {
            Err(Refusal::new(
                Code::UpdateMod,
                "Update the game's mod to use mailbox version 2.",
            ))
        } else if let MailboxKind::Mod { id, .. } | MailboxKind::Shared(id) = &self.origin
            && id != &hello.game
        {
            Err(Refusal::new(
                Code::UpdateMod,
                format!("Set game to {id} for this folder."),
            ))
        } else {
            desktop::choose(&hello)
        };
        let refusal = match &choice {
            Err(error) => error.clone(),
            Ok(_) if inherited => {
                Refusal::new(Code::NotReady, "BouBou restarted. Start a new epoch.")
            }
            Ok(_) => Refusal::new(self.waiting.0, self.waiting.1),
        };
        if !inherited {
            self.out.shown.push(Shown::Note(format!(
                "{} {}. {}",
                hello.game, hello.game_version, refusal.fix
            )));
        }
        let welcome = Welcome {
            b: self.b.clone(),
            boubou: env!("CARGO_PKG_VERSION").into(),
            error: Some(refusal),
            ..Welcome::default()
        };
        let mut epoch = Epoch {
            e: message.e,
            choice: choice.ok(),
            talking: false,
            promoting: false,
            guarded_promotion: false,
            provisional_welcome: None,
            promotion_ticket: None,
            key_matcher: desktop::key::Matcher::new(),
            key_fence: None,
            key_welcome: None,
            staged_key_sample: None,
            mic_key: None,
            mic: None,
            told_mic: None,
            catalogue: hello
                .tools
                .iter()
                .enumerate()
                .map(|(i, tool)| (tool.name.clone(), i))
                .collect(),
            hello: *hello,
            welcome: Box::new(welcome),
            runner_session: None,
            handled,
            next_s: 1,
            sent: Vec::new(),
            waiting: VecDeque::new(),
            heard: now,
            game: None,
            awaiting_state: None,
            r#gen: 0,
            response: None,
            deliveries: VecDeque::new(),
            requests: 0,
            receipts: Vec::new(),
            next: VecDeque::new(),
            ask: None,
            asked: 0,
            context_tokens: None,
            action: None,
            acted: HashSet::new(),
            lines: [0; 2],
            speeches: 0,
            speaking: None,
            understood: None,
        };
        epoch.queue(Body::Welcome(epoch.welcome.clone()));
        self.epoch = Some(epoch);
    }

    fn retired(&self, e: &String) -> bool {
        self.inherited.as_ref() == Some(e) || self.retired.contains(e)
    }

    fn retire(&mut self, e: String) {
        if !self.retired.contains(&e) {
            if self.retired.len() == EPOCHS_KEPT {
                self.retired.pop_front();
            }
            self.retired.push_back(e);
        }
    }

    /// Ends the epoch: its session closes, playback stops and `to_game.json` empties.
    fn close(&mut self, why: &str) {
        if let Some(epoch) = self.epoch.take() {
            self.out.runner.clear();
            self.out.silence = true;
            self.out.note(format!("Epoch {} closed: {why}", epoch.e));
            if self.inherited.as_ref() != Some(&epoch.e) {
                self.out.shown.push(Shown::Note(format!("Unlinked: {why}")));
                if epoch.handled > 1 {
                    self.retire(epoch.e);
                } else {
                    self.unanswered = Some(epoch.e);
                }
            }
        }
    }

    fn handle(&mut self, message: Message, now: Instant) {
        let (Some(epoch), out) = (&mut self.epoch, &mut self.out) else {
            return;
        };
        if !matches!(&message.body, Body::Key(_)) {
            epoch.expire_ask(out, now);
        }
        if matches!(&message.body, Body::Event(event) if event.r#gen < epoch.r#gen) {
            return;
        }
        if let Some(fault) = epoch.refuses(&message.body) {
            out.note(format!(
                "Ignored the game's s {}: {}",
                message.s,
                serde_json::to_value(&message.body).expect("bodies serialize")["t"]
            ));
            let origin = match &message.body {
                Body::Status(_) => Origin::Status(message.s),
                _ => Origin::Message(message.s),
            };
            return epoch.reject(origin, fault);
        }
        match message.body {
            Body::Status(status) => {
                let r#gen = status.r#gen.unwrap_or_default();
                let ack = if status.ack < epoch.next_s {
                    status.ack
                } else {
                    0
                };
                epoch.sent.retain(|message| message.s > ack);
                let paused = status.paused == Some(true);
                // Remember the named key across setup. Key events remain fenced until
                // the app acknowledges the welcome granting held speech.
                let talk_key = status
                    .talk_key
                    .filter(|_| epoch.hello.named_key == Some(true));
                // Typed turns advance independently. Compare status with status.
                // A late snapshot may revoke a hold but cannot renew one.
                if let Some(game) = &mut epoch.game
                    && r#gen < game.r#gen
                {
                    game.paused |= paused;
                    if paused
                        || game.talk_key != talk_key
                        || epoch.key_welcome.is_some_and(|s| ack < s)
                    {
                        game.talk_key = None;
                        epoch.reset_key();
                    }
                    return;
                }
                epoch.see(r#gen, false, out, now);
                epoch.heard = now;
                if !paused && epoch.key_fence.flatten().is_some_and(|s| ack >= s) {
                    if let Some(sample) = desktop::key::Sample::now()
                        && epoch.key_matcher.arm(sample)
                    {
                        epoch.key_fence = None;
                    } else {
                        epoch.hard_fence_key();
                    }
                }
                if epoch.guarded_promotion
                    && (paused
                        || epoch.key_welcome.is_some_and(|s| ack < s)
                        // A press of one key never counts for another.
                        || (epoch.game.as_ref()).is_some_and(|g| g.talk_key != talk_key))
                {
                    epoch.reset_key();
                }
                let game = GameStatus {
                    r#gen,
                    at: now,
                    ack,
                    paused,
                    state: status.state.unwrap_or_default(),
                    #[cfg(any(windows, all(target_os = "macos", target_arch = "aarch64"), test))]
                    offered: epoch.offered(&status.offered.unwrap_or_default()),
                    talk_key,
                };
                if let Some(review) = status.review
                    && !game.paused
                {
                    epoch.review(message.s, review, r#gen, &game, out, now);
                }
                epoch.game = Some(game);
            }
            Body::Key(key) => {
                if epoch.key_eligible(now) {
                    if let Some(sample) = desktop::key::Sample::now() {
                        epoch.key_matcher.report(message.s, key.up, key.at, sample);
                        if !epoch.key_matcher.armed() {
                            epoch.hard_fence_key();
                        }
                    } else {
                        epoch.hard_fence_key();
                    }
                }
            }
            Body::Cancel(cancel) => epoch.see(cancel.r#gen, true, out, now),
            Body::Turn(turn) => epoch.turn(message.s, turn, out, now),
            Body::Event(event) => {
                epoch.see(event.r#gen, false, out, now);
                let facts = epoch.context(&event.facts);
                let input = format!("[{}] {facts}", event.kind);
                out.shown.push(Shown::Input(input.clone()));
                out.record(&event.id, input, now);
                epoch.next.push_back(Next::Event(message.s, event));
            }
            Body::Result(outcome) => epoch.result(message.s, outcome, out, now),
            Body::Ask(ask) => epoch.ask(message.s, ask, now),
            Body::Report(report) => self.out.report = Some(report),
            _ => {} // Refused above.
        }
    }

    /// Starts what may start now, and closes the link once the game has gone silent.
    pub fn tick(&mut self, now: Instant) {
        let (Some(epoch), out) = (&mut self.epoch, &mut self.out) else {
            return;
        };
        let patience = if self.ended { STALE } else { SILENT };
        if now.duration_since(epoch.heard) > patience {
            return self.close("the game stopped sending its status");
        }
        if epoch.talking {
            if epoch.missing_ack(now) {
                return self.close("the session did not acknowledge a request");
            }
            epoch.expire(out, now);
            epoch.start_next(out, now);
        }
    }
}

#[cfg(any(windows, all(target_os = "macos", target_arch = "aarch64"), test))]
impl Link {
    /// Push to talk began: the reply stops, and the answer to the speech gets the game's latest
    /// state and offered tools, as a typed turn does.
    pub fn speech(&mut self, now: Instant) {
        if let (Some(epoch), out) = (&mut self.epoch, &mut self.out)
            && epoch.talking
            && !epoch.configuring()
        {
            epoch.speech(out, now);
        }
    }

    /// The held audio has been sent. Its transcript may already be here.
    pub fn spoken(&mut self, now: Instant) {
        if let (Some(epoch), out) = (&mut self.epoch, &mut self.out)
            && let Some(speech) = &mut epoch.speaking
            && speech.released.is_none()
        {
            speech.released = Some(now);
            let words = epoch.understood.as_ref().map(|(_, text)| text.clone());
            out.record(&speech.turn, words.unwrap_or_default(), now);
        }
    }

    /// The hold ended and none of its audio was sent, so no transcript will come.
    fn unspoken(&mut self) {
        if let Some(epoch) = &mut self.epoch
            && let Some(speech) = epoch.speaking.take_if(|speech| speech.released.is_none())
        {
            self.out.discard();
            self.out
                .note(format!("Nothing was sent in {}", speech.turn));
        }
    }
}

impl Link {
    /// Adds BouBou's status, which replaces the last one.
    pub fn heartbeat(&mut self, playing: bool, listening: bool) {
        let Some(epoch) = &mut self.epoch else {
            return;
        };
        let mode = if epoch.ask_active() {
            Mode::Idle
        } else if listening {
            Mode::Listening
        } else if playing {
            Mode::Speaking
        } else if epoch
            .response
            .as_ref()
            .is_some_and(|r| matches!(r.target, Target::Reply(_) | Target::Reading))
            || epoch
                .speaking
                .as_ref()
                .is_some_and(|s| s.released.is_some())
        {
            Mode::Thinking
        } else {
            Mode::Idle
        };
        epoch.told_mic = epoch.mic;
        epoch.queue(Body::Status(Status {
            ack: epoch.handled,
            b: Some(self.b.clone()),
            mode: Some(mode),
            mic: epoch.mic,
            r#gen: None,
            paused: None,
            state: None,
            offered: None,
            review: None,
            talk_key: None,
        }));
    }

    /// Handles one event from the runner, and returns the speech to play.
    pub fn runner_event(&mut self, event: &Value, now: Instant) -> Option<Vec<i16>> {
        let (Some(epoch), out) = (&mut self.epoch, &mut self.out) else {
            return None;
        };
        if self.inherited.as_ref() == Some(&epoch.e) {
            return None;
        }
        // A missing or rejected write leaves the conversation or tool selection uncertain.
        // Never answer from a partial turn or retry an action in a new session.
        if epoch.missing_ack(now) {
            self.close("the session did not acknowledge a request");
            return None;
        }
        if event["type"] == "session.updated" {
            let session = &event["session"];
            if let Some(id) = &epoch.runner_session
                && session["id"] != *id
            {
                return None;
            }
            if session["id"].as_str().is_none_or(str::is_empty)
                || epoch.hello.app_reply.is_some()
                    && epoch.welcome.stt.is_some()
                    && session["audio"]["input"].get("turn_detection") != Some(&Value::Null)
            {
                self.close("the session did not confirm manual replies for held speech");
                return None;
            }
            epoch.updated(event);
            return None;
        } else if event["type"] == "response.created"
            && epoch.hello.app_reply.is_some()
            && !event["response"]["metadata"]["boubou_request"].is_string()
        {
            self.close("the session answered before the game requested a reply");
            return None;
        }
        if event["type"] == "error"
            && let Some(id) = event["error"]["event_id"].as_str()
        {
            if epoch.speaking.as_ref().is_some_and(|s| s.hold == id) {
                self.close("the session rejected the held input");
                return None;
            }
            let Some(index) = epoch.receipts.iter().position(|receipt| receipt.id == id) else {
                return epoch.runner_event(event, out, now);
            };
            let kind = epoch.receipts.remove(index).kind;
            if kind == Write::Session && epoch.refuse_setting(&event["error"], out) {
                // The next tick ends the session. The app can start a new epoch.
            } else if matches!(kind, Write::Item | Write::AcceptedSpeech)
                && matches!(
                    event["error"]["code"].as_str(),
                    Some("input_too_long" | "insufficient_capacity" | "inference_failed")
                )
            {
                epoch.reject_input(id, &event["error"], out, now);
            } else if let Write::Result { message, .. } = kind
                && event["error"]["code"] == "input_too_long"
                && epoch.welcome.rejections.is_some()
            {
                epoch.reject(
                    Origin::Message(message),
                    Fault::at("reason", "send a shorter result for this call"),
                );
            } else if kind == Write::Delete && event["error"]["code"] == "item_not_found" {
                // A sibling was also refused or the approval was still pending.
            } else if kind != Write::DiscardedCall
                || event["error"]["type"] != "invalid_conversation_item"
                    && event["error"]["code"] != "invalid_conversation_item"
            {
                self.close("the session rejected an item or session update");
            }
            return None;
        }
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
    /// last turns, the link's log and the end of the game's log, read from the mailbox folder
    /// and, for an app in the shared folder, from nowhere outside its own,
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
        if let Some(epoch) = &self.epoch {
            let hello = &epoch.hello;
            text += &format!(
                "Game: {} {} · mod {} · save {} · {}\n",
                hello.game, hello.game_version, hello.mod_version, hello.save, hello.name
            );
            for (stage, model, backend) in epoch.welcome.stages() {
                if let (Some(model), Some(backend)) = (model, backend) {
                    text += &format!("{stage}: {model} · {backend}\n");
                }
            }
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
        // The mailbox itself can contain private requests and answers.
        let files = ["to_boubou.txt", "to_game.json", "to_game.json.tmp"];
        if let Ok(path) = mailbox.join(&report.log).canonicalize()
            && let Some(name) = path.file_name().and_then(|name| name.to_str())
            && !files.iter().any(|file| name.eq_ignore_ascii_case(file))
            && (matches!(self.origin, MailboxKind::Fixed)
                || matches!(&self.origin, MailboxKind::Mod { log: Some(log), .. } if *log == path)
                || mailbox
                    .canonicalize()
                    .is_ok_and(|own| path.starts_with(own)))
            && let Ok(log) = tail(&path)
        {
            text += &format!("\nGame log {}, end:\n{log}\n", report.log);
        }
        anonymous(&text)
    }
}

impl Out {
    fn send(&mut self, send: impl FnMut(Value) -> Result<()>) -> Result<()> {
        self.runner.drain(..).try_for_each(send)
    }

    fn discard(&mut self) {
        self.runner.push(json!({"type": DISCARD}));
    }

    /// Report the heard portion of a reply after cancelling it.
    /// What already waits behind that can belong to the next turn.
    fn heard(&mut self, events: Vec<Value>) {
        let cancel = (self.runner.iter()).rposition(|event| event["type"] == "response.cancel");
        let at = cancel.map_or(0, |at| at + 1);
        self.runner.splice(at..at, events);
    }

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

    /// The player's reply is lost. The app decides what they get instead. The error message
    /// can quote the app, so it stays private.
    fn reply_failed(&mut self) {
        self.shown.push(Shown::ReplyDone);
        self.shown.push(Shown::Note(
            "BouBou could not finish a reply for the game.".into(),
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
}

fn user_message(text: &str) -> Value {
    json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": text}]})
}

/// The samples of an audio delta from a host that relays the wire format.
fn wire_pcm(event: &Value) -> Option<Vec<i16>> {
    let bytes = STANDARD.decode(event["delta"].as_str()?).ok()?;
    let (samples, tail) = bytes.as_chunks::<2>();
    tail.is_empty()
        .then(|| samples.iter().copied().map(i16::from_le_bytes).collect())
}

fn function_output(call: &str, output: &str) -> Value {
    json!({"type": "function_call_output", "call_id": call, "output": output})
}

impl Welcome {
    fn select(&mut self, hello: &Hello, selection: &Selection) {
        let fields = selection.fields();
        let field = |key: &str| fields[key].as_str().map(str::to_owned);
        self.text = Some(true);
        (self.stt, self.stt_backend) = (field("stt"), field("stt_backend"));
        (self.llm, self.llm_backend) = (field("llm"), field("llm_backend"));
        (self.tts, self.tts_backend) = (field("tts"), field("tts_backend"));
        self.voice_id = (hello.voice_id.and(selection.tts)).map(|tts| tts.voice.into());
    }
}

impl Epoch {
    /// Opens the conversation of an app that was told to wait. A new welcome on this epoch
    /// follows once the runner confirms the session and the app is neither paused nor silent.
    fn begin(&mut self, session: Value, out: &mut Out, now: Instant) {
        self.talking = true;
        self.promoting = true;
        self.welcome.error = None;
        self.write(Write::Session, session, out, now);
    }

    /// Whether held speech can reach something that answers it.
    fn hears(&self) -> bool {
        self.welcome.stt.is_some() && (self.generates() || self.hello.app_reply.is_some())
    }

    fn generates(&self) -> bool {
        self.welcome.llm.is_some()
    }

    fn speaks(&self) -> bool {
        self.welcome.tts.is_some()
    }

    /// Refuses the epoch if the runner's error is about its context budget or token limit, and
    /// says which values the runner takes.
    fn refuse_setting(&mut self, error: &Value, out: &mut Out) -> bool {
        if self.configuring() && error["code"] == "insufficient_capacity" {
            self.refuse(Refusal::new(Code::InsufficientCapacity, NO_MEMORY));
            return true;
        }
        if self.configuring() && error["code"] == "input_too_long" {
            self.refuse(Refusal::new(Code::TooLong, "Shorten the game's instructions or leave more room for them in the context budget."));
            return true;
        }
        let (field, name) = match error["param"].as_str() {
            Some("session.context_budget.total_tokens")
                if self.hello.settings.contains_key("context_budget") =>
            {
                ("context_budget.total_tokens", "context budget")
            }
            Some("session.max_output_tokens")
                if self.hello.settings.contains_key("max_output_tokens") =>
            {
                ("max_output_tokens", "max_output_tokens")
            }
            _ => return false,
        };
        let (Some(minimum), Some(maximum)) = (error["minimum"].as_u64(), error["maximum"].as_u64())
        else {
            return false;
        };
        let fix = format!("The game's mod must ask for a {name} of {minimum} to {maximum} tokens.");
        out.note(format!("Epoch {} refused: {fix}", self.e));
        out.shown.push(Shown::Note(format!(
            "Cannot link with {} {}. {fix}",
            self.hello.game, self.hello.game_version
        )));
        self.refuse(Refusal {
            field: Some(field.into()),
            minimum: Some(minimum),
            maximum: Some(maximum),
            ..Refusal::new(Code::UnsupportedSetting, fix)
        });
        true
    }

    /// Ends the session, and tells the app so in a new welcome on its epoch.
    fn refuse(&mut self, refusal: Refusal) {
        if refusal.code != Code::NotReady {
            self.choice = None;
        }
        self.talking = false;
        self.promoting = false;
        self.receipts.clear();
        *self.welcome = Welcome {
            b: self.welcome.b.clone(),
            boubou: self.welcome.boubou.clone(),
            error: Some(refusal),
            ..Welcome::default()
        };
        self.queue(Body::Welcome(self.welcome.clone()));
    }

    /// The runner is gone. Fails the request that it was working on or that waited for it.
    fn fail_ask(&mut self, out: &mut Out, now: Instant) {
        self.deliver(Some(DeliveryStatus::Failed));
        self.expire_ask(out, now);
        let running = self
            .response
            .take_if(|response| matches!(response.target, Target::Ask(_)));
        let id = match running.map(|response| response.target) {
            Some(Target::Ask(id)) => Some(id),
            _ => self.ask.take().map(|(ask, _)| ask.id),
        };
        if let Some(id) = id {
            self.queue(Body::Answer(Answer::failed(id, Failure::Error)));
        }
    }

    fn welcome_pending(&self) -> bool {
        self.waiting
            .iter()
            .any(|body| matches!(body, Body::Welcome(_)))
    }

    fn configuring(&self) -> bool {
        self.promoting
    }

    /// A desktop welcome offers held speech only together with the key reports it needs.
    fn confirm_talk_key(&mut self, voice: bool) {
        self.welcome.talk_key = voice.then_some(true);
        self.welcome.mic_state = self.hello.mic_state.filter(|_| voice);
        self.welcome.named_key = self.hello.named_key.filter(|_| voice);
    }

    fn updated(&mut self, event: &Value) {
        let Some(index) = self.receipts.iter().position(|r| r.kind == Write::Session) else {
            return;
        };
        self.receipts.remove(index);
        let session = &event["session"];
        self.runner_session = session["id"].as_str().map(String::from);
        if let Ok(budget) =
            serde_json::from_value::<ContextBudget>(event["context_budget_confirmed"].clone())
            && self
                .hello
                .settings
                .get("context_budget")
                .and_then(|asked| asked.get("total_tokens"))
                .is_none_or(|total| *total == budget.total_tokens)
        {
            self.context_tokens = Some(budget.total_tokens);
            self.welcome.context_budget = self
                .hello
                .settings
                .contains_key("context_budget")
                .then_some(budget);
        }
        if event["max_output_tokens_confirmed"] == true {
            self.welcome.max_output_tokens = self
                .hello
                .settings
                .get("max_output_tokens")
                .and_then(Value::as_u64);
        }
        {
            let asked = &self.hello.settings;
            let welcome = &mut self.welcome;
            welcome.language = asked.get("language").and_then(|_| {
                session["audio"]["input"]["transcription"]["language"]
                    .as_str()
                    .map(str::to_owned)
            });
            welcome.reply_language = asked
                .get("reply_language")
                .and_then(|_| session["reply_language"].as_str().map(str::to_owned));
            welcome.temperature = asked
                .get("temperature")
                .and(session["temperature"].as_f64());
            welcome.top_p = asked.get("top_p").and(session["top_p"].as_f64());
        }
        if self.hello.ask_timeout.is_some() && event["host_deadlines_confirmed"] == true {
            self.welcome.ask_timeout = Some(ASK_TIMEOUT);
        }
        if event["exact_instructions_confirmed"] == true {
            self.welcome.exact_instructions = self.hello.exact_instructions;
        }
        if event["app_reply_length_confirmed"] == true {
            self.welcome.app_reply_length = self.hello.app_reply_length;
        }
        if self.hello.long_reply.is_some() {
            self.welcome.long_reply =
                serde_json::from_value(event["long_reply_confirmed"].clone()).ok();
        }
        self.welcome.decision_turns = self
            .hello
            .decision_turns
            .filter(|_| event["decision_turns_confirmed"] == true);
        self.welcome.silent_failure = self.hello.silent_failure;
        self.welcome.rejections = self.hello.rejections;
        self.welcome.app_reply = self.hello.app_reply;
        self.welcome.review_offers = self.hello.review_offers.and(self.welcome.decision_turns);
        self.welcome.event_reply = self.hello.event_reply;
        self.welcome.tool_choice = self.hello.tool_choice;
        self.welcome.turn_tool_choice = self.hello.turn_tool_choice;
        self.queue(Body::Welcome(self.welcome.clone()));
    }

    fn request_id(&mut self) -> String {
        self.requests += 1;
        format!("boubou_{}_{}", self.e, self.requests)
    }

    fn missing_ack(&self, now: Instant) -> bool {
        self.receipts.first().is_some_and(|r| now >= r.deadline)
            || self
                .response
                .as_ref()
                .is_some_and(|r| matches!(r.target, Target::Cancelled { .. }) && now >= r.deadline)
    }

    fn write(&mut self, kind: Write, mut body: Value, out: &mut Out, now: Instant) -> String {
        let id = self.request_id();
        out.runner.push(if kind == Write::Session {
            json!({"type": "session.update", "event_id": id, "session": body})
        } else {
            body["id"] = json!(id);
            json!({"type": "conversation.item.create", "event_id": id, "item": body})
        });
        self.receipts.push(Receipt {
            id: id.clone(),
            kind,
            deadline: now + ACK_LIMIT,
        });
        id
    }

    fn output(&mut self, call: &str, output: &str, out: &mut Out, now: Instant) {
        self.write(Write::ToolResult, function_output(call, output), out, now);
    }

    /// Why the app may not send this now, apart from a turn or review, which can be stale first.
    fn refuses(&self, body: &Body) -> Option<Fault> {
        let welcome = &self.welcome;
        let unconfirmed = |field| Some(Fault::at(field, UNCONFIRMED));
        let work = matches!(
            body,
            Body::Turn(_) | Body::Event(_) | Body::Result(_) | Body::Ask(_)
        );
        if work && (!self.talking || self.configuring()) {
            return Some("send work only while the latest welcome is successful".into());
        }
        match body {
            Body::Event(event) => {
                if event.reply.is_some() && welcome.event_reply.is_none() {
                    unconfirmed("reply")
                } else if event.reply.is_none() && !self.generates() {
                    Some(Fault::at("reply", NEEDS_LLM))
                } else if event.max_output_tokens.is_some() && welcome.max_output_tokens.is_none() {
                    unconfirmed("max_output_tokens")
                } else if event.offered.is_none() {
                    None
                } else if welcome.decision_turns.is_none() {
                    unconfirmed("offered")
                } else if event.r#gen != self.r#gen {
                    let rule = "an event that offers tools has the current gen";
                    Some(Fault::at("gen", rule))
                } else {
                    let rule = "an event cannot offer tools during held speech";
                    self.speaking.as_ref().map(|_| Fault::at("offered", rule))
                }
            }
            Body::Result(outcome)
                if outcome.status == Ending::Silent && welcome.decision_turns.is_none() =>
            {
                unconfirmed("status")
            }
            Body::Ask(ask) if ask.timeout_ms.is_some() && welcome.ask_timeout.is_none() => {
                unconfirmed("timeout_ms")
            }
            Body::Ask(ask)
                if ask.max_output_tokens.is_some() && welcome.max_output_tokens.is_none() =>
            {
                unconfirmed("max_output_tokens")
            }
            Body::Key(_) if welcome.talk_key.is_none() => unconfirmed("t"),
            Body::Status(status) if status.b.is_some() => {
                Some(Fault::at("b", "only BouBou's status has b and mode"))
            }
            Body::Turn(_)
            | Body::Result(_)
            | Body::Ask(_)
            | Body::Key(_)
            | Body::Status(_)
            | Body::Cancel(_)
            | Body::Report(_) => None,
            _ => Some(Fault::at("t", "only BouBou sends this type of message")),
        }
    }

    /// Tells an app that asked for it why a message was dropped or a turn did not fit.
    fn reject(&mut self, origin: Origin, fault: Fault) {
        if self.welcome.rejections.is_none() {
            return;
        }
        let status = matches!(origin, Origin::Status(_));
        let (message, turn) = match origin {
            Origin::Message(s) | Origin::Status(s) => (Some(s), None),
            Origin::Speech(turn) => (None, Some(turn)),
        };
        self.queue(Body::Rejected(Rejected {
            message,
            turn,
            field: fault.field.map(Into::into),
            rule: fault.rule.into(),
            minimum: fault.minimum,
            maximum: fault.maximum,
            status,
        }));
    }

    /// The runner found no room for a turn. An `ask` says so itself, unless its own limit is at
    /// fault, which only a rejection can name.
    fn unfit(&mut self, target: &Target, error: &Value) {
        let limit = error["param"] == "response.max_output_tokens";
        let origin = match target {
            Target::Reply(reply) => reply.origin(),
            Target::Ask(_) if limit => Origin::Message(self.asked),
            _ => return,
        };
        if limit {
            let field = match origin {
                Origin::Speech(_) => "review.max_output_tokens",
                _ => "max_output_tokens",
            };
            self.reject(
                origin,
                Fault {
                    minimum: error["minimum"].as_u64(),
                    maximum: error["maximum"].as_u64(),
                    ..Fault::at(field, "max_output_tokens is below the context budget")
                },
            );
        } else {
            self.reject_turn(origin, error);
        }
    }

    fn reject_turn(&mut self, origin: Origin, error: &Value) {
        let fault = match error["code"].as_str() {
            Some("insufficient_capacity") => NO_MEMORY.into(),
            Some("input_too_long") => Fault {
                maximum: self.context_tokens,
                ..Fault::at(
                    "context_budget.total_tokens",
                    "a turn and the room kept for its reply fit the context budget; send less or lower max_output_tokens",
                )
            },
            _ => return,
        };
        self.reject(origin, fault);
    }

    /// Keep only the latest welcome, status, rejected status and say per turn.
    fn queue(&mut self, body: Body) {
        if self.guarded_promotion && matches!(body, Body::Welcome(_)) {
            self.key_matcher.fence();
        }
        let replaces = |old: &Body| match (old, &body) {
            (Body::Say(old), Body::Say(new)) => {
                old.turn == new.turn && (!old.done || self.welcome.decision_turns.is_none())
            }
            (Body::Status(_), Body::Status(_)) | (Body::Welcome(_), Body::Welcome(_)) => true,
            (Body::Rejected(old), Body::Rejected(new)) => old.status && new.status,
            _ => false,
        };
        let guarded_welcome = self.guarded_promotion
            && self.promoting
            && matches!(&body, Body::Welcome(welcome) if welcome.error.is_none());
        if !guarded_welcome {
            self.sent.retain(|message| !replaces(&message.body));
        }
        self.waiting.retain(|old| !replaces(old));
        if matches!(body, Body::Welcome(_)) {
            // A fast setup can replace not_ready before the first heartbeat goes out.
            self.waiting.push_front(body);
        } else {
            self.waiting.push_back(body);
        }
    }

    fn file(&mut self, now: Instant) -> String {
        let held = self
            .game
            .as_ref()
            .is_some_and(|game| game.paused || now.duration_since(game.at) > STALE);
        let mut line = ascii(&self.sent);
        let mut kept = VecDeque::new();
        while let Some(body) = self.waiting.pop_front() {
            if self.promoting
                && self.guarded_promotion
                && matches!(&body, Body::Welcome(w) if w.error.is_none())
            {
                kept.push_back(body);
                continue;
            }
            let immediate = match &body {
                Body::Status(_) | Body::Welcome(_) => true,
                // A faulty status itself makes the latest one old. The welcome goes first.
                Body::Rejected(rejected) => rejected.status && !self.promoting,
                _ => false,
            };
            if immediate || (kept.is_empty() && !held && line.len() < FULL) {
                let (v, e, s) = (VERSION, self.e.clone(), self.next_s);
                if matches!(body, Body::Status(_)) && self.key_fence == Some(None) {
                    self.key_fence = Some(Some(s));
                }
                if s == 1 {
                    // The game answers the welcome, which may wait for the session to open.
                    self.heard = now;
                }
                if let Body::Welcome(welcome) = &body {
                    if self.guarded_promotion {
                        self.key_welcome = (self.talking && welcome.error.is_none()).then_some(s);
                        self.key_matcher.fence();
                        if self.key_fence.is_none() && self.key_welcome.is_some() {
                            if let Some(sample) = desktop::key::Sample::now() {
                                self.key_matcher.arm(sample);
                            } else {
                                self.hard_fence_key();
                            }
                        }
                    }
                    self.awaiting_state = (self.talking && welcome.error.is_none()).then_some(s);
                    if welcome.error.is_none() {
                        self.promoting = false;
                    }
                }
                if let Body::Say(say) = &body
                    && say.done
                    && let Some(delivery) = self.deliveries.front_mut()
                    && delivery.turn == say.turn
                {
                    delivery.say = s;
                    self.deliver(None);
                }
                if let Body::Say(say) = &body
                    && let Some(speech) = &mut self.speaking
                    && say.turn == speech.turn
                    && self.welcome.app_reply.is_some()
                {
                    speech.review = Some((s, now + REVIEW_LIMIT));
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

    /// Reserve a sequence without exposing the provisional welcome to retransmission.
    fn stage_promotion(&mut self, now: Instant) -> Option<(String, Instant)> {
        if !self.guarded_promotion || !self.promoting || self.provisional_welcome.is_some() {
            return None;
        }
        let game = self.game.as_ref()?;
        let not_after = game.at + STALE;
        if game.paused || now >= not_after {
            return None;
        }
        let index = self
            .waiting
            .iter()
            .position(|body| matches!(body, Body::Welcome(welcome) if welcome.error.is_none()))?;
        let body = self.waiting.remove(index)?;
        let message = Message {
            v: VERSION,
            e: self.e.clone(),
            s: self.next_s,
            body,
        };
        self.next_s += 1;
        let mut view: Vec<_> = self
            .sent
            .iter()
            .filter(|message| !matches!(message.body, Body::Welcome(_)))
            .collect();
        view.push(&message);
        let line = ascii(&view) + "\n";
        self.provisional_welcome = Some(message);
        self.staged_key_sample = desktop::key::Sample::now();
        Some((line, not_after))
    }

    /// What a game may still get once BouBou stops answering it: how its turns ended, and the
    /// newest welcome, such as one that withdraws a capability. They keep their numbers.
    fn last_messages(&self) -> String {
        let view: Vec<_> = self
            .sent
            .iter()
            .filter(|message| terminal(&message.body) || matches!(message.body, Body::Welcome(_)))
            .collect();
        ascii(&view) + "\n"
    }

    /// What the game's file may say once BouBou quits: all of it, unless it proposes an action.
    fn last_view(&self) -> String {
        if self.proposes() {
            self.last_messages()
        } else {
            ascii(&self.sent) + "\n"
        }
    }

    fn proposes(&self) -> bool {
        self.sent
            .iter()
            .any(|message| matches!(message.body, Body::Act(_)))
    }

    /// Finalize only after the writer resolves the exact staged packet.
    fn resolve_promotion(&mut self, receipt: writer::Receipt) {
        if matches!(
            receipt,
            writer::Receipt::Pending | writer::Receipt::Admitted
        ) {
            return;
        }
        let Some(message) = self.provisional_welcome.take() else {
            return;
        };
        // A newer welcome takes this one's place.
        let newer = self.welcome_pending();
        let staged_key_sample = self.staged_key_sample.take();
        match receipt {
            writer::Receipt::Delivered => {
                self.sent
                    .retain(|sent| !matches!(sent.body, Body::Welcome(_)));
                let s = message.s;
                if !newer {
                    self.key_welcome = self.talking.then_some(s);
                    self.key_matcher.fence();
                    if self.key_fence.is_none() && self.key_welcome.is_some() {
                        if let Some(sample) = staged_key_sample {
                            self.key_matcher.arm(sample);
                        } else {
                            self.hard_fence_key();
                        }
                    }
                }
                if !newer && self.game.as_ref().is_none_or(|game| game.ack < s) {
                    self.sent.push(message);
                }
                self.awaiting_state = self.talking.then_some(s);
                // The game can answer it from now on, and a newer one needs no guard.
                self.promoting = false;
            }
            writer::Receipt::Retired => {
                if self.promoting && !newer {
                    self.waiting.push_front(message.body);
                }
            }
            writer::Receipt::Pending | writer::Receipt::Admitted => unreachable!(),
        }
    }

    fn reset_key(&mut self) {
        self.reset_key_with(desktop::key::Sample::now());
    }

    fn reset_key_with(&mut self, sample: Option<desktop::key::Sample>) {
        if self.key_fence.is_some() {
            self.key_matcher.fence();
            return;
        }
        let Some(sample) = sample else {
            self.hard_fence_key();
            return;
        };
        if self.key_matcher.armed() && !self.key_matcher.check(sample) {
            self.hard_fence_key();
            return;
        }
        self.key_matcher.fence();
        if !self.key_matcher.arm(sample) {
            self.hard_fence_key();
        }
    }

    fn hard_fence_key(&mut self) {
        self.key_matcher.fence();
        self.key_fence = Some(None);
    }

    fn check_key_clock(&mut self, sample: Option<desktop::key::Sample>) {
        if self.key_fence.is_none()
            && self.key_matcher.armed()
            && !sample.is_some_and(|sample| self.key_matcher.check(sample))
        {
            self.hard_fence_key();
        }
    }

    fn key_eligible(&self, now: Instant) -> bool {
        self.key_fence.is_none()
            && self.key_matcher.armed()
            && self.guarded_promotion
            && self.talking
            && self.welcome.error.is_none()
            && self.welcome.text == Some(true)
            && self.welcome.voice == Some(true)
            && self.welcome.talk_key == Some(true)
            && !self.configuring()
            && self.provisional_welcome.is_none()
            && !self.welcome_pending()
            && self.key_welcome.is_some_and(|s| {
                self.game.as_ref().is_some_and(|game| {
                    !game.paused
                        && game.talk_key.is_some()
                        && game.ack >= s
                        && now.saturating_duration_since(game.at) <= STALE
                })
            })
    }

    fn take_ready_status(&mut self, now: Instant) -> bool {
        if let Some(s) = self.awaiting_state
            && !(self.guarded_promotion && self.promoting)
            && let Some(game) = &self.game
            && game.ack >= s
            && !game.paused
            && now.duration_since(game.at) <= STALE
            && !self.welcome_pending()
        {
            self.awaiting_state = None;
            return true;
        }
        false
    }

    /// Keeps the highest generation seen; a higher one cancels the active response and stops
    /// playback. `stopped` is as in `gaps::cancel`.
    fn see(&mut self, r#gen: u64, stopped: bool, out: &mut Out, now: Instant) {
        if r#gen > self.r#gen {
            if self.guarded_promotion {
                self.reset_key();
            }
            self.r#gen = r#gen;
            out.silence = true;
            // A completed or already cancelled request can still have queued audio.
            if stopped
                && self
                    .response
                    .as_ref()
                    .is_none_or(|r| matches!(r.target, Target::Cancelled { .. }))
            {
                out.runner.push(gaps::cancel(true));
            }
            self.cancel(stopped, out, now);
        }
    }

    fn ask_active(&self) -> bool {
        self.response
            .as_ref()
            .is_some_and(|r| matches!(r.target, Target::Ask(_)))
    }

    fn ask(&mut self, s: u64, ask: Ask, now: Instant) {
        let limit = match &ask.timeout_ms {
            None => Some(REPLY_LIMIT),
            Some(ms) => ms
                .as_u64()
                .filter(|ms| (1..=ASK_TIMEOUT.maximum_ms).contains(ms))
                .map(Duration::from_millis),
        };
        let Some(limit) = limit else {
            return self.queue(Body::Answer(Answer::Failed {
                id: ask.id,
                reason: Failure::Invalid,
                field: Some("timeout_ms".into()),
                minimum: Some(1),
                maximum: Some(ASK_TIMEOUT.maximum_ms),
            }));
        };
        if !self.generates() {
            self.queue(Body::Answer(Answer::failed(ask.id, Failure::Error)));
        } else if self.ask.is_some() || self.ask_active() {
            self.queue(Body::Answer(Answer::failed(ask.id, Failure::Busy)));
        } else {
            self.ask = Some((ask, now + limit));
            self.asked = s;
        }
    }

    /// Cancel once, even before response.created. Retain the request to match its terminal
    /// event, but detach its recipient so that no later output can reach the app. `stopped` is as
    /// in `gaps::cancel`.
    fn interrupt(&mut self, stopped: bool, out: &mut Out, now: Instant) -> Option<Target> {
        let response = self.response.as_mut()?;
        if matches!(response.target, Target::Cancelled { .. }) {
            return None;
        }
        out.runner.push(gaps::cancel(stopped));
        response.deadline = now + ACK_LIMIT;
        let settle_calls = matches!(response.target, Target::Reply(_));
        let mut target =
            std::mem::replace(&mut response.target, Target::Cancelled { settle_calls });
        // Until response.created the model is still counting the input.
        if response.id.is_none()
            && let Target::Reply(reply) = &mut target
            && !reply.items.is_empty()
        {
            self.cancel_input(
                std::mem::take(&mut reply.items),
                reply.message.is_some(),
                out,
                now,
            );
        }
        Some(target)
    }

    // Acknowledged app input survives interruption, but must be trimmable
    // before the next turn. A partial write or superseded hold is withdrawn.
    fn cancel_input(&mut self, items: Vec<String>, typed: bool, out: &mut Out, now: Instant) {
        if typed && self.receipts.is_empty() {
            out.runner.push(json!({"type":"boubou.link.end_turn"}));
        } else {
            self.rollback(items, None, out, now);
        }
    }

    fn cancel(&mut self, stopped: bool, out: &mut Out, now: Instant) {
        self.deliver(Some(DeliveryStatus::Interrupted));
        self.expire_ask(out, now);
        if self.welcome.llm.is_some()
            && let Some(next) = self.next.pop_front()
        {
            match next {
                Next::Reply(reply) if !reply.items.is_empty() => {
                    self.cancel_input(reply.items, reply.message.is_some(), out, now);
                }
                Next::Reading {
                    source: Some(LineSource::Item(_, item)),
                    ..
                } => {
                    self.cancel_input(vec![item], true, out, now);
                }
                other => self.next.push_front(other),
            }
        }
        if self.take_speech().is_some() {
            out.discard();
        }
        if let Some((ask, _)) = self.ask.take() {
            self.queue(Body::Answer(Answer::Cancelled { id: ask.id }));
        }
        match self.interrupt(stopped, out, now) {
            Some(Target::Ask(id)) => self.queue(Body::Answer(Answer::Cancelled { id })),
            Some(Target::Reply(reply)) if self.welcome.decision_turns.is_some() => {
                self.end_empty(reply.turn, reply.r#gen, DeliveryStatus::Interrupted);
            }
            _ => {}
        }
        self.understood = None;
    }

    fn tool(&self, name: &str) -> Option<&Tool> {
        self.catalogue.get(name).map(|&i| &self.hello.tools[i])
    }

    fn offered(&self, offers: &[Offer]) -> Vec<Offer> {
        if !self.talking || self.configuring() {
            return Vec::new();
        }
        offers
            .iter()
            .filter_map(|offer| {
                let tool = self.tool(offer.name())?;
                let Offer::Subset {
                    parameter, values, ..
                } = offer
                else {
                    return Some(offer.clone());
                };
                self.welcome.decision_turns?;
                let property = tool.parameters.get("properties")?.get(parameter)?;
                let declared = property["enum"].as_array()?;
                if property["type"] != "string" || values.len() > declared.len() {
                    return None;
                }
                // Keep the schema order, and drop the tool if any value was not declared.
                let mut wanted: HashSet<_> = values.iter().map(String::as_str).collect();
                let mut selected = Vec::new();
                for option in declared {
                    let value = option.as_str()?;
                    if wanted.remove(value) {
                        selected.push(value.to_owned());
                    }
                }
                (selected.len() == values.len()).then(|| Offer::Subset {
                    name: tool.name.clone(),
                    parameter: parameter.clone(),
                    values: selected,
                })
            })
            .collect()
    }

    fn answer(
        &self,
        turn: String,
        r#gen: u64,
        mut tools: Vec<Offer>,
        reply: Option<String>,
        choice: Option<ToolChoice>,
        max_output_tokens: Option<u64>,
    ) -> Result<Next, Fault> {
        if let Some(text) = reply {
            return Ok(Next::reading(Some(turn), r#gen, text));
        }
        if !self.generates() {
            return Err(Fault::at("reply", NEEDS_LLM));
        }
        if max_output_tokens.is_some() && self.welcome.max_output_tokens.is_none() {
            return Err(Fault::at("max_output_tokens", UNCONFIRMED));
        }
        // Narrow both the model request and the proposals we can forward, including a correction.
        if let Some(selection) = &choice {
            if (self.welcome.tool_choice)
                .or(self.welcome.turn_tool_choice)
                .is_none()
            {
                return Err(Fault::at("tool_choice", UNCONFIRMED));
            }
            match selection {
                ToolChoice::Required if tools.is_empty() => {
                    return Err(Fault::at(
                        "tool_choice",
                        "a required tool needs a valid offer",
                    ));
                }
                ToolChoice::Required | ToolChoice::Auto => {}
                ToolChoice::None => tools.clear(),
                ToolChoice::Function(name) => {
                    tools.retain(|offer| offer.name() == name);
                    if tools.is_empty() {
                        let rule = "choose a function that the turn offers and the session has now";
                        return Err(Fault::at("tool_choice", rule));
                    }
                }
            }
        }
        Ok(Next::Reply(ReplyTo {
            turn,
            message: None,
            r#gen,
            pending_input: None,
            items: Vec::new(),
            tools,
            choice,
            max_output_tokens,
            correction: false,
            event: false,
            after_action: false,
            spoke: false,
        }))
    }

    fn turn(&mut self, s: u64, turn: Turn, out: &mut Out, now: Instant) {
        if turn.r#gen <= self.r#gen {
            return;
        }
        if turn.reply.is_some() && self.welcome.app_reply.is_none() {
            return self.reject(Origin::Message(s), Fault::at("reply", UNCONFIRMED));
        }
        // Consume the generation even if the chosen name is absent from this session.
        // A repeated turn without the invalid choice must not reopen automatic selection.
        self.see(turn.r#gen, false, out, now);
        let next = self.answer(
            turn.id.clone(),
            turn.r#gen,
            self.offered(&turn.offered),
            turn.reply,
            turn.tool_choice,
            turn.max_output_tokens,
        );
        let mut next = match next {
            Ok(next) => next,
            Err(fault) => return self.reject(Origin::Message(s), fault),
        };
        if let Next::Reply(reply) = &mut next {
            reply.message = Some(s);
        }
        out.asked = true;
        out.shown.push(Shown::Input(turn.input.clone()));
        out.record(&turn.id, turn.input.clone(), now);
        // Serialize native input groups with their receipts and delivery.
        // A call can still arrive in the cancelled response.
        match &mut next {
            Next::Reply(reply) => reply.pending_input = Some((turn.state, turn.input)),
            Next::Reading { source, .. } if self.generates() => {
                *source = Some(LineSource::Context(s, turn.state));
            }
            _ => {}
        }
        self.next.push_back(next);
    }

    fn context(&self, facts: &Flat) -> String {
        if self.welcome.decision_turns.is_some()
            && facts.len() == 1
            && let Some(Value::String(text)) = facts.get("boubou.context")
        {
            return text.clone();
        }
        serde_json::to_string(facts).expect("facts serialize")
    }

    // An app-only answer contributes context but no unanswered question.
    fn write_context(&mut self, state: Flat, out: &mut Out, now: Instant) -> String {
        let item = user_message(&format!("{STATE_MARK} {}", self.context(&state)));
        self.write(Write::Item, item, out, now)
    }

    fn write_input(
        &mut self,
        state: Flat,
        words: &str,
        out: &mut Out,
        now: Instant,
    ) -> Vec<String> {
        vec![
            self.write_context(state, out, now),
            self.write(Write::Item, user_message(words), out, now),
        ]
    }

    /// A hold binds its offers at key-down. Reviewed decision turns can use
    /// the transcript to select their context when the app acknowledges it.
    #[cfg(any(windows, all(target_os = "macos", target_arch = "aarch64"), test))]
    fn speech(&mut self, out: &mut Out, now: Instant) {
        out.silence = true;
        // A cancelled reply reports no end of its own.
        out.shown.push(Shown::ReplyDone);
        self.cancel(true, out, now);
        // Interrupt app replies even when their events are still queued.
        // Keep ordinary events whose input has not reached the runner.
        self.next
            .retain(|next| matches!(next, Next::Event(_, event) if event.reply.is_none() && event.offered.is_none()));
        self.speeches += 1;
        let turn = format!("b{}", self.speeches);
        let tools = self
            .game
            .as_ref()
            .map_or_else(Vec::new, |game| self.offered(&game.offered));
        let mut state = None;
        if self.generates()
            && (self.welcome.decision_turns.is_none() || self.welcome.app_reply.is_none())
        {
            state = Some(
                self.game
                    .as_ref()
                    .map_or_else(Flat::new, |game| game.state.clone()),
            );
        }
        let hold = self.request_id();
        out.runner.push(json!({"type": HOLD, "event_id": hold}));
        self.speaking = Some(Speech {
            turn,
            r#gen: self.r#gen,
            state,
            tools,
            hold,
            item: None,
            released: None,
            review: None,
        });
    }

    fn take_speech(&mut self) -> Option<Speech> {
        let speech = self.speaking.take()?;
        let keep = |body: &Body| !matches!(body, Body::Say(s) if s.turn == speech.turn);
        self.waiting.retain(keep);
        self.sent.retain(|m| keep(&m.body));
        Some(speech)
    }

    fn delete(&mut self, id: String, out: &mut Out, now: Instant) {
        // The original create can still return an error for this item.
        let request = format!("delete_{id}");
        out.runner.push(json!({
            "type":"conversation.item.delete", "event_id":request, "item_id":id
        }));
        self.receipts.push(Receipt {
            id: request,
            kind: Write::Delete,
            deadline: now + ACK_LIMIT,
        });
    }

    fn rollback(&mut self, items: Vec<String>, failed: Option<&str>, out: &mut Out, now: Instant) {
        for id in items {
            if let Some(index) = self
                .receipts
                .iter()
                .position(|r| r.kind == Write::AcceptedSpeech && r.id == id)
            {
                // Stop a pending count. A completed write may already have a
                // receipt in flight, so remove its item in either case.
                self.receipts.remove(index);
                out.discard();
            }
            if Some(id.as_str()) != failed {
                self.delete(id, out, now);
            }
        }
    }

    /// An item can fail before response.create. Do not advance to a reply
    /// based on the preceding turn, or remove another turn's inputs.
    fn reject_input(&mut self, id: &str, error: &Value, out: &mut Out, now: Instant) {
        let Some(pos) = self.next.iter().position(|next| next.has_item(id)) else {
            return;
        };
        match self.next.remove(pos) {
            Some(Next::Reply(mut reply)) => {
                self.rollback(std::mem::take(&mut reply.items), Some(id), out, now);
                if reply.r#gen == self.r#gen {
                    self.reject_turn(reply.origin(), error);
                    self.fail(reply, out);
                }
            }
            Some(Next::Reading {
                source: Some(LineSource::Item(s, _)),
                subtitle_for: Some(turn),
                r#gen,
                ..
            }) if r#gen == self.r#gen => {
                self.reject_turn(Origin::Message(s), error);
                self.end_empty(turn, r#gen, DeliveryStatus::Failed);
            }
            _ => (),
        }
    }

    /// Lets the next reply read an accepted held turn.
    fn accept(
        &mut self,
        reply: &mut ReplyTo,
        state: Option<Flat>,
        id: String,
        out: &mut Out,
        now: Instant,
    ) {
        if let Some(state) = state {
            reply.items.push(self.write_context(state, out, now));
        }
        reply.items.push(id.clone());
        out.runner
            .push(json!({"type": ACCEPT, "event_id": id, "item_id": id}));
        self.receipts.push(Receipt {
            id,
            kind: Write::AcceptedSpeech,
            deadline: now + ACK_LIMIT,
        });
    }

    /// Keep the held order. A review may remove tools or narrow the same declared enum.
    /// Invalid or missing scope never falls back to the full menu.
    fn reviewed_tools(&self, held: Vec<Offer>, review: &Review) -> Option<Vec<Offer>> {
        let Some(names) = &review.offered else {
            return (self.welcome.review_offers.is_none() || review.reply.is_some())
                .then_some(held);
        };
        self.welcome.review_offers?;
        let selected = self.offered(names);
        if selected.len() != names.len() {
            return None;
        }
        let mut selected: HashMap<_, _> = selected.iter().map(|o| (o.name(), o)).collect();
        let mut result = Vec::new();
        for original in &held {
            let Some(next) = selected.remove(original.name()) else {
                continue;
            };
            if let Offer::Subset {
                parameter, values, ..
            } = original
            {
                let Offer::Subset {
                    parameter: key,
                    values: subset,
                    ..
                } = next
                else {
                    return None;
                };
                // Both lists are in declaration order.
                let mut allowed = values.iter();
                if parameter != key || !subset.iter().all(|v| allowed.any(|item| item == v)) {
                    return None;
                }
            }
            result.push(next.clone());
        }
        selected.is_empty().then_some(result)
    }

    fn review(
        &mut self,
        s: u64,
        review: Review,
        r#gen: u64,
        game: &GameStatus,
        out: &mut Out,
        now: Instant,
    ) {
        if self.welcome.app_reply.is_none() {
            return self.reject(Origin::Status(s), Fault::at("review", UNCONFIRMED));
        }
        if let Some(speech) = &self.speaking
            && speech.turn == review.turn
            && speech.r#gen == r#gen
            && speech
                .review
                .is_some_and(|(s, until)| game.ack >= s && now < until)
        {
            let speech = self.take_speech().expect("reviewed speech");
            let tools = self.reviewed_tools(speech.tools, &review);
            if tools.is_none() {
                out.note(format!("Rejected the reviewed offers for {}", speech.turn));
            }
            let rule = "a review keeps to the offers of its turn, with review_offers confirmed";
            let offers = Fault::at("review.offered", rule);
            let mut next = tools.ok_or(offers).and_then(|tools| {
                let answer = self.answer(
                    speech.turn,
                    speech.r#gen,
                    tools,
                    review.reply,
                    review.tool_choice,
                    review.max_output_tokens,
                );
                answer.map_err(|fault| Fault {
                    field: Some(match fault.field {
                        Some("tool_choice") => "review.tool_choice",
                        Some("reply") => "review.reply",
                        _ => "review.max_output_tokens",
                    }),
                    ..fault
                })
            });
            let item = speech.item.expect("transcribed speech");
            if let Ok(Next::Reply(reply)) = &mut next {
                let state = self
                    .welcome
                    .decision_turns
                    .map(|_| game.state.clone())
                    .or(speech.state);
                self.accept(reply, state, item, out, now);
            } else {
                out.discard();
            }
            // No event may insert a new item ahead of the reviewed turn.
            match next {
                Ok(next) => self.next.push_front(next),
                Err(fault) => self.reject(Origin::Status(s), fault),
            }
        }
    }

    fn entries(&self, tools: &[Offer]) -> Vec<Value> {
        tools
            .iter()
            .filter_map(|offer| {
                let tool = self.tool(offer.name())?;
                let mut entry = json!({"type":"function","name":tool.name,
                    "description":tool.description,"parameters":tool.parameters});
                if let Offer::Subset {
                    parameter, values, ..
                } = offer
                {
                    let field = &mut entry["parameters"]["properties"][parameter];
                    field["enum"] = json!(values);
                    if let Some(property) = field.as_object_mut()
                        && let Some(default) = property.get("default")
                        && !values.iter().any(|choice| default == choice)
                    {
                        property.remove("default");
                    }
                }
                Some(entry)
            })
            .collect()
    }

    fn expect_response(&mut self, target: Target, deadline: Instant) -> String {
        let request = self.request_id();
        self.response = Some(Response {
            request: request.clone(),
            id: None,
            target,
            text: String::new(),
            audio_started: false,
            audio: Audio::None,
            calls: Vec::new(),
            deadline,
        });
        request
    }

    fn request(&mut self, target: Target, mut response: Value, out: &mut Out, deadline: Instant) {
        let request = self.expect_response(target, deadline);
        response["metadata"] = json!({"boubou_request": request});
        out.runner
            .push(json!({"type": "response.create", "event_id": request, "response": response}));
    }

    fn result(&mut self, s: u64, outcome: Outcome, out: &mut Out, now: Instant) {
        let Some(action) = self.action.as_ref().filter(|a| a.id == outcome.call) else {
            if !self.acted.contains(&outcome.call) {
                let rule = "a result names a call that BouBou sent";
                self.reject(Origin::Message(s), Fault::at("call", rule));
            }
            return out.note(format!("A result for an unknown call {}", outcome.call));
        };
        if self
            .receipts
            .iter()
            .any(|r| matches!(r.kind, Write::Result { .. }))
        {
            return;
        }
        let output = if self.welcome.decision_turns.is_some() {
            let mut result = json!({"status": outcome.status});
            if let Some(reason) = outcome.reason {
                result["reason"] = reason.into();
            }
            match outcome.status {
                Ending::Refused => {
                    result["can_retry"] = json!(self.current(action) && !action.reply.correction)
                }
                Ending::Failed => result["can_retry"] = json!(false),
                _ => {}
            }
            result.to_string()
        } else {
            let status = serde_json::to_value(outcome.status).expect("statuses serialize");
            let status = status.as_str().expect("a status is a string");
            match outcome.reason {
                Some(reason) => format!("{status}: {reason}"),
                None => status.to_owned(),
            }
        };
        let kind = Write::Result {
            message: s,
            status: outcome.status,
            reply: outcome.reply,
        };
        self.write(kind, function_output(&outcome.call, &output), out, now);
    }

    fn current(&self, action: &Action) -> bool {
        action.reply.r#gen >= self.r#gen && action.speeches == self.speeches
    }

    fn settled(&mut self, status: Ending, reply: Option<String>, item: &Value, out: &mut Out) {
        let Some(action) = self.action.take() else {
            return;
        };
        if let Some(record) = out.turn(&action.reply.turn) {
            record.result = item["output"].as_str().unwrap_or_default().into();
        }
        // Still settle the action, but never retry it or speak for an interrupted turn.
        if !self.current(&action) {
            return;
        }
        let call = action.reply;
        if let Some(text) = reply {
            self.next
                .push_back(Next::reading(Some(call.turn), call.r#gen, text));
            return;
        }
        match status {
            Ending::Silent => {
                if !call.spoke {
                    self.end_empty(call.turn, call.r#gen, DeliveryStatus::Silent);
                }
            }
            Ending::Started | Ending::Cancelled => {}
            Ending::Done | Ending::Failed => self.next.push_back(Next::Reply(ReplyTo {
                tools: Vec::new(),
                choice: None,
                correction: false,
                after_action: true,
                ..call
            })),
            Ending::Refused => self.refused(call),
        }
    }

    /// Allow one correction with the same tools.
    fn refused(&mut self, mut reply: ReplyTo) {
        if reply.correction {
            let keeps = self.welcome.decision_turns.or(self.welcome.silent_failure);
            if !reply.spoke || keeps.is_none() {
                self.fallback(reply.turn, reply.r#gen, 1);
            }
        } else {
            reply.correction = true;
            self.next.push_back(Next::Reply(reply));
        }
    }

    /// Pick once from no_answer (0) or refused (1). Keep the subtitle even
    /// if playback is interrupted or synthesis fails. Without lines, or for an app that wants
    /// none, the turn ends with an empty final say.
    fn fallback(&mut self, turn: String, r#gen: u64, which: usize) {
        let silent = self.welcome.silent_failure.is_some();
        let Some(fallback) = self.hello.fallback.as_ref().filter(|_| !silent) else {
            return self.end_empty(turn, r#gen, DeliveryStatus::Failed);
        };
        let lines = [&fallback.no_answer, &fallback.refused][which];
        let text = lines[self.lines[which] % lines.len()].clone();
        self.lines[which] += 1;
        self.say(turn, r#gen, text.clone(), true);
        self.next.push_front(Next::reading(None, r#gen, text));
    }

    /// End a turn that got no answer. The player hears a no_answer line, while the reply
    /// to an event the app reported ends with an empty final say, unheard and unseen.
    /// After an action, asking again could repeat it: a completed follow-up leaves the
    /// turn its last line, and a failed one may have streamed part of a line, so it ends
    /// with an empty final say.
    fn unanswered(&mut self, reply: ReplyTo, failed: bool) {
        if self.welcome.decision_turns.is_some() {
            return self.end_empty(reply.turn, reply.r#gen, DeliveryStatus::Failed);
        }
        if reply.after_action && !failed {
            return;
        }
        if reply.event || reply.after_action {
            self.say(reply.turn, reply.r#gen, String::new(), true);
        } else {
            self.fallback(reply.turn, reply.r#gen, 0);
        }
    }

    fn end_empty(&mut self, turn: String, r#gen: u64, status: DeliveryStatus) {
        self.end(turn, r#gen, String::new(), Some(status));
    }

    fn end(&mut self, turn: String, r#gen: u64, text: String, status: Option<DeliveryStatus>) {
        if self.welcome.decision_turns.is_some() {
            self.deliveries.push_back(PendingLine {
                turn: turn.clone(),
                r#gen,
                say: 0,
                status,
            });
        }
        self.say(turn, r#gen, text, true);
    }

    /// End a turn whose reply reached its token limit. Keep what the player already heard, and
    /// let an app that knows of such ends decide whether to ask for more.
    fn cut(&mut self, reply: ReplyTo, text: String, status: Option<DeliveryStatus>) {
        let status = if text.is_empty() {
            Some(DeliveryStatus::Failed)
        } else {
            status
        };
        self.end(reply.turn, reply.r#gen, text, status);
        if self.welcome.max_output_tokens.is_some()
            && let Some(Body::Say(say)) = self.waiting.back_mut()
        {
            say.incomplete = Some(true);
        }
    }

    fn deliver(&mut self, outcome: Option<DeliveryStatus>) {
        let Some(line) = self.deliveries.front_mut() else {
            return;
        };
        line.status = line.status.or(outcome);
        if let Some(status) = line.status
            && line.say != 0
        {
            let line = self.deliveries.pop_front().unwrap();
            self.queue(Body::Delivery(Delivery {
                b: self.welcome.b.clone(),
                turn: line.turn,
                r#gen: line.r#gen,
                say: line.say,
                status,
            }));
        }
    }

    fn transcript(&self, turn: &str) -> Option<&String> {
        self.understood
            .as_ref()
            .filter(|(id, _)| id == turn)
            .map(|(_, text)| text)
    }

    /// A `say` of a speech turn carries what was heard.
    fn say(&mut self, turn: String, r#gen: u64, text: String, done: bool) {
        let heard = self.transcript(&turn).cloned();
        self.queue(Body::Say(Say {
            turn,
            r#gen,
            text,
            done,
            heard,
            incomplete: None,
        }));
    }

    /// Finish the previous response, including cancellations, and collect every tool
    /// result and item receipt before creating another. A waiting ask goes last.
    fn start_next(&mut self, out: &mut Out, now: Instant) {
        if self.response.is_some()
            || !self.deliveries.is_empty()
            || self.action.is_some()
            || !self.receipts.is_empty()
        {
            return;
        }
        if let Some(speech) = &self.speaking {
            if speech.released.is_none() || self.understood.is_none() {
                return;
            }
            if self.welcome.app_reply.is_some() {
                if speech.review.is_none() && self.waiting.is_empty() {
                    self.say(speech.turn.clone(), speech.r#gen, String::new(), false);
                }
                return;
            }
            let s = self.speaking.take().expect("transcribed speech");
            if let Ok(Next::Reply(mut reply)) =
                self.answer(s.turn, s.r#gen, s.tools, None, None, None)
            {
                self.accept(
                    &mut reply,
                    s.state,
                    s.item.expect("transcribed speech"),
                    out,
                    now,
                );
                self.next.push_front(Next::Reply(reply));
            }
            if !self.receipts.is_empty() {
                return;
            }
        }
        while let Some(next) = self.next.pop_front() {
            match next {
                Next::Reading {
                    subtitle_for,
                    r#gen,
                    text,
                    source,
                } => {
                    if r#gen < self.r#gen {
                        continue;
                    }
                    if let Some(LineSource::Context(s, state)) = source {
                        let item = self.write_context(state, out, now);
                        self.next.push_front(Next::Reading {
                            subtitle_for,
                            r#gen,
                            text,
                            source: Some(LineSource::Item(s, item)),
                        });
                        return;
                    }
                    if let Some(turn) = subtitle_for {
                        if let Some(record) = out.turn(&turn) {
                            record.first_text.get_or_insert(now - record.began);
                            record.reply.clone_from(&text);
                            record.done = Some(now - record.began);
                        }
                        let unheard = (!self.speaks()).then_some(DeliveryStatus::TextOnly);
                        self.end(turn, r#gen, text.clone(), unheard);
                        out.shown
                            .push(Shown::Reply(self.hello.name.clone(), text.clone()));
                        out.shown.push(Shown::ReplyDone);
                    }
                    if !self.speaks() {
                        if self.generates() {
                            out.runner.push(json!({"type":"boubou.link.end_turn"}));
                        }
                        return;
                    }
                    let request = self.expect_response(Target::Reading, now + REPLY_LIMIT);
                    out.runner
                        .push(json!({"type": SPEAK, "event_id": request, "text": text}));
                    return;
                }
                Next::Event(s, event) if event.r#gen >= self.r#gen => {
                    out.asked = true;
                    let facts = self.context(&event.facts);
                    let mut item = format!("{EVENT_MARK} {} {facts}", event.kind);
                    if let Some(call) = &event.call {
                        item += &format!(" (call {call})");
                    }
                    let item = self
                        .generates()
                        .then(|| self.write(Write::Item, user_message(&item), out, now));
                    if let Some(text) = event.reply {
                        self.next.push_front(Next::Reading {
                            subtitle_for: Some(event.id),
                            r#gen: event.r#gen,
                            text,
                            source: item.map(|id| LineSource::Item(s, id)),
                        });
                        return;
                    }
                    self.next.push_front(Next::Reply(ReplyTo {
                        turn: event.id,
                        message: Some(s),
                        r#gen: event.r#gen,
                        pending_input: None,
                        items: item.into_iter().collect(),
                        tools: self.offered(&event.offered.unwrap_or_default()),
                        choice: None,
                        max_output_tokens: event.max_output_tokens,
                        correction: false,
                        event: true,
                        after_action: false,
                        spoke: false,
                    }));
                    return;
                }
                Next::Reply(mut reply) if reply.r#gen >= self.r#gen => {
                    if let Some((state, words)) = reply.pending_input.take() {
                        reply.items = self.write_input(state, &words, out, now);
                        self.next.push_front(Next::Reply(reply));
                        return;
                    }
                    let choice = reply.choice.as_ref().unwrap_or(if reply.tools.is_empty() {
                        &ToolChoice::None
                    } else {
                        &ToolChoice::Auto
                    });
                    let mut response =
                        json!({"tools": self.entries(&reply.tools), "tool_choice":choice});
                    if let Some(limit) = reply.max_output_tokens {
                        response["max_output_tokens"] = json!(limit);
                    }
                    return self.request(Target::Reply(reply), response, out, now + REPLY_LIMIT);
                }
                Next::Event(_, Event { id: turn, .. }) | Next::Reply(ReplyTo { turn, .. }) => {
                    out.note(format!("Dropped the stale reply to {turn}"));
                }
            }
        }
        if let Some((ask, deadline)) = self.ask.take() {
            // `conversation: "none"` prevents history writes. The other fields prevent
            // history reads, inherited instructions and tool settings, and speech.
            let mut response = json!({
                "conversation": "none",
                "output_modalities": ["text"],
                "instructions": ask.instructions,
                "tools": [],
                "tool_choice": "none",
                "input": [user_message(&ask.input)],
            });
            if let Some(limit) = ask.max_output_tokens {
                response["max_output_tokens"] = json!(limit);
            }
            self.request(Target::Ask(ask.id), response, out, deadline);
        }
    }

    fn expire_ask(&mut self, out: &mut Out, now: Instant) {
        let id = if let Some((ask, _)) = self.ask.take_if(|(_, deadline)| now >= *deadline) {
            ask.id
        } else if self
            .response
            .as_ref()
            .is_some_and(|r| matches!(r.target, Target::Ask(_)) && now >= r.deadline)
            && let Some(Target::Ask(id)) = self.interrupt(false, out, now)
        {
            id
        } else {
            return;
        };
        self.queue(Body::Answer(Answer::failed(id, Failure::Timeout)));
    }

    /// A held turn without words gets no answer. Runtime owns worker progress deadlines.
    fn expire(&mut self, out: &mut Out, now: Instant) {
        if let Some(speech) = &self.speaking
            && let Some(released) = speech.released
            && match speech.review {
                Some((_, until)) => now >= until,
                None if speech.item.is_some() => now.duration_since(released) > REPLY_LIMIT,
                None => now.duration_since(released) > NO_SPEECH,
            }
        {
            let speech = self.take_speech().expect("expired speech");
            if self.understood.take().is_some() && self.welcome.app_reply.is_some() {
                out.discard();
                let note = if self.game.as_ref().is_some_and(|game| game.paused) {
                    "The game was paused. Resume and say that again."
                } else {
                    "The game did not review this turn in time. Try again."
                }
                .to_owned();
                out.note(note.clone());
                out.shown.push(Shown::Note(note));
            } else {
                out.discard();
                out.note(format!("Heard nothing in {}", speech.turn));
            }
        }
        self.expire_ask(out, now);
    }

    fn runner_event(&mut self, event: &Value, out: &mut Out, now: Instant) -> Option<Vec<i16>> {
        // A terminal or a delta may arrive after the deadline between two ticks.
        self.expire_ask(out, now);
        let id = event["response_id"]
            .as_str()
            .or_else(|| event["response"]["id"].as_str());
        let kind = event["type"].as_str().unwrap_or_default();
        let item = event["item_id"].as_str();
        // The speech item may be named at speech start or commit.
        if matches!(
            kind,
            "input_audio_buffer.speech_started" | "input_audio_buffer.committed"
        ) {
            if let (Some(speech), Some(item)) = (&mut self.speaking, item)
                && speech.item.is_none()
                && event["boubou_hold"] == speech.hold
            {
                speech.item = Some(item.into());
            }
            return None;
        }
        if let Some(end) = kind.strip_prefix("conversation.item.input_audio_transcription.")
            && (end == "completed" || end == "failed")
        {
            let speech = self.speaking.as_ref()?;
            if speech.item.as_deref()? != item? || self.understood.is_some() {
                return None;
            }
            let heard = event["transcript"].as_str().unwrap_or_default().trim();
            if end == "failed" || heard.is_empty() {
                if event["error"]["code"] == "insufficient_capacity" {
                    self.reject(Origin::Speech(speech.turn.clone()), NO_MEMORY.into());
                } else {
                    out.note(format!("Heard nothing in {}", speech.turn));
                }
                self.speaking = None;
                out.discard();
                return None;
            }
            if let Some(record) = out.turn(&speech.turn) {
                record.input = heard.into();
            }
            out.shown.push(Shown::Input(heard.into()));
            self.understood = Some((speech.turn.clone(), heard.into()));
            return None;
        }
        if kind == "conversation.item.created" {
            let id = event["item"]["id"].as_str()?;
            let index = self
                .receipts
                .iter()
                .position(|r| r.id == id && !matches!(r.kind, Write::Session | Write::Delete))?;
            if let Write::Result { status, reply, .. } = self.receipts.remove(index).kind {
                self.settled(status, reply, &event["item"], out);
            }
            return None;
        }
        if kind == "conversation.item.deleted" {
            let id = item?;
            self.receipts
                .retain(|r| r.kind != Write::Delete || r.id.strip_prefix("delete_") != Some(id));
            return None;
        }
        let request = event["response"]["metadata"]["boubou_request"].as_str();
        if kind == "response.created" {
            let id = id?.to_owned();
            if let Some(request) = request {
                // A cancellation can race the response creation event.
                // A late create cannot claim a different request or cancel the new one.
                if let Some(response) = &mut self.response
                    && response.request == request
                    && response.id.is_none()
                {
                    response.id = Some(id);
                }
            } else if self.response.is_none() {
                // Unsolicited automatic output can never own a later key press.
                out.runner.push(json!({"type": "response.cancel"}));
            }
            return None;
        }
        if kind == "error" && event["error"]["event_id"] == HEARD {
            return None;
        }
        if kind == "error" {
            // A rejected create has no response.done. Generation errors after creation
            // do have one. Never include a runner's message (possibly app input) in a report.
            let request = event["error"]["event_id"].as_str();
            if let Some(mut response) = self
                .response
                .take_if(|r| r.id.is_none() && Some(r.request.as_str()) == request)
            {
                let purpose = response.target.purpose();
                out.note(format!(
                    "The session rejected response.create for the {purpose}."
                ));
                // No shorter input can make room for a reply limit as large as the context budget.
                let status = match event["error"]["code"].as_str() {
                    Some("insufficient_capacity") => "insufficient_capacity",
                    Some("input_too_long") => "input_too_long",
                    _ if event["error"]["param"] == "response.max_output_tokens" => {
                        "input_too_long"
                    }
                    _ => "failed",
                };
                if status != "failed" {
                    self.unfit(&response.target, &event["error"]);
                }
                // Only a rejected create leaves the inputs in the open turn.
                // A response.done can include speech the player already heard.
                if self.welcome.llm.is_some()
                    && let Target::Reply(reply) = &mut response.target
                {
                    self.rollback(std::mem::take(&mut reply.items), None, out, now);
                }
                self.done(response, status, out, now);
            } else {
                out.note("The session reported an error.".into());
            }
            return None;
        }
        let response = self.response.as_mut()?;
        let matches_id = response.id.as_deref() == Some(id?);
        if kind == "response.done" {
            let status = event["response"]["status"].as_str().unwrap_or_default();
            // The session echoes the request on response.done. If response.created
            // was lost, settle readings and failures without accepting unseen model output.
            let confirmed = response.id.is_none()
                && request == Some(&response.request)
                && match response.target {
                    Target::Reading
                    | Target::Cancelled {
                        settle_calls: false,
                    } => true,
                    Target::Reply(_) | Target::Cancelled { settle_calls: true } => {
                        matches!(status, "cancelled" | "failed" | "incomplete")
                    }
                    Target::Ask(_) => false,
                };
            if matches_id || confirmed {
                let response = self.response.take().expect("matched response");
                if matches!(status, "failed" | "incomplete") {
                    let purpose = response.target.purpose();
                    out.note(format!(
                        "The session ended the {purpose} with status {status}."
                    ));
                }
                let details = &event["response"]["status_details"];
                let status = if status == "failed" {
                    match &details["error"] {
                        e if e["code"] == "insufficient_capacity" => "insufficient_capacity",
                        e if e["code"] == "input_too_long" => "input_too_long",
                        _ => status,
                    }
                } else if status == "incomplete"
                    && matches_id
                    && details["reason"] == "max_output_tokens"
                    // Any other app gets the words, but no other sign of the cut.
                    && (self.welcome.max_output_tokens.is_some()
                        || matches!(response.target, Target::Reply(_)) && !response.text.is_empty())
                {
                    "max_output_tokens"
                } else {
                    status
                };
                if matches!(status, "input_too_long" | "insufficient_capacity") {
                    self.unfit(&response.target, &details["error"]);
                }
                self.done(response, status, out, now);
            }
            return None;
        }
        if !matches_id {
            return None;
        }
        if kind == "response.output_audio.done" && response.audio == Audio::Streaming {
            response.audio = Audio::Finished;
        }
        if kind == "response.output_audio.delta"
            && matches!(response.target, Target::Reply(_) | Target::Reading)
        {
            let samples = out.pcm.take().or_else(|| wire_pcm(event));
            let Some(samples) = samples.filter(|samples| !samples.is_empty()) else {
                response.audio = Audio::Invalid;
                return None;
            };
            response.audio_started = true;
            if response.audio != Audio::Invalid {
                response.audio = Audio::Streaming;
            }
            return Some(samples);
        }
        if kind == "response.function_call_arguments.done"
            && matches!(
                response.target,
                Target::Reply(_) | Target::Cancelled { settle_calls: true }
            )
        {
            let text = |key: &str| event[key].as_str().unwrap_or_default().to_owned();
            response
                .calls
                .push((text("call_id"), text("name"), text("arguments")));
            return None;
        }
        let reply = match &response.target {
            Target::Cancelled { .. } | Target::Reading => return None,
            Target::Ask(_) => {
                if kind == "response.output_text.delta" {
                    response.text += event["delta"].as_str()?;
                }
                return None;
            }
            Target::Reply(reply) => reply,
        };
        match kind {
            "response.output_audio_transcript.delta" | "response.output_text.delta" => {
                if kind == "response.output_audio_transcript.delta" && response.audio == Audio::None
                {
                    response.audio = Audio::Streaming;
                }
                let delta = event["delta"].as_str()?;
                response.text += delta;
                let (turn, r#gen, text) = (reply.turn.clone(), reply.r#gen, response.text.clone());
                if let Some(record) = out.turn(&turn) {
                    record.first_text.get_or_insert(now - record.began);
                }
                out.shown
                    .push(Shown::Reply(self.hello.name.clone(), delta.into()));
                self.say(turn, r#gen, text, false);
                None
            }
            _ => None,
        }
    }

    fn done(&mut self, response: Response, status: &str, out: &mut Out, now: Instant) {
        let Response {
            target,
            text,
            calls,
            ..
        } = response;
        // What the runner sent of a cut reply still counts.
        let cut = status == "max_output_tokens";
        out.silence |= status != "completed" && !cut && response.audio_started;
        let delivery = if status == "cancelled" {
            Some(DeliveryStatus::Interrupted)
        } else if status != "completed" && !cut {
            Some(DeliveryStatus::Failed)
        } else if response.audio_started && response.audio == Audio::Finished {
            None // The device still owns the last samples.
        } else if response.audio != Audio::None || matches!(target, Target::Reading) {
            Some(DeliveryStatus::Failed)
        } else {
            Some(DeliveryStatus::TextOnly)
        };
        if delivery == Some(DeliveryStatus::Failed) && self.welcome.decision_turns.is_some() {
            out.silence |= response.audio_started;
        }
        if matches!(target, Target::Reading) {
            if !matches!(status, "completed" | "cancelled") {
                out.reply_failed();
            }
            self.deliver(delivery);
            return;
        }
        if let Target::Ask(id) = target {
            let answer = match status {
                "completed" => Answer::Done { id, text },
                "cancelled" => Answer::Cancelled { id },
                "input_too_long" => Answer::failed(id, Failure::TooLong),
                "insufficient_capacity" => Answer::failed(id, Failure::InsufficientCapacity),
                "max_output_tokens" => Answer::failed(id, Failure::MaxOutputTokens),
                _ => Answer::failed(id, Failure::Error),
            };
            return self.queue(Body::Answer(answer));
        }
        // A result identifies only the call ID. Settle each ID once, and never
        // ask the app to choose between conflicting proposals for the same ID.
        let ambiguous = calls.first().is_some_and(|first| {
            first.0.is_empty()
                || calls
                    .iter()
                    .any(|other| other.0 == first.0 && other != first)
        });
        let mut seen = HashSet::new();
        let mut calls = calls.into_iter().filter(|(id, ..)| seen.insert(id.clone()));
        let cancelled = matches!(target, Target::Cancelled { .. }) || status == "cancelled";
        if cancelled || status != "completed" {
            let output = if cancelled {
                "cancelled: the player moved on"
            } else {
                "failed: the reply did not finish"
            };
            for (call, ..) in calls {
                let kind = if status == "completed" {
                    Write::ToolResult
                } else {
                    Write::DiscardedCall
                };
                self.write(kind, function_output(&call, output), out, now);
            }
            if let Target::Reply(reply) = target {
                if cut {
                    if let Some(record) = out.turn(&reply.turn) {
                        record.done = Some(now - record.began);
                        record.reply.clone_from(&text);
                    }
                    out.shown.push(Shown::ReplyDone);
                    self.cut(reply, text, delivery);
                } else if cancelled && self.welcome.decision_turns.is_some() {
                    self.end(reply.turn, reply.r#gen, String::new(), delivery);
                } else {
                    // A playback correction can cancel a reply the app still expects.
                    // A superseding turn would already have changed the target.
                    self.fail(reply, out);
                }
            }
            return;
        }
        let Target::Reply(mut reply) = target else {
            return;
        };
        reply.items.clear();
        if let Some(record) = out.turn(&reply.turn) {
            record.done = Some(now - record.began);
            record.reply.clone_from(&text);
        }
        out.shown.push(Shown::ReplyDone);
        let silent = text.is_empty();
        reply.spoke = !silent;
        if !silent {
            self.end(reply.turn.clone(), reply.r#gen, text, delivery);
        }
        if self.welcome.decision_turns.is_some() && response.audio_started && silent {
            out.silence = true;
        }
        // The reply, while nothing has answered its turn yet.
        let mut left = Some(reply);
        if let Some((call, name, arguments)) = calls.next() {
            let reply = left.take().expect("the reply is still open");
            let offer = reply
                .tools
                .iter()
                .find(|offer| offer.name() == name)
                .zip(self.tool(&name));
            match (offer, serde_json::from_str(&arguments)) {
                _ if ambiguous => {
                    self.output(&call, "refused: ambiguous call ID", out, now);
                    left = Some(reply);
                }
                (None, _) => {
                    self.output(&call, "refused: tool was not offered", out, now);
                    if reply.tools.is_empty() {
                        left = Some(reply);
                    } else {
                        self.refused(reply);
                    }
                }
                (Some((offer, tool)), Ok(Value::Object(args))) if !offer.allows(tool, &args) => {
                    self.output(&call, "refused: value was not offered", out, now);
                    self.refused(reply);
                }
                (_, Ok(Value::Object(args))) => {
                    if let Some(record) = out.turn(&reply.turn) {
                        record.act = format!("{name} {arguments}");
                    }
                    // The call may be the entire reply. Send the transcript first
                    // so the app can check the request against the proposed target.
                    if silent
                        && self.welcome.app_reply.is_none()
                        && self.transcript(&reply.turn).is_some()
                    {
                        self.say(reply.turn.clone(), reply.r#gen, String::new(), false);
                    }
                    let act = Act {
                        call,
                        turn: reply.turn.clone(),
                        r#gen: reply.r#gen,
                        name,
                        args,
                    };
                    self.acted.insert(act.call.clone());
                    self.action = Some(Action {
                        id: act.call.clone(),
                        reply,
                        speeches: self.speeches,
                    });
                    self.queue(Body::Act(act));
                }
                _ => {
                    self.output(&call, "refused: arguments are not a JSON object", out, now);
                    self.refused(reply);
                }
            }
        }
        for (call, ..) in calls {
            self.output(&call, "refused: one action at a time", out, now);
        }
        // Text already ended the turn. Without text or a call to retry or forward, nothing would.
        if silent && let Some(reply) = left {
            self.unanswered(reply, false);
        }
    }

    /// A runner error or a reply that does not come fails the turn, not the link.
    fn fail(&mut self, response: ReplyTo, out: &mut Out) {
        out.reply_failed();
        self.unanswered(response, true);
    }
}

/// A running game writes every second. A time in the future is only a wrong clock.
fn is_recent(modified: SystemTime) -> bool {
    !modified.elapsed().is_ok_and(|age| age > SILENT)
}

/// Reject the whole snapshot if it grew past the bound. A prefix could omit
/// a cancellation or a newer epoch. Allow the game to replace an open file.
fn read_mailbox(path: &Path, size: u64) -> std::io::Result<Option<Vec<u8>>> {
    if size > MAX_MAILBOX_BYTES {
        return Ok(None);
    }
    let mut options = fs::File::options();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.read(true).open(path)?;
    let meta = file.metadata()?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
    }
    if !meta.is_file() {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    let mut bytes = Vec::with_capacity(size as usize + 1);
    file.take(MAX_MAILBOX_BYTES + 1).read_to_end(&mut bytes)?;
    Ok((bytes.len() as u64 <= MAX_MAILBOX_BYTES).then_some(bytes))
}

/// The complete lines of `to_boubou.txt`.
fn lines(contents: &str) -> Vec<&str> {
    contents
        .split_inclusive('\n')
        .filter_map(|line| line.strip_suffix('\n'))
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect()
}

fn greetings(lines: &[&str]) -> impl Iterator<Item = Message> {
    lines.iter().rev().filter_map(|line| {
        Message::parse(line)
            .ok()
            .filter(|message| matches!(message.body, Body::Hello(_)))
    })
}

/// Read `e` and `s` leniently so a message that breaks a rule still counts.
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
    file.take(4 * LOG_TAIL as u64).read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes);
    let skip = text.chars().count().saturating_sub(LOG_TAIL);
    Ok(text.chars().skip(skip).collect())
}

/// Replaces the home folder and the user name in `text`. On Windows both can also appear
/// under the short name the file system keeps for older programs, such as `JOHNSM~1`.
fn anonymous(text: &str) -> String {
    let Some(home) = dirs::home_dir() else {
        return text.into();
    };
    let text = without(text, &home);
    #[cfg(windows)]
    let text = match short(&home) {
        Some(short) if short != home => without(&text, &short),
        _ => text,
    };
    text
}

/// The short 8.3 form of an existing path. It equals `path` where Windows keeps none.
#[cfg(windows)]
fn short(path: &Path) -> Option<PathBuf> {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use windows_sys::Win32::Storage::FileSystem::GetShortPathNameW;

    let path: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut short = vec![0; 32_768];
    // SAFETY: path is terminated, and the buffer's capacity is in UTF-16 code units.
    let length =
        unsafe { GetShortPathNameW(path.as_ptr(), short.as_mut_ptr(), short.len() as u32) };
    let short = short.get(..length as usize).filter(|s| !s.is_empty())?;
    Some(std::ffi::OsString::from_wide(short).into())
}

fn without(text: &str, home: &Path) -> String {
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

#[cfg(unix)]
fn token<const N: usize>() -> Result<String> {
    let mut bytes = [0; N];
    fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(boubou_runtime::assets::hex(&bytes))
}

/// A private Realtime conversation with nonblocking event methods.
/// Playback and display are optional. Their defaults serve text only.
pub trait Host {
    /// Whether there is a conversation to hand over.
    fn talking(&self) -> bool {
        true
    }
    /// Start a fresh conversation, for a game if `linked`, or back for the microphone.
    fn restart(&mut self, linked: bool) -> Result<()>;
    /// Forward one Realtime event to the host's active session.
    fn send_event(&mut self, event: Value) -> Result<()>;
    /// Return the next Realtime event or None if none is waiting.
    fn read(&mut self) -> Result<Option<Value>>;
    /// The samples of the `response.output_audio.delta` that `read` just returned. A host that
    /// has them leaves `delta` out of the event. The default is for base64 in `delta`.
    fn take_pcm(&mut self) -> Option<Vec<i16>> {
        None
    }
    fn playing(&self) -> bool {
        false
    }
    /// Called only once all submitted samples have left the host queue.
    fn playback_outcome(&mut self) -> DeliveryStatus {
        DeliveryStatus::TextOnly
    }
    /// `item` is the conversation item that the speech belongs to.
    fn play(&mut self, _pcm: Vec<i16>, _item: Option<&str>) {}
    /// The session ended a reply, however it ended. Nothing more of it plays.
    fn finish(&mut self) {}
    /// Drop the reply that is playing or waiting to play. Returns events that tell the runner how
    /// much of it was heard, if this host knows.
    fn silence(&mut self) -> Result<Vec<Value>> {
        Ok(Vec::new())
    }
    /// The next reply answers a turn or an event of the app, not held speech.
    fn asked(&mut self) {}
    fn show(&mut self, _shown: Shown) {}
}

/// There is no conversation to hand over yet.
struct Loading;

impl Host for Loading {
    fn talking(&self) -> bool {
        false
    }

    fn restart(&mut self, _linked: bool) -> Result<()> {
        Ok(())
    }

    fn send_event(&mut self, _event: Value) -> Result<()> {
        Ok(())
    }

    fn read(&mut self) -> Result<Option<Value>> {
        Ok(None)
    }

    fn playback_outcome(&mut self) -> DeliveryStatus {
        DeliveryStatus::Failed
    }
}

/// A game linked through the one of `mailboxes` whose `to_boubou.txt` changed last. Once it is
/// reserved, it holds the conversation until its epoch ends.
pub(crate) struct Game {
    mailboxes: Mailboxes,
    /// Only a desktop app can take its folder away.
    watching: bool,
    link: Link,
    mailbox: Option<(PathBuf, Option<(u64, SystemTime)>)>,
    writer: Writer,
    beat: Instant,
    /// The epoch whose session holds the runner.
    linked: Option<String>,
}

impl Game {
    fn new(mailboxes: impl Into<Mailboxes>) -> Result<Self> {
        let mailboxes = mailboxes.into();
        let direct = mailboxes.is_mod();
        let mut link = Link::new(token::<6>()?);
        link.out.shown.push(Shown::Note(format!(
            "Watching for a game in {}",
            mailboxes.places().join(" or ")
        )));
        Ok(Self {
            mailboxes,
            watching: true,
            link,
            mailbox: None,
            writer: Writer::start(move |folder, contents, current| {
                // The game can replace a mod folder between discovery and an async retry.
                if direct && folder.canonicalize()? != folder {
                    return Err(std::io::ErrorKind::PermissionDenied.into());
                }
                writer::attempt(folder, contents, current)
            })?,
            beat: Instant::now(),
            linked: None,
        })
    }

    /// One pass while the session opens. A game that says hello is told to wait.
    #[cfg_attr(not(any(windows, test)), allow(dead_code))]
    pub(crate) fn wait(&mut self) -> Result<()> {
        self.tick_with(&mut Loading, false).map(drop)
    }

    /// Recheck microphone authority without changing the selected models.
    #[cfg(any(windows, all(target_os = "macos", target_arch = "aarch64"), test))]
    pub(crate) fn offer_desktop_voice(&mut self, voice: impl FnOnce(App) -> bool) {
        let Some(epoch) = &mut self.link.epoch else {
            return;
        };
        let Some(before) = epoch.welcome.voice else {
            return;
        };
        let voice = epoch.guarded_promotion
            && epoch.hears()
            && voice(App::of(&self.link.origin, &epoch.hello.game));
        if voice == before {
            return;
        }
        epoch.welcome.voice = Some(voice);
        epoch.confirm_talk_key(voice);
        // A welcome held back for a paused game would still say the opposite.
        let held = epoch
            .waiting
            .iter()
            .any(|body| matches!(body, Body::Welcome(welcome) if welcome.error.is_none()));
        // So would one that the writer already has.
        let staged = epoch.provisional_welcome.is_some();
        if epoch.talking && (held || staged || !epoch.configuring()) {
            epoch.queue(Body::Welcome(epoch.welcome.clone()));
        }
    }

    pub fn linked(&self) -> bool {
        self.linked.is_some()
    }

    /// The epoch that opened with this boot, and talks or waits for the runner.
    fn live_epoch(&self) -> Option<&str> {
        let epoch = self.link.epoch.as_ref()?;
        (self.link.inherited.as_ref() != Some(&epoch.e) && epoch.choice.is_some())
            .then_some(&epoch.e)
    }

    /// The live epoch, once its game has sent a status.
    pub(crate) fn reserved(&self) -> Option<&str> {
        self.live_epoch()
            .filter(|_| self.link.epoch.as_ref().is_some_and(|e| e.game.is_some()))
    }

    /// Whether the mailbox stays, even if another changed later. A game that was just welcomed
    /// gets a moment to read that and send its first status. Leaving earlier would strand it on
    /// an epoch that it thinks is open.
    fn keeps_mailbox(&self, now: Instant) -> bool {
        self.reserved().is_some()
            || self.live_epoch().is_some()
                && (self.link.epoch.as_ref())
                    .is_some_and(|epoch| now.duration_since(epoch.heard) <= STALE)
                && (self.mailbox.as_ref())
                    .is_some_and(|(folder, _)| folder.join("to_boubou.txt").exists())
    }

    /// The link owns the session during setup, but cannot accept a hold yet.
    #[cfg(any(windows, all(target_os = "macos", target_arch = "aarch64"), test))]
    pub fn configuring(&self) -> bool {
        self.link.epoch.as_ref().is_some_and(Epoch::configuring)
    }

    pub(super) fn finish(&mut self, runner_failed: Option<Instant>) {
        let pending = self.writer.finish();
        let Some((folder, _)) = &self.mailbox else {
            return;
        };
        if matches!(self.link.origin, MailboxKind::Mod { .. })
            && !folder.canonicalize().is_ok_and(|p| p == *folder)
        {
            return;
        }
        // Runner loss can be followed by Drop. Finish this epoch only once.
        let Some(mut epoch) = self.link.epoch.take() else {
            if pending.is_some() {
                writer::flush(folder, "[]\n", runner_failed.is_some());
            }
            return;
        };
        let clear_due = pending.as_deref() == Some("[]\n");
        let dirty = pending.is_some() && !clear_due;
        let before = epoch.next_s;
        if let Some(now) = runner_failed {
            epoch.fail_ask(&mut self.link.out, now);
            // Admit messages under the usual pause, backlog and ordering rules.
            let _ = epoch.file(now);
        }

        // A delivered proposal stays in the file until the game acknowledges it.
        let contents = if runner_failed.is_none() && dirty {
            epoch.last_view()
        } else if !clear_due && epoch.proposes()
            || epoch
                .sent
                .iter()
                .any(|message| terminal(&message.body) && (dirty || message.s >= before))
        {
            epoch.last_messages()
        } else if clear_due {
            "[]\n".to_owned()
        } else {
            return;
        };
        writer::flush(folder, &contents, runner_failed.is_some());
    }

    fn runner_output(
        writer: &Writer,
        link: &mut Link,
        event: &Value,
        now: Instant,
    ) -> Option<Vec<i16>> {
        let was_open = link.epoch.is_some();
        let pcm = link.runner_event(event, now);
        if was_open && link.epoch.is_none() {
            publish(writer, link, "[]\n".into());
        }
        pcm
    }
}

#[cfg(any(windows, all(target_os = "macos", target_arch = "aarch64"), test))]
impl Game {
    /// Push to talk began.
    pub(crate) fn speech_with(
        &mut self,
        now: Instant,
        send: impl FnMut(Value) -> Result<()>,
    ) -> Result<()> {
        self.link.speech(now);
        // Capture can send PCM before the next mailbox tick.
        if self.linked.is_some() {
            self.link.out.send(send)?;
        }
        Ok(())
    }

    /// The press that claimed the last key report is accepted. Later states of the microphone
    /// are about it.
    pub(crate) fn key_accepted(&mut self) {
        if let Some(epoch) = &mut self.link.epoch {
            let claimed = epoch.key_matcher.take_claimed();
            epoch.mic_key = claimed.filter(|_| epoch.welcome.mic_state == Some(true));
        }
    }

    /// Whether the microphone delivers audio during the press that is held, or `None` once it is
    /// over. The next tick tells the app of a change.
    pub(crate) fn show_mic(&mut self, steady: Option<bool>) {
        let Some(epoch) = &mut self.link.epoch else {
            return;
        };
        if steady.is_none() {
            epoch.mic_key = None;
        }
        epoch.mic = epoch.mic_key.zip(steady).map(|(key, steady)| Mic {
            key,
            state: if steady {
                MicState::Ready
            } else {
                MicState::Preparing
            },
        });
    }

    /// Tells the app at once that its microphone opens, which can hold up the next tick.
    pub(crate) fn mic_opening(&mut self) {
        self.show_mic(Some(false));
        let link = &mut self.link;
        if self.mailbox.is_some() && link.epoch.as_ref().is_some_and(|epoch| epoch.mic.is_some()) {
            // The press has stopped any reply, and nothing listens yet.
            link.heartbeat(false, false);
            let now = Instant::now();
            self.beat = now + HEARTBEAT;
            publish_current(&self.writer, link, now);
        }
    }

    /// Stops the audio of a reply that a press has just ended. Call it before the speaker gets
    /// more audio, or the rest of that reply is heard until the next tick.
    pub(crate) fn silence(&mut self, host: &mut impl Host) -> Result<()> {
        silence(&mut self.link, self.linked.as_deref(), host)
    }

    /// The held audio went to the runner.
    pub fn spoken(&mut self, now: Instant) {
        self.link.spoken(now);
    }

    /// The hold is over. Unless its audio went to the runner, nothing waits for it.
    pub(crate) fn unspoken(&mut self) {
        self.link.unspoken();
    }
}

impl Game {
    fn receive(
        &mut self,
        now: Instant,
        read: impl FnOnce(&Path, u64) -> std::io::Result<Option<Vec<u8>>>,
    ) {
        let Some((folder, seen)) = &mut self.mailbox else {
            return;
        };
        let path = folder.join("to_boubou.txt");
        let Ok(meta) = path.symlink_metadata() else {
            return;
        };
        let Ok(modified) = meta.modified() else {
            return;
        };
        let stamp = (meta.len(), modified);
        let link = &mut self.link;
        if *seen == Some(stamp)
            || !meta.is_file()
            || matches!(link.origin, MailboxKind::Mod { .. })
                && !folder.canonicalize().is_ok_and(|p| p == *folder)
        {
            return;
        }
        // Retry failed reads and incomplete handoffs on the next tick.
        let Ok(contents) = read(&path, stamp.0) else {
            return;
        };
        // The ready welcome may have landed during this read. Wait for its
        // delivery receipt before handling the first turn that answers it.
        if resolve_promotion_ticket(link) {
            return;
        }
        *seen = Some(stamp);
        let Some(contents) = contents else {
            link.out.note(
                "Ignored to_boubou.txt over 4 MiB. Keep only unacknowledged messages.".into(),
            );
            return;
        };
        // A running game writes every second, even while paused. A stale file
        // on the first pass may belong to a game that already quit.
        if link.started || is_recent(modified) {
            link.read(&String::from_utf8_lossy(&contents), now);
            // Only a fresh status can start a session. A file with a bad
            // timestamp counts no later than the previous heartbeat.
            if !modified.elapsed().is_ok_and(|age| age <= STALE)
                && let Some(epoch) = &mut link.epoch
                && !epoch.talking
                && let Some(status) = &mut epoch.game
            {
                status.at = status.at.min(self.beat - HEARTBEAT);
            }
        }
    }

    /// Reads and writes the mailbox, and hands the session to the epoch that talks
    /// or back to the microphone. Returns whether it changed hands.
    pub(crate) fn tick_with(
        &mut self,
        host: &mut (impl Host + ?Sized),
        held: bool,
    ) -> Result<bool> {
        let now = Instant::now();
        let bound = self.mailboxes.bound();
        let search =
            self.watching && (self.mailbox.is_none() || !bound && !self.keeps_mailbox(now));
        let mut notes = if bound {
            Vec::new()
        } else {
            self.mailboxes.look(now)
        };
        let (link, mailbox) = (&mut self.link, &mut self.mailbox);
        resolve_promotion_ticket(link);
        if let Some(epoch) = &mut link.epoch
            && epoch.guarded_promotion
        {
            epoch.check_key_clock(desktop::key::Sample::now());
        }
        let mut changed = false;
        // The mailbox is the folder whose `to_boubou.txt` changed last. A live game keeps its own
        // until its epoch ends, even while its file is missing.
        if search
            && let Some(folder) = self.mailboxes.newest()
            && mailbox
                .as_ref()
                .is_none_or(|(current, _)| *current != folder)
            && let Some(origin) = self.mailboxes.origin(&folder, &mut notes)
        {
            link.origin = origin;
            // A new mailbox gets a fresh session even if its epoch ID repeats.
            changed = self.linked.is_some();
            link.close("the game moved to another folder");
            link.started = false;
            link.unanswered = None;
            link.retired.clear();
            self.writer.select(&folder);
            *mailbox = Some((folder, None));
        }
        link.out.shown.extend(notes.into_iter().map(Shown::Note));
        let previous = link.epoch.as_ref().map(|epoch| epoch.e.clone());
        self.receive(now, read_mailbox);
        let (link, mailbox) = (&mut self.link, &mut self.mailbox);
        // A final say has its own sequence. Wait for this response's PCM to drain
        // before starting any subsequent output. A new input above wins the race.
        if let Some(epoch) = &mut link.epoch
            && epoch
                .deliveries
                .front()
                .is_some_and(|line| line.status.is_none())
            && epoch.response.is_none()
            && host.talking()
            && !host.playing()
        {
            epoch.deliver(Some(host.playback_outcome()));
        }
        link.tick(now);
        if std::mem::take(&mut link.out.asked) {
            host.asked();
        }
        if previous.is_some()
            && previous.as_deref() != link.epoch.as_ref().map(|epoch| epoch.e.as_str())
        {
            publish(&self.writer, link, "[]\n".into());
        }
        let first_status = link
            .epoch
            .as_mut()
            .is_some_and(|epoch| epoch.take_ready_status(now));
        let mic_changed = link.epoch.as_mut().is_some_and(|epoch| {
            // The caller drops the hold after this.
            if epoch.key_matcher.invalidated() {
                (epoch.mic_key, epoch.mic) = (None, None);
            }
            epoch.mic != epoch.told_mic
        });
        if first_status || mic_changed || now >= self.beat {
            link.heartbeat(host.playing(), held);
            self.beat = now + HEARTBEAT;
        }
        let wanted = link.session().map(str::to_owned);
        if host.talking() {
            changed |= wanted != self.linked;
            // Stop the old audio before waiting for a session or collecting new PCM.
            let silence = std::mem::take(&mut link.out.silence);
            if changed || (self.linked.is_some() && silence) {
                let heard = host.silence()?;
                // A new session does not know the items of the last one.
                if !changed {
                    link.out.heard(heard);
                }
            }
            if changed {
                host.restart(wanted.is_some())?;
                link.session_ready(Instant::now());
                self.linked = wanted;
            }
            if self.linked.is_some() {
                link.out.send(|event| host.send_event(event))?;
                // As in the microphone loop, leave time for keys, heartbeats and deadlines.
                for _ in 0..64 {
                    let Some(event) = host.read()? else { break };
                    link.out.pcm = host.take_pcm();
                    if let Some(pcm) =
                        Self::runner_output(&self.writer, link, &event, Instant::now())
                    {
                        host.play(pcm, event["item_id"].as_str());
                    }
                    if event["type"] == "response.done" {
                        host.finish();
                    }
                }
            }
        }
        if self.linked.is_none() {
            link.out.runner.clear();
        }
        silence(link, self.linked.as_deref(), host)?;
        link.out.shown.drain(..).for_each(|item| host.show(item));
        if let Some((folder, _)) = mailbox {
            if let Some(report) = link.out.report.take() {
                let bundle = link.bundle(&report, folder);
                match save_report(&bundle) {
                    Ok(path) => {
                        host.show(Shown::Note(format!("Report saved to {}", path.display())))
                    }
                    Err(error) => link.out.note(format!("Could not save the report: {error}")),
                }
            }
            publish_current(&self.writer, link, Instant::now());
        }
        Ok(changed)
    }
}

impl Drop for Game {
    fn drop(&mut self) {
        self.finish(None);
    }
}

/// Stops a reply that has ended early. Only a linked game's replies play; a refused one leaves
/// the conversation alone.
fn silence(link: &mut Link, linked: Option<&str>, host: &mut (impl Host + ?Sized)) -> Result<()> {
    if std::mem::take(&mut link.out.silence) && linked.is_some() {
        let heard = host.silence()?;
        // The epoch may have closed since. The next session does not know these items.
        if link.session() == linked {
            link.out.heard(heard);
        }
    }
    Ok(())
}

fn terminal(body: &Body) -> bool {
    matches!(
        body,
        Body::Answer(_) | Body::Delivery(_) | Body::Say(Say { done: true, .. })
    )
}

/// Settles a ready welcome once the writer reports its outcome. Returns whether the game may
/// already see one that the writer has not reported yet.
fn resolve_promotion_ticket(link: &mut Link) -> bool {
    let Some(epoch) = &mut link.epoch else {
        return false;
    };
    let Some(ticket) = &epoch.promotion_ticket else {
        return false;
    };
    let receipt = ticket.status();
    if matches!(
        receipt,
        writer::Receipt::Delivered | writer::Receipt::Retired
    ) {
        epoch.promotion_ticket = None;
        epoch.resolve_promotion(receipt);
    }
    receipt == writer::Receipt::Admitted
}

fn publish_current(writer: &Writer, link: &mut Link, now: Instant) {
    resolve_promotion_ticket(link);
    if let Some(epoch) = &mut link.epoch
        && let Some(ticket) = &epoch.promotion_ticket
    {
        let wanted = epoch.promoting
            && epoch
                .game
                .as_ref()
                .is_some_and(|game| !game.paused && now.duration_since(game.at) <= STALE)
            && !epoch.welcome_pending();
        if !wanted {
            writer.retire_guarded(ticket);
        }
        resolve_promotion_ticket(link);
        if link
            .epoch
            .as_ref()
            .is_some_and(|epoch| epoch.promotion_ticket.is_some())
        {
            return;
        }
    }
    if let Some(epoch) = &mut link.epoch
        && let Some((contents, deadline)) = epoch.stage_promotion(now)
    {
        epoch.promotion_ticket = writer.submit_guarded(contents, deadline);
        if epoch.promotion_ticket.is_none() {
            epoch.resolve_promotion(writer::Receipt::Retired);
        }
        return;
    }
    let contents = link.file(now);
    publish(writer, link, contents);
}

fn publish(writer: &Writer, link: &mut Link, contents: String) {
    if let Some(kind) = writer.submit(contents) {
        link.out
            .note(format!("Could not write to_game.json: {kind}"));
    }
}

/// The folder that reports are saved in. It is created if it is missing.
pub fn reports_folder() -> Result<PathBuf> {
    let folder = dirs::data_local_dir()
        .context("Cannot find a folder for reports")?
        .join("boubou")
        .join("reports");
    fs::create_dir_all(&folder)?;
    Ok(folder)
}

fn save_report(report: &str) -> Result<PathBuf> {
    let folder = reports_folder()?;
    let time = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let path = folder.join(format!("game-link-{time}.txt"));
    fs::write(&path, report)?;
    Ok(path)
}
