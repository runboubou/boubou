//! The output device that Windows has as the default. It can go away or change at any time.

use super::Sink;
use crate::playback::gaps::Stats;
use crate::windows::playback::PlaybackError;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// How often to look for an output device at most.
pub(in crate::windows) const LOOK: Duration = Duration::from_secs(2);

/// Without a device, reply audio is dropped as it arrives, and only its text shows.
pub(in crate::windows) struct DefaultDevice<S, O> {
    /// Opens the device that is the default by then.
    open: O,
    device: Option<S>,
    /// It closes with the next look, since that can take a moment too.
    lost: Option<S>,
    /// The previous output can still be audible after a device change.
    previous_tail: Option<Instant>,
    opening: Option<JoinHandle<Result<S, PlaybackError>>>,
    /// When the last look began.
    looked: Option<Instant>,
    /// That look takes so long that replies no longer wait for it.
    late: bool,
    silent: bool,
}

impl<S, O> DefaultDevice<S, O>
where
    S: Sink + Send + 'static,
    O: Fn() -> Result<S, PlaybackError> + Clone + Send + 'static,
{
    pub(in crate::windows) fn new(open: O) -> Self {
        Self {
            open,
            device: None,
            lost: None,
            previous_tail: None,
            opening: None,
            looked: None,
            late: false,
            silent: false,
        }
    }

    #[cfg(test)]
    pub(in crate::windows) fn device(&mut self) -> &mut S {
        self.device.as_mut().expect("an open device")
    }
}

/// Has `device`, and never looks for another one.
#[cfg(test)]
pub(in crate::windows) fn only(
    device: Option<super::FakeSink>,
) -> DefaultDevice<super::FakeSink, fn() -> Result<super::FakeSink, PlaybackError>> {
    DefaultDevice {
        silent: device.is_none(),
        device,
        looked: Some(Instant::now() + Duration::from_secs(3_600)),
        ..DefaultDevice::new(|| Err(PlaybackError::OutputUnavailable))
    }
}

impl<S, O> Sink for DefaultDevice<S, O>
where
    S: Sink + Send + 'static,
    O: Fn() -> Result<S, PlaybackError> + Clone + Send + 'static,
{
    fn release(&mut self) {
        self.previous_tail = self.capture_after();
        self.lost = self.device.take();
    }

    fn capture_after(&self) -> Option<Instant> {
        self.previous_tail
            .max(self.device.as_ref().and_then(Sink::capture_after))
    }

    fn look(&mut self, now: Instant) -> bool {
        if self.device.is_some() {
            return false;
        }
        if let Some(opening) = self.opening.take_if(|opening| opening.is_finished()) {
            // Whatever failed may work the next time.
            self.device = opening.join().ok().and_then(Result::ok);
            self.silent = self.device.is_none();
            return !self.silent;
        }
        let due = (self.looked).is_none_or(|at| now.saturating_duration_since(at) >= LOOK);
        self.late = due && self.opening.is_some();
        if due && self.opening.is_none() {
            self.looked = Some(now);
            let (lost, open) = (self.lost.take(), self.open.clone());
            // Windows can be slow to answer while devices change.
            self.opening = thread::Builder::new()
                .name("sound output".into())
                .spawn(move || {
                    drop(lost);
                    open()
                })
                .ok();
        }
        self.silent |= !self.opening();
        false
    }

    fn opening(&self) -> bool {
        self.opening.is_some() && !self.late
    }

    fn available(&self) -> bool {
        self.device.is_some()
    }

    fn silent(&self) -> bool {
        self.silent
    }

    fn enqueue(&mut self, pcm: &[i16]) -> Result<(), PlaybackError> {
        self.device
            .as_mut()
            .map_or(Ok(()), |sink| sink.enqueue(pcm))
    }

    fn finish(&mut self) -> Result<(), PlaybackError> {
        self.device.as_mut().map_or(Ok(()), Sink::finish)
    }

    fn take_stats(&mut self) -> Option<Stats> {
        self.device.as_mut().and_then(Sink::take_stats)
    }

    fn clear(&mut self) -> Result<(), PlaybackError> {
        self.device.as_mut().map_or(Ok(()), Sink::clear)
    }

    fn take_dropped(&mut self) -> Option<usize> {
        self.device.as_mut().and_then(Sink::take_dropped)
    }

    fn pending_samples(&self) -> Result<usize, PlaybackError> {
        self.device.as_ref().map_or(Ok(0), Sink::pending_samples)
    }

    fn check(&self) -> Result<(), PlaybackError> {
        self.device.as_ref().map_or(Ok(()), Sink::check)
    }
}

#[cfg(test)]
mod tests;
