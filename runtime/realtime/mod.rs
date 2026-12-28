//! One ordered conversation. Only this owner consumes commands and worker
//! results. Its event loop performs no blocking model or network I/O.
mod audio;
mod history;
mod jobs;
mod reply;
mod settings;

use crate::{
    Runtime,
    generation::{Finish, Prompt},
    models::catalog::Selection,
};
use anyhow::{Context, Result, ensure};
use audio::{Boundary, Buffer};
use history::{History, Item};
use jobs::{Jobs, ResultPart, Ticket, Update, Work};
use reply::Reply;
use serde_json::{Value, json};
use settings::Settings;
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet, VecDeque},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Public,
    Game,
}

pub struct Event {
    pub event: Value,
    pub pcm: Option<Vec<i16>>,
}

pub struct Session(RefCell<State>);

#[derive(Debug)]
pub struct InvalidSetting {
    pub field: &'static str,
    pub range: Option<(u32, u32)>,
}

// A reply has its own output settings. Audio controls do not change the
// model prompt and must reach the detector even while generation is busy.
fn updates_only(event: &Value, field: &str) -> bool {
    event["type"] == "session.update"
        && event["session"].as_object().is_some_and(|fields| {
            fields.contains_key(field) && fields.keys().all(|k| k == "type" || k == field)
        })
}

