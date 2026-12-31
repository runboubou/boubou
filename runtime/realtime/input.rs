//! Capture can advance past a running reply. Its boundaries keep their
//! original place among edits, including while the detector is busy.
use super::*;

const TRANSCRIPTION_FAILED: &str = "input_audio_transcription_failed";

impl Input {
    fn command(&self) -> Option<&Command> {
        if let Self::Request(request) = self {
            Some(&request.command)
        } else {
            None
        }
    }

    fn rejects_audio(&self) -> bool {
        matches!(self, Self::Failed(_, Some(_)))
            || matches!(
                self.command(),
                Some(Command::Invalid {
                    input: InvalidInput::Append | InvalidInput::Commit,
                    ..
                })
            )
    }

    fn audio(&self) -> bool {
        matches!(self.command(), Some(Command::Append(_)))
    }

    fn listening(&self) -> bool {
        matches!(self, Self::Listening { .. })
    }

    fn pending_audio(&self) -> bool {
        self.listening() || self.audio()
    }

    pub(super) fn recognition(&self) -> bool {
        matches!(self, Input::Capture(_)) || matches!(self.command(), Some(Command::Transcribe(_)))
    }

    fn capture_boundary(&self, settings: &Settings) -> bool {
        match self.command() {
            Some(Command::Commit { .. } | Command::Clear) => true,
            Some(Command::Update(edit)) => edit.resets_input(settings),
            _ => self.rejects_audio(),
        }
    }

    fn targets_committed_item(&self, history: &History) -> bool {
        match self.command() {
            Some(Command::Delete { item_id, .. } | Command::Retrieve(item_id)) => {
                history.contains(item_id)
            }
            _ => false,
        }
    }

    fn edit(&self) -> bool {
        matches!(
            self.command(),
            Some(
                Command::Update(_)
                    | Command::Record { .. }
                    | Command::Delete { .. }
                    | Command::Retrieve(_)
                    | Command::Invalid {
                        input: InvalidInput::User,
                        ..
                    }
            )
        )
    }

    fn bytes(&self) -> usize {
        match self {
            Self::Request(req) => match &req.command {
                Command::Transcribe(pcm) | Command::Append(pcm) => {
                    req.bytes.max(std::mem::size_of_val(pcm.as_slice()))
                }
                _ => req.bytes,
            },
            Self::Capture(c) => c.bytes,
            _ => 0,
        }
    }
}

impl Session {
    /// A transport rejected new words before submission. Keep later bare
    /// replies from answering an older question, even if it is still pending.
    pub fn reject_user_input(&self) {
        let mut state = self.0.borrow_mut();
        let at = state.waiting.len();
        state.barrier(at, "invalid_conversation_item");
    }

    /// A durable sender can keep a request until there is room. Control
    /// commands bypass the waiting queue.
    pub fn can_queue(&self, bytes: usize) -> bool {
        let state = self.0.borrow();
        let (slot, remaining) = state.queue_room(false);
        slot && bytes <= remaining && state.check_reader().is_ok()
    }
}

impl State {
    pub(super) fn blocked(&self, input: &Input) -> bool {
        if self.preparing.is_some()
            || self.recognition.is_some()
            || (input.recognition() && self.advancing())
            || input.listening()
            || (input.audio() && self.checking.is_some())
        {
            return true;
        }
        let Some(reply) = &self.reply else {
            return false;
        };
        match input.command() {
            Some(Command::Update(edit)) => !edit.audio_only(),
            Some(Command::Record { .. } | Command::Delete { .. }) => true,
            Some(Command::Reply(r)) => {
                r.isolated
                    || r.user_text.is_some()
                    || r.input.is_some()
                    || (r.needs_input()
                        && self
                            .history
                            .unanswered
                            .is_some_and(|t| Some(t) != reply.turn))
            }
            _ => matches!(input, Input::Auto(_)),
        }
    }

    pub(super) fn can_capture(&self, position: usize) -> bool {
        self.models.stt.is_some()
            && !self.preparing.as_ref().is_some_and(|p| {
                matches!(&p.plan.change, Change::Update(edit) if edit.resets_input(&self.settings))
            })
            && self.waiting.range(..position).all(|i| !i.capture_boundary(&self.settings))
    }

