//! Queue speech for playback on the default Windows device.

use super::{Sink, playback};
use crate::windows::log;
use crate::windows::playback::PlaybackError;
use crate::{
    link::{DeliveryStatus, Playback},
    playback::{
        Items,
        gaps::{Chunks, Hold, Stats},
    },
};
use anyhow::Result;
use std::time::Instant;

pub(super) use crate::playback::AHEAD;
/// Refill in 0.1-second pieces so the speaker never runs dry between writes.
pub(super) const CHUNK: usize = 2_400;

/// Tells the trace what the replies' playback was like, and the log when one began.
fn report(sink: &mut impl Sink, now: Instant) {
    while let Some(stats) = sink.take_stats() {
        match stats {
            Stats::First => {
                log::first_audio(now);
                crate::trace("playback.first", format_args!(""));
            }
            Stats::Reply(reply) => crate::trace("playback.reply", format_args!("{reply}")),
        }
    }
}

/// Reply audio that the speaker has no room for yet. Each conversation has its
/// own queue, and they share the speaker.
#[derive(Default)]
pub(in crate::windows) struct Queue {
    chunks: Chunks,
    items: Items,
    hold: Hold,
    /// Samples of the first chunk that the speaker already has.
    offset: usize,
    /// What the speaker still had to play after the last refill.
    scheduled: usize,
}

impl Queue {
    fn waiting(&self) -> usize {
        self.chunks.iter().flatten().map(Vec::len).sum::<usize>() - self.offset
    }

    pub(in crate::windows) fn blocks_capture(&self, press: Instant) -> bool {
        self.items.blocks_capture(press)
    }

    pub(in crate::windows) fn full(&self) -> bool {
        self.scheduled + self.waiting() >= AHEAD
    }

    pub(in crate::windows) fn push(&mut self, item: &str, pcm: Vec<i16>) {
        if self.items.push(item, pcm.len()) {
            self.chunks.push_back(Some(pcm));
        }
    }

    pub(in crate::windows) fn finish(&mut self) {
        if self.items.finish() {
            self.chunks.push_back(None);
        }
    }

    pub(in crate::windows) fn take_due(&mut self) -> Vec<Playback> {
        self.items.take()
    }

    pub(in crate::windows) fn idle(&self, sink: &impl Sink) -> Result<bool> {
        Ok(self.waiting() == 0 && sink.pending_samples().map_err(playback)? == 0)
    }

    pub(in crate::windows) fn clear(&mut self, sink: &mut impl Sink) -> Result<Vec<Playback>> {
        sink.clear().map_err(playback)?;
        let unheard = self.drop_waiting() + sink.take_dropped().unwrap_or(0);
        report(sink, Instant::now());
        self.items.discard(unheard, DeliveryStatus::Interrupted);
        self.items.finish();
        Ok(self.items.take())
    }

    fn drop_waiting(&mut self) -> usize {
        let waiting = self.waiting();
        self.chunks.clear();
        self.scheduled = 0;
        self.hold = Hold::default();
        self.offset = 0;
        waiting
    }

    fn lose(&mut self, sink: &mut impl Sink) {
        let _ = sink.clear();
        let unheard = self.drop_waiting() + sink.take_dropped().unwrap_or(0);
        report(sink, Instant::now());
        sink.release();
        self.items.discard(unheard, DeliveryStatus::Failed);
    }

    /// Tops up the speaker, and goes on with another one if its device was lost. Returns whether
    /// it played or dropped anything since the last refill.
    pub(in crate::windows) fn refill(
        &mut self,
        sink: &mut impl Sink,
        now: Instant,
    ) -> Result<bool> {
        if sink.check().is_err() {
            self.lose(sink);
        }
        sink.look(now);
        if sink.opening() {
            return Ok(false);
        }
        if !sink.available() {
            let waiting = self.drop_waiting();
            self.items.discard(waiting, DeliveryStatus::TextOnly);
            return Ok(waiting != 0);
        }
        let pending = sink.pending_samples().map_err(playback)?;
        // A device callback can drain the last samples at any time. Collect
        // their first-sound report before retiring the corresponding item.
        report(sink, now);
        let played = pending < self.scheduled;
        self.scheduled = pending;
        self.items.drain(pending + self.waiting());
        while let Some(chunk) = self.chunks.front() {
            let Some(chunk) = chunk else {
                sink.finish().map_err(playback)?;
                self.chunks.pop_front();
                self.hold = Hold::default();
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
