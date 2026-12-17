//! Keep one spoken conversation on the private runner session.
//! The typed request matches the Unix typed turn in `src/realtime.rs`. Playback keeps
//! the bounded look-ahead of `Speaker::refill` in `src/live.rs`, which the
//! Windows binary cannot include.

use super::capture::hold::{Delivery, Hold, Press, PressPermit, Recording};
use super::playback::PlaybackError;
use super::reply::{Reply, ReplyEvent};
use anyhow::{Result, anyhow, ensure};
use cpal::StreamInstant;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// At most five seconds wait in the speaker queue. The rest stays in the chunks
/// the runner delivered, as in `src/live.rs`.
const AHEAD: usize = 5 * 24_000;
/// Refill in 0.1-second pieces so the speaker never runs dry between writes.
const CHUNK: usize = 2_400;
/// Neither a runner event nor drained playback for this long ends the turn.
/// The Unix session uses the same bound for requests and playback.
const STALL: Duration = Duration::from_secs(120);
/// How long the runner may take to report speech in a delivered take. It says
/// nothing about a take in which it hears none.
const SPEECH_WAIT: Duration = Duration::from_secs(5);
/// How long a take with speech may wait for its reply, which the runner
/// announces with its first audio. Shorter than `STALL`, so a take that never
/// gets a reply does not end the session.
const ANSWER_WAIT: Duration = Duration::from_secs(60);

/// Where reply audio goes: the Windows speaker, or a recorder in tests.
pub(in crate::windows) trait Sink {
    fn enqueue(&mut self, pcm: &[i16]) -> Result<(), PlaybackError>;
    fn clear(&mut self) -> Result<(), PlaybackError>;
    fn pending_samples(&self) -> Result<usize, PlaybackError>;
    fn check(&self) -> Result<(), PlaybackError>;
}

#[cfg(windows)]
impl Sink for super::playback::Speaker {
    fn enqueue(&mut self, pcm: &[i16]) -> Result<(), PlaybackError> {
        Self::enqueue(self, pcm)
    }

    fn clear(&mut self) -> Result<(), PlaybackError> {
        Self::clear(self)
    }

    fn pending_samples(&self) -> Result<usize, PlaybackError> {
        Self::pending_samples(self)
    }

    fn check(&self) -> Result<(), PlaybackError> {
        Self::check(self)
    }
}

/// The private runner session as the turn sees it.
pub(in crate::windows) trait Runner {
    /// The next event, or `None` after a short wait without one.
    fn read(&mut self) -> Result<Option<Value>>;
    fn send_event(&mut self, event: Value) -> Result<()>;
}

#[cfg(windows)]
impl Runner for super::runner::Owner {
    fn read(&mut self) -> Result<Option<Value>> {
        Self::read(self)
    }

    fn send_event(&mut self, event: Value) -> Result<()> {
        Self::send_event(self, event)
    }
}

/// The runner session's held-key audio path.
pub(in crate::windows) trait Holds: Runner {
    /// Starts a hold for a fresh press. `None` means the hold refused the press:
    /// it is stale, or an automatically finished press still awaits its release.
    fn begin_hold(
        &mut self,
        hold: &mut Hold,
        source: u64,
        started_at: Instant,
        start: StreamInstant,
        ceiling: StreamInstant,
    ) -> Result<Option<PressPermit>>;

    /// Sends a finished recording once, if its permit is current and not revoked.
    fn send_recording(
        &mut self,
        recording: Recording<'_>,
        current: impl Fn() -> Option<Press>,
    ) -> Result<Delivery>;
}

#[cfg(windows)]
impl Holds for super::runner::Owner {
    fn begin_hold(
        &mut self,
        hold: &mut Hold,
        source: u64,
        started_at: Instant,
        start: StreamInstant,
        ceiling: StreamInstant,
    ) -> Result<Option<PressPermit>> {
        Self::begin_hold(self, hold, source, started_at, start, ceiling)
    }

    fn send_recording(
        &mut self,
        recording: Recording<'_>,
        current: impl Fn() -> Option<Press>,
    ) -> Result<Delivery> {
        Self::send_recording(self, recording, current)
    }
}

/// One typed user message and a spoken reply without tools.
pub(in crate::windows) fn request(text: &str) -> [Value; 2] {
    [
        json!({"type":"conversation.item.create","item":{
            "type":"message","role":"user",
            "content":[{"type":"input_text","text":text}]
        }}),
        json!({"type":"response.create","response":{
            "output_modalities":["audio"],"tools":[],"tool_choice":"none"
        }}),
    ]
}

