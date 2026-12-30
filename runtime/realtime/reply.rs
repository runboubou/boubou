//! A reply streams words while the previous sentence is being synthesized.
//! Only the ordered owner can commit the result and release its calls.
use super::*;
use audio::Downsample;
use history::Playback;
use prepare::Draft;
use std::sync::{Arc, atomic::AtomicBool};

pub(super) struct Reply {
    pub request: Option<String>,
    pub info: ReplyInfo,
    pub item: String,
    pub settings: Settings,
    pub uses_history: bool,
    pub turn: Option<u64>,
    generation: Option<Ticket>,
    pub synthesis: Option<Ticket>,
    speech_error: Option<&'static str>,
    finish: Option<Finish>,
    leading: String,
    pub text: String,
    pub sent: usize,
    pub reserved: usize,
    boundary: Sentence,
    pub playback: Playback,
    convert: Downsample,
    // Keep the exact frame count at receipt. A rounded full-drain report
    // must never claim samples emitted after it arrived.
    pub heard: Option<(Heard, usize)>,
    pub caption_receipt: Option<String>,
}

impl Reply {
    fn new(
        state: &State,
        request: Option<String>,
        item: String,
        settings: Settings,
        turn: Option<u64>,
        metadata: Value,
    ) -> Self {
        Self {
            request,
            info: ReplyInfo {
                id: id("resp"),
                conversation_id: turn.map(|_| state.id.clone()),
                metadata,
                audio: settings.audio,
            },
            reserved: if turn.is_some() {
                Self::minimum(&item, settings.audio)
            } else {
                0
            },
            item,
            uses_history: false,
            turn,
            generation: None,
            synthesis: None,
            speech_error: None,
            finish: None,
            leading: String::new(),
            text: String::new(),
            sent: 0,
            boundary: Sentence::default(),
            playback: Playback {
                private: turn.is_none(),
                ..Playback::new(settings.output_rate)
            },
            settings,
            convert: Downsample::default(),
            heard: None,
            caption_receipt: None,
        }
    }

    pub fn minimum(item: &str, audio: bool) -> usize {
        let bytes = Item::answer(item.into(), String::new(), audio, Status::Incomplete).bytes();
        let source = if audio {
            std::mem::size_of::<Playback>() + std::mem::size_of::<(String, usize)>() + 1
        } else {
            0
        };
        bytes + 1 + source
    }

    pub fn owns(&self, id: &Arc<AtomicBool>) -> bool {
        self.generation
            .iter()
            .chain(&self.synthesis)
            .any(|t| t.owns(id))
    }

    pub fn ready(&self) -> bool {
        self.finish.is_some() && self.synthesis.is_none()
    }

    // The app still owes words. No generation job will supply them.
    fn open(&self) -> bool {
        self.generation.is_none() && self.finish.is_none()
    }

    /// Estimate a live cut without moving any completed sentence boundary.
    pub fn report(&mut self, heard: Heard) -> (String, u64) {
        let (frames, ms) = self.playback.offset(heard).unwrap();
        // The last delivered frame can precede the converter's tail.
        // Only a fully played, finished passage has a known text boundary.
        self.playback.prefix = if frames != 0
            && frames == self.playback.samples
            && self.synthesis.is_none()
            && self.speech_error.is_none()
        {
            self.sent
        } else {
            0
        };
        if self.synthesis.is_some() {
            self.playback.unfinished();
        }
        self.heard = Some((heard, frames));
        (self.heard_text(frames), ms)
    }

    fn heard_text(&self, frames: usize) -> String {
        if self.playback.prefix != 0 {
            self.text[..self.playback.prefix].trim().to_owned()
        } else {
            self.playback.heard(frames)
        }
    }

    fn settle(&mut self) {
        // The rate converter can still hold the end of a drained passage.
        // A speech failure already flushed it and estimated the last one.
        if self.speech_error.is_none() {
            for (_, end) in &mut self.playback.sentences {
                *end = (*end).min(self.playback.samples);
            }
        }
        if self.synthesis.is_some() {
            self.playback.unfinished();
        }
    }

