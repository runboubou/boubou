//! Drive one typed, spoken turn on the private runner session.
//! The request matches the Unix typed turn in `src/realtime.rs`. Playback keeps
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

fn playback(error: PlaybackError) -> anyhow::Error {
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
    /// The runner heard speech and dropped the rest of this reply.
    pub(in crate::windows) interrupted: bool,
}

pub(in crate::windows) struct Turn {
    reply: Reply,
    /// The first reply created after the request. Only its end finishes the turn.
    id: Option<String>,
    chunks: VecDeque<Vec<i16>>,
    offset: usize,
    scheduled: usize,
    spoken: Spoken,
    answered: bool,
    last_progress: Instant,
}

impl Turn {
    pub(in crate::windows) fn new(now: Instant) -> Self {
        Self {
            reply: Reply::default(),
            id: None,
            chunks: VecDeque::new(),
            offset: 0,
            scheduled: 0,
            spoken: Spoken::default(),
            answered: false,
            last_progress: now,
        }
    }

    /// Applies one polled event, or none, then refills the speaker. Returns the
    /// reply once its `response.done` has arrived and the speaker queue is empty.
    pub(in crate::windows) fn step(
        &mut self,
        event: Option<&Value>,
        sink: &mut impl Sink,
        now: Instant,
    ) -> Result<Option<Spoken>> {
        sink.check().map_err(playback)?;
        if let Some(event) = event {
            self.last_progress = now;
            self.apply(event, sink)?;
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
        if self.answered && self.chunks.is_empty() && sink.pending_samples().map_err(playback)? == 0
        {
            return Ok(Some(std::mem::take(&mut self.spoken)));
        }
        ensure!(
            now.saturating_duration_since(self.last_progress) < STALL,
            "The voice reply stopped making progress. Restart the conversation."
        );
        Ok(None)
    }

    fn apply(&mut self, event: &Value, sink: &mut impl Sink) -> Result<()> {
        let kind = event["type"].as_str().unwrap_or_default();
        let id = event["response"]["id"].as_str();
        if kind == "response.created" && self.id.is_none() {
            self.id = id.map(str::to_owned);
        }
        // The reader also reports the end of an older reply, and none for a
        // reply it muted. Only the end of this turn's reply finishes the turn.
        let ours = kind == "response.done" && id.is_some() && id == self.id.as_deref();
        match self.reply.process(event)? {
            Some(ReplyEvent::Text(text)) => self.spoken.text.push_str(&text),
            Some(ReplyEvent::Audio(pcm)) => self.chunks.push_back(pcm),
            Some(ReplyEvent::SpeechStarted) => {
                // Before the end the runner mutes the rest of the reply. After it,
                // only speech that cuts off queued audio interrupts the reply.
                let unplayed =
                    !self.chunks.is_empty() || sink.pending_samples().map_err(playback)? > 0;
                self.chunks.clear();
                self.offset = 0;
                sink.clear().map_err(playback)?;
                self.spoken.interrupted |= self.id.is_some() && (!self.answered || unplayed);
            }
            // Recognition and cancellation need a held key, which a typed turn never sets.
            Some(ReplyEvent::Done | ReplyEvent::Heard(_) | ReplyEvent::Cancel) | None => {}
        }
        self.answered |= ours;
        Ok(())
    }
}

/// Sends one typed turn on an idle session and plays its reply to the end.
pub(in crate::windows) fn speak(
    runner: &mut impl Runner,
    sink: &mut impl Sink,
    text: &str,
) -> Result<Spoken> {
    for event in request(text) {
        runner.send_event(event)?;
    }
    let mut turn = Turn::new(Instant::now());
    loop {
        let event = runner.read()?;
        if let Some(spoken) = turn.step(event.as_ref(), sink, Instant::now())? {
            return Ok(spoken);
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

#[cfg(test)]
mod tests;