pub(in crate::windows) fn playback(error: PlaybackError) -> anyhow::Error {
    anyhow!(match error {
        PlaybackError::QueueFull => "The reply overflowed the 30-second playback queue.",
        PlaybackError::Storage => "Cannot reserve memory for reply playback.",
        PlaybackError::OutputUnavailable => {
            "No Windows audio output is available. Check the output device and restart."
        }
        PlaybackError::OutputLost => {
            "The Windows audio output was lost. Check the output device and restart."
        }
    })
}

#[derive(Debug, Default, Eq, PartialEq)]
pub(in crate::windows) struct Spoken {
    pub(in crate::windows) text: String,
    /// Detected speech cut off part of the reply.
    pub(in crate::windows) interrupted: bool,
}

/// What one step of the conversation reports to the player.
#[cfg_attr(test, derive(Debug, Eq, PartialEq))]
pub(in crate::windows) enum Output {
    /// What the runner recognized from a held recording. Its reply follows unrequested.
    Heard(String),
    /// Reply text from a reply that has not been talked over.
    Text(String),
    /// Detected speech cut off an open reply or audio that had not played.
    Interrupted,
}

/// A delivered take without its reply yet. The runner refuses another request
/// while it prepares that reply.
struct Take {
    /// The item the runner opened for the take's speech.
    item: Option<String>,
    until: Instant,
}

/// One private runner session, and the only reader of its events. Replies play
/// whether or not this host asked for them, as in `src/live.rs`.
pub(in crate::windows) struct Conversation {
    reply: Reply,
    /// A typed request was sent and no reply has been created since.
    awaiting: bool,
    take: Option<Take>,
    /// Replies created and not yet ended, muted or not. The reader reports no
    /// end for a muted reply, so ends are tracked here from the raw ids.
    open: Vec<String>,
    chunks: VecDeque<Vec<i16>>,
    offset: usize,
    scheduled: usize,
    last_progress: Instant,
    /// The key was pressed while a typed request waited. Its reply is cancelled.
    superseded: bool,
    /// A reply must be cancelled once the current event has been applied.
    cancel_due: bool,
}

impl Conversation {
    pub(in crate::windows) fn new(now: Instant) -> Self {
        Self {
            reply: Reply::default(),
            awaiting: false,
            take: None,
            open: Vec::new(),
            chunks: VecDeque::new(),
            offset: 0,
            scheduled: 0,
            last_progress: now,
            superseded: false,
            cancel_due: false,
        }
    }

    /// No reply is awaited, open or queued, and the speaker has drained.
    pub(in crate::windows) fn idle(&self, sink: &impl Sink) -> Result<bool> {
        Ok(!self.awaiting
            && self.take.is_none()
            && self.open.is_empty()
            && self.chunks.is_empty()
            && sink.pending_samples().map_err(playback)? == 0)
    }

    /// Sends one typed turn.
    pub(in crate::windows) fn say(
        &mut self,
        runner: &mut impl Runner,
        sink: &impl Sink,
        text: &str,
        now: Instant,
    ) -> Result<()> {
        ensure!(self.idle(sink)?, "Wait for the current reply to finish.");
        for event in request(text) {
            runner.send_event(event)?;
        }
        self.awaiting = true;
        self.last_progress = now;
        Ok(())
    }

    /// The player pressed the talk key. Stops the current reply: a reply still
    /// being generated is cancelled once, and queued speech is dropped. Returns
    /// whether anything was cut off, as `begin_turn` in `src/live.rs` does.
    pub(in crate::windows) fn press(
        &mut self,
        runner: &mut impl Runner,
        sink: &mut impl Sink,
    ) -> Result<bool> {
        // A stray cancel is a runner error, so cancel only a reply known to run.
        let cancel = self.reply.interrupt();
        if cancel {
            runner.send_event(Reply::cancel_event())?;
        }
        let cut =
            cancel || !self.chunks.is_empty() || sink.pending_samples().map_err(playback)? > 0;
        self.chunks.clear();
        self.offset = 0;
        sink.clear().map_err(playback)?;
        self.reply.set_held(true);
        self.superseded |= self.awaiting;
        Ok(cut)
    }

    /// A recording was delivered. The runner answers it unasked, unless it hears
    /// no words.
    pub(in crate::windows) fn take_sent(&mut self, now: Instant) {
        self.take = Some(Take {
            item: None,
            until: now + SPEECH_WAIT,
        });
    }

    /// The player released the talk key. Replies created from now on play.
    pub(in crate::windows) fn release(&mut self) {
        self.reply.set_held(false);
    }