    fn stage(&mut self, state: &State) -> Result<(), Status> {
        while self.settings.audio && self.synthesis.is_none() && self.speech_error.is_none() {
            let remaining = &self.text[self.sent..];
            let Some(len) = self.boundary.next(remaining, self.finish.is_some()) else {
                return Ok(());
            };
            self.boundary = Sentence::default();
            let sentence = &remaining[..len];
            let speak = sentence.contains(char::is_alphanumeric);
            // Reserve actual serialized text plus the correctable source
            // before a sentence can reach the player. The first frame and
            // its first byte were already reserved on admission.
            let mut cost =
                self.reserved + serde_json::to_vec(sentence).unwrap().len() - 2 + sentence.len();
            if self.sent == 0 {
                cost -= 2;
            } else if speak && !self.playback.sentences.is_empty() {
                cost += std::mem::size_of::<(String, usize)>();
            }
            if self.turn.is_some() && state.room(cost, self.turn, self.settings.trim).is_none() {
                return Err(Status::Failed("input_too_long"));
            }
            if !speak {
                if let Some((spoken, _)) = self.playback.sentences.last_mut() {
                    spoken.push_str(sentence);
                }
            } else {
                let Ok(ticket) = state.jobs.submit(Work::Speak(
                    self.settings.voice.clone().unwrap(),
                    self.settings.reply_language.map(|(code, _)| code),
                    sentence.trim().into(),
                )) else {
                    self.speech_error = Some("inference_failed");
                    break;
                };
                self.synthesis = Some(ticket);
                // A heading containing only symbols consumes no speech
                // job. Keep it with the first sentence for a full drain.
                let source = if self.playback.sentences.is_empty() {
                    &self.text[..self.sent + len]
                } else {
                    sentence
                };
                self.playback.sentences.push((source.into(), 0));
            }
            self.sent += len;
            self.reserved = cost;
        }
        Ok(())
    }
}

#[path = "../../engines/sentence.rs"]
mod sentence;

// A delta can end just before the whitespace that completes a sentence.
// Keep that last character for the next scan, even across UTF-8 boundaries.
#[derive(Default)]
struct Sentence {
    bytes: usize,
    chars: usize,
}

impl Sentence {
    fn next(&mut self, text: &str, done: bool) -> Option<usize> {
        let mut rest = text[self.bytes..].chars().peekable();
        while let Some(c) = rest.next() {
            let end = self.bytes + c.len_utf8();
            if let Some(next) = rest.peek()
                && (matches!(c, '\n' | '。' | '！' | '？')
                    || next.is_whitespace() && sentence::ends_sentence(&text[..end]))
                && !text[..self.bytes].trim().is_empty()
            {
                return Some(end);
            }
            if self.chars + 1 == crate::models::MAX_INPUT_CHARS {
                return Some(
                    text[..end]
                        .rmatch_indices(char::is_whitespace)
                        .next()
                        .map_or(end, |(i, space)| i + space.len()),
                );
            }
            if rest.peek().is_none() {
                break;
            }
            self.bytes = end;
            self.chars += 1;
        }
        (done && !text.is_empty()).then_some(text.len())
    }
}

impl State {
    pub(super) fn generate(
        &mut self,
        request: Option<String>,
        settings: Settings,
        draft: Draft,
        ticket: Ticket,
    ) {
        let turn =
            (!draft.isolated).then(|| draft.target.unwrap_or_else(|| self.history.answer_turn()));
        let mut reply = Reply::new(self, request, draft.item, settings, turn, draft.metadata);
        reply.uses_history = draft.input.is_none();
        reply.playback.target = draft.target;
        reply.generation = Some(ticket);
        self.created(&reply);
        self.reply = Some(reply);
    }

    pub(super) fn begin_line(
        &mut self,
        request: Option<String>,
        settings: Settings,
        text: Say,
        isolated: bool,
        metadata: Value,
    ) {
        let mut reply = Reply::new(
            self,
            request,
            self.history.item_id(),
            settings,
            (!isolated).then(|| self.history.answer_turn()),
            metadata,
        );
        let stored = !isolated && self.models.llm.is_some();
        let (bytes, source) = match &text {
            Say::Text(text) => {
                reply.finish = Some(Finish::Stop);
                if reply.settings.audio {
                    reply.sent = text.len();
                    reply.playback.sentences.push((text.clone(), 0));
                }
                let bytes = if stored {
                    Item::answer(
                        reply.item.clone(),
                        text.clone(),
                        reply.settings.audio,
                        Status::Completed,
                    )
                    .bytes()
                } else {
                    0
                };
                let source = if reply.settings.audio {
                    reply.playback.bytes()
                } else {
                    0
                };
                reply.reserved = bytes + source;
                (bytes, source)
            }
            Say::Stream if stored => (reply.reserved, 0),
            // Only stored passages are checked as they arrive. Admit the
            // longest line now, at worst one passage per character.
            Say::Stream => (
                0,
                reply.playback.bytes()
                    + crate::models::MAX_INPUT_CHARS * (4 + std::mem::size_of::<(String, usize)>()),
            ),
        };
        let Some(skip) = self.output_room(bytes, source, &reply) else {
            self.refuse(reply.request, "input_too_long", "response.say");
            return;
        };
        if let Say::Text(text) = &text
            && reply.settings.audio
        {
            let Ok(ticket) = self.jobs.submit(Work::Speak(
                reply.settings.voice.clone().unwrap(),
                reply.settings.reply_language.map(|(code, _)| code),
                text.clone(),
            )) else {
                self.refuse(reply.request, "inference_failed", "tts");
                return;
            };
            reply.synthesis = Some(ticket);
        }
        if skip > 0 {
            self.advance_history(skip);
        }
        self.created(&reply);
        if let Say::Text(text) = text {
            self.delta(&mut reply, text);
        }
        self.reply = Some(reply);
    }

