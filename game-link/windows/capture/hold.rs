use std::collections::TryReserveError;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

use super::*;

const MAX_SAMPLES: usize = 480_256;
const MAX_FRAMES: usize = MAX_SAMPLES.div_ceil(OUTPUT_FRAME);
pub(in crate::windows) const MAX_HOLD: Duration = Duration::from_secs(30);
pub(in crate::windows) const DRAIN_WAIT: Duration = Duration::from_millis(100);

/// The owner issues globally increasing sequences for genuine presses on this stream.
/// Queued packets and commands carry the original token, including on a reused stream.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::windows) struct Press {
    pub owner: u64,
    pub source: u64,
    sequence: u64,
}

#[cfg(any(windows, test))]
pub(in crate::windows) fn next_identity() -> anyhow::Result<u64> {
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(1);
    let mut id = NEXT.load(Ordering::Relaxed);
    loop {
        let next = id
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("Input identities exhausted."))?;
        match NEXT.compare_exchange_weak(id, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return Ok(id),
            Err(actual) => id = actual,
        }
    }
}

#[cfg(any(windows, test))]
impl Press {
    pub(in crate::windows) fn issue(owner: u64, source: u64) -> anyhow::Result<Self> {
        Ok(Self {
            owner,
            source,
            sequence: next_identity()?,
        })
    }
}

/// Keep this handle with the accepted press. An input watcher can revoke it
/// even while the owner is writing or after the hold finalized.
#[derive(Clone)]
pub(in crate::windows) struct PressPermit {
    press: Press,
    revoked: Arc<AtomicBool>,
}

impl PressPermit {
    /// Only the owner of the session issues a permit, for a press its hold accepted.
    pub(in crate::windows) fn new(press: Press) -> Self {
        Self {
            press,
            revoked: Arc::default(),
        }
    }

    pub(in crate::windows) fn press(&self) -> Press {
        self.press
    }

    pub(in crate::windows) fn revoke(&self) {
        self.revoked.store(true, Ordering::Release);
    }

    pub(in crate::windows) fn revoked(&self) -> bool {
        self.revoked.load(Ordering::Acquire)
    }
}

/// Whether a recording reached the runner.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::windows) enum Delivery {
    Written,
    Discarded,
}

#[derive(Debug, Eq, PartialEq)]
pub(in crate::windows) enum EndReason {
    Released,
    Limit,
}

#[cfg_attr(test, derive(Debug))]
#[derive(Eq, PartialEq)]
pub(in crate::windows) struct Recording<'a> {
    press: Press,
    start: StreamInstant,
    end: StreamInstant,
    samples: &'a [i16],
    frame_times: &'a [StreamInstant],
    reason: EndReason,
    capacity_limited: bool,
}

#[cfg(any(windows, test))]
impl<'a> Recording<'a> {
    pub(in crate::windows) fn samples(&self) -> usize {
        self.samples.len()
    }

    pub(in crate::windows) fn into_audio(self) -> (Press, &'a [i16]) {
        (self.press, self.samples)
    }
}

#[cfg_attr(test, derive(Debug))]
#[derive(Eq, PartialEq)]
pub(in crate::windows) enum Outcome<'a> {
    Pending,
    Recording(Recording<'a>),
    Empty(Press, EndReason),
    Discarded(Press, Option<CaptureError>),
}

impl Outcome<'_> {
    pub(in crate::windows) fn reached_limit(&self) -> bool {
        matches!(
            self,
            Self::Recording(Recording {
                reason: EndReason::Limit,
                ..
            }) | Self::Empty(_, EndReason::Limit)
        )
    }
}

#[derive(Debug)]
pub(in crate::windows) enum SetupError {
    Config,
    Storage,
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
    start: StreamInstant,
    ceiling: StreamInstant,
    release: Option<Release>,
    watermark: Option<StreamInstant>,
}

impl Active {
    fn time_error(&self, now: Instant, processed_through: Option<Instant>) -> Option<CaptureError> {
        if now < self.started_at
            || processed_through.is_some_and(|previous| now < previous)
            || self.release.is_some_and(|release| now < release.at)
        {
            return Some(CaptureError::InvalidClock);
        }
        if self.release.is_some_and(|release| {
            release.at < self.deadline && now.duration_since(release.at) >= DRAIN_WAIT
        }) {
            return Some(CaptureError::DrainExpired);
        }
        None
    }
}

pub(in crate::windows) struct Hold {
    converter: Converter,
    storage: Storage,
    last_sequence: Option<u64>,
    processed_through: Option<Instant>,
    active: Option<Active>,
    awaiting_release: Option<Press>,
    discarded: Option<(Press, Option<CaptureError>)>,
}

impl Hold {
    pub fn new(source: u64, config: &cpal::SupportedStreamConfig) -> Result<Self, SetupError> {
        Ok(Self {
            converter: Converter::new(source, config).map_err(|_| SetupError::Config)?,
            storage: Storage::new().map_err(|_| SetupError::Storage)?,
            last_sequence: None,
            processed_through: None,
            active: None,
            awaiting_release: None,
            discarded: None,
        })
    }

