//! Queue speech for playback on the default Windows device.

use super::{Sink, playback};
use crate::gaps::{self, Chunks, Hold, Items, Stats};
use crate::host::log;
use crate::host::playback::PlaybackError;
use anyhow::Result;
use serde_json::Value;
use std::time::Instant;

/// At most five seconds wait in the speaker queue. The rest stays in the chunks
/// the runner delivered.
pub(super) const AHEAD: usize = 5 * 24_000;
/// Refill in 0.1-second pieces so the speaker never runs dry between writes.
pub(super) const CHUNK: usize = 2_400;

/// Tells the trace what the replies' playback was like, and the log when one began.
fn report(sink: &mut impl Sink, now: Instant) {
    gaps::report(|| {
        let stats = sink.take_stats();
        if stats == Some(Stats::First) {
            log::first_audio(now);
        }
        stats
    });
}

/// What became of the audio of a reply.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(in crate::host) enum Outcome {
    #[default]
    Played,
    /// Some of it was lost with the output device.
    Cut,
    /// There was no output device.
    TextOnly,
}

/// Reply audio that the speaker has no room for yet. Each conversation has its
/// own queue, and they share the speaker.
#[derive(Default)]
pub(in crate::host) struct Queue {
    chunks: Chunks,
    items: Items,
    hold: Hold,
    /// Samples of the first chunk that the speaker already has.
    offset: usize,
    /// What the speaker still had to play after the last refill.
    scheduled: usize,
    /// The runner still sends the last reply.
    open: bool,
    /// The rest of that reply is dropped, because the output device changed during it.
    cut: bool,
    /// How much of the speech in `items` nobody heard, once a lost device has cut that reply.
    unheard: Option<usize>,
    /// The start of the first reply here was dropped without an output device.
    begun: bool,
    /// Of the reply whose audio was here last.
    outcome: Outcome,
    /// What the runner has to know about lost speech. It ignores this until the reply has ended.
    due: Vec<Value>,
}

impl Queue {
    /// Stop draining the model stream until the device has room again.
    pub(in crate::host) fn full(&self) -> bool {
        self.scheduled + self.chunks.iter().flatten().map(Vec::len).sum::<usize>() - self.offset
            >= AHEAD
    }

    /// `item` is the conversation item that the speech belongs to.
    pub(in crate::host) fn push(&mut self, pcm: Vec<i16>, item: Option<&str>) {
        self.open = true;
        if self.cut {
            let Some(unheard) = &mut self.unheard else {
                return;
            };
            *unheard += pcm.len();
            self.outcome = Outcome::Cut;
        }
        if let Some(item) = item {
            self.items.push(item, pcm.len());
        }
        if !self.cut {
            self.chunks.push_back(Some(pcm));
        }
    }

    /// The reply has no more audio. The speaker learns it once it has all of it.
    pub(in crate::host) fn finish(&mut self) {
        self.open = false;
        if !std::mem::take(&mut self.cut) {
            self.chunks.push_back(None);
        } else if let Some(unheard) = self.unheard.take() {
            let items = std::mem::take(&mut self.items);
            self.due.append(&mut items.heard(unheard));
        }
    }

    /// What the runner has to know by now about speech that a lost device did not play.
    pub(in crate::host) fn take_due(&mut self) -> Vec<Value> {
        std::mem::take(&mut self.due)
    }

    /// Asked once nothing of the reply waits.
    pub(in crate::host) fn outcome(&self) -> Outcome {
        self.outcome
    }

    /// Nothing waits here or in the speaker.
    pub(in crate::host) fn idle(&self, sink: &impl Sink) -> Result<bool> {
        Ok(!self.chunks.iter().any(Option::is_some)
            && sink.pending_samples().map_err(playback)? == 0)
    }

