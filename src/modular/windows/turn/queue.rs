//! Reply audio on its way to the speaker. This keeps the bounded look-ahead of
//! `Speaker::refill` in `src/live.rs`, which the Windows binary cannot include.

use super::{Sink, playback};
use crate::gaps::{self, Chunks, Hold, Items};
use anyhow::Result;
use serde_json::Value;
use std::time::Instant;

/// At most five seconds wait in the speaker queue. The rest stays in the chunks
/// the runner delivered.
pub(super) const AHEAD: usize = 5 * 24_000;
/// Refill in 0.1-second pieces so the speaker never runs dry between writes.
pub(super) const CHUNK: usize = 2_400;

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
    /// `item` is the conversation item that the speech belongs to.
    pub(in crate::windows) fn push(&mut self, pcm: Vec<i16>, item: Option<&str>) {
        if let Some(item) = item {
            self.items.push(item, pcm.len());
        }
        self.chunks.push_back(Some(pcm));
    }

    /// The reply has no more audio. The speaker learns it once it has all of it.
    pub(in crate::windows) fn finish(&mut self) {
        self.chunks.push_back(None);
    }

    /// Nothing waits here or in the speaker.
    pub(in crate::windows) fn idle(&self, sink: &impl Sink) -> Result<bool> {
        Ok(!self.chunks.iter().any(Option::is_some)
            && sink.pending_samples().map_err(playback)? == 0)
    }

    /// Drops everything that has not played. Returns what the runner has to know about it, once it
    /// knows of the cancel: how much was heard. No events without an output device.
    pub(in crate::windows) fn clear(&mut self, sink: &mut impl Sink) -> Result<Vec<Value>> {
        let waiting = self.chunks.iter().flatten().map(Vec::len).sum::<usize>() - self.offset;
        let items = std::mem::take(&mut self.items);
        self.chunks.clear();
        self.hold = Hold::default();
        self.offset = 0;
        sink.clear().map_err(playback)?;
        // Also what the talk key has cleared just before this.
        let dropped = sink.take_dropped();
        gaps::report(|| sink.take_stats());
        Ok(dropped.map_or_else(Vec::new, |dropped| items.heard(waiting + dropped)))
    }

    /// Tops up the speaker. Returns whether it played or dropped anything since
    /// the last refill.
    pub(in crate::windows) fn refill(
        &mut self,
        sink: &mut impl Sink,
        now: Instant,
    ) -> Result<bool> {
        gaps::report(|| sink.take_stats());
        let pending = sink.pending_samples().map_err(playback)?;
        let played = pending < self.scheduled;
        self.scheduled = pending;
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
            sink.enqueue(&chunk[self.offset..end]).map_err(playback)?;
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
