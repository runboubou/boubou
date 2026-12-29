//! Control does not wait for recognition, prompt counts or a slow player.
use super::*;

impl Session {
    pub fn interrupt(&self, cause: Interrupt) -> Result<()> {
        let mut state = self.0.borrow_mut();
        state.check_reader()?;
        state.interrupt(Some(cause));
        Ok(())
    }
}

impl State {
    pub(super) fn cancel(
        &mut self,
        request: Option<String>,
        target: Option<&Target>,
        stopped: bool,
    ) {
        let Some(target) = target else {
            return self.interrupt(Some(if stopped {
                Interrupt::Stop
            } else {
                Interrupt::Cancel
            }));
        };
        if self.reply.as_ref().is_some_and(|r| match target {
            Target::Response(id) => r.info.id == *id,
            Target::Request(id) => r.request.as_ref() == Some(id),
        }) {
            self.cancel_reply(stopped);
            return;
        }
        let Target::Request(id) = target else {
            self.refuse(request, "response_not_found", "response_id");
            return;
        };
        if self.preparing.as_ref().is_some_and(|p| {
            p.plan.request.as_ref() == Some(id) && matches!(p.plan.change, Change::Reply(_))
        }) {
            if self.cancel_count(stopped) {
                let position = self.advance();
                self.emit(None, Output::Position(position));
            }
        } else if let Some(active) = self.recognition.take_if(|r| {
            r.capture.reply == ReplyMode::Standalone && r.capture.request.as_ref() == Some(id)
        }) {
            self.refuse(active.capture.request, "transcription_cancelled", "audio");
        } else if let Some(at) = self.waiting.iter().position(|i| {
            matches!(i, Input::Request(r) if r.id.as_ref() == Some(id)
                && matches!(r.command, Command::Reply(_) | Command::Transcribe(_)))
        }) {
            let Some(Input::Request(req)) = self.waiting.remove(at) else {
                unreachable!()
            };
            self.cancel_pending(req, at);
        } else {
            self.refuse(request, "response_not_found", "request_id");
        }
    }

    fn cancel_pending(&mut self, request: Request, at: usize) {
        if request.user_write() {
            self.barrier(at, "response_cancelled");
        }
        if matches!(request.command, Command::Transcribe(_)) {
            self.refuse(request.id, "transcription_cancelled", "audio");
        } else {
            self.refuse(request.id, "response_cancelled", "response");
        }
    }

    fn cancel_count(&mut self, stopped: bool) -> bool {
        let Some(prep) = self
            .preparing
            .take_if(|p| matches!(p.plan.change, Change::Reply(_)))
        else {
            return false;
        };
        let Change::Reply(draft) = prep.plan.change else {
            unreachable!()
        };
        if !draft.automatic {
            self.refuse(prep.plan.request, "response_cancelled", "response");
        }
        if stopped
            && prep.plan.settings.audio
            && draft.extra.is_none()
            && let Some(turn) = draft.target
        {
            return self.history.stop_request(turn);
        }
        false
    }

