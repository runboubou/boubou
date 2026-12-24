//! Keep one spoken conversation on the private runner session.
//! The typed request matches the Unix typed turn in `src/realtime.rs`.

use super::capture::hold::{Delivery, Hold, Press, PressPermit, Recording};
use super::playback::PlaybackError;
use super::reply::{Reply, ReplyEvent};
#[cfg(test)]
use crate::gaps::Meter;
use crate::gaps::Stats;
use crate::shared::link::app::App;
use crate::trace::Refusal;
use anyhow::{Result, anyhow, ensure};
use cpal::StreamInstant;
use serde_json::{Value, json};
#[cfg(test)]
use std::collections::VecDeque;
use std::time::{Duration, Instant};

pub(in crate::windows) mod queue;

use queue::Queue;

/// Neither a runner event nor drained playback for this long ends the turn.
/// The Unix session uses the same bound for requests and playback.
pub(in crate::windows) const STALL: Duration = Duration::from_secs(120);
/// How long the runner may take to report speech in a delivered take. It says
/// nothing about a take in which it hears none.
const SPEECH_WAIT: Duration = Duration::from_secs(5);
/// How long the runner may be silent while it owes a reply to a take. It
/// announces the reply with its first audio. Shorter than `STALL`, so a take
/// that never gets a reply does not end the session.
const ANSWER_WAIT: Duration = Duration::from_secs(60);
/// Tells the person that a long hold was sent, but gave no turn.
const NO_WORDS: &str = "No words were recognized. Hold the key and say that again.";

/// Where reply audio goes: the Windows speaker, or a recorder in tests.
pub(in crate::windows) trait Sink {
    /// Lets go of the device while no game is linked, if `reopen` can take one again.
    fn close(&mut self) {}
    fn reopen(&mut self) -> Result<(), PlaybackError> {
        Ok(())
    }

    #[cfg(windows)]
    fn available(&self) -> bool {
        true
    }
    fn enqueue(&mut self, pcm: &[i16]) -> Result<(), PlaybackError>;
    /// The reply that was queued last has no more audio. Changes nothing that plays.
    fn finish(&mut self) -> Result<(), PlaybackError>;
    /// What the replies' playback was like, one thing at a time.
    fn take_stats(&mut self) -> Option<Stats>;
    /// Drops what has not played, for `take_dropped`.
    fn clear(&mut self) -> Result<(), PlaybackError>;
    /// How many samples `clear` has dropped since speech was last queued, however often it was
    /// called. Tells it once. `None` without an output device, where nothing was heard at all.
    fn take_dropped(&mut self) -> Option<usize>;
    fn pending_samples(&self) -> Result<usize, PlaybackError>;
    fn check(&self) -> Result<(), PlaybackError>;
}

#[cfg(windows)]
impl Device for super::playback::Speaker {
    fn open() -> Result<Self, PlaybackError> {
        Self::open()
    }
}

#[cfg(windows)]
impl Sink for super::playback::Speaker {
    fn enqueue(&mut self, pcm: &[i16]) -> Result<(), PlaybackError> {
        Self::enqueue(self, pcm)
    }

    fn finish(&mut self) -> Result<(), PlaybackError> {
        Self::finish(self)
    }

    fn take_stats(&mut self) -> Option<Stats> {
        Self::take_stats(self)
    }

    fn clear(&mut self) -> Result<(), PlaybackError> {
        Self::clear(self)
    }

    fn take_dropped(&mut self) -> Option<usize> {
        Self::take_dropped(self)
    }

    fn pending_samples(&self) -> Result<usize, PlaybackError> {
        Self::pending_samples(self)
    }

    fn check(&self) -> Result<(), PlaybackError> {
        Self::check(self)
    }
}

/// Opens the output device that is the default by then.
pub(in crate::windows) trait Device: Sink + Sized {
    fn open() -> Result<Self, PlaybackError>;
}

/// No output device: reply audio is dropped as it arrives, and only its text shows.
impl<S: Device> Sink for Option<S> {
    fn close(&mut self) {
        *self = None;
    }

    fn reopen(&mut self) -> Result<(), PlaybackError> {
        *self = match S::open() {
            Err(PlaybackError::OutputUnavailable) => None,
            device => Some(device?),
        };
        Ok(())
    }

