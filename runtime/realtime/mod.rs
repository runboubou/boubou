//! One ordered conversation. Only this owner consumes commands and worker
//! results. Its event loop performs no blocking model or network I/O.
mod api;
mod audio;
mod control;
mod history;
mod input;
mod items;
mod jobs;
mod prepare;
mod preview;
mod reply;
mod settings;

#[cfg(any(test, feature = "test-support"))]
pub mod test_support;

pub use api::*;
pub use items::{Item, Response};
pub use settings::{Description, Update};

use crate::{
    Runtime,
    generation::{Finish, Prompt},
    models::{
        cache::Verified,
        catalog::{Bound, Detector, Selection},
    },
};
use anyhow::{Result, ensure};
use audio::{Boundary, Buffer};
use history::History;
use items::Say;
use jobs::{Jobs, ResultPart, Ticket, Work};
use prepare::{Change, Preparation};
use preview::Preview;
use reply::Reply;
use serde_json::{Value, json};
use settings::Settings;
use std::{
    cell::RefCell,
    collections::VecDeque,
    hash::{BuildHasher, RandomState},
    sync::atomic::{AtomicU64, Ordering},
    sync::{Arc, LazyLock},
    time::{Duration, Instant},
};

/// Total encoded input waiting behind earlier operations.
pub const MAX_QUEUED_BYTES: usize = 4 << 20;

pub struct Session(RefCell<State>);

impl Runtime {
    pub fn open(&self, selection: Selection, check: &dyn Fn() -> Result<()>) -> Result<Session> {
        self.open_with(selection, &Verified::default(), check)
    }