    /// Only an explicit command can cancel an independent clip. A speech
    /// start interrupts replies, regardless of what else is being transcribed.
    pub(super) fn interrupt(&mut self, command: Option<Interrupt>) {
        let stopped = command == Some(Interrupt::Stop);
        let mut superseded = command == Some(Interrupt::NewInput) && self.history.turn != 0
            || self
                .preparing
                .as_ref()
                .is_some_and(|p| matches!(&p.plan.change, Change::Reply(d) if !d.isolated))
            || self
                .history
                .playback
                .values()
                .any(|p| !p.private && p.pending());
        let changed = self.history.stop_audio(Instant::now(), stopped);
        for input in std::mem::take(&mut self.waiting) {
            match input {
                Input::Auto(turn) => {
                    superseded = true;
                    if stopped && self.settings.audio {
                        self.history.stop_request(turn);
                    }
                }
                Input::Request(r)
                    if matches!(r.command, Command::Reply(_))
                        || command.is_some() && matches!(r.command, Command::Transcribe(_)) =>
                {
                    superseded |=
                        matches!(&r.command,Command::Reply(response) if !response.isolated);
                    self.cancel_pending(r, self.waiting.len())
                }
                Input::Capture(mut c) => {
                    c.reply.interrupt();
                    self.waiting.push_back(Input::Capture(c));
                }
                other => self.waiting.push_back(other),
            }
        }
        if let Some(active) = self
            .recognition
            .take_if(|r| command.is_some() && r.capture.reply == ReplyMode::Standalone)
        {
            self.refuse(active.capture.request, "transcription_cancelled", "audio");
        } else if let Some(active) = &mut self.recognition {
            active.capture.reply.interrupt();
        }
        self.cancel_count(stopped);
        let conversational = self.reply.as_ref().is_some_and(|r| r.turn.is_some());
        self.cancel_reply(stopped);
        if !conversational && (stopped || changed || superseded) {
            let position = self.advance();
            self.emit(None, Output::Position(position));
        }
        if changed
            || self
                .preparing
                .as_ref()
                .is_some_and(|p| self.stale(p.plan.after.as_deref()))
        {
            self.recount();
        }
    }

    fn cancel_reply(&mut self, stopped: bool) {
        if let Some(mut reply) = self.reply.take() {
            // Admission is irrevocable, even if Created has not left this queue.
            self.events.retain(|e| match &e.kind {
                Output::Announced { response_id, .. } if *response_id == reply.info.id => {
                    reply.text.clear();
                    false
                }
                Output::Delta { response_id, .. } | Output::Audio { response_id, .. } => {
                    *response_id != reply.info.id
                }
                _ => true,
            });
            reply.playback.explicit_stop |= stopped && reply.settings.audio;
            self.finish(reply, Status::Cancelled, vec![]);
        }
    }

    pub(super) fn playback(
        &mut self,
        request: Option<String>,
        item_id: String,
        heard: Heard,
        stopped: bool,
    ) {
        let live = self
            .reply
            .as_mut()
            .filter(|r| r.item == item_id && r.settings.audio);
        let (text, audio_end_ms, private) = if let Some(r) = live {
            match heard {
                Heard::Queued => {
                    r.playback.queued = true;
                    return;
                }
                Heard::TextOnly => {
                    r.synthesis = None;
                    r.settings.audio = false;
                    r.info.audio = false;
                    // Captions are provisional until generation ends.
                    r.heard = Some((heard, 0));
                    r.caption_receipt = request;
                    return;
                }
                Heard::Samples(_) | Heard::Millis(_) => {
                    if r.synthesis.is_some() {
                        r.playback.unfinished();
                    }
                    let (frames, ms) = r.playback.offset(heard).unwrap();
                    r.heard = Some((heard, frames));
                    r.playback.explicit_stop |= stopped;
                    r.playback.queued = false;
                    (r.playback.heard(frames), ms, r.turn.is_none())
                }
            }
        } else if matches!(heard, Heard::Queued)
            && let Some(p) = self.history.playback.get_mut(&item_id)
        {
            p.queued = true;
            return;
        } else if let Some((changed, text, ms, private)) =
            self.history.truncate(&item_id, heard, stopped)
        {
            if changed {
                if let Some(r) = self.reply.as_ref().filter(|r| r.uses_history) {
                    // Only the corrected item was stopped. A separate global
                    // Stop can still reach the invalidated, unheard answer.
                    if r.settings.audio && r.text.is_empty() && r.turn == self.history.unanswered {
                        self.history.paused_before_output = r.playback.target;
                    }
                    self.cancel_reply(false);
                } else {
                    self.advance();
                }
                self.recount();
            }
            (text, ms, private)
        } else {
            self.refuse(request, "item_not_found", "item_id");
            return;
        };
        self.emit(
            request,
            Output::Truncated {
                item_id,
                text,
                audio_end_ms,
                position: (!private).then(|| self.position.clone()),
            },
        );
    }
}
