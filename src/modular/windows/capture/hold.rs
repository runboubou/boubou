use std::collections::TryReserveError;
use std::time::{Duration, Instant};

use super::*;

const MAX_SAMPLES: usize = 480_256;
const MAX_FRAMES: usize = MAX_SAMPLES.div_ceil(OUTPUT_FRAME);
const MAX_HOLD: Duration = Duration::from_secs(30);
const DRAIN_WAIT: Duration = Duration::from_millis(100);

/// The owner issues globally increasing sequences for genuine presses on this stream.
/// Queued packets and commands carry the original token, including on a reused stream.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::windows) struct Press {
    pub owner: u64,
    pub source: u64,
    pub sequence: u64,
}

#[derive(Debug, Eq, PartialEq)]
pub(in crate::windows) enum EndReason {
    Released,
    Limit,
}

#[derive(Debug, Eq, PartialEq)]
pub(in crate::windows) struct Recording<'a> {
    pub press: Press,
    pub start: StreamInstant,
    pub end: StreamInstant,
    pub samples: &'a [i16],
    pub frame_times: &'a [StreamInstant],
    pub reason: EndReason,
    pub capacity_limited: bool,
}

#[derive(Debug, Eq, PartialEq)]
pub(in crate::windows) enum Outcome<'a> {
    Pending,
    Recording(Recording<'a>),
    Empty(Press),
    Discarded(Press, Option<CaptureError>),
}

#[derive(Debug)]
pub(in crate::windows) enum SetupError {
    Config(CaptureError),
    Storage(TryReserveError),
}

struct Storage {
    samples: Vec<i16>,
    frame_times: Vec<StreamInstant>,
    capacity_limited: bool,
}

impl Storage {
    fn new() -> Result<Self, TryReserveError> {
        let mut samples = Vec::new();
        let mut frame_times = Vec::new();
        samples.try_reserve_exact(MAX_SAMPLES)?;
        frame_times.try_reserve_exact(MAX_FRAMES)?;
        Ok(Self {
            samples,
            frame_times,
            capacity_limited: false,
        })
    }

    fn append(&mut self, frame: TimedPcm<'_>) {
        let count = if self.frame_times.len() < MAX_FRAMES {
            frame.samples.len().min(MAX_SAMPLES - self.samples.len())
        } else {
            0
        };
        self.capacity_limited |= count < frame.samples.len();
        if count != 0 {
            self.frame_times.push(frame.captured_at);
            self.samples.extend_from_slice(&frame.samples[..count]);
        }
    }