    /// The caller maps the original press and original press plus 30 seconds to
    /// conservative stream bounds independently. Both bounds account for uncertainty.
    /// Cancel the affected press if the bounds cannot be established. `started_at`
    /// is the original event time, which can precede a processing tick.
    ///
    /// `Ok(false)` means the stream or sequence is stale, or this owner is still
    /// awaiting the release of an automatically completed press. Suppressed
    /// sequences are consumed. Only a fresh genuine press may start a hold.
    /// A fresh press that reaches interval validation supersedes any pending
    /// discard notification, even if its own bounds fail validation.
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
            .is_some_and(|waiting| waiting.owner == press.owner)
        {
            return Ok(false);
        }
        let previous = self.active.take();
        self.awaiting_release = None;
        self.discarded = None;
        self.storage.clear();
        if previous.is_some_and(|active| {
            started_at
                < active
                    .release
                    .map_or(active.started_at, |release| release.at)
        }) {
            self.converter.discard();
            return Err(CaptureError::InvalidClock);
        }
        let Some(deadline) = started_at.checked_add(MAX_HOLD) else {
            self.converter.discard();
            return Err(CaptureError::InvalidClock);
        };
        // WASAPI and Windows Instant derive elapsed time from QPC. Their origins
        // can differ, and the owner has already inset both bounds for uncertainty.
        if ceiling
            .checked_duration_since(start)
            .is_none_or(|span| span > MAX_HOLD)
        {
            self.converter.discard();
            return Err(CaptureError::InvalidInterval);
        }
        self.converter.begin(start, Some(ceiling))?;
        self.active = Some(Active {
            press,
            started_at,
            deadline,
            start,
            ceiling,
            release: None,
            watermark: None,
        });
        Ok(true)
    }

    /// Where the open hold of `press` starts and ends in stream time. It ends
    /// at the applied release, or at the 30-second ceiling until then.
    pub(in crate::windows) fn span(&self, press: Press) -> Option<(StreamInstant, StreamInstant)> {
        let active = self
            .active
            .as_ref()
            .filter(|active| active.press == press)?;
        let end = active
            .release
            .map_or(active.ceiling, |release| release.bound.min(active.ceiling));
        Some((active.start, end))
    }

    /// Whether the audio pushed into the open hold of `press` reaches its end.
    pub(in crate::windows) fn reached(&self, press: Press) -> bool {
        self.span(press).is_some_and(|(start, end)| {
            let watermark = self.active.as_ref().and_then(|active| active.watermark);
            end == start || watermark.is_some_and(|watermark| watermark >= end)
        })
    }

    /// The audio taken so far into the open hold of `press`. It only grows, unless `restart`
    /// drops it.
    pub(in crate::windows) fn taken(&self, press: Press) -> Option<&[i16]> {
        self.active
            .as_ref()
            .is_some_and(|active| active.press == press)
            .then_some(&self.storage.samples)
    }

    /// `now` is the current processing time, monotonic across pushes and polls.
    /// CPAL's stream timestamps describe when the audio was captured and delivered.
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
        if let Some(error) = active.time_error(now, self.processed_through) {
            self.discard(press, Some(error));
            return;
        }
        self.processed_through = Some(now);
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
    /// stream-clock mapping. Both survive queuing unchanged. After automatic
    /// completion, a matching release re-arms the owner regardless of either time.
    pub fn release(&mut self, press: Press, at: Instant, bound: StreamInstant) {
        if self.awaiting_release == Some(press) {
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
        let end = bound.min(active.ceiling);
        let valid_span = at
            .checked_duration_since(active.started_at)
            .is_some_and(|elapsed| {
                end.checked_duration_since(active.start)
                    .is_some_and(|span| span <= elapsed.min(MAX_HOLD))
            });
        if active.release.is_some() || !valid_span || self.converter.confirm_end(end).is_err() {
            self.discard(press, Some(CaptureError::InvalidInterval));
            return;
        }
        active.release = Some(release);
    }

    pub fn cancel(&mut self, press: Press) {
        self.discard(press, None);
    }

    /// Drops the audio taken so far. The open hold of `press` keeps its bounds and goes
    /// on with the next packet, which need not follow the last one.
    pub(in crate::windows) fn restart(&mut self, press: Press) {
        let Some(active) = self.active.as_mut().filter(|active| active.press == press) else {
            return;
        };
        active.watermark = None;
        self.storage.clear();
        let mut begun = self.converter.begin(active.start, Some(active.ceiling));
        if let Some(release) = active.release {
            let end = release.bound.min(active.ceiling);
            begun = begun.and_then(|()| self.converter.confirm_end(end));
        }
        if let Err(error) = begun {
            self.discard(press, Some(error));
        }
    }

    /// Tag an asynchronous loss with the affected press before queuing it.
    pub fn input_lost(&mut self, press: Press) {
        self.discard(press, Some(CaptureError::InputUnavailable));
    }

    fn discard(&mut self, press: Press, error: Option<CaptureError>) {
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

    /// Poll independently of callbacks with monotonic processing time.
    /// Before polling at or past the deadline with no applied release, the owner
    /// must confirm the press remained held and eligible through the deadline,
    /// including applying all relevant queued control edges and invalidations.
    /// This poll can return the auto-limit recording, which is consumed once.
    pub fn poll(&mut self, now: Instant) -> Outcome<'_> {
        if let Some(active) = &self.active {
            if let Some(error) = active.time_error(now, self.processed_through) {
                self.discard(active.press, Some(error));
            } else if now.saturating_duration_since(active.deadline) >= DRAIN_WAIT
                && !self.reached(active.press)
            {
                // Apply the limit timeout after feeding already confirmed audio.
                self.discard(active.press, Some(CaptureError::DrainExpired));
            }
        }
        if self
            .processed_through
            .is_none_or(|previous| now >= previous)
        {
            self.processed_through = Some(now);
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
            self.awaiting_release = Some(active.press);
        }
        if storage.samples.iter().all(|&sample| sample == 0) {
            storage.clear();
            return Outcome::Empty(active.press, reason);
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