    /// Reads at most one runner event, applies it, and sends any cancel it made due.
    pub(in crate::windows) fn poll(
        &mut self,
        runner: &mut impl Runner,
        sink: &mut impl Sink,
        now: Instant,
    ) -> Result<Option<Output>> {
        let event = runner.read()?;
        let output = self.step(event.as_ref(), sink, now)?;
        if std::mem::take(&mut self.cancel_due) {
            runner.send_event(Reply::cancel_event())?;
        }
        Ok(output)
    }

    /// Applies one polled event, or none, then refills the speaker. A cancel it
    /// makes due is sent by `poll`.
    pub(in crate::windows) fn step(
        &mut self,
        event: Option<&Value>,
        sink: &mut impl Sink,
        now: Instant,
    ) -> Result<Option<Output>> {
        sink.check().map_err(playback)?;
        let mut output = None;
        if let Some(event) = event {
            self.last_progress = now;
            output = self.apply(event, sink, now)?;
        }
        self.take.take_if(|take| take.until <= now);
        let pending = sink.pending_samples().map_err(playback)?;
        if pending < self.scheduled {
            self.last_progress = now;
        }
        self.scheduled = pending;
        while self.scheduled < AHEAD
            && let Some(chunk) = self.chunks.front()
        {
            let room = (AHEAD - self.scheduled).min(CHUNK);
            let end = (self.offset + room).min(chunk.len());
            sink.enqueue(&chunk[self.offset..end]).map_err(playback)?;
            self.scheduled += end - self.offset;
            if end == chunk.len() {
                self.chunks.pop_front();
                self.offset = 0;
            } else {
                self.offset = end;
            }
        }
        // An idle session may wait for the player as long as it likes.
        if self.idle(sink)? {
            self.last_progress = now;
        }
        ensure!(
            now.saturating_duration_since(self.last_progress) < STALL,
            "The voice reply stopped making progress. Restart the conversation."
        );
        Ok(output)
    }

    fn apply(
        &mut self,
        event: &Value,
        sink: &mut impl Sink,
        now: Instant,
    ) -> Result<Option<Output>> {
        self.follow_take(event, now);
        let id = event["response"]["id"].as_str();
        let kind = event["type"].as_str().unwrap_or_default();
        match (kind, id) {
            ("response.created", Some(id)) => {
                self.awaiting = false;
                self.open.push(id.to_owned());
            }
            ("response.done", Some(id)) => self.open.retain(|open| open != id),
            _ => {}
        }
        let processed = self.reply.process(event)?;
        // A press while a typed request waited supersedes its late reply. A reply
        // the held key already cancelled is not cancelled twice.
        if kind == "response.created" && std::mem::take(&mut self.superseded) {
            self.cancel_due |= self.reply.interrupt();
        }
        Ok(match processed {
            Some(ReplyEvent::Text(text)) => Some(Output::Text(text)),
            Some(ReplyEvent::Audio(pcm)) => {
                self.chunks.push_back(pcm);
                None
            }
            Some(ReplyEvent::SpeechStarted) => {
                let cut = !self.open.is_empty()
                    || !self.chunks.is_empty()
                    || sink.pending_samples().map_err(playback)? > 0;
                self.chunks.clear();
                self.offset = 0;
                sink.clear().map_err(playback)?;
                cut.then_some(Output::Interrupted)
            }
            Some(ReplyEvent::Heard(text)) => Some(Output::Heard(text)),
            // A reply was created while the key is held. The reader has muted it.
            Some(ReplyEvent::Cancel) => {
                self.cancel_due = true;
                None
            }
            // Ends are tracked from the raw ids above.
            Some(ReplyEvent::Done) | None => None,
        })
    }

    /// Ends the wait for a take once its reply exists or none will come. Events
    /// of an earlier take do not count, so its own speech must come first.
    fn follow_take(&mut self, event: &Value, now: Instant) {
        let Some(take) = &mut self.take else {
            return;
        };
        let item = event["item_id"].as_str();
        let own = take.item.is_some() && take.item.as_deref() == item;
        let over = match event["type"].as_str().unwrap_or_default() {
            "input_audio_buffer.speech_started" => {
                take.item = item.map(str::to_owned);
                take.until = now + ANSWER_WAIT;
                false
            }
            // The reply to a typed request can still come first.
            "response.created" => take.item.is_some() && !self.awaiting,
            "conversation.item.input_audio_transcription.failed" => own,
            "conversation.item.input_audio_transcription.completed" => {
                own && event["transcript"]
                    .as_str()
                    .is_none_or(|text| text.trim().is_empty())
            }
            _ => false,
        };
        if over {
            self.take = None;
        }
    }