    fn outstanding(&self, id: &str) -> bool {
        self.reply
            .as_ref()
            .is_some_and(|r| r.request.as_deref() == Some(id))
            || self
                .preparing
                .as_ref()
                .is_some_and(|p| p.plan.request.as_deref() == Some(id))
            || self
                .recognition
                .as_ref()
                .is_some_and(|r| r.capture.request.as_deref() == Some(id))
            || self.waiting.iter().any(|i| match i {
                Input::Request(r) => r.id.as_deref() == Some(id),
                Input::Capture(c) => c.request.as_deref() == Some(id),
                _ => false,
            })
            || self.events.iter().any(|e| e.request.as_deref() == Some(id))
    }

    pub(super) fn input(&mut self, input: Input) -> Result<()> {
        self.check_reader()?;
        let mut position = self.waiting.len();
        if let Input::Request(request) = &input {
            if matches!(request.command, Command::Reply(_) | Command::Transcribe(_))
                && request.id.as_deref().is_some_and(|id| self.outstanding(id))
            {
                if request.user_write() {
                    self.barrier(position, "invalid_conversation_item");
                }
                self.refuse(request.id.clone(), "duplicate_request_id", "request_id");
                return Ok(());
            }
            // A refused commit still ends its own clip, in queue order.
            if self.stale(request.after(&self.models)) {
                if request.user_write() {
                    self.barrier(position, "invalid_conversation_item");
                } else if matches!(request.command, Command::Commit { .. }) {
                    self.reject_audio(InvalidInput::Commit);
                }
                self.refuse(request.id.clone(), "stale_position", "after");
                return Ok(());
            }
            match &request.command {
                // Never retain control behind a resize or a blocked writer.
                // Changed playback makes an in-flight count stale.
                // An edit may itself be waiting for the line to end.
                Command::Cancel { .. }
                | Command::Playback { .. }
                | Command::Say { .. }
                | Command::Invalid {
                    input: InvalidInput::Say(_),
                    ..
                } => {
                    return self.dispatch(input, 0);
                }
                Command::Update(edit) if edit.changes_offers(&self.settings) => {
                    // Only a pending automatic reply follows new offers.
                    // An explicit request keeps its original settings.
                    if let Some(auto) = self.preparing.as_ref().and_then(|p| p.plan.automatic()) {
                        self.preparing = None;
                        self.waiting.push_front(Input::Auto(auto));
                        position += 1;
                    }
                }
                _ => (),
            }
        }
        // Clear can cancel pending detection, including a damaged clip.
        // Never reach through a commit or a change of capture settings.
        if matches!(input.command(), Some(Command::Clear))
            && self.settings.detect.is_some()
            && self.can_capture(0)
            && self
                .waiting
                .iter()
                .all(|i| i.rejects_audio() || !i.capture_boundary(&self.settings))
        {
            self.stop_listening();
            self.drain_audio(true)?;
            return self.dispatch(input, 0);
        }
        if self.can_capture(position) {
            match input.command() {
                Some(Command::Append(_))
                    if self
                        .waiting
                        .iter()
                        .rev()
                        .take_while(|i| !i.listening())
                        .all(|i| !i.audio() && (self.checking.is_none() || !i.edit())) =>
                {
                    return self.dispatch(input, position);
                }
                Some(Command::Update(edit))
                    if edit.audio_only()
                        && edit.resets_input(&self.settings)
                        && self.waiting.len() == 1
                        && self.waiting.front().is_some_and(Input::listening)
                        && !self.audio.may_end(&self.models)
                        && !self.blocked(&input) =>
                {
                    return self.dispatch(input, 0);
                }
                Some(Command::Clear) => {
                    self.take_appends(false);
                    return self.dispatch(input, 0);
                }
                _ if input.rejects_audio() && self.settings.detect.is_some() => {
                    self.fail_pending_audio(true);
                    position = self.waiting.len();
                }
                Some(Command::Commit { .. }) => {
                    // Check admission before taking the samples away from a
                    // reply waiting on detection. A commit absorbs queued PCM.
                    let (slot, remaining) = self.queue_room(true);
                    if !slot || input.bytes() > remaining {
                        self.enqueue(input, position);
                        return Ok(());
                    }
                    self.stop_listening();
                    self.take_appends(true);
                    position = self.waiting.len();
                }
                _ => (),
            }
        }
        if !self.blocked(&input) && self.waiting.is_empty() {
            return self.dispatch(input, 0);
        }
        if matches!(input, Input::Capture(_) | Input::Failed(..))
            && let Some(at) = self.waiting.iter().position(Input::listening)
        {
            // The detector's own result now guards this position.
            self.waiting[at] = Input::Listening { damaged: false };
            position = at;
        }
        self.enqueue(input, position);
        Ok(())
    }