    pub(crate) fn open_with(
        &self,
        selection: Selection,
        verified: &Verified,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Session> {
        ensure!(selection.models().next().is_some(), "Select a model");
        let executor = self.session_workers(&selection, verified, check)?;
        let jobs = Jobs::start(executor, selection.clone())?;
        Ok(Session::new(selection, jobs))
    }
}

fn id(prefix: &str) -> String {
    // A host restart must not recreate an old position at the same count.
    static INSTANCE: LazyLock<u64> =
        LazyLock::new(|| RandomState::new().hash_one(std::process::id()));
    static NEXT: AtomicU64 = AtomicU64::new(1);
    format!(
        "{prefix}_{:x}_{:x}",
        *INSTANCE,
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

struct Request {
    id: Option<String>,
    command: Command,
    bytes: usize,
    defaults: Option<Arc<Settings>>,
}

impl Request {
    fn user_write(&self) -> bool {
        match &self.command {
            Command::Record { item, .. } => item.is_user(),
            Command::Reply(r) => r.user_text.is_some(),
            Command::Invalid {
                input: InvalidInput::User,
                ..
            } => true,
            _ => false,
        }
    }

    fn after(&self, models: &Selection) -> Option<&str> {
        match &self.command {
            Command::Record { after, .. } | Command::Delete { after, .. } => after.as_deref(),
            // Without STT there is no audio turn to guard or discard.
            Command::Commit { after } if models.stt.is_some() => after.as_deref(),
            Command::Reply(response) => response.after.as_deref(),
            _ => None,
        }
    }
}

enum Input {
    Request(Request),
    // Reserve the capture's place while scoring. A later rejection must
    // leave a failure here unless detection produces a complete turn.
    Listening { damaged: bool },
    Failed(&'static str, Option<Discard>),
    Capture(Capture),
    Auto(u64),
}

// The first rejected chunk can stop active speech. The last rejection
// determines whether the buffer is clear or invalid until the next commit.
struct Discard {
    first: InvalidInput,
    last: Option<InvalidInput>,
}

#[derive(PartialEq)]
enum ReplyMode {
    Manual,
    Automatic,
    Passive,
    Standalone,
}

impl ReplyMode {
    fn interrupt(&mut self) {
        if *self == Self::Automatic {
            *self = Self::Passive;
        }
    }
}

struct Capture {
    bytes: usize,
    request: Option<String>,
    item: String,
    pcm: Vec<i16>,
    language: Option<String>,
    trim: bool,
    reply: ReplyMode,
}

struct Recognition {
    ticket: Ticket,
    capture: Capture,
}

struct State {
    id: String,
    position: String,
    models: Selection,
    settings: Arc<Settings>,
    history: History,
    audio: Buffer,
    checking: Option<(Ticket, Bound<Detector>)>,
    speech: Option<String>,
    preview: Option<Preview>,
    recognition: Option<Recognition>,
    failed_input: Option<&'static str>,
    preparing: Option<Preparation>,
    reply: Option<Reply>,
    waiting: VecDeque<Input>,
    events: VecDeque<Event>,
    // Tickets above cancel before the worker channels close.
    jobs: Jobs,
}

impl Session {
    /// Validate setup and preview the effective public parameters before acquiring models.
    pub fn validate(
        mut models: Selection,
        update: &Update,
    ) -> Result<(Selection, Value), InvalidSetting> {
        let settings = Settings::new(&models).change(update, &models, None)?;
        let mut session = models.fields();
        settings.write_parameters(&models, &mut session);
        models.budget = settings.budget;
        models.tts = settings.voice;
        Ok((models, session))
    }

    fn new(mut models: Selection, jobs: Jobs) -> Self {
        if models.stt.is_some() {
            models
                .vad
                .get_or_insert(Bound::builtin(&crate::models::catalog::EARSHOT));
        }
        let mut state = State {
            id: id("session"),
            position: id("p"),
            settings: Settings::new(&models).into(),
            models,
            history: History::default(),
            jobs,
            audio: Buffer::default(),
            checking: None,
            speech: None,
            preview: None,
            recognition: None,
            failed_input: None,
            preparing: None,
            reply: None,
            waiting: VecDeque::new(),
            events: VecDeque::new(),
        };
        state.emit(None, Output::Opened(state.describe()));
        Self(RefCell::new(state))
    }

    pub fn position(&self) -> String {
        self.0.borrow().position.clone()
    }

    pub fn send(&self, request: Option<String>, command: Command) -> Result<()> {
        self.send_sized(request, command, 0)
    }

    /// Charge the bytes received on a bounded transport while this request waits.
    pub fn send_sized(
        &self,
        request: Option<String>,
        command: Command,
        bytes: usize,
    ) -> Result<()> {
        self.0.borrow_mut().input(Input::Request(Request {
            id: request,
            command,
            bytes,
            defaults: None,
        }))
    }

    pub fn read(&self) -> Result<Option<Event>> {
        self.poll(true)
    }

    /// Consume an already ordered event while the player cannot take more
    /// PCM. Leave inference results on the bounded worker channel.
    pub fn poll_queued(&self) -> Result<Option<Event>> {
        let ready = self
            .0
            .borrow()
            .events
            .front()
            .is_some_and(|event| !matches!(event.kind, Output::Audio { .. }));
        self.poll(ready)
    }

    /// Detection and interruption continue even when the reader cannot
    /// consume another event. Worker channels apply backpressure to output.
    pub fn poll(&self, output_ready: bool) -> Result<Option<Event>> {
        let mut state = self.0.borrow_mut();
        while let Ok(update) = state.jobs.detections.try_recv() {
            state.check_reader()?;
            state.receive(update)?;
        }
        state.drain_audio(false)?;
        if !output_ready {
            // A final waiting for the last speculative step can start even
            // when a full player prevents delivery of its result.
            if state.waiting.front().is_some_and(Input::recognition) {
                state.dispatch_next()?;
            }
            state.preview_input();
            return Ok(None);
        }
        loop {
            if let Some(event) = state.events.pop_front() {
                if let Output::Delta {
                    audio: false,
                    text,
                    response_id,
                    ..
                } = &event.kind
                    && let Some(reply) = state.reply.as_mut().filter(|r| r.info.id == *response_id)
                {
                    reply.sent += text.len();
                }
                return Ok(Some(event));
            }
            if let Some(reply) = state.reply.take_if(|r| r.ready()) {
                state.complete(reply);
                continue;
            }
            if state.dispatch_next()? {
                continue;
            }
            state.preview_input();
            if let Some(event) = state.interim() {
                return Ok(Some(event));
            }
            match state.jobs.results.try_recv() {
                Ok(result) => state.receive(result)?,
                Err(std::sync::mpsc::TryRecvError::Empty) => return Ok(None),
                Err(_) => anyhow::bail!("Inference jobs stopped"),
            }
        }
    }
}

impl State {
    fn describe(&self) -> Description {
        Description {
            id: self.id.clone(),
            position: self.position.clone(),
            models: self.models.clone(),
            settings: self.settings.clone(),
        }
    }

    fn emit(&mut self, request: Option<String>, kind: Output) {
        self.events.push_back(Event { request, kind });
    }

    fn advance(&mut self) -> String {
        self.position = id("p");
        self.position.clone()
    }

    fn stale(&self, after: Option<&str>) -> bool {
        after.is_some_and(|value| value != self.position)
    }

    fn refuse(&mut self, request: Option<String>, code: &'static str, field: &str) {
        self.emit(
            request,
            Output::Refused {
                code,
                field: field.into(),
                range: None,
            },
        );
    }

    fn check_reader(&self) -> Result<()> {
        // A single admission or completion may evict hundreds of old items.
        // Charge their bytes without treating each as a new client request.
        let mut count = 0;
        let mut bytes = 0;
        for event in &self.events {
            if event.request.is_some() || !matches!(event.kind, Output::Deleted { .. }) {
                count += 1;
            }
            bytes += event.feedback_bytes(&self.settings);
            ensure!(
                count < 256 && bytes < MAX_QUEUED_BYTES,
                "Client stopped reading"
            );
        }
        Ok(())
    }

    fn dispatch_next(&mut self) -> Result<bool> {
        let at = self.next_command();
        if self.waiting.get(at).is_some_and(|next| !self.blocked(next))
            && let Some(next) = self.waiting.remove(at)
        {
            self.dispatch(next, at)?;
            if at > 0 {
                self.coalesce_failures();
            }
            return Ok(true);
        }
        Ok(false)
    }

    fn dispatch(&mut self, input: Input, at: usize) -> Result<()> {
        let request = match input {
            Input::Listening { .. } => unreachable!("pending capture blocks dispatch"),
            Input::Failed(code, Some(discard)) => {
                self.barrier(at, code);
                self.discard_audio(discard.first);
                if let Some(last) = discard.last {
                    self.discard_audio(last);
                }
                return Ok(());
            }
            Input::Failed(code, None) => {
                self.failed_input = Some(code);
                return Ok(());
            }
            Input::Capture(capture) => {
                self.recognize(capture);
                return Ok(());
            }
            Input::Auto(turn) => {
                if self.history.unanswered == Some(turn) {
                    self.begin_reply(None, Response::default(), Some(turn), 0, None);
                }
                return Ok(());
            }
            Input::Request(request) => request,
        };
        // Only a successful new user write may remove the failure barrier.
        // Keep it in place if validation, counting or dispatch refuses.
        if request.user_write() {
            self.failed_input = Some("invalid_conversation_item");
        }
        if self.stale(request.after(&self.models)) {
            if matches!(request.command, Command::Commit { .. }) {
                self.clear_audio();
                self.barrier(at, "input_audio_transcription_failed");
            }
            self.refuse(request.id, "stale_position", "after");
            return Ok(());
        }
        let Request {
            id, command, bytes, ..
        } = request;
        let prior = request.defaults.as_deref();
        match command {
            Command::Update(update) => {
                // An update may pass queued requests to refresh automatic offers.
                // Bind those requests once, before the first such update.
                for pending in self.waiting.range_mut(..at) {
                    if let Input::Request(req) = pending {
                        req.defaults.get_or_insert_with(|| self.settings.clone());
                    }
                }
                self.update(id, update, bytes)
            }
            Command::Append(pcm) => self.append(pcm, at)?,
            Command::Clear | Command::Commit { .. } | Command::Transcribe(_)
                if self.models.stt.is_none() =>
            {
                self.refuse(id, "invalid_request", "stt");
            }
            Command::Clear => {
                self.clear_audio();
                self.emit(id, Output::Cleared);
            }
            Command::Commit { .. } => self.manual(id, at, prior, bytes),
            Command::Transcribe(pcm) => {
                let defaults = prior.unwrap_or(&self.settings);
                match audio::clip(pcm, defaults.input_rate) {
                    Ok(pcm) => self.recognize(Capture {
                        request: id,
                        bytes: bytes.max(std::mem::size_of_val(pcm.as_slice())),
                        item: self.history.item_id(),
                        pcm,
                        language: defaults.language.clone(),
                        trim: defaults.trim,
                        reply: ReplyMode::Standalone,
                    }),
                    Err(code) => {
                        self.discard_clip(id.as_ref());
                        self.refuse(id, code, "audio");
                    }
                }
            }
            Command::Record { item, after } => self.record(id, item, after, bytes, prior),
            Command::Retrieve(item_id) => {
                if let Some(entry) = self.history.items.iter().find(|i| i.item.id == item_id) {
                    self.emit(id, Output::Retrieved(entry.item.clone()));
                } else {
                    self.refuse(id, "item_not_found", "item_id");
                }
            }
            Command::Delete { item_id, .. } => {
                if let Some(at) = self.history.items.iter().position(|i| i.item.id == item_id) {
                    self.history.remove(at);
                    let position = self.advance();
                    self.emit(id, Output::Deleted { item_id, position });
                } else {
                    self.refuse(id, "item_not_found", "item_id");
                }
            }
            Command::Reply(response) => self.begin_reply(id, response, None, bytes, prior),
            Command::Say { response_id, text } => self.say(id, Some(response_id), Ok(text)),
            Command::Invalid {
                input: InvalidInput::Say(target),
                ..
            } => self.say(id, target, Err(())),
            Command::Playback {
                item_id,
                heard,
                stopped,
            } => self.playback(id, item_id, heard, stopped.unwrap_or(false)),
            Command::Invalid { field, input } => {
                if self.models.stt.is_some()
                    && matches!(input, InvalidInput::Append | InvalidInput::Commit)
                {
                    self.barrier(at, "input_audio_transcription_failed");
                    self.discard_audio(input);
                }
                self.refuse(id, "invalid_request", &field);
            }
            Command::Cancel { target, stopped } => self.cancel(
                id,
                target.as_ref(),
                stopped.unwrap_or(self.settings.detect.is_none() || self.speech.is_none()),
            ),
        }
        Ok(())
    }

    fn receive(&mut self, (id, part): jobs::Update) -> Result<()> {
        if let Some((_, binding)) = self.checking.take_if(|(ticket, _)| ticket.owns(&id)) {
            if let ResultPart::Scores(state, scores) = part {
                let boundary = self.audio.scored(&binding, state, scores);
                return self.listen(boundary);
            }
            self.input(Input::Failed("input_audio_transcription_failed", None))?;
            self.invalidate_audio();
            self.refuse(
                None,
                part.failure(),
                if binding.turn_completion {
                    "turn"
                } else {
                    "vad"
                },
            );
        } else if let Some(preview) = self.preview.as_mut().filter(|p| p.owns(&id)) {
            preview.receive(part);
        } else if let Some(active) = self.recognition.take_if(|r| r.ticket.owns(&id)) {
            self.transcribed(active.capture, part);
        } else if let Some(prep) = self.preparing.take_if(|p| p.ticket.owns(&id)) {
            self.counted(prep, part)?;
        } else if let Some(reply) = self.reply.take_if(|r| r.owns(&id)) {
            self.progress(reply, &id, part);
        }
        Ok(())
    }
}

impl Event {
    // A blocked reader can keep sending commands. Bound its correlated
    // feedback, including copied item contents and repeated request IDs.
    fn feedback_bytes(&self, current: &Arc<Settings>) -> usize {
        self.request.as_ref().map_or(0, String::len)
            + match &self.kind {
                Output::Refused { field, .. } => field.len(),
                Output::Recorded { item, .. } | Output::Retrieved(item) => item.bytes(),
                // The active settings already belong to the session. Only a
                // superseded snapshot keeps extra prompt data alive.
                Output::Opened(s) | Output::Updated(s) if Arc::ptr_eq(&s.settings, current) => {
                    s.id.len() + s.position.len()
                }
                Output::Opened(s) | Output::Updated(s) => serde_json::to_vec(s).unwrap().len(),
                Output::Truncated { item_id, text, .. } => item_id.len() + text.len(),
                Output::Transcript {
                    item_id,
                    text,
                    language,
                    ..
                } => item_id.len() + text.len() + language.as_ref().map_or(0, String::len),
                Output::Deleted { item_id, .. } => item_id.len(),
                Output::Delta { text, .. } => text.len(),
                Output::Audio { pcm, .. } => std::mem::size_of_val(pcm.as_slice()),
                Output::Created(info) => serde_json::to_vec(&info.metadata).unwrap().len(),
                Output::Done {
                    text,
                    calls,
                    response,
                    ..
                } => {
                    text.len()
                        + serde_json::to_vec(&response.metadata).unwrap().len()
                        + serde_json::to_vec(calls).unwrap().len()
                }
                _ => 0,
            }
    }
}

impl ResultPart {
    fn failure(&self) -> &'static str {
        match self {
            Self::Capacity => "insufficient_capacity",
            Self::MissingFiles => "missing_files",
            Self::Busy => "busy",
            Self::Incompatible => "unsupported_model",
            _ => "inference_failed",
        }
    }
}

#[cfg(test)]
mod tests;
