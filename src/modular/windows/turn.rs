//! Keep one spoken conversation on the private runner session.
//! The typed request matches the Unix typed turn in `src/realtime.rs`. Playback keeps
//! the bounded look-ahead of `Speaker::refill` in `src/live.rs`, which the
//! Windows binary cannot include.

use super::playback::PlaybackError;
use super::reply::{Reply, ReplyEvent};
use anyhow::{Result, anyhow, ensure};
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

/// One private runner session, and the only reader of its events. Replies play
/// whether or not this host asked for them, as in `src/live.rs`.
pub(in crate::windows) struct Conversation {
    reply: Reply,
    /// A typed request was sent and no reply has been created since. Recordings
    /// never set this: a tap or a hold with no words gets no reply.
    awaiting: bool,
    /// Replies created and not yet ended, muted or not. The reader reports no
    /// end for a muted reply, so ends are tracked here from the raw ids.
    open: Vec<String>,
    chunks: VecDeque<Vec<i16>>,
    offset: usize,
    scheduled: usize,
    last_progress: Instant,
}

impl Conversation {
    pub(in crate::windows) fn new(now: Instant) -> Self {
        Self {
            reply: Reply::default(),
            awaiting: false,
            open: Vec::new(),
            chunks: VecDeque::new(),
            offset: 0,
            scheduled: 0,
            last_progress: now,
        }
    }

    /// No reply is awaited, open or queued, and the speaker has drained.
    pub(in crate::windows) fn idle(&self, sink: &impl Sink) -> Result<bool> {
        Ok(!self.awaiting
            && self.open.is_empty()
            && self.chunks.is_empty()
            && sink.pending_samples().map_err(playback)? == 0)
    }

    /// Sends one typed turn. Interrupting a reply by key comes with the key handling.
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

    /// Applies one polled event, or none, then refills the speaker.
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
            output = self.apply(event, sink)?;
        }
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

    fn apply(&mut self, event: &Value, sink: &mut impl Sink) -> Result<Option<Output>> {
        let id = event["response"]["id"].as_str();
        match (event["type"].as_str().unwrap_or_default(), id) {
            ("response.created", Some(id)) => {
                self.awaiting = false;
                self.open.push(id.to_owned());
            }
            ("response.done", Some(id)) => self.open.retain(|open| open != id),
            _ => {}
        }
        Ok(match self.reply.process(event)? {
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
            // Ends are tracked from the raw ids above. Cancelling a reply created
            // while the key is held comes with the key handling.
            Some(ReplyEvent::Done | ReplyEvent::Cancel) | None => None,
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
            let event = runner.read()?;
            match self.step(event.as_ref(), sink, Instant::now())? {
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

/// Plays back scripted runner events, then reports no event, and records what was sent.
#[cfg(test)]
#[derive(Default)]
pub(in crate::windows) struct Script {
    pub(in crate::windows) events: VecDeque<Result<Value, &'static str>>,
    pub(in crate::windows) sent: Vec<Value>,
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