    fn take_appends(&mut self, commit: bool) {
        self.waiting.retain_mut(|i| {
            let Input::Request(Request {
                command: Command::Append(pcm),
                ..
            }) = i
            else {
                return true;
            };
            if commit {
                self.audio
                    .append(std::mem::take(pcm), &self.settings, &self.models);
            }
            false
        });
        self.coalesce_failures();
    }

    pub(super) fn discard_audio(&mut self, kind: InvalidInput) {
        if matches!(kind, InvalidInput::Append) {
            self.invalidate_audio();
        } else {
            self.clear_audio();
        }
    }

    // Errors belong to the capture path too. Waiting for conversation
    // edits to apply them can prevent the next voice interruption.
    pub(super) fn drain_audio(&mut self, clearing: bool) -> Result<()> {
        while self.checking.is_none()
            && let Some(at) = self
                .waiting
                .iter()
                .position(|i| i.audio() || self.settings.detect.is_some() && i.rejects_audio())
            && self.can_capture(at)
            && let Some(input) = self.waiting.remove(at)
        {
            self.check_reader()?;
            if clearing && input.audio() {
                if self.waiting.range(at..).any(Input::rejects_audio) {
                    self.barrier(at, TRANSCRIPTION_FAILED);
                }
            } else {
                self.dispatch(input, at)?;
            }
            self.coalesce_failures();
        }
        Ok(())
    }

    // Leave a failure where a bare reply is waiting for unscored audio.
    // If a complete turn is still possible, let detection settle first.
    fn fail_pending_audio(&mut self, allow_endpoint: bool) {
        if !allow_endpoint || !self.audio.may_end(&self.models) {
            self.checking = None;
        }
        for at in (0..self.waiting.len()).rev() {
            let pending = &mut self.waiting[at];
            if self.checking.is_some()
                && let Input::Listening { damaged } = pending
            {
                *damaged = true;
            } else if pending.pending_audio() {
                self.retire_audio(at, true);
            }
        }
        self.coalesce_failures();
    }

    fn retire_audio(&mut self, at: usize, rejected: bool) {
        let removed = self.waiting.remove(at);
        if rejected || matches!(removed, Some(Input::Listening { damaged: true })) {
            self.barrier(at, TRANSCRIPTION_FAILED);
        }
    }

    // Keep a failed clip behind any earlier boundary. Consecutive refusals
    // share one slot, even if the queue is full.
    fn reject_audio(&mut self, kind: InvalidInput) {
        if self.can_capture(self.waiting.len()) {
            if self.settings.detect.is_some() {
                self.fail_pending_audio(matches!(kind, InvalidInput::Append));
            } else {
                self.take_appends(false);
            }
            if self.checking.is_none() {
                self.discard_audio(kind);
                self.barrier(self.waiting.len(), TRANSCRIPTION_FAILED);
                return;
            }
        }
        self.waiting.push_back(Input::Failed(
            TRANSCRIPTION_FAILED,
            Some(Discard {
                first: kind,
                last: None,
            }),
        ));
        self.coalesce_failures();
    }

    pub(super) fn barrier(&mut self, at: usize, code: &'static str) {
        if at > 0
            && let Input::Failed(earlier, _) = &mut self.waiting[at - 1]
        {
            *earlier = code;
        } else {
            self.waiting.insert(at, Input::Failed(code, None));
        }
    }