    #[cfg(windows)]
    fn available(&self) -> bool {
        self.as_ref().is_some_and(Sink::available)
    }

    fn enqueue(&mut self, pcm: &[i16]) -> Result<(), PlaybackError> {
        self.as_mut().map_or(Ok(()), |sink| sink.enqueue(pcm))
    }

    fn finish(&mut self) -> Result<(), PlaybackError> {
        self.as_mut().map_or(Ok(()), |sink| sink.finish())
    }

    fn take_stats(&mut self) -> Option<Stats> {
        self.as_mut().and_then(|sink| sink.take_stats())
    }

    fn clear(&mut self) -> Result<(), PlaybackError> {
        self.as_mut().map_or(Ok(()), |sink| sink.clear())
    }

    fn take_dropped(&mut self) -> Option<usize> {
        self.as_mut().and_then(|sink| sink.take_dropped())
    }

    fn pending_samples(&self) -> Result<usize, PlaybackError> {
        self.as_ref().map_or(Ok(0), |sink| sink.pending_samples())
    }

    fn check(&self) -> Result<(), PlaybackError> {
        self.as_ref().map_or(Ok(()), |sink| sink.check())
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

/// Evidence required to admit a press.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::windows) enum Requirement {
    Local,
    Observed(Instant),
}

/// Who a held key talks to.
pub(in crate::windows) trait Talk {
    /// A requirement may be given only once; `None` means still waiting.
    fn required_through(
        &mut self,
        earliest: Option<Instant>,
        press: Instant,
        previous: Option<Instant>,
    ) -> Option<Requirement>;
    /// Why the last answer for this press was `None`. Asked only while the trace is on.
    fn refusal(
        &self,
        _earliest: Option<Instant>,
        _press: Instant,
        _previous: Option<Instant>,
    ) -> Option<Refusal> {
        None
    }
    /// The key went down. Stops the current reply. Returns whether to report that a
    /// reply was cut off. Comes before any audio of the hold.
    fn press(&mut self, runner: &mut impl Runner, sink: &mut impl Sink) -> Result<bool>;
    /// The accepted press opens the microphone now, which can block for long.
    fn opening(&mut self) {}
    /// The recording was delivered. `now` is from before the write. `release` follows.
    fn take_sent(&mut self, now: Instant);
    /// A hold long enough for words is over, and no newer press replaced it. `unsent` is what to
    /// tell the person if nothing was sent. A game shows its own text.
    fn long_hold(&mut self, _unsent: Option<&'static str>) {}
    /// The press is over, with or without a recording. Can come twice for one press.
    fn release(&mut self);
    /// The game that takes held speech now, and until when without a newer status. `None`
    /// keeps the talk key off. Only the desktop app asks.
    fn talk_until(&self) -> Option<(App<'_>, Instant)> {
        None
    }
}

impl Talk for Conversation {
    fn required_through(
        &mut self,
        _earliest: Option<Instant>,
        _press: Instant,
        _previous: Option<Instant>,
    ) -> Option<Requirement> {
        Some(Requirement::Local)
    }

    fn press(&mut self, runner: &mut impl Runner, sink: &mut impl Sink) -> Result<bool> {
        Self::press(self, runner, sink)
    }

    fn take_sent(&mut self, now: Instant) {
        Self::take_sent(self, now);
    }

    fn long_hold(&mut self, unsent: Option<&'static str>) {
        match unsent {
            None => self.takes.long = true,
            line => self.takes.notice = line,
        }
    }