    fn clear(&mut self) {
        self.samples.clear();
        self.frame_times.clear();
        self.capacity_limited = false;
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Release {
    at: Instant,
    bound: StreamInstant,
}

struct Active {
    press: Press,
    started_at: Instant,
    deadline: Instant,
    observed_at: Instant,
    start: StreamInstant,
    ceiling: StreamInstant,
    release: Option<Release>,
    watermark: Option<StreamInstant>,
}

impl Active {
    fn time_error(&self, now: Instant) -> Option<CaptureError> {
        if now < self.observed_at || self.release.is_some_and(|release| now < release.at) {
            return Some(CaptureError::InvalidClock);
        }
        let endpoint = self
            .release
            .map_or(self.deadline, |release| release.at.min(self.deadline));
        if now
            .checked_duration_since(endpoint)
            .is_some_and(|elapsed| elapsed >= DRAIN_WAIT)
        {
            return Some(CaptureError::DrainExpired);
        }
        None
    }
}

struct AwaitingRelease {
    press: Press,
    deadline: Instant,
    start: StreamInstant,
}

pub(in crate::windows) struct Hold {
    converter: Converter,
    storage: Storage,
    last_sequence: Option<u64>,
    polled_through: Option<Instant>,
    active: Option<Active>,
    awaiting_release: Option<AwaitingRelease>,
    discarded: Option<(Press, Option<CaptureError>)>,
}

impl Hold {
    pub fn new(source: u64, config: &cpal::SupportedStreamConfig) -> Result<Self, SetupError> {
        Ok(Self {
            converter: Converter::new(source, config).map_err(SetupError::Config)?,
            storage: Storage::new().map_err(SetupError::Storage)?,
            last_sequence: None,
            polled_through: None,
            active: None,
            awaiting_release: None,
            discarded: None,
        })
    }

    /// The caller maps the original press and original press plus 30 seconds to
    /// conservative stream bounds independently. Both bounds account for uncertainty.
    /// Cancel the affected press if the bounds cannot be established.
    pub fn begin(
        &mut self,
        press: Press,
        started_at: Instant,
        start: StreamInstant,
        ceiling: StreamInstant,
    ) -> Result<bool, CaptureError> {
        if press.source != self.converter.source
            || self
                .last_sequence
                .is_some_and(|last| press.sequence <= last)
        {
            return Ok(false);
        }
        self.last_sequence = Some(press.sequence);
        if self
            .awaiting_release
            .as_ref()
            .is_some_and(|waiting| waiting.press.owner == press.owner)
        {
            return Ok(false);
        }
        let previous = self.active.take();
        self.awaiting_release = None;
        self.discarded = None;
        self.storage.clear();
        if self.polled_through.is_some_and(|poll| started_at < poll)
            || previous.is_some_and(|active| {
                started_at
                    < active
                        .release
                        .map_or(active.started_at, |release| release.at)
            })
        {
            self.converter.discard();
            return Err(CaptureError::InvalidClock);
        }
        let Some(deadline) = started_at.checked_add(MAX_HOLD) else {
            self.converter.discard();
            return Err(CaptureError::InvalidClock);
        };
        self.converter.begin(start, Some(ceiling))?;
        self.active = Some(Active {
            press,
            started_at,
            deadline,
            observed_at: started_at,
            start,
            ceiling,
            release: None,
            watermark: None,
        });
        Ok(true)
    }

    /// `now` is the current processing time, separate from CPAL's stream timestamps.
    pub fn push<T: SizedSample>(
        &mut self,
        press: Press,
        input: &[T],
        info: &InputCallbackInfo,
        now: Instant,
    ) where
        f64: FromSample<T>,
    {
        let Some(active) = self.active.as_mut().filter(|active| active.press == press) else {
            return;
        };
        if let Some(error) = active.time_error(now) {
            self.discard(press, Some(error));
            return;
        }
        active.observed_at = now;
        let storage = &mut self.storage;
        match self
            .converter
            .push(press.source, input, info, None, |frame| {
                storage.append(frame);
                Ok(())
            }) {
            Ok(watermark) => active.watermark = Some(watermark),
            Err(error) => self.discard(press, Some(error)),
        }
    }

    /// `at` is the original monotonic release time and `bound` is its conservative
    /// stream-clock mapping. Both survive queuing unchanged.
    pub fn release(&mut self, press: Press, at: Instant, bound: StreamInstant) {
        if self.awaiting_release.as_ref().is_some_and(|waiting| {
            waiting.press == press && at >= waiting.deadline && bound >= waiting.start
        }) {
            self.awaiting_release = None;
            return;
        }
        let Some(active) = self.active.as_mut().filter(|active| active.press == press) else {
            return;
        };
        let release = Release { at, bound };
        if active.release == Some(release) {
            return;
        }
        if at < active.started_at
            || self.polled_through.is_some_and(|poll| at < poll)
            || active.release.is_some()
            || self
                .converter
                .confirm_end(bound.min(active.ceiling))
                .is_err()
        {
            self.discard(press, Some(CaptureError::InvalidInterval));
            return;
        }
        active.release = Some(release);
    }

    pub fn cancel(&mut self, press: Press) {
        self.discard(press, None);
    }

    /// Tag an asynchronous loss with the affected press before queuing it.
    pub fn input_lost(&mut self, press: Press) {
        self.discard(press, Some(CaptureError::InputUnavailable));
    }

    fn discard(&mut self, press: Press, error: Option<CaptureError>) {
        if self
            .awaiting_release
            .as_ref()
            .is_some_and(|waiting| waiting.press == press)
        {
            self.awaiting_release = None;
        }
        if self
            .active
            .as_ref()
            .is_some_and(|active| active.press == press)
        {
            self.active = None;
            self.converter.discard();
            self.storage.clear();
            self.discarded = Some((press, error));
        }
    }

    /// Poll independently of callbacks. Apply queued owner edges and invalidations
    /// through `now` first. Polling at the deadline confirms the key was still held
    /// and eligible through that deadline unless a release was already applied.
    pub fn poll(&mut self, now: Instant) -> Outcome<'_> {
        if self.polled_through.is_none_or(|previous| now >= previous) {
            self.polled_through = Some(now);
        }
        if let Some(active) = &mut self.active {
            if let Some(error) = active.time_error(now) {
                let press = active.press;
                self.discard(press, Some(error));
            } else {
                active.observed_at = now;
            }
        }
        if let Some((press, error)) = self.discarded.take() {
            return Outcome::Discarded(press, error);
        }
        let Some(active) = &self.active else {
            return Outcome::Pending;
        };
        let (end, reason) = match active.release {
            Some(release) if release.at < active.deadline => {
                (release.bound.min(active.ceiling), EndReason::Released)
            }
            Some(release) => (release.bound.min(active.ceiling), EndReason::Limit),
            None if now >= active.deadline => (active.ceiling, EndReason::Limit),
            None => return Outcome::Pending,
        };
        if end != active.start && active.watermark.is_none_or(|watermark| watermark < end) {
            return Outcome::Pending;
        }
        self.finish(end, reason)
    }

    fn finish(&mut self, end: StreamInstant, reason: EndReason) -> Outcome<'_> {
        let active = self.active.take().expect("active interval");
        let storage = &mut self.storage;
        if let Err(error) = self.converter.finish(end, |frame| {
            storage.append(frame);
            Ok(())
        }) {
            storage.clear();
            return Outcome::Discarded(active.press, Some(error));
        }
        if active.release.is_none() {
            self.awaiting_release = Some(AwaitingRelease {
                press: active.press,
                deadline: active.deadline,
                start: active.start,
            });
        }
        if storage.samples.iter().all(|&sample| sample == 0) {
            storage.clear();
            return Outcome::Empty(active.press);
        }
        Outcome::Recording(Recording {
            press: active.press,
            start: active.start,
            end,
            samples: &storage.samples,
            frame_times: &storage.frame_times,
            reason,
            capacity_limited: storage.capacity_limited,
        })
    }
}

#[cfg(test)]
mod tests;