    // Removing a request, edit or capture can join failures. The later
    // reason wins, but a rejected text input cannot undo audio cleanup.
    pub(super) fn coalesce_failures(&mut self) {
        if self.waiting.len() < 2 {
            return;
        }
        let mut queue = Vec::from(std::mem::take(&mut self.waiting));
        queue.dedup_by(|later, earlier| {
            let (Input::Failed(next, after), Input::Failed(code, before)) = (later, earlier) else {
                return false;
            };
            *code = *next;
            if let Some(discard) = after.take() {
                if let Some(first) = before {
                    first.last = Some(discard.last.unwrap_or(discard.first));
                } else {
                    *before = Some(discard);
                }
            }
            true
        });
        self.waiting = queue.into();
    }

    fn queue_room(&self, committing: bool) -> (bool, usize) {
        let mut count = 0;
        let mut bytes = self.preparing.as_ref().map_or(0, |p| p.plan.bytes)
            + self.recognition.as_ref().map_or(0, |r| r.capture.bytes);
        // A commit absorbs queued samples, joining the failures on either side.
        let mut previous_failed = false;
        for input in &self.waiting {
            if committing && input.pending_audio() {
                continue;
            }
            let failed = matches!(input, Input::Failed(..));
            if !previous_failed || !failed {
                count += 1;
            }
            previous_failed = failed;
            bytes += input.bytes();
        }
        (count < 64, MAX_QUEUED_BYTES.saturating_sub(bytes))
    }

    fn enqueue(&mut self, input: Input, at: usize) {
        if let Input::Failed(code, None) = input {
            self.barrier(at, code);
            return;
        }
        let (slot, remaining) = self.queue_room(false);
        let oversized = input.bytes() > remaining;
        if !oversized
            && let Some(Command::Append(more)) = input.command()
            && let Some(Input::Request(Request {
                command: Command::Append(last),
                bytes,
                ..
            })) = self.waiting.back_mut()
        {
            // Preserve one excess sample to reject a whole overlong turn.
            let room = (audio::MAX_QUEUED + 1).saturating_sub(last.len());
            last.extend_from_slice(&more[..more.len().min(room)]);
            *bytes += input.bytes();
            return;
        }
        if !oversized && slot {
            self.waiting.insert(at, input);
            return;
        }
        match input {
            Input::Capture(c) => {
                self.preview.take_if(|p| p.matches(&c));
                self.barrier(at, TRANSCRIPTION_FAILED);
                self.emit(
                    c.request,
                    Output::TranscriptionFailed {
                        item_id: c.item,
                        code: "input_too_long",
                    },
                );
            }
            Input::Request(req) => {
                if req.user_write() {
                    self.barrier(at, "input_too_long");
                } else if self.models.stt.is_some() {
                    match req.command {
                        Command::Commit { .. } => self.reject_audio(InvalidInput::Commit),
                        Command::Append(_) => self.reject_audio(InvalidInput::Append),
                        Command::Transcribe(_) => self.discard_clip(req.id.as_ref()),
                        Command::Invalid { input, .. } => self.reject_audio(input),
                        _ => (),
                    }
                }
                self.refuse(req.id, "input_too_long", "request");
            }
            _ => unreachable!("only external requests and completed captures are queued"),
        }
    }

    // Apply updated offers before an automatic response without moving a
    // later utterance, a later deletion or an audio format change ahead of it.
    pub(super) fn next_command(&self) -> usize {
        if matches!(self.waiting.front(), Some(Input::Auto(_))) {
            let mut capture = None;
            for (at, input) in self.waiting.iter().enumerate() {
                if let Some(Command::Update(edit)) = input.command() {
                    if self
                        .waiting
                        .get(1)
                        .is_some_and(|i| matches!(i.command(), Some(Command::Update(_))))
                    {
                        return 1;
                    }
                    if let Some(edit) = self
                        .waiting
                        .iter()
                        .take(at)
                        .take_while(|i| {
                            !matches!(
                                i.command(),
                                Some(
                                    Command::Reply(_)
                                        | Command::Record { .. }
                                        | Command::Commit { .. }
                                )
                            )
                        })
                        .position(|i| i.targets_committed_item(&self.history))
                    {
                        return edit;
                    }
                    return if edit.affects_input() {
                        capture.unwrap_or(at)
                    } else {
                        at
                    };
                }
                if input.pending_audio() || input.capture_boundary(&self.settings) {
                    capture.get_or_insert(at);
                }
            }
        }
        0
    }