impl Runtime {
    pub fn open(
        &self,
        selection: Selection,
        mode: Mode,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Session> {
        self.open_with(selection, mode, self.ops.files.offline, check)
    }

    /// Only the desktop may fetch a consenting game's selected assets.
    /// Public requests and later session operations retain the host's offline policy.
    #[cfg(any(windows, test))]
    pub fn open_game_with_downloads(
        &self,
        selection: Selection,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Session> {
        self.open_with(selection, Mode::Game, false, check)
    }

    fn open_with(
        &self,
        selection: Selection,
        mode: Mode,
        offline: bool,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Session> {
        ensure!(selection.models().next().is_some(), "Select a model");
        let operations = self.session_workers(selection, offline, check)?;
        let jobs = Jobs::start(operations, selection)?;
        Ok(Session::new(selection, mode, jobs))
    }
}

fn id(prefix: &str) -> String {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    format!("{prefix}_{}", NEXT.fetch_add(1, Ordering::Relaxed))
}

enum Input {
    Event(Value),
    Rejected(Value, String),
    Audio(Vec<i16>),
    // Keep the capture's position while a detector is working. Later
    // requests remain visible to interruption, even during audio replay.
    Listening,
    Refused(&'static str),
    Transcribe {
        item: String,
        pcm: Vec<i16>,
        language: Option<String>,
        reply: ReplyMode,
    },
    Auto,
}

impl Input {
    fn capture_boundary(&self, settings: &Settings) -> bool {
        match self {
            Self::Rejected(..) => !self.edit(),
            Self::Event(e) => match e["type"].as_str() {
                Some("input_audio_buffer.commit" | "input_audio_buffer.clear") => true,
                Some("session.update") => settings.resets_input(&e["session"]),
                _ => false,
            },
            _ => false,
        }
    }

    fn targets_committed_item(&self, history: &History) -> bool {
        let Self::Event(event) = self else {
            return false;
        };
        matches!(
            event["type"].as_str(),
            Some("conversation.item.delete" | "conversation.item.retrieve")
        ) && event["item_id"]
            .as_str()
            .is_some_and(|id| history.contains(id))
    }

    fn edit(&self) -> bool {
        matches!(self, Input::Rejected(e, _) if e["type"] == "conversation.item.create")
            || matches!(self, Input::Event(e) if matches!(e["type"].as_str(), Some(
                "session.update" | "conversation.item.create" | "conversation.item.delete" |
                "conversation.item.retrieve" | "conversation.item.truncate"
            )))
    }
}

#[derive(PartialEq)]
enum ReplyMode {
    Manual,
    Automatic,
    Interrupted,
}

impl ReplyMode {
    fn interrupt(&mut self) {
        if *self == Self::Automatic {
            *self = Self::Interrupted;
        }
    }
}

struct Recognition {
    ticket: Ticket,
    item: String,
    reply: ReplyMode,
}

enum Change {
    Settings,
    Insert(Item),
    Reply { automatic: bool },
}

struct Preparation {
    ticket: Ticket,
    stale: bool,
    event: Value,
    settings: Settings,
    change: Change,
    prompt: Prompt,
    skip: usize,
}

struct State {
    id: String,
    mode: Mode,
    models: Selection,
    settings: Settings,
    history: History,
    audio: Buffer,
    checking: Option<(Ticket, &'static crate::models::catalog::Detector)>,
    speech: Option<String>,
    recognition: Option<Recognition>,
    hold: Option<String>,
    review: Option<Value>,
    failed_input: Option<&'static str>,
    failed_outputs: HashSet<String>,
    // Only the call ID and its charge survive an isolated response.
    isolated: HashMap<String, usize>,
    preparing: Option<Preparation>,
    reply: Option<Reply>,
    waiting: VecDeque<Input>,
    events: VecDeque<Event>,
    // One already-bounded model result may announce many calls or deletions.
    // Limit extra input-driven events independently of that batch.
    batch: usize,
    queued_until: Instant,
    // Tickets above cancel before the worker channels close.
    jobs: Jobs,
}

impl Session {
    /// Check initial settings before acquiring or downloading any models.
    /// Only the loaded model can check the rendered prompt's token count.
    pub fn validate(
        mut models: Selection,
        mode: Mode,
        raw: &Value,
    ) -> Result<Selection, InvalidSetting> {
        let defaults = Settings::new(models, mode);
        let settings =
            defaults
                .change(raw, models, false, mode)
                .map_err(|field| InvalidSetting {
                    field,
                    range: defaults.token_range(field, raw, models),
                })?;
        models.budget = settings.budget;
        Ok(models)
    }

    fn new(mut models: Selection, mode: Mode, jobs: Jobs) -> Self {
        if mode == Mode::Public && models.stt.is_some() {
            models.vad.get_or_insert(&crate::models::catalog::EARSHOT);
        }
        let mut state = State {
            id: id("session"),
            mode,
            models,
            settings: Settings::new(models, mode),
            history: History::default(),
            jobs,
            audio: Buffer::default(),
            checking: None,
            speech: None,
            recognition: None,
            hold: None,
            review: None,
            failed_input: None,
            failed_outputs: HashSet::new(),
            isolated: HashMap::new(),
            preparing: None,
            reply: None,
            waiting: VecDeque::new(),
            events: VecDeque::new(),
            batch: 0,
            queued_until: Instant::now(),
        };
        state.emit(json!({"type":"session.created","session":state.describe()}));
        Self(RefCell::new(state))
    }

    pub fn send(&self, event: Value) -> Result<()> {
        self.0.borrow_mut().input(Input::Event(event))
    }

    /// Order an undecodable input with accepted writes. A pipelined reply
    /// must not answer a previous user message or skip a pending result.
    pub fn reject_input(&self, event: Value, field: String) -> Result<()> {
        self.0.borrow_mut().input(Input::Rejected(event, field))
    }

    pub fn append(&self, pcm: Vec<i16>) -> Result<()> {
        self.0.borrow_mut().input(Input::Audio(pcm))
    }

    /// Poll without blocking. Keep backpressure on model output until
    /// the caller takes its next event. Cancellation stays independent.
    pub fn read(&self) -> Result<Option<Event>> {
        self.poll(true)
    }

    /// Continue processing speech detection even when the client cannot
    /// accept an event. Leave all output queued until the client is ready.
    pub fn poll(&self, output_ready: bool) -> Result<Option<Event>> {
        let mut state = self.0.borrow_mut();
        while let Ok(update) = state.jobs.detections.try_recv() {
            state.check_reader()?;
            state.receive(update)?;
        }
        // Audio split by a queued edit can still interrupt a blocked reply.
        while state.checking.is_none()
            && let Some(at) = state
                .waiting
                .iter()
                .position(|i| matches!(i, Input::Audio(_)))
            && state.can_capture(at)
            && let Some(Input::Audio(pcm)) = state.waiting.remove(at)
        {
            state.check_reader()?;
            state.append(pcm, at)?;
        }
        if !output_ready {
            return Ok(None);
        }
        loop {
            if let Some(event) = state.events.pop_front() {
                state.batch = state.batch.saturating_sub(1);
                if event.event["type"] == "response.output_text.delta"
                    && let Some(reply) = &mut state.reply
                {
                    reply.sent += event.event["delta"].as_str().unwrap().len();
                }
                return Ok(Some(event));
            }
            let at = state.next_command();
            if state
                .waiting
                .get(at)
                .is_some_and(|next| !state.blocked(next))
                && let Some(next) = state.waiting.remove(at)
            {
                state.dispatch(next, at)?;
                continue;
            }
            match state.jobs.results.try_recv() {
                Ok(result) => {
                    state.receive(result)?;
                    state.batch = state.events.len();
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => return Ok(None),
                Err(_) => anyhow::bail!("Inference jobs stopped"),
            }
        }
    }
}

impl State {
    fn describe(&self) -> Value {
        self.settings.describe(&self.id, self.models)
    }

    fn emit(&mut self, mut event: Value) {
        event["event_id"] = id("event").into();
        self.events.push_back(Event { event, pcm: None });
    }

    fn error(&mut self, event: &Value, code: &str, param: &str) {
        let kind = if matches!(code, "inference_failed" | "insufficient_capacity") {
            "server_error"
        } else {
            "invalid_request_error"
        };
        let mut error = json!({"type":kind,"code":code,"param":param,"event_id":event["event_id"],
            "message":format!("Request refused ({param}, {code}).")
        });
        if code == "invalid_value"
            && let Some((scope, field)) = param.split_once('.')
            && let Some((minimum, maximum)) =
                self.settings.token_range(field, &event[scope], self.models)
        {
            error["message"] =
                format!("Choose a whole number of tokens from {minimum} to {maximum} for {param}.")
                    .into();
            error["minimum"] = minimum.into();
            error["maximum"] = maximum.into();
        }
        if code == "insufficient_capacity" {
            error["message"] = "Not enough memory for the selected models and context.".into();
        }
        self.emit(json!({"type":"error","error":error}));
    }

    fn blocked(&self, input: &Input) -> bool {
        if self.preparing.is_some()
            || self.recognition.is_some()
            || matches!(input, Input::Listening)
            || (matches!(input, Input::Audio(_)) && self.checking.is_some())
        {
            return true;
        }
        // Serialize edits with the visible reply. Capture, transcription and
        // explicit interruption are independent of generation and playback.
        self.reply.is_some()
            && match input {
                Input::Auto => true,
                Input::Rejected(..) => input.edit(),
                Input::Event(e) => {
                    !updates_only(e, "audio")
                        && matches!(
                            e["type"].as_str(),
                            Some(
                                "session.update"
                                    | "conversation.item.create"
                                    | "conversation.item.delete"
                                    | "boubou.link.accept"
                            )
                        )
                }
                _ => false,
            }
    }

    fn check_reader(&self) -> Result<()> {
        ensure!(
            self.events.len().saturating_sub(self.batch) < 256,
            "Client stopped reading"
        );
        Ok(())
    }

    // A rate or mode change and an explicit clear or commit must settle
    // before any later samples are interpreted.
    fn can_capture(&self, position: usize) -> bool {
        self.models.stt.is_some()
            && !self
                .preparing
                .as_ref()
                .is_some_and(|p| self.settings.resets_input(&p.event["session"]))
            && self
                .waiting
                .range(..position)
                .all(|i| !i.capture_boundary(&self.settings))
    }

    fn input(&mut self, input: Input) -> Result<()> {
        self.check_reader()?;
        let mut position = self.waiting.len();
        if let Input::Event(v) = &input {
            match v["type"].as_str() {
                // An automatic reply has no accepted prompt yet. If the app
                // changes its offers, count again with the accepted revision.
                // Explicit requests keep the choices at their queue position.
                Some("session.update")
                    if (v["session"]
                        .get("tools")
                        .is_some_and(|t| t.as_array() != Some(&self.settings.tools))
                        || v["session"]
                            .get("tool_choice")
                            .is_some_and(|c| c != &self.settings.choice))
                        && self
                            .preparing
                            .take_if(|p| matches!(p.change, Change::Reply { automatic: true }))
                            .is_some() =>
                {
                    self.waiting.push_front(Input::Auto);
                    position += 1;
                }
                Some("response.cancel") => {
                    if let Some(asked) = v.get("response_id")
                        && self.reply.as_ref().is_none_or(|r| asked != r.id.as_str())
                    {
                        self.error(v, "response_not_found", "response_id");
                        return Ok(());
                    }
                    let stopped = match v.get("stopped") {
                        None => self.mode == Mode::Public && self.speech.is_none(),
                        Some(Value::Bool(stopped)) => *stopped,
                        _ => {
                            self.error(v, "invalid_value", "stopped");
                            return Ok(());
                        }
                    };
                    let targeted = v.get("response_id").is_some();
                    if stopped {
                        self.mark_stopped(targeted);
                    }
                    if targeted {
                        self.cancel_reply();
                    } else {
                        self.interrupt()?;
                    }
                    return Ok(());
                }
                Some("boubou.link.discard" | "boubou.link.hold") if self.mode == Mode::Game => {
                    self.discard();
                    if v["type"] == "boubou.link.hold" {
                        if self.models.stt.is_none() || !v["event_id"].is_string() {
                            self.error(v, "invalid_request", "stt");
                        } else {
                            // After response.done a press can be the only stop signal.
                            self.mark_stopped(false);
                            self.hold = v["event_id"].as_str().map(str::to_owned);
                        }
                        self.interrupt()?;
                    }
                    return Ok(());
                }
                Some("conversation.item.truncate") => {
                    // A settings count can already have resized the decoder.
                    // Settle it first, then apply playback corrections in
                    // arrival order before any queued work sees history.
                    position = self.waiting.partition_point(|i| {
                        matches!(i, Input::Event(e) if e["type"] == "conversation.item.truncate")
                    });
                    if position == 0
                        && !self
                            .preparing
                            .as_ref()
                            .is_some_and(|p| matches!(p.change, Change::Settings))
                    {
                        return self.truncate(v);
                    }
                }
                _ => (),
            }
        }
        // Keep listening while a previous utterance is being recognized or
        // counted, without overtaking a format or detection mode change.
        if self.can_capture(position) {
            match input {
                // Never join samples across an edit while an earlier batch
                // is still being scored. Each batch needs its own queue position.
                Input::Audio(pcm)
                    if self
                        .waiting
                        .iter()
                        .rev()
                        .take_while(|i| !matches!(i, Input::Listening))
                        .all(|i| {
                            !matches!(i, Input::Audio(_)) && (self.checking.is_none() || !i.edit())
                        }) =>
                {
                    return self.append(pcm, position);
                }
                Input::Event(ref event)
                    if updates_only(event, "audio")
                        && self.settings.resets_input(&event["session"])
                        && self.waiting.len() == 1
                        && matches!(self.waiting.front(), Some(Input::Listening))
                        && !self.audio.may_end(self.models)
                        && !self.blocked(&input) =>
                {
                    return self.dispatch(input, 0);
                }
                Input::Event(ref event) if event["type"] == "input_audio_buffer.clear" => {
                    self.waiting.retain(|i| !matches!(i, Input::Audio(_)));
                    return self.dispatch(input, 0);
                }
                Input::Rejected(..) if !input.edit() => {
                    // A complete earlier utterance can still satisfy a request
                    // waiting on the detector. Otherwise refuse it in place.
                    if self.checking.is_some() && self.audio.may_end(self.models) {
                        self.input(Input::Refused("input_audio_transcription_failed"))?;
                        position += 1;
                    } else {
                        self.checking = None;
                        for pending in &mut self.waiting {
                            if matches!(pending, Input::Listening | Input::Audio(_)) {
                                *pending = Input::Refused("input_audio_transcription_failed");
                            }
                        }
                    }
                }
                Input::Event(ref event) if event["type"] == "input_audio_buffer.commit" => {
                    // Freeze capture here even if a previous recognition is
                    // still running. The commit owns all pending samples.
                    self.stop_listening();
                    self.waiting.retain_mut(|i| {
                        let Input::Audio(pcm) = i else { return true };
                        self.audio
                            .append(std::mem::take(pcm), &self.settings, self.models);
                        false
                    });
                    position = self.waiting.len();
                }
                _ => (),
            }
        }
        if self.blocked(&input) || !self.waiting.is_empty() {
            if let Input::Audio(more) = &input
                && let Some(Input::Audio(last)) = self.waiting.back_mut()
            {
                // Keep one excess sample to reject the whole turn once the
                // pending update settles. Never commit a truncated prefix.
                let room = (audio::MAX_QUEUED + 1).saturating_sub(last.len());
                last.extend_from_slice(&more[..more.len().min(room)]);
                return Ok(());
            }
            ensure!(self.waiting.len() < 64, "Too many pending requests");
            // A capture failure must follow any earlier transcript or edit
            // and precede the request waiting for this capture.
            if matches!(input, Input::Transcribe { .. } | Input::Refused(_)) {
                position = self
                    .waiting
                    .iter()
                    .position(|i| matches!(i, Input::Listening))
                    .unwrap_or(position);
            }
            self.waiting.insert(position, input);
            Ok(())
        } else {
            self.dispatch(input, 0)
        }
    }

    fn mark_stopped(&mut self, targeted: bool) {
        let turn = match &self.reply {
            Some(r) if r.uses_history && r.settings.audio => r.turn,
            // Cancelling a background response by ID leaves playback alone.
            _ if !targeted => self.history.stop_queued(),
            _ => None,
        };
        if let Some(turn) = turn {
            self.history.stop_request(turn);
            // Even a paused reply with an already empty transcript can gain
            // a cancellation note before the question being counted.
            if let Some(p) = &mut self.preparing
                && matches!(p.change, Change::Insert(_))
            {
                p.stale = true;
            }
        }
    }

    fn interrupt(&mut self) -> Result<()> {
        self.queued_until = Instant::now();
        let changed = self.history.stop_audio(self.queued_until);
        let mut cancelled = Vec::new();
        self.waiting.retain_mut(|input| match input {
            Input::Auto => false,
            Input::Transcribe { reply, .. } => {
                reply.interrupt();
                true
            }
            Input::Event(v)
                if v["type"] == "response.create"
                    || v["type"] == "boubou.link.speak" && self.mode == Mode::Game =>
            {
                if self.mode == Mode::Game {
                    cancelled.push(v.take());
                }
                false
            }
            _ => true,
        });
        for event in cancelled {
            self.error(&event, "response_cancelled", "response");
        }
        if let Some(recognition) = &mut self.recognition {
            recognition.reply.interrupt();
        }
        if let Some(prep) = self
            .preparing
            .take_if(|p| matches!(p.change, Change::Reply { .. }))
            && self.mode == Mode::Game
        {
            self.error(&prep.event, "response_cancelled", "response");
        }
        self.cancel_reply();
        if changed {
            self.recount()?;
        }
        Ok(())
    }

    // Playback can shorten the prompt while the next input is being counted.
    // A settings change may have resized the decoder and must settle first.
    fn recount(&mut self) -> Result<()> {
        if let Some(p) = &mut self.preparing
            && matches!(p.change, Change::Settings)
        {
            p.stale = true;
        } else if let Some(p) = self.preparing.take() {
            drop(p.ticket);
            self.prepare(p.event, p.change, 0)?;
        }
        Ok(())
    }

    fn cancel_reply(&mut self) {
        if let Some(reply) = self.reply.take() {
            let mut unpublished = None;
            self.events.retain(|e| {
                if e.event["type"] == "response.created" && e.event["response"]["id"] == reply.id {
                    unpublished = Some(e.event["response"]["metadata"]["boubou_request"].clone());
                    return false;
                }
                // Keep the structural events paired for a visible response.
                // No pending text or audio delta may follow cancellation.
                e.event["response_id"] != reply.id
                    || unpublished.is_none()
                        && matches!(
                            e.event["type"].as_str(),
                            Some("response.output_item.added" | "response.content_part.added")
                        )
            });
            if let Some(request) = unpublished {
                if self.mode == Mode::Game {
                    self.error(
                        &json!({"event_id":request}),
                        "response_cancelled",
                        "response",
                    );
                }
            } else {
                self.finish(reply, "cancelled", vec![]);
            }
        }
    }

    fn stop_listening(&mut self) {
        self.checking = None;
        self.waiting.retain(|i| !matches!(i, Input::Listening));
    }

    fn clear_audio(&mut self) {
        self.stop_listening();
        self.audio = Buffer::default();
        self.speech = None;
    }

    fn discard(&mut self) {
        self.recognition = None;
        self.review = None;
        self.preparing
            .take_if(|p| p.event["type"] == "boubou.link.accept");
        self.failed_input = None;
        self.hold = None;
        self.clear_audio();
        self.events.retain(|e| {
            !matches!(
                e.event["type"].as_str(),
                Some(
                    "input_audio_buffer.committed"
                        | "conversation.item.input_audio_transcription.completed"
                        | "conversation.item.input_audio_transcription.failed"
                )
            )
        });
        self.waiting.retain(|i|matches!(i,Input::Event(v) if v["type"]!="input_audio_buffer.commit" && v["type"]!="boubou.link.accept"));
    }

    // Only an accepted user message or a result for the exact pending call
    // can clear its refusal. Both wire errors and validation use this path.
    fn begin_item(&mut self, item: &Value) -> Option<u64> {
        if item["type"] == "function_call_output" {
            let turn = self.history.pending(&item["call_id"])?;
            if self.mode == Mode::Public {
                self.failed_outputs
                    .insert(item["call_id"].as_str()?.to_owned());
            }
            return item["output"].is_string().then_some(turn);
        }
        if self.mode == Mode::Public
            && !matches!(item["role"].as_str(), Some("assistant" | "system"))
        {
            self.failed_input = Some("invalid_conversation_item");
        }
        message(item).map(|_| self.history.turn)
    }

    fn dispatch(&mut self, input: Input, at: usize) -> Result<()> {
        let automatic = matches!(input, Input::Auto);
        let event = match input {
            Input::Listening => unreachable!("pending capture blocks dispatch"),
            Input::Refused(code) => {
                self.failed_input = Some(code);
                return Ok(());
            }
            Input::Audio(pcm) => return self.append(pcm, at),
            Input::Transcribe {
                item,
                pcm,
                language,
                reply,
            } => {
                let ticket = self.jobs.submit(Work::Recognize(pcm, language))?;
                self.recognition = Some(Recognition {
                    ticket,
                    item,
                    reply,
                });
                return Ok(());
            }
            Input::Auto => json!({"type":"response.create"}),
            Input::Rejected(event, field) => {
                if event["type"] == "conversation.item.create" {
                    self.begin_item(&event["item"]);
                } else if self.models.stt.is_some() {
                    self.waiting
                        .insert(at, Input::Refused("input_audio_transcription_failed"));
                    if event["type"] == "input_audio_buffer.append" {
                        self.invalidate_audio();
                    } else {
                        self.clear_audio();
                    }
                }
                self.error(&event, "invalid_request", &field);
                return Ok(());
            }
            Input::Event(v) => v,
        };
        let key = event["item_id"].as_str().unwrap_or_default();
        match event["type"].as_str().unwrap_or_default() {
            "session.update" if !event["session"].is_object() => {
                self.error(&event, "invalid_value", "session")
            }
            "session.update" => self.prepare(event, Change::Settings, 0)?,
            "conversation.item.truncate" => self.truncate(&event)?,
            "conversation.item.create" => {
                let mut item = event["item"].clone();
                let duplicate = item.get("id").is_some_and(|v| {
                    v.as_str().is_none_or(|s| {
                        s.is_empty()
                            || self.history.contains(s)
                            || self.speech.as_deref() == Some(s)
                            || self
                                .waiting
                                .iter()
                                .any(|i| matches!(i,Input::Transcribe{item,..} if item == s))
                    })
                });
                if item.is_object() && item.get("id").is_none() {
                    item["id"] = self.history.item_id().into();
                }
                if !duplicate
                    && item["type"] == "function_call_output"
                    && item["output"].is_string()
                    && let Some(id) = item["call_id"].as_str()
                    && self.isolated.remove(id).is_some()
                {
                    self.emit(json!({"type":"conversation.item.created","item":item}));
                    return Ok(());
                }
                let turn = self.begin_item(&item);
                if let Some(turn) = turn.filter(|_| !duplicate && self.models.llm.is_some()) {
                    let item = Item::new(item, turn);
                    if item.value["type"] == "function_call_output" {
                        // An effect may already have happened. Settle within
                        // storage limits even if no further reply would fit.
                        if self.admit_history(item.bytes, None) {
                            self.insert(item);
                        } else {
                            self.error(&event, "input_too_long", "item");
                        }
                    } else {
                        self.prepare(event, Change::Insert(item), 0)?;
                    }
                } else {
                    self.error(&event, "invalid_conversation_item", "item");
                }
            }
            "conversation.item.retrieve" => {
                if let Some(item) = self.history.items.iter().find(|i| i.id == key) {
                    self.emit(json!({"type":"conversation.item.retrieved","item":item.value}));
                } else {
                    self.error(&event, "item_not_found", "item_id");
                }
            }
            "conversation.item.delete" => {
                if let Some(i) = self
                    .history
                    .items
                    .iter()
                    .position(|i| i.id == key && i.value["type"] == "message")
                {
                    self.history.items.remove(i);
                    self.emit(json!({"type":"conversation.item.deleted","item_id":key}));
                } else {
                    self.error(&event, "item_not_found", "item_id");
                }
            }
            "input_audio_buffer.clear" | "input_audio_buffer.commit"
                if self.models.stt.is_none() =>
            {
                self.error(&event, "invalid_request", "stt");
            }
            "input_audio_buffer.clear" => {
                self.clear_audio();
                self.emit(json!({"type":"input_audio_buffer.cleared"}));
            }
            "input_audio_buffer.commit" => {
                if self.mode == Mode::Game && self.hold.is_none() {
                    return Ok(());
                }
                match self.audio.commit() {
                    Ok(pcm) => {
                        let next = self.capture(pcm, false);
                        if at == 0 {
                            self.dispatch(next, 0)?;
                        } else {
                            self.waiting.insert(at, next);
                        }
                    }
                    Err(code) => {
                        self.speech = None;
                        self.hold = None;
                        if self.mode == Mode::Public {
                            self.waiting
                                .insert(at, Input::Refused("input_audio_transcription_failed"));
                        }
                        self.error(&event, code, "audio");
                    }
                }
                self.stop_listening();
            }
            "response.create" => {
                if let Some(code) = self
                    .failed_input
                    .or((!self.failed_outputs.is_empty()).then_some("invalid_conversation_item"))
                    && event["response"].get("input").is_none()
                    && event["response"]["conversation"] != "none"
                {
                    self.error(&event, code, "input");
                } else if self.reply.is_some() {
                    self.error(
                        &event,
                        "conversation_already_has_active_response",
                        "response",
                    );
                } else if self.models.llm.is_none() {
                    self.error(&event, "invalid_request", "llm");
                } else {
                    self.prepare(event, Change::Reply { automatic }, 0)?;
                }
            }
            "boubou.link.accept" if self.mode == Mode::Game => {
                if let Some(item) = self.review.take_if(|item| item["id"] == key) {
                    let item = Item::new(item, self.history.turn);
                    if self.models.llm.is_some() {
                        self.prepare(event, Change::Insert(item), 0)?;
                    } else {
                        self.insert(item);
                    }
                } else {
                    self.error(&event, "invalid_conversation_item", "item_id");
                }
            }
            // A text-only game supplied its own line. The preceding context
            // can leave as a complete turn, just as after a spoken line.
            "boubou.link.end_turn" if self.mode == Mode::Game => self.history.commit_script(),
            "boubou.link.speak" if self.mode == Mode::Game && self.models.tts.is_some() => {
                if let Some(text) = event["text"].as_str().filter(|s| {
                    !s.trim().is_empty() && s.chars().count() <= crate::models::MAX_INPUT_CHARS
                }) {
                    // A scripted line queues behind audio already playing.
                    self.cancel_reply();
                    self.begin_line(text, &event)?;
                } else {
                    self.error(&event, "invalid_request", "text");
                }
            }
            _ => self.error(&event, "invalid_request", "type"),
        }
        Ok(())
    }

    fn append(&mut self, pcm: Vec<i16>, position: usize) -> Result<()> {
        if self.models.stt.is_none() {
            self.error(&Value::Null, "invalid_request", "stt");
            return Ok(());
        }
        if self.mode == Mode::Game && self.hold.is_none() {
            return Ok(());
        }
        let boundary = self.audio.append(pcm, &self.settings, self.models);
        // During replay the client may have already cleared, refused or
        // committed these samples. Only that command can end this capture.
        if boundary.is_none() {
            match self
                .waiting
                .range(position..)
                .find(|i| i.capture_boundary(&self.settings))
            {
                Some(Input::Rejected(..)) => {
                    self.waiting
                        .insert(position, Input::Refused("input_audio_transcription_failed"));
                    return Ok(());
                }
                Some(Input::Event(e)) if e["type"] != "session.update" => return Ok(()),
                _ => (),
            }
        }
        if self.checking.is_none() && (self.settings.detect.is_some() || boundary.is_some()) {
            self.waiting.insert(position, Input::Listening);
        }
        if boundary.is_some() {
            self.checking = None;
        }
        self.listen(boundary)
    }

    fn listen(&mut self, mut boundary: Option<Boundary>) -> Result<()> {
        while self.checking.is_none() {
            let Some(event) = boundary
                .take()
                .or_else(|| self.audio.next(self.models, self.settings.detect.as_ref()?))
            else {
                break;
            };
            match event {
                Boundary::Check(binding, input) => {
                    let ticket = self.jobs.submit(Work::Detect(binding, input))?;
                    self.checking = Some((ticket, binding));
                }
                Boundary::Start(at) => {
                    let item = self.history.item_id();
                    self.emit(json!({"type":"input_audio_buffer.speech_started","item_id":item,"audio_start_ms":at}));
                    self.speech = Some(item);
                    if self.settings.detect.as_ref().unwrap().interrupt_response {
                        self.interrupt()?;
                    }
                }
                Boundary::End(at, samples) => {
                    self.emit(json!({"type":"input_audio_buffer.speech_stopped","item_id":self.speech,"audio_end_ms":at}));
                    self.commit(
                        samples,
                        self.settings.detect.as_ref().unwrap().create_response,
                    )?;
                }
                Boundary::Overflow(at) => {
                    self.input(Input::Refused("audio_too_long"))?;
                    self.stop_speech(at);
                    self.error(&Value::Null, "audio_too_long", "audio");
                }
            }
        }
        if self.checking.is_none() {
            self.stop_listening();
        }
        Ok(())
    }

    fn stop_speech(&mut self, at: u64) {
        if let Some(item) = self.speech.take() {
            self.emit(json!({"type":"input_audio_buffer.speech_stopped","item_id":item,"audio_end_ms":at}));
        }
    }

    fn invalidate_audio(&mut self) {
        self.stop_listening();
        let at = self.audio.invalidate(self.settings.detect.is_some());
        self.stop_speech(at);
    }

    fn commit(&mut self, pcm: Vec<i16>, create: bool) -> Result<()> {
        let next = self.capture(pcm, create);
        self.input(next)
    }

    fn capture(&mut self, pcm: Vec<i16>, create: bool) -> Input {
        let item = self.speech.take().unwrap_or_else(|| self.history.item_id());
        let mut receipt = json!({"type":"input_audio_buffer.committed","item_id":item});
        if let Some(hold) = self.hold.take() {
            receipt["boubou_hold"] = hold.into();
        }
        self.emit(receipt);
        if self.mode == Mode::Public {
            self.emit(json!({"type":"conversation.item.created","item":audio_item(&item,"")}));
        }
        Input::Transcribe {
            item,
            pcm,
            language: self.settings.language.clone(),
            reply: if create {
                ReplyMode::Automatic
            } else {
                ReplyMode::Manual
            },
        }
    }

    fn prepare(&mut self, event: Value, change: Change, skip: usize) -> Result<()> {
        let scope = if matches!(change, Change::Reply { .. }) {
            "response"
        } else {
            "session"
        };
        let options = if matches!(change, Change::Insert(_)) {
            json!({})
        } else {
            event.get(scope).cloned().unwrap_or_else(|| json!({}))
        };
        let settings =
            match self
                .settings
                .change(&options, self.models, scope == "response", self.mode)
            {
                Ok(settings) => settings,
                Err(field) => {
                    self.error(&event, "invalid_value", &format!("{scope}.{field}"));
                    return Ok(());
                }
            };
        if settings.voice != self.settings.voice
            && settings
                .voice
                .is_some_and(|voice| self.jobs.missing_voice(voice))
        {
            self.error(
                &event,
                "missing_files",
                &format!("{scope}.audio.output.voice"),
            );
            return Ok(());
        }
        // A settled result may have filled the context. Re-enabling
        // truncation changes no prompt and must still be possible.
        if self.models.llm.is_none()
            || updates_only(&event, "audio")
            || updates_only(&event, "truncation")
        {
            self.apply(settings, &options);
            return Ok(());
        }
        let mut skip = skip;
        let messages = if let Some(items) = options["input"].as_array() {
            let Some(input) = items.iter().map(message).collect::<Option<Vec<_>>>() else {
                self.error(&event, "invalid_value", "response.input");
                return Ok(());
            };
            input
        } else if options["conversation"] == "none" {
            vec![]
        } else {
            let extra = if let Change::Insert(item) = &change {
                Some(item)
            } else {
                None
            };
            if self.mode == Mode::Game && !matches!(change, Change::Settings) {
                skip = skip.max(self.history.staged_trim());
            }
            self.history.messages(skip, extra)
        };
        let mut prompt = settings.prompt(messages);
        // A game sends the offers and reply limit on response.create.
        if self.mode == Mode::Game && matches!(change, Change::Insert(_)) {
            prompt.max_tokens = 1;
        }
        let ticket = self.jobs.submit(Work::Count(prompt.clone()))?;
        self.preparing = Some(Preparation {
            ticket,
            stale: false,
            event,
            settings,
            change,
            prompt,
            skip,
        });
        Ok(())
    }

    fn counted(&mut self, plan: Preparation, tokens: Option<usize>) -> Result<()> {
        if plan.stale {
            return self.prepare(plan.event, plan.change, 0);
        }
        let Preparation {
            event,
            settings,
            change,
            mut prompt,
            skip,
            ..
        } = plan;
        let fits = match (tokens.filter(|&n| prompt.fits(n)), &change) {
            (None, _) => false,
            (Some(_), Change::Insert(item)) => self.history.fits(skip, item.bytes),
            (Some(n), Change::Reply { .. }) if settings.budget.output.is_none() => {
                // The resolved limit may need more digits than the one-token reservation.
                prompt.max_tokens = settings.budget.total - n as u32;
                prompt.request(false)?.is_some()
            }
            _ => true,
        };
        if !fits {
            let inherited = event["response"].get("input").is_none()
                && event["response"]["conversation"] != "none";
            if inherited
                && settings.trim
                && (self.mode == Mode::Game || !matches!(change, Change::Settings))
                && let Some(next) = self.history.trim_to(skip)
                && (next < self.history.items.len() || !matches!(change, Change::Reply { .. }))
            {
                return self.prepare(event, change, next);
            }
            // An unanswered spoken turn is still committed. Let a later
            // input trim it, without deleting anything on this refusal.
            if inherited
                && matches!(change, Change::Reply { .. })
                && self.mode == Mode::Public
                && self.history.items.last().is_some_and(|i| {
                    i.turn == self.history.turn && i.value["content"][0]["type"] == "input_audio"
                })
            {
                self.history.turn += 1;
            }
            self.error(
                &event,
                "input_too_long",
                match change {
                    Change::Settings => "session.context_budget",
                    Change::Insert(_) => "item",
                    Change::Reply { .. } => "response",
                },
            );
            return Ok(());
        };
        // Do not discard an older turn to make room for game state or
        // held speech the app can still withdraw before response.create.
        if self.mode == Mode::Game
            && let Change::Insert(mut item) = change
        {
            item.trim_before = self
                .history
                .items
                .get(skip)
                .map_or(self.history.turn, |i| i.turn);
            self.insert(item);
            return Ok(());
        }
        self.trim_history(skip);
        match change {
            Change::Settings => self.apply(settings, &event["session"]),
            Change::Insert(value) => self.insert(value),
            Change::Reply { .. } => self.generate(settings, prompt, &event["response"])?,
        }
        Ok(())
    }

    fn trim_history(&mut self, skip: usize) {
        let removed: Vec<_> = self.history.items.drain(..skip).collect();
        if self.mode == Mode::Public {
            for item in removed {
                self.emit(json!({"type":"conversation.item.deleted","item_id":item.id}));
            }
        }
    }

    // Never remove a turn still receiving an answer, or anything on refusal.
    fn admit_history(&mut self, bytes: usize, active: Option<u64>) -> bool {
        let mut skip = 0;
        while !self.history.fits(skip, bytes) {
            let Some(next) = self.history.trim_to(skip) else {
                return false;
            };
            if !self.settings.trim || active == Some(self.history.items[skip].turn) {
                return false;
            }
            skip = next;
        }
        self.trim_history(skip);
        true
    }

    fn apply(&mut self, settings: Settings, requested: &Value) {
        if self.settings.resets_input(requested) {
            self.clear_audio();
        } else if let Some(vad) = &settings.detect {
            self.audio.trim_idle(vad);
        }
        self.settings = settings;
        let mut updated = if self.mode == Mode::Game {
            json!({
                "decision_turns_confirmed":true,
                "exact_instructions_confirmed":true,"app_reply_length_confirmed":true,
                "max_output_tokens_confirmed":self.models.llm.is_some(),"host_deadlines_confirmed":true,
                "long_reply_confirmed":{"maximum_characters":crate::models::MAX_INPUT_CHARS},
                "reply_language_confirmed":true
            })
        } else {
            json!({})
        };
        updated["type"] = "session.updated".into();
        updated["session"] = self.describe();
        if let Some(model) = self.models.llm
            && requested.get("context_budget").is_some()
        {
            updated["context_budget_confirmed"] = json!({
                "total_tokens":self.settings.budget.total,"maximum_tokens":model.context_tokens
            });
        }
        self.emit(updated);
    }

    fn insert(&mut self, item: Item) {
        self.emit(json!({"type":"conversation.item.created","item":item.value}));
        if item.value["type"] == "function_call_output"
            && let Some(call) = item.value["call_id"].as_str()
        {
            self.failed_outputs.remove(call);
        } else if item.value["role"] == "user" {
            self.failed_input = None;
        }
        if self.models.llm.is_some() {
            self.history.insert(item);
        }
    }

    // A reply uses the latest session controls without answering any later
    // turns. Process any buffered waveform before changing how to read it.
    fn next_command(&self) -> usize {
        if matches!(self.waiting.front(), Some(Input::Auto)) {
            let mut capture = None;
            for (at, input) in self.waiting.iter().enumerate() {
                match input {
                    Input::Event(e) if e["type"] == "session.update" => {
                        if self.waiting.get(1).is_some_and(Input::edit) {
                            return 1;
                        }
                        // Keep earlier reads and deletions of committed items in order.
                        // An edit of the next utterance must wait for its transcript.
                        if let Some(edit) = self
                            .waiting
                            .iter()
                            .take(at)
                            .take_while(
                                |i| !matches!(i, Input::Event(v) if v["type"] == "response.create"),
                            )
                            .position(|i| i.targets_committed_item(&self.history))
                        {
                            return edit;
                        }
                        return if e["session"]["audio"].get("input").is_some() {
                            capture.unwrap_or(at)
                        } else {
                            at
                        };
                    }
                    i if matches!(i, Input::Audio(_) | Input::Listening)
                        || i.capture_boundary(&self.settings) =>
                    {
                        capture.get_or_insert(at);
                    }
                    _ => (),
                }
            }
        }
        0
    }

    fn receive(&mut self, (id, part): Update) -> Result<()> {
        if let Some((_, binding)) = self.checking.take_if(|(ticket, _)| ticket.owns(&id)) {
            if let ResultPart::Scores(state, scores) = part {
                let boundary = self.audio.scored(binding, state, scores);
                return self.listen(boundary);
            }
            self.input(Input::Refused("input_audio_transcription_failed"))?;
            self.invalidate_audio();
            let code = if matches!(part, ResultPart::Capacity) {
                "insufficient_capacity"
            } else {
                "inference_failed"
            };
            self.error(
                &Value::Null,
                code,
                if binding.turn_completion {
                    "turn"
                } else {
                    "vad"
                },
            );
        } else if let Some(active) = self.recognition.take_if(|r| r.ticket.owns(&id)) {
            let item = active.item;
            if let ResultPart::Transcript(text) = &part
                && !text.trim().is_empty()
            {
                let value = audio_item(&item, text);
                if self.mode == Mode::Public
                    && self.models.llm.is_some()
                    && !self
                        .admit_history(Item::cost(&value), self.reply.as_ref().and_then(|r| r.turn))
                {
                    self.failed_input = Some("input_audio_transcription_failed");
                    self.emit(json!({"type":"conversation.item.input_audio_transcription.failed","item_id":item,"content_index":0,
                        "error":{"code":"input_too_long","message":"The conversation is full."}}));
                    return Ok(());
                }
                self.emit(json!({"type":"conversation.item.input_audio_transcription.completed","item_id":item,"content_index":0,"transcript":text}));
                if self.mode == Mode::Game {
                    self.review = Some(value);
                } else {
                    if self.models.llm.is_some() {
                        self.history.items.push(Item::new(value, self.history.turn));
                    }
                    self.failed_input = None;
                    if active.reply == ReplyMode::Automatic {
                        let edits = self.waiting.iter().take_while(|i| i.edit()).count();
                        self.waiting.insert(edits, Input::Auto);
                    }
                }
            } else {
                // A passive false start must not invalidate a committed question.
                // A requested reply must not silently answer the previous turn.
                if active.reply == ReplyMode::Manual
                    || self
                        .waiting
                        .iter()
                        .any(|i| matches!(i, Input::Event(v) if v["type"] == "response.create"))
                {
                    self.failed_input = Some("input_audio_transcription_failed");
                }
                let error = if matches!(part, ResultPart::Capacity) {
                    json!({"code":"insufficient_capacity","message":"Not enough memory for transcription."})
                } else {
                    json!({"code":"transcription_failed","message":"No transcript available."})
                };
                self.emit(json!({"type":"conversation.item.input_audio_transcription.failed","item_id":item,"content_index":0,
                    "error":error}));
            }
        } else if let Some(prep) = self.preparing.take_if(|p| p.ticket.owns(&id)) {
            if let ResultPart::Count(n) = part {
                self.counted(prep, n)?;
            } else if let ResultPart::Capacity = part {
                let param = if prep.event["session"].get("context_budget").is_some() {
                    "session.context_budget.total_tokens"
                } else {
                    "llm"
                };
                self.error(&prep.event, "insufficient_capacity", param);
            } else {
                self.error(&prep.event, "inference_failed", "llm");
            }
        } else if let Some(reply) = self.reply.take_if(|r| r.owns(&id)) {
            self.progress(reply, part)?;
        }
        Ok(())
    }

    fn truncate(&mut self, event: &Value) -> Result<()> {
        if event.get("content_index").is_some_and(|i| i != 0) {
            self.error(event, "invalid_value", "content_index");
            return Ok(());
        }
        let item = event["item_id"].as_str().unwrap_or_default();
        let Some(ms) = event["audio_end_ms"].as_u64() else {
            self.error(event, "invalid_value", "audio_end_ms");
            return Ok(());
        };
        if let Some(reply) = self
            .reply
            .as_mut()
            .filter(|r| r.item == item && r.settings.audio)
        {
            reply.heard = Some(ms);
        } else if let Some(changed) = self.history.truncate(
            item,
            ms,
            &mut self.queued_until,
            self.mode == Mode::Public && self.speech.is_none(),
        ) {
            // Invalidate only work which saw a different conversation prefix.
            if changed && self.reply.as_ref().is_some_and(|r| r.uses_history) {
                self.cancel_reply();
            }
            if changed {
                self.recount()?;
            }
        } else {
            self.error(event, "item_not_found", "item_id");
            return Ok(());
        }
        self.emit(json!({"type":"conversation.item.truncated","item_id":item,"content_index":0,"audio_end_ms":ms}));
        Ok(())
    }
}

fn audio_item(id: &str, text: &str) -> Value {
    json!({"id":id,"type":"message","role":"user","content":[{"type":"input_audio","transcript":text}]})
}

fn message(item: &Value) -> Option<Value> {
    let role = item["role"].as_str()?;
    let parts = item["content"].as_array()?;
    let part = parts.first()?;
    let text = part["text"].as_str()?;
    (item["type"] == "message"
        && matches!(role, "user" | "assistant" | "system")
        && parts.len() == 1
        && matches!(
            part["type"].as_str()?,
            "input_text" | "output_text" | "text"
        )
        && !text.trim().is_empty())
    .then(|| json!({"role":role,"content":text}))
}

#[cfg(test)]
mod tests;