    /// Sends one typed turn on an idle session and plays until the session is idle again.
    pub(in crate::windows) fn speak(
        &mut self,
        runner: &mut impl Runner,
        sink: &mut impl Sink,
        text: &str,
    ) -> Result<Spoken> {
        self.say(runner, sink, text, Instant::now())?;
        let mut spoken = Spoken::default();
        loop {
            match self.poll(runner, sink, Instant::now())? {
                Some(Output::Text(text)) => spoken.text.push_str(&text),
                Some(Output::Interrupted) => spoken.interrupted = true,
                Some(Output::Heard(_)) | None => {}
            }
            if self.idle(sink)? {
                return Ok(spoken);
            }
        }
    }
}

/// Records what the turn plays. Without `instant`, samples stay pending until
/// the test drains them.
#[cfg(test)]
#[derive(Default)]
pub(in crate::windows) struct FakeSink {
    pub(in crate::windows) played: Vec<i16>,
    pub(in crate::windows) writes: Vec<usize>,
    pub(in crate::windows) pending: usize,
    pub(in crate::windows) instant: bool,
    pub(in crate::windows) lost: bool,
}

#[cfg(test)]
impl Sink for FakeSink {
    fn enqueue(&mut self, pcm: &[i16]) -> Result<(), PlaybackError> {
        self.check()?;
        self.played.extend_from_slice(pcm);
        self.writes.push(pcm.len());
        if !self.instant {
            self.pending += pcm.len();
        }
        Ok(())
    }

    fn clear(&mut self) -> Result<(), PlaybackError> {
        self.pending = 0;
        Ok(())
    }

    fn pending_samples(&self) -> Result<usize, PlaybackError> {
        Ok(self.pending)
    }

    fn check(&self) -> Result<(), PlaybackError> {
        if self.lost {
            return Err(PlaybackError::OutputLost);
        }
        Ok(())
    }
}

/// Plays back scripted runner events, then reports no event, and records what was
/// sent. Holds follow `Configured` in `runner.rs`: one current permit, and a
/// recording is delivered once.
#[cfg(test)]
#[derive(Default)]
pub(in crate::windows) struct Script {
    pub(in crate::windows) events: VecDeque<Result<Value, &'static str>>,
    pub(in crate::windows) sent: Vec<Value>,
    pub(in crate::windows) expected: Option<PressPermit>,
    pub(in crate::windows) recordings: Vec<Vec<i16>>,
}

/// The session identity a scripted press is issued for.
#[cfg(test)]
pub(in crate::windows) const SCRIPT_OWNER: u64 = 1;

#[cfg(test)]
impl Holds for Script {
    fn begin_hold(
        &mut self,
        hold: &mut Hold,
        source: u64,
        started_at: Instant,
        start: StreamInstant,
        ceiling: StreamInstant,
    ) -> Result<Option<PressPermit>> {
        let press = Press::issue(SCRIPT_OWNER, source)?;
        let accepted = hold.begin(press, started_at, start, ceiling);
        if matches!(accepted, Ok(false)) {
            return Ok(None);
        }
        if let Some(previous) = self.expected.take() {
            previous.revoke();
        }
        accepted.map_err(|error| anyhow!("Cannot begin the T1 audio hold ({error:?})."))?;
        let permit = PressPermit::new(press);
        self.expected = Some(permit.clone());
        Ok(Some(permit))
    }

    fn send_recording(
        &mut self,
        recording: Recording<'_>,
        current: impl Fn() -> Option<Press>,
    ) -> Result<Delivery> {
        let (press, samples) = recording.into_audio();
        let Some(permit) = self.expected.take_if(|expected| expected.press() == press) else {
            return Ok(Delivery::Discarded);
        };
        if current() != Some(press) || permit.revoked() {
            return Ok(Delivery::Discarded);
        }
        self.recordings.push(samples.to_vec());
        Ok(Delivery::Written)
    }
}

#[cfg(test)]
impl Runner for Script {
    fn read(&mut self) -> Result<Option<Value>> {
        match self.events.pop_front() {
            Some(Ok(event)) => Ok(Some(event)),
            Some(Err(message)) => Err(anyhow!(message)),
            None => Ok(None),
        }
    }

    fn send_event(&mut self, event: Value) -> Result<()> {
        self.sent.push(event);
        Ok(())
    }
}

#[cfg(test)]
mod tests;