    fn stop_listening(&mut self) {
        self.checking = None;
        if let Some(at) = self.waiting.iter().position(Input::listening) {
            self.retire_audio(at, false);
            self.coalesce_failures();
        }
    }

    pub(super) fn clear_audio(&mut self) {
        self.stop_listening();
        self.audio = Buffer::default();
        self.discard_preview();
    }

    pub(super) fn append(&mut self, pcm: Vec<i16>, position: usize) -> Result<()> {
        if self.models.stt.is_none() {
            self.refuse(None, "invalid_request", "stt");
            return Ok(());
        }
        let boundary = self.audio.append(pcm, &self.settings, &self.models);
        if boundary.is_none()
            && let Some(next) = self
                .waiting
                .range(position..)
                .find(|i| i.capture_boundary(&self.settings))
        {
            if self.settings.detect.is_some() && next.rejects_audio() {
                self.barrier(position, TRANSCRIPTION_FAILED);
                return Ok(());
            }
            if !matches!(next.command(), Some(Command::Update(_))) {
                return Ok(());
            }
        }
        if self.checking.is_none() && (self.settings.detect.is_some() || boundary.is_some()) {
            self.waiting
                .insert(position, Input::Listening { damaged: false });
        }
        if boundary.is_some() {
            self.checking = None;
        }
        self.listen(boundary)
    }

    pub(super) fn listen(&mut self, mut boundary: Option<Boundary>) -> Result<()> {
        while self.checking.is_none() {
            let Some(event) = boundary.take().or_else(|| {
                self.audio
                    .next(&self.models, self.settings.detect.as_ref()?)
            }) else {
                break;
            };
            match event {
                Boundary::Check(binding, input) => {
                    let ticket = self.jobs.submit(Work::Detect(binding.clone(), input))?;
                    self.checking = Some((ticket, binding));
                }
                Boundary::Start(at_ms) => {
                    let item_id = self.history.item_id();
                    self.speech = Some(item_id.clone());
                    self.emit(None, Output::Started { item_id, at_ms });
                    if self.settings.detect.as_ref().unwrap().interrupt_response {
                        self.interrupt(None);
                    }
                }
                Boundary::End(at_ms, samples) => {
                    if let Some(item_id) = self.speech.clone() {
                        self.emit(None, Output::Stopped { item_id, at_ms });
                    }
                    self.commit(
                        samples,
                        self.settings.detect.as_ref().unwrap().create_response,
                    )?;
                }
                Boundary::Overflow(at) => {
                    self.input(Input::Failed("audio_too_long", None))?;
                    self.stop_speech(at);
                    self.refuse(None, "audio_too_long", "audio");
                }
            }
        }
        if self.checking.is_none() {
            self.stop_listening();
        }
        Ok(())
    }

    fn stop_speech(&mut self, at_ms: u64) {
        if self.settings.detect.is_some()
            && let Some(item_id) = self.speech.clone()
        {
            self.emit(None, Output::Stopped { item_id, at_ms });
        }
        self.discard_preview();
    }

    pub(super) fn invalidate_audio(&mut self) {
        self.stop_listening();
        let at = self.audio.invalidate(self.settings.detect.is_some());
        self.stop_speech(at);
    }

    pub(super) fn manual(
        &mut self,
        request: Option<String>,
        at: usize,
        prior: Option<&Settings>,
        bytes: usize,
    ) {
        match self.audio.commit() {
            Ok(pcm) => {
                let mut capture = self.capture(pcm, ReplyMode::Manual, request, prior);
                // The commit carries its own request ID in addition to the buffered audio.
                capture.bytes += bytes;
                if at == 0 && !self.advancing() {
                    self.recognize(capture);
                } else if at == 0 {
                    // This commit already owns the next recognition slot.
                    // Later queued edits cannot consume its admission.
                    self.waiting.push_front(Input::Capture(capture));
                } else {
                    self.enqueue(Input::Capture(capture), at);
                }
            }
            Err(code) => {
                self.discard_preview();
                self.barrier(at, TRANSCRIPTION_FAILED);
                self.refuse(request, code, "audio");
            }
        }
        self.stop_listening();
    }

