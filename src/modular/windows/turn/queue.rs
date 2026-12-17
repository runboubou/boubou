//! Reply audio on its way to the speaker. This keeps the bounded look-ahead of
//! `Speaker::refill` in `src/live.rs`, which the Windows binary cannot include.

use super::{Sink, playback};
use anyhow::Result;
use std::collections::VecDeque;

/// At most five seconds wait in the speaker queue. The rest stays in the chunks
/// the runner delivered.
pub(super) const AHEAD: usize = 5 * 24_000;
/// Refill in 0.1-second pieces so the speaker never runs dry between writes.
pub(super) const CHUNK: usize = 2_400;

/// Reply audio that the speaker has no room for yet. Each conversation has its
/// own queue, and they share the speaker.
#[derive(Default)]
pub(in crate::windows) struct Queue {
    chunks: VecDeque<Vec<i16>>,
    /// Samples of the first chunk that the speaker already has.
    offset: usize,
    /// What the speaker still had to play after the last refill.
    scheduled: usize,
}

impl Queue {
    pub(in crate::windows) fn push(&mut self, pcm: Vec<i16>) {
        self.chunks.push_back(pcm);
    }

    /// Nothing waits here or in the speaker.
    pub(in crate::windows) fn idle(&self, sink: &impl Sink) -> Result<bool> {
        Ok(self.chunks.is_empty() && sink.pending_samples().map_err(playback)? == 0)
    }

    /// Drops everything that has not played. Returns whether there was any.
    pub(in crate::windows) fn clear(&mut self, sink: &mut impl Sink) -> Result<bool> {
        let cut = !self.idle(sink)?;
        self.chunks.clear();
        self.offset = 0;
        sink.clear().map_err(playback)?;
        Ok(cut)
    }

    /// Tops up the speaker. Returns whether it played or dropped anything since
    /// the last refill.
    pub(in crate::windows) fn refill(&mut self, sink: &mut impl Sink) -> Result<bool> {
        let pending = sink.pending_samples().map_err(playback)?;
        let played = pending < self.scheduled;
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
        Ok(played)
    }
}
