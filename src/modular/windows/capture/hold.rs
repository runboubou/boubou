use std::collections::TryReserveError;
use std::time::Instant;

use super::*;

const MAX_SAMPLES: usize = 480_256;
const MAX_FRAMES: usize = MAX_SAMPLES.div_ceil(OUTPUT_FRAME);

/// The owner issues globally increasing sequences for genuine presses on this stream.
/// Queued packets and commands carry the original token, including on a reused stream.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::windows) struct Press {
    pub owner: u64,
    pub source: u64,
    pub sequence: u64,
}

#[derive(Debug, Eq, PartialEq)]
pub(in crate::windows) struct Recording<'a> {
    pub press: Press,
    pub start: StreamInstant,
    pub end: StreamInstant,
    pub samples: &'a [i16],
    pub frame_times: &'a [StreamInstant],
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
        let count = frame.samples.len().min(MAX_SAMPLES - self.samples.len());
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
    start: StreamInstant,
    ceiling: StreamInstant,
    release: Option<Release>,
    watermark: Option<StreamInstant>,
}

pub(in crate::windows) struct Hold {
    converter: Converter,
    storage: Storage,
    last_sequence: Option<u64>,
    active: Option<Active>,
    discarded: Option<(Press, Option<CaptureError>)>,
}

impl Hold {
    pub fn new(source: u64, config: &cpal::SupportedStreamConfig) -> Result<Self, SetupError> {
        Ok(Self {
            converter: Converter::new(source, config).map_err(SetupError::Config)?,
            storage: Storage::new().map_err(SetupError::Storage)?,
            last_sequence: None,
            active: None,
            discarded: None,
        })
    }

    /// The caller maps the original press and original press plus 30 seconds to
    /// conservative stream bounds independently. Both bounds account for uncertainty.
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
        self.active = None;
        self.discarded = None;
        self.storage.clear();
        self.converter.begin(start, Some(ceiling))?;
        self.active = Some(Active {
            press,
            started_at,
            start,
            ceiling,
            release: None,
            watermark: None,
        });
        Ok(true)
    }

    pub fn push<T: SizedSample>(&mut self, press: Press, input: &[T], info: &InputCallbackInfo)
    where
        f64: FromSample<T>,
    {
        let Some(active) = self.active.as_mut().filter(|active| active.press == press) else {
            return;
        };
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

    pub fn release(&mut self, press: Press, at: Instant, bound: StreamInstant) {
        let Some(active) = self.active.as_mut().filter(|active| active.press == press) else {
            return;
        };
        let release = Release { at, bound };
        if active.release == Some(release) {
            return;
        }
        let interval = self.converter.interval.as_mut().expect("active interval");
        if at < active.started_at
            || active.release.is_some()
            || interval
                .set_end(bound.min(active.ceiling), self.converter.rate)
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

    pub fn poll(&mut self) -> Outcome<'_> {
        if let Some((press, error)) = self.discarded.take() {
            return Outcome::Discarded(press, error);
        }
        let Some(active) = &self.active else {
            return Outcome::Pending;
        };
        let Some(release) = active.release else {
            return Outcome::Pending;
        };
        let end = release.bound.min(active.ceiling);
        if end != active.start && active.watermark.is_none_or(|watermark| watermark < end) {
            return Outcome::Pending;
        }
        self.finish(end)
    }

    fn finish(&mut self, end: StreamInstant) -> Outcome<'_> {
        let active = self.active.take().expect("active interval");
        let storage = &mut self.storage;
        if let Err(error) = self.converter.finish(end, |frame| {
            storage.append(frame);
            Ok(())
        }) {
            storage.clear();
            return Outcome::Discarded(active.press, Some(error));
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
            capacity_limited: storage.capacity_limited,
        })
    }
}

#[cfg(test)]
mod tests;