    pub(super) fn commit(&mut self, pcm: Vec<i16>, create: bool) -> Result<()> {
        let mode = if create {
            ReplyMode::Automatic
        } else {
            ReplyMode::Passive
        };
        let capture = self.capture(pcm, mode, None, None);
        self.input(Input::Capture(capture))
    }

    fn capture(
        &mut self,
        pcm: Vec<i16>,
        reply: ReplyMode,
        request: Option<String>,
        prior: Option<&Settings>,
    ) -> Capture {
        let item = self.speech.take().unwrap_or_else(|| self.history.item_id());
        self.emit(
            request.clone(),
            Output::Committed {
                item_id: item.clone(),
                retained: self.models.llm.is_some(),
            },
        );
        let defaults = prior.unwrap_or(&self.settings);
        Capture {
            bytes: std::mem::size_of_val(pcm.as_slice()),
            request,
            item,
            pcm,
            language: defaults.language.clone(),
            trim: defaults.trim,
            reply,
        }
    }

    pub(super) fn recognize(&mut self, mut capture: Capture) {
        let work = self
            .preview
            .take_if(|p| p.matches(&capture))
            .and_then(|p| p.finish(&mut capture.pcm))
            .unwrap_or_else(|| {
                Work::Recognize(std::mem::take(&mut capture.pcm), capture.language.take())
            });
        match self.jobs.submit(work) {
            Ok(ticket) => self.recognition = Some(Recognition { ticket, capture }),
            Err(_) => self.transcribed(capture, ResultPart::Failed),
        }
    }

    pub(super) fn transcribed(&mut self, capture: Capture, part: ResultPart) {
        let Capture {
            request,
            item: item_id,
            trim,
            reply,
            ..
        } = capture;
        let standalone = reply == ReplyMode::Standalone;
        let code = match part {
            ResultPart::Transcript(text, _) if text.trim().is_empty() => "no_speech",
            ResultPart::Transcript(text, language) => {
                if standalone || self.models.llm.is_none() {
                    self.emit(
                        request,
                        Output::Transcript {
                            item_id,
                            text,
                            language,
                            position: None,
                        },
                    );
                    return;
                } else {
                    let item = Item::user(item_id.clone(), text.clone(), true);
                    let bytes = item.bytes();
                    let active = self.reply.as_ref().and_then(|r| r.turn);
                    let reserved = self
                        .reply
                        .as_ref()
                        .filter(|r| r.turn.is_some())
                        .map_or(0, |r| r.reserved);
                    if let Some(skip) = self.room(bytes + reserved, active, trim) {
                        let position = Some(self.advance_history(skip));
                        let turn = self.history.turn + 1;
                        self.history.insert(item, turn, bytes);
                        self.failed_input = None;
                        self.emit(
                            request,
                            Output::Transcript {
                                item_id,
                                text,
                                language,
                                position,
                            },
                        );
                        if reply == ReplyMode::Automatic {
                            let edits = self
                                .waiting
                                .iter()
                                .take_while(|i| {
                                    matches!(i.command(), Some(Command::Update(_)))
                                        || i.targets_committed_item(&self.history)
                                })
                                .count();
                            self.waiting.insert(edits, Input::Auto(turn));
                        }
                        return;
                    }
                    "input_too_long"
                }
            }
            ResultPart::Capacity
            | ResultPart::Busy
            | ResultPart::MissingFiles
            | ResultPart::Incompatible => part.failure(),
            _ => "transcription_failed",
        };
        let awaiting = self
            .waiting
            .iter()
            .take_while(|i| !matches!(i, Input::Capture(_)))
            .any(|i| matches!(i.command(), Some(Command::Reply(r)) if r.needs_input()));
        if !standalone && (reply == ReplyMode::Manual || awaiting || code != "no_speech") {
            self.failed_input = Some(TRANSCRIPTION_FAILED);
        }
        self.emit(request, Output::TranscriptionFailed { item_id, code });
    }
}