    /// Drops everything that has not played. Returns what the runner has to know about it, once it
    /// knows of the cancel: how much was heard. Text-only replies need no correction.
    pub(in crate::host) fn clear(&mut self, sink: &mut impl Sink) -> Result<Vec<Value>> {
        self.skip_begun();
        let waiting = self.drop_waiting();
        let items = std::mem::take(&mut self.items);
        let unheard = self.unheard.take();
        (self.open, self.cut) = (false, false);
        sink.clear().map_err(playback)?;
        // Include what the talk key just cleared. While opening, the device has
        // taken no samples, but the speech waiting here was still due to play.
        let dropped = sink.take_dropped().or_else(|| sink.opening().then_some(0));
        report(sink, Instant::now());
        let mut due = self.take_due();
        if let Some(unheard) = unheard.or(dropped.map(|dropped| waiting + dropped)) {
            due.append(&mut items.heard(unheard));
        }
        Ok(due)
    }

    /// Returns how much speech this was.
    fn drop_waiting(&mut self) -> usize {
        let waiting = self.chunks.iter().flatten().map(Vec::len).sum::<usize>() - self.offset;
        self.chunks.clear();
        self.scheduled = 0;
        self.hold = Hold::default();
        (self.offset, self.begun) = (0, false);
        waiting
    }

    /// Drops all speech that the lost device has not played, and what follows of an open reply.
    fn lose(&mut self, sink: &mut impl Sink) {
        // A device that cannot even say what it had left has nothing more to tell.
        let _ = sink.clear();
        let unheard = self.drop_waiting() + sink.take_dropped().unwrap_or(0);
        report(sink, Instant::now());
        sink.release();
        if unheard > 0 {
            self.outcome = Outcome::Cut;
        }
        if !self.open {
            let items = std::mem::take(&mut self.items);
            self.due.append(&mut items.heard(unheard));
        } else if !self.cut {
            (self.cut, self.unheard) = (true, Some(unheard));
        }
    }

    /// A reply that began without a device stays text only, even on a new device.
    fn skip_begun(&mut self) {
        if !std::mem::take(&mut self.begun) {
            return;
        }
        self.hold = Hold::default();
        self.offset = 0;
        while let Some(chunk) = self.chunks.pop_front() {
            if chunk.is_none() {
                return;
            }
        }
        self.cut = true;
    }

    /// Tops up the speaker, and goes on with another one if its device was lost. Returns whether
    /// it played or dropped anything since the last refill.
    pub(in crate::host) fn refill(&mut self, sink: &mut impl Sink, now: Instant) -> Result<bool> {
        report(sink, now);
        if sink.check().is_err() {
            self.lose(sink);
        }
        if sink.look(now) {
            self.skip_begun();
        }
        if sink.opening() {
            return Ok(false);
        }
        let pending = sink.pending_samples().map_err(playback)?;
        let played = pending < self.scheduled;
        self.scheduled = pending;
        while let Some(chunk) = self.chunks.front() {
            let Some(chunk) = chunk else {
                sink.finish().map_err(playback)?;
                self.chunks.pop_front();
                self.hold = Hold::default();
                self.begun = false;
                continue;
            };
            if self.scheduled >= AHEAD
                || (self.hold).keeps(&self.chunks, self.offset, self.scheduled, now)
            {
                break;
            }
            let room = (AHEAD - self.scheduled).min(CHUNK);
            let end = (self.offset + room).min(chunk.len());
            match sink.enqueue(&chunk[self.offset..end]) {
                // Just now. The next refill sees to it.
                Err(PlaybackError::OutputLost) => break,
                queued => queued.map_err(playback)?,
            }
            self.begun = !sink.available();
            self.outcome = if self.begun {
                Outcome::TextOnly
            } else {
                Outcome::Played
            };
            self.scheduled += end - self.offset;
            if end == chunk.len() {
                self.chunks.pop_front();
                self.offset = 0;
            } else {
                self.offset = end;
            }
        }
        Ok(played)
    }
}