    /// Append to the open line or end it. A fragment for any other target
    /// leaves the active reply alone.
    pub(super) fn say(
        &mut self,
        request: Option<String>,
        response_id: Option<String>,
        text: Result<Option<String>, ()>,
    ) {
        let Some(mut r) = self
            .reply
            .take_if(|r| r.open() && response_id.as_ref().is_none_or(|id| *id == r.info.id))
        else {
            let code = if response_id.is_some() {
                "response_not_found"
            } else {
                "invalid_request"
            };
            self.refuse(request, code, "response_id");
            return;
        };
        let code = match text {
            Ok(Some(text)) => {
                let chars = |s: &str| s.chars().count();
                if chars(&r.leading) + chars(&r.text) + chars(&text)
                    <= crate::models::MAX_INPUT_CHARS
                {
                    self.write(&mut r, text);
                    return self.proceed(r);
                }
                "input_too_long"
            }
            Ok(None) if !r.text.is_empty() => {
                r.finish = Some(Finish::Stop);
                return self.proceed(r);
            }
            _ => "invalid_request",
        };
        self.finish(r, Status::Failed(code), vec![]);
    }

    fn created(&mut self, reply: &Reply) {
        if let Some(turn) = reply.turn {
            self.history.turn = turn;
        }
        // A later Stop belongs to the new reply. Silent private work
        // leaves the player's interrupted answer alone.
        if reply.turn.is_some() || reply.settings.audio {
            self.history.clear_pause();
        }
        self.emit(reply.request.clone(), Output::Created(reply.info.clone()));
    }

    fn delta(&mut self, r: &mut Reply, text: String) {
        if text.is_empty() || (r.text.is_empty() && text.trim().is_empty()) {
            return;
        }
        if r.text.is_empty() {
            // The peer can announce the item before accepting its first words.
            self.emit(
                None,
                Output::Announced {
                    response_id: r.info.id.clone(),
                    item_id: r.item.clone(),
                    audio: r.settings.audio,
                },
            );
        }
        r.text.push_str(&text);
        // Small fragments must not fill the queue of a reader that is busy.
        if let Some(Event {
            kind:
                Output::Delta {
                    item_id,
                    text: unsent,
                    audio,
                    ..
                },
            ..
        }) = self.events.back_mut()
            && *item_id == r.item
            && *audio == r.settings.audio
        {
            unsent.push_str(&text);
            return;
        }
        self.emit(
            r.request.clone(),
            Output::Delta {
                response_id: r.info.id.clone(),
                item_id: r.item.clone(),
                text,
                audio: r.settings.audio,
            },
        );
    }

    fn audio_delta(&mut self, r: &mut Reply, pcm: Vec<i16>) {
        if pcm.is_empty() {
            return;
        }
        let now = Instant::now();
        let start = r
            .playback
            .until
            .or_else(|| self.history.queued_until())
            .unwrap_or(now);
        r.playback.append(start.max(now), pcm.len());
        self.emit(
            r.request.clone(),
            Output::Audio {
                response_id: r.info.id.clone(),
                item_id: r.item.clone(),
                rate: r.settings.output_rate,
                pcm,
            },
        );
    }