    fn release(&mut self) {
        Self::release(self);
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
    anyhow!(error)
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

/// Delivered takes that the runner may still answer. It refuses another request
/// while it prepares a reply, and can owe several.
#[derive(Default)]
struct Takes {
    /// The wait for speech in the last take ends here.
    unheard: Option<Instant>,
    /// Items with speech and no final transcription yet.
    items: Vec<String>,
    /// Transcriptions with words whose reply has not been created.
    owed: usize,
    /// The wait for `items` and `owed` ends here.
    until: Option<Instant>,
    /// Takes without reported speech, for the trace: when to give each up, and its reason then.
    quiet: Vec<(Instant, &'static str)>,
    /// The last press gave a long take, and nothing is known of its words yet.
    long: bool,
    /// A line for the person, reported once.
    notice: Option<&'static str>,
}

/// Traces why a delivered take gave no turn.
fn trace_unheard(reason: &str) {
    crate::trace("hold.unheard", format_args!("reason={reason}"));
}

impl Takes {
    fn sent(&mut self, now: Instant) {
        self.unheard = Some(now + SPEECH_WAIT);
        self.quiet.push((now + SPEECH_WAIT, "NoSpeech"));
    }

    fn waiting(&self) -> bool {
        self.unheard.is_some() || !self.items.is_empty() || self.owed > 0
    }

    /// `asked` means that a typed request still waits for its own reply.
    fn follow(&mut self, event: &Value, asked: bool, now: Instant) {
        let item = event["item_id"].as_str();
        // The item of the last take, once its speech was reported.
        let last = self.unheard.is_none() && self.items.last().map(String::as_str) == item;
        match (event["type"].as_str().unwrap_or_default(), item) {
            ("input_audio_buffer.speech_started", Some(item)) => {
                self.unheard = None;
                // The runner reports speech soon, so this is most likely the last take.
                self.quiet.pop();
                self.items.push(item.to_owned());
                // New speech cancels every reply the runner was preparing. An
                // item still being transcribed keeps its turn.
                self.owed = 0;
            }
            ("conversation.item.input_audio_transcription.completed", Some(item)) => {
                let words = event["transcript"]
                    .as_str()
                    .is_some_and(|text| !text.trim().is_empty());
                if words {
                    // The runner joins a take to an unanswered one without reporting its speech.
                    self.long &= !last && self.unheard.is_none();
                    for (_, reason) in &mut self.quiet {
                        *reason = "NoSpeechOrJoined";
                    }
                }
                if self.end(item) {
                    if words {
                        self.owed += 1;
                    } else {
                        trace_unheard("NoWords");
                        self.no_words(last);
                    }
                }
            }
            ("conversation.item.input_audio_transcription.failed", Some(item)) => {
                if self.end(item) {
                    trace_unheard("Failed");
                    self.no_words(last);
                }
            }
            ("response.created", _) if !asked => self.owed = self.owed.saturating_sub(1),
            // A cancel also drops the replies not created yet, without an event.
            ("response.done", _) if event["response"]["status"] == "cancelled" => self.owed = 0,
            _ => {}
        }
        self.until = Some(now + ANSWER_WAIT);
    }

    /// Tells the person once, if this was the last take and a long one.
    fn no_words(&mut self, last: bool) {
        if last && std::mem::take(&mut self.long) {
            self.notice = Some(NO_WORDS);
        }
    }

    /// Whether the item was still being transcribed.
    fn end(&mut self, item: &str) -> bool {
        let before = self.items.len();
        self.items.retain(|open| open != item);
        self.items.len() < before
    }

    fn expire(&mut self, now: Instant) {
        let quiet = self.unheard.take_if(|until| *until <= now).is_some();
        self.no_words(quiet);
        for (_, reason) in self.quiet.extract_if(.., |(until, _)| *until <= now) {
            trace_unheard(reason);
        }
        if self.until.take_if(|until| *until <= now).is_some() {
            self.no_words(self.unheard.is_none() && !self.items.is_empty());
            for _ in self.items.drain(..) {
                trace_unheard("NoTranscript");
            }
            for _ in 0..std::mem::take(&mut self.owed) {
                trace_unheard("NoReply");
            }
        }
    }
}

/// The session is over, as when a game takes the runner.
impl Drop for Takes {
    fn drop(&mut self) {
        for _ in 0..self.quiet.len() + self.items.len() {
            trace_unheard("Interrupted");
        }
    }
}

/// One private runner session, and the only reader of its events. Replies play
/// whether or not this host asked for them, as in `src/live.rs`.
pub(in crate::windows) struct Conversation {
    reply: Reply,
    /// A typed request was sent and no reply has been created since.
    awaiting: bool,
    takes: Takes,
    /// Replies created and not yet ended, muted or not. The reader reports no
    /// end for a muted reply, so ends are tracked here from the raw ids.
    open: Vec<String>,
    queue: Queue,
    last_progress: Instant,
    /// The key was pressed while a typed request waited. Its reply is cancelled.
    superseded: bool,
    /// A reply must be cancelled once the current event has been applied.
    cancel_due: bool,
    /// What the runner must then know about speech that the event stopped.
    heard: Vec<Value>,
}

impl Conversation {
    pub(in crate::windows) fn new(now: Instant) -> Self {
        Self {
            reply: Reply::default(),
            awaiting: false,
            takes: Takes::default(),
            open: Vec::new(),
            queue: Queue::default(),
            last_progress: now,
            superseded: false,
            cancel_due: false,
            heard: Vec::new(),
        }
    }

    /// No reply is awaited, open or queued, and the speaker has drained.
    pub(in crate::windows) fn idle(&self, sink: &impl Sink) -> Result<bool> {
        Ok(!self.awaiting
            && !self.takes.waiting()
            && self.open.is_empty()
            && self.queue.idle(sink)?)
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
        let cut = cancel || !self.queue.idle(sink)?;
        // The runner has to know of the cancel before.
        for event in self.queue.clear(sink)? {
            runner.send_event(event)?;
        }
        self.reply.set_held(true);
        self.superseded |= self.awaiting;
        self.takes.long = false;
        Ok(cut)
    }

    /// A line for the person about a hold that came to nothing, reported once.
    pub(in crate::windows) fn notice(&mut self) -> Option<&'static str> {
        self.takes.notice.take()
    }

    /// A recording was delivered. The runner answers it unasked, unless it hears
    /// no words.
    pub(in crate::windows) fn take_sent(&mut self, now: Instant) {
        self.takes.sent(now);
        self.last_progress = now;
    }

    /// The player released the talk key. Replies created from now on play.
    pub(in crate::windows) fn release(&mut self) {
        self.reply.set_held(false);
    }

    /// Reads at most one runner event, applies it, and sends any cancel it made due, then how much
    /// was heard of speech that it stopped.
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
        for event in self.heard.drain(..) {
            runner.send_event(event)?;
        }
        Ok(output)
    }

    /// Applies one polled event, or none, then refills the speaker. What it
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
        self.takes.expire(now);
        if self.queue.refill(sink, now)? {
            self.last_progress = now;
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
        self.takes.follow(event, self.awaiting, now);
        let id = event["response"]["id"].as_str();
        let kind = event["type"].as_str().unwrap_or_default();
        match (kind, id) {
            ("response.created", Some(id)) => {
                self.awaiting = false;
                self.open.push(id.to_owned());
            }
            ("response.done", Some(id)) => {
                self.open.retain(|open| open != id);
                self.queue.finish();
            }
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
                self.queue.push(pcm, event["item_id"].as_str());
                None
            }
            Some(ReplyEvent::SpeechStarted) => {
                let cut = !self.open.is_empty() || !self.queue.idle(sink)?;
                self.heard = self.queue.clear(sink)?;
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
    pub(in crate::windows) dropped: usize,
    pub(in crate::windows) instant: bool,
    pub(in crate::windows) lost: bool,
    /// Hears audio as it plays: at once if `instant`, or when the test plays it.
    pub(in crate::windows) meter: Meter,
}

#[cfg(test)]
impl Device for FakeSink {
    fn open() -> Result<Self, PlaybackError> {
        Ok(Self::default())
    }
}

#[cfg(test)]
impl Sink for FakeSink {
    fn enqueue(&mut self, pcm: &[i16]) -> Result<(), PlaybackError> {
        self.check()?;
        self.played.extend_from_slice(pcm);
        self.writes.push(pcm.len());
        self.dropped = 0;
        self.meter.push(pcm);
        if self.instant {
            self.meter.played(pcm.len(), 0);
        } else {
            self.pending += pcm.len();
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<(), PlaybackError> {
        self.meter.finish();
        Ok(())
    }

    fn take_stats(&mut self) -> Option<Stats> {
        self.meter.take()
    }

    fn clear(&mut self) -> Result<(), PlaybackError> {
        self.dropped += std::mem::take(&mut self.pending);
        self.meter.clear();
        Ok(())
    }

    fn take_dropped(&mut self) -> Option<usize> {
        Some(std::mem::take(&mut self.dropped))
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
