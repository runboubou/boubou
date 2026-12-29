//! Map talk-key times onto the microphone's stream clock (#181 §3.6).
//!
//! On Windows, `Instant` and cpal's WASAPI timestamps both come from QPC, but
//! their origins can differ (see `Hold::begin`). One paired read anchors them.
//! Every mapping is moved inward by the anchor's uncertainty, so a hold never
//! takes audio from before the press or after the release, as far as the packets'
//! times are right. `packets` evens those out.

use super::super::capture::hold::MAX_HOLD;
use cpal::StreamInstant;
use std::time::{Duration, Instant};

/// cpal reports WASAPI times on a 100-nanosecond grid, rounded down.
const TICK: Duration = Duration::from_nanos(100);
/// Allowance for the error of the device's capture timestamps, which cpal does
/// not report. To be measured on Windows 11 hardware.
pub(in crate::windows) const DEVICE_SLACK: Duration = Duration::from_millis(1);
/// The widest paired read that still anchors the clocks.
const MAX_SPREAD: Duration = Duration::from_micros(50);

pub(in crate::windows) struct Anchor {
    instant: Instant,
    stream: StreamInstant,
    /// How far a mapped time can be from the true one, in either direction.
    slack: Duration,
}

impl Anchor {
    /// Reads the clocks up to `tries` times and keeps the narrowest read. `read`
    /// returns `Instant::now()`, then the stream's now, then `Instant::now()`.
    /// `None` when no read is narrow enough.
    pub(in crate::windows) fn sample(
        mut read: impl FnMut() -> (Instant, StreamInstant, Instant),
        tries: usize,
        device: Duration,
    ) -> Option<Self> {
        (0..tries)
            .filter_map(|_| {
                let (before, stream, after) = read();
                Some((after.checked_duration_since(before)?, before, stream))
            })
            .filter(|(spread, ..)| *spread <= MAX_SPREAD)
            .min_by_key(|(spread, ..)| *spread)
            .map(|(spread, before, stream)| Self {
                instant: before + spread / 2,
                stream,
                slack: spread / 2 + TICK + device,
            })
    }

    #[cfg(test)]
    pub(in crate::windows) fn slack(&self) -> Duration {
        self.slack
    }

    fn map(&self, at: Instant) -> Option<StreamInstant> {
        match at.checked_duration_since(self.instant) {
            Some(later) => self.stream.checked_add(later),
            None => self.stream.checked_sub(self.instant - at),
        }
    }

    /// The hold for a press at `at`: from just after the press to just before
    /// the 30-second limit. `None` when Hold would refuse it.
    pub(in crate::windows) fn interval(
        &self,
        at: Instant,
    ) -> Option<(StreamInstant, StreamInstant)> {
        let start = self.map(at)?.checked_add(self.slack)?;
        let ceiling = self
            .map(at.checked_add(MAX_HOLD)?)?
            .checked_sub(self.slack)?;
        // The span is 30 seconds less both insets. Hold refuses a ceiling
        // before the start.
        ceiling.checked_duration_since(start)?;
        Some((start, ceiling))
    }

    /// The end of a hold released at `at`: just before the release. The span
    /// from the interval's start is never longer than the physical hold. A tap
    /// shorter than the uncertainty ends before its start, and the hold drops it.
    pub(in crate::windows) fn bound(&self, at: Instant) -> Option<StreamInstant> {
        self.map(at)?.checked_sub(self.slack)
    }

    /// The latest stream time audio may reach while key times up to `through`
    /// have been observed. A release observed later maps no earlier than this,
    /// so pushing audio up to the gate never passes it.
    pub(in crate::windows) fn gate(&self, through: Instant) -> Option<StreamInstant> {
        // Packet starts can sit one grid step above their reported time.
        self.bound(through)?.checked_sub(2 * TICK)
    }
}

#[cfg(test)]
mod tests;