    fn write(&mut self, r: &mut Reply, text: String) {
        // Wait for a speakable word before opening an audio item.
        if r.settings.audio && r.text.is_empty() && !text.contains(char::is_alphanumeric) {
            r.leading.push_str(&text);
        } else {
            let leading = std::mem::take(&mut r.leading);
            // A supplied line keeps even a whitespace-only first fragment.
            let text = if leading.is_empty() || (!r.open() && leading.trim().is_empty()) {
                text
            } else {
                leading + &text
            };
            self.delta(r, text);
        }
    }

    pub(super) fn progress(&mut self, mut r: Reply, source: &Arc<AtomicBool>, part: ResultPart) {
        match part {
            ResultPart::Text(delta) => {
                if r.text.len() + r.leading.len() + delta.len() > crate::generation::MAX_PROMPT {
                    self.finish(r, Status::Failed("input_too_long"), vec![]);
                    return;
                }
                self.write(&mut r, delta);
            }
            ResultPart::Finished(finish) => {
                r.generation = None;
                let finish = finish.resolve(&r.settings.tools, &r.settings.choice);
                if matches!(finish, Finish::Cancelled | Finish::Invalid)
                    || (!matches!(finish, Finish::Calls(_)) && r.text.trim().is_empty())
                {
                    self.finish(r, Status::Failed("inference_failed"), vec![]);
                    return;
                }
                if matches!(finish, Finish::Length) {
                    self.finish(r, Status::Incomplete, vec![]);
                    return;
                }
                r.finish = Some(finish);
            }
            ResultPart::Pcm(pcm) => {
                let converted = r.convert.push(pcm, r.settings.output_rate == 16000);
                self.audio_delta(&mut r, converted);
            }
            ResultPart::Spoken => {
                let end = r.convert.boundary(r.playback.samples);
                let before = r.playback.sentences.iter().rev().nth(1).map_or(0, |s| s.1);
                if end == before {
                    r.speech_error = Some("inference_failed");
                } else {
                    r.synthesis = None;
                    r.playback.sentences.last_mut().unwrap().1 = end;
                }
            }
            other if r.synthesis.as_ref().is_some_and(|t| t.owns(source)) => {
                r.speech_error = Some(other.failure());
            }
            other => {
                self.finish(r, Status::Failed(other.failure()), vec![]);
                return;
            }
        }
        self.proceed(r);
    }

    fn proceed(&mut self, mut r: Reply) {
        if let Err(status) = r.stage(self) {
            self.finish(r, status, vec![]);
            return;
        }
        if r.settings.audio && r.speech_error.is_some() {
            // Drain the resampler before estimating an unfinished sentence.
            // Its lookahead can still include the end of the previous one.
            let tail = r.convert.finish();
            self.audio_delta(&mut r, tail);
            if r.synthesis.take().is_some() {
                r.playback.unfinished();
            }
        }
        // Only keep a running generation if it can still propose tools.
        if let Some(code) = r.speech_error
            && (r.open() || r.settings.tools.is_empty() || r.settings.choice == "none")
        {
            self.finish(r, Status::SpeechFailed(code), vec![]);
            return;
        }
        self.reply = Some(r);
    }

    pub(super) fn complete(&mut self, mut r: Reply) {
        // An end message can arrive while the player is blocked. Only
        // count the converter's tail when the reader can take it.
        if r.settings.audio && r.speech_error.is_none() {
            let tail = r.convert.finish();
            if !tail.is_empty() {
                self.audio_delta(&mut r, tail);
                r.playback.sentences.last_mut().unwrap().1 = r.playback.samples;
                self.reply = Some(r);
                return;
            }
        }
        // The player may have switched to captions while generation was running.
        let status = match r.speech_error {
            Some(code) if r.settings.audio => Status::SpeechFailed(code),
            _ => Status::Completed,
        };
        let calls = match r.finish.take().unwrap() {
            Finish::Calls(calls) => calls
                .into_iter()
                .map(|call| {
                    let function = &call["function"];
                    Call {
                        id: self.history.item_id(),
                        call_id: id("call"),
                        name: function["name"].as_str().unwrap().to_owned(),
                        arguments: function["arguments"].as_str().unwrap().to_owned(),
                    }
                })
                .collect(),
            Finish::Stop => vec![],
            _ => unreachable!("rejected before synthesis"),
        };
        self.finish(r, status, calls);
    }

    fn output_room(&mut self, bytes: usize, source: usize, reply: &Reply) -> Option<usize> {
        if bytes != 0 {
            return self.room(bytes + source, reply.turn, reply.settings.trim);
        }
        // Sources without a dialogue item include private audio, synthesis
        // without an LLM and announced items cancelled before any sound.
        let detached = |p: &Playback| self.models.llm.is_none() || p.private || p.samples == 0;
        let cost = |history: &History| {
            history
                .playback
                .iter()
                .filter(|(_, p)| detached(p))
                .map(|(id, p)| id.len() + p.bytes())
                .sum::<usize>()
        };
        if cost(&self.history) + source > crate::generation::MAX_PROMPT {
            self.history
                .playback
                .retain(|_, p| !detached(p) || p.pending());
        }
        (cost(&self.history) + source <= crate::generation::MAX_PROMPT).then_some(0)
    }

    pub(super) fn finish(&mut self, mut r: Reply, mut status: Status, mut calls: Vec<Call>) {
        // Generation can end before speech reaches its normal drain point.
        // An explicit cut must never enqueue another sample.
        if r.settings.audio && matches!(status, Status::Incomplete | Status::Failed(_)) {
            let tail = r.convert.finish();
            self.audio_delta(&mut r, tail);
        }
        let has_item = !r.text.is_empty();
        let spoken = r.settings.audio && r.playback.samples > 0;
        if spoken && status != Status::Completed {
            r.text.truncate(r.sent);
        }
        let mut item = (has_item
            && r.turn.is_some()
            && self.models.llm.is_some()
            && (status == Status::Completed || spoken))
            .then(|| Item::answer(r.item.clone(), r.text.clone(), r.settings.audio, status));
        let bytes = item.as_ref().map_or(0, Item::bytes);
        if r.settings.audio && has_item {
            r.settle();
            if status != Status::Completed || r.heard.is_some() {
                r.playback.paused = status == Status::Cancelled
                    && r.heard.is_none()
                    && !r.playback.explicit_stop
                    && r.playback.target.is_some()
                    && self.history.turn == r.turn.unwrap_or_default();
                // A failure or token limit still drains the audio already sent.
                // Only a cut freezes the clock before those samples play.
                let frames = if status == Status::Cancelled || r.heard.is_some() {
                    let heard = r
                        .heard
                        .map_or_else(|| r.playback.elapsed(Instant::now()), |(_, n)| n);
                    r.playback.until = None;
                    heard
                } else {
                    r.playback.samples
                };
                r.text = r.heard_text(frames);
                if let Some(answer) = &mut item {
                    answer.set_transcript(r.text.clone());
                }
            }
            if !spoken {
                // Announced items accept late zero offsets even when no
                // sample was delivered. Keep no unspoken source text.
                r.playback.sentences = Vec::new();
            }
        } else if status != Status::Completed && !matches!(r.heard, Some((Heard::TextOnly, _))) {
            r.text.truncate(r.sent);
        }

        if r.playback.explicit_stop
            && r.text.is_empty()
            && let Some(turn) = r.playback.target
        {
            self.history.stop_request(turn);
        }
        let correctable =
            has_item && r.settings.audio && !matches!(r.heard, Some((Heard::Samples(_), _)));
        let source = if correctable { r.playback.bytes() } else { 0 };
        let mut skip = 0;
        if bytes + source > 0 {
            if let Some(evict) = self.output_room(bytes, source, &r) {
                skip = evict;
                if let Some(item) = item {
                    self.history.insert(item, r.turn.unwrap(), bytes);
                }
                if correctable {
                    r.playback.completed = status == Status::Completed;
                    r.playback.prefix = r.text.len();
                    self.history.playback.insert(r.item.clone(), r.playback);
                }
            } else {
                status = Status::Failed("input_too_long");
                calls.clear();
            }
        }
        let position = r.turn.map(|turn| {
            let settled = status == Status::Completed || !calls.is_empty();
            if settled {
                self.history.answered(turn, !calls.is_empty());
            }
            if settled || status == Status::Cancelled || spoken {
                self.advance_history(skip)
            } else {
                self.position.clone()
            }
        });
        if matches!(r.heard, Some((Heard::TextOnly, _))) {
            if status != Status::Completed {
                r.text.clear();
            }
            self.emit(
                r.caption_receipt,
                Output::Truncated {
                    item_id: r.item.clone(),
                    text: r.text.clone(),
                    audio_end_ms: 0,
                    position: position.clone(),
                },
            );
        }
        self.emit(
            r.request,
            Output::Done {
                response: r.info,
                status,
                item_id: has_item.then_some(r.item),
                text: r.text,
                calls,
                position,
            },
        );
    }
}
