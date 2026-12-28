//! Bind a captured press to one live conversation and account for playback on Windows.

use super::capture::hold::{Delivery, Hold, Press, PressPermit, Recording};
use super::playback::PlaybackError;
#[cfg(test)]
use crate::gaps::Meter;
use crate::gaps::Stats;
use crate::link::app::{App, Button};
use crate::trace::Refusal;
use anyhow::{Result, anyhow};
use boubou_runtime::audio::MAX_TURN_SAMPLES;
use cpal::StreamInstant;
use serde_json::Value;
use std::time::Instant;

pub(in crate::host) mod device;
pub(in crate::host) mod queue;

/// Where reply audio goes: the Windows speaker, or a recorder in tests.
pub(in crate::host) trait Sink {
    /// Lets go of the device while no game is linked, if `reopen` can take one again.
    fn release(&mut self) {}
    /// Looks for a device from time to time while there is none, without waiting for it. Returns
    /// whether one has just come.
    fn look(&mut self, _now: Instant) -> bool {
        false
    }
    /// A device may come at any moment, so speech should wait for it.
    fn opening(&self) -> bool {
        false
    }
    fn available(&self) -> bool {
        true
    }
    /// Replies cannot sound, as far as anyone knows. A look for a device that has just begun
    /// changes nothing about it.
    fn silent(&self) -> bool {
        false
    }
    fn enqueue(&mut self, pcm: &[i16]) -> Result<(), PlaybackError>;
    /// The reply that was queued last has no more audio. Changes nothing that plays.
    fn finish(&mut self) -> Result<(), PlaybackError>;
    /// What the replies' playback was like, one thing at a time.
    fn take_stats(&mut self) -> Option<Stats>;
    /// Drops what has not played, for `take_dropped`.
    fn clear(&mut self) -> Result<(), PlaybackError>;
    /// How many samples `clear` has dropped since speech was last queued, however often it was
    /// called. Tells it once. `None` without an output device, where nothing was heard at all.
    fn take_dropped(&mut self) -> Option<usize>;
    fn pending_samples(&self) -> Result<usize, PlaybackError>;
    fn check(&self) -> Result<(), PlaybackError>;
}

#[cfg(windows)]
impl Sink for super::playback::Speaker {
    fn enqueue(&mut self, pcm: &[i16]) -> Result<(), PlaybackError> {
        Self::enqueue(self, pcm)
    }

    fn finish(&mut self) -> Result<(), PlaybackError> {
        Self::finish(self)
    }

    fn take_stats(&mut self) -> Option<Stats> {
        Self::take_stats(self)
    }

    fn clear(&mut self) -> Result<(), PlaybackError> {
        Self::clear(self)
    }

    fn take_dropped(&mut self) -> Option<usize> {
        Self::take_dropped(self)
    }

    fn pending_samples(&self) -> Result<usize, PlaybackError> {
        Self::pending_samples(self)
    }

    fn check(&self) -> Result<(), PlaybackError> {
        Self::check(self)
    }
}

/// Each accepted press has one permit. A new press or a dropped session invalidates it.
pub(in crate::host) trait Runner {
    fn send_event(&mut self, event: Value) -> Result<()>;
}

pub(in crate::host) trait Holds: Runner {
    fn session(&self) -> u64;
    fn permit(&mut self) -> &mut Option<PressPermit>;
    fn commit(&mut self, pcm: Vec<i16>) -> Result<()>;

    fn begin_hold(
        &mut self,
        hold: &mut Hold,
        source: u64,
        started_at: Instant,
        start: StreamInstant,
        ceiling: StreamInstant,
    ) -> Result<Option<PressPermit>> {
        let press = Press::issue(self.session(), source)?;
        let accepted = hold.begin(press, started_at, start, ceiling);
        if matches!(accepted, Ok(false)) {
            return Ok(None);
        }
        if let Some(previous) = self.permit().take() {
            previous.revoke();
        }
        accepted.map_err(|error| anyhow!("Cannot begin the audio hold ({error:?})."))?;
        let permit = PressPermit::new(press);
        *self.permit() = Some(permit.clone());
        Ok(Some(permit))
    }

    fn send_recording(
        &mut self,
        recording: Recording<'_>,
        current: impl Fn() -> Option<Press>,
    ) -> Result<Delivery> {
        let (press, samples) = recording.into_audio();
        let Some(permit) = self.permit().take_if(|expected| expected.press() == press) else {
            return Ok(Delivery::Discarded);
        };
        if current() != Some(press) || permit.revoked() {
            return Ok(Delivery::Discarded);
        }
        // A fast microphone clock can yield slightly more than 30 seconds of PCM.
        self.commit(samples[..samples.len().min(MAX_TURN_SAMPLES)].to_vec())?;
        Ok(Delivery::Written)
    }
}

/// Evidence required to admit a press.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::host) enum Requirement {
    Local,
    Observed(Instant),
}

/// Who a held key talks to.
pub(in crate::host) trait Talk {
    /// A requirement may be given only once; `None` means still waiting.
    fn required_through(
        &mut self,
        earliest: Option<Instant>,
        press: Instant,
        previous: Option<Instant>,
    ) -> Option<Requirement>;
    /// Why the last answer for this press was `None`. Asked only while the trace is on.
    fn refusal(
        &self,
        _earliest: Option<Instant>,
        _press: Instant,
        _previous: Option<Instant>,
    ) -> Option<Refusal> {
        None
    }
    /// The key went down. Stops the current reply. Returns whether to report that a
    /// reply was cut off. Comes before any audio of the hold.
    fn press(&mut self, runner: &mut impl Runner, sink: &mut impl Sink) -> Result<bool>;
    /// The accepted press opens the microphone now, which can block for long.
    fn opening(&mut self) {}
    /// The recording was delivered. `now` is from before the write. `release` follows.
    fn take_sent(&mut self, now: Instant);
    /// The press is over, with or without a recording. Can come twice for one press.
    fn release(&mut self);
    /// The game that takes held speech now, its talk key, and until when without a newer
    /// status. `None` keeps the talk key off. Only the desktop app asks.
    fn talk_until(&self) -> Option<(App<'_>, Button, Instant)> {
        None
    }
}

pub(in crate::host) fn playback(error: PlaybackError) -> anyhow::Error {
    anyhow!(error)
}

/// An accepted key press interrupted a reply.
#[cfg_attr(test, derive(Debug, Eq, PartialEq))]
pub(in crate::host) enum Output {
    Interrupted,
}

#[cfg(test)]
#[derive(Default)]
pub(in crate::host) struct FakeSink {
    pub(in crate::host) played: Vec<i16>,
    pub(in crate::host) writes: Vec<usize>,
    pub(in crate::host) pending: usize,
    pub(in crate::host) dropped: usize,
    pub(in crate::host) instant: bool,
    pub(in crate::host) lost: bool,
    /// Hears audio as it plays: at once if `instant`, or when the test plays it.
    pub(in crate::host) meter: Meter,
}

#[cfg(test)]
impl Sink for FakeSink {
    fn enqueue(&mut self, pcm: &[i16]) -> Result<(), PlaybackError> {
        self.check()?;
        self.played.extend_from_slice(pcm);
        self.writes.push(pcm.len());
        self.dropped = 0;
        self.meter.push(pcm);
        if self.instant {
            self.meter.played(pcm.len(), 0);
        } else {
            self.pending += pcm.len();
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<(), PlaybackError> {
        self.meter.finish();
        Ok(())
    }

    fn take_stats(&mut self) -> Option<Stats> {
        self.meter.take()
    }

    fn clear(&mut self) -> Result<(), PlaybackError> {
        self.dropped += std::mem::take(&mut self.pending);
        self.meter.clear();
        Ok(())
    }

    fn take_dropped(&mut self) -> Option<usize> {
        Some(std::mem::take(&mut self.dropped))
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
#[derive(Default)]
pub(in crate::host) struct Script {
    pub(in crate::host) sent: Vec<Value>,
    pub(in crate::host) expected: Option<PressPermit>,
    pub(in crate::host) recordings: Vec<Vec<i16>>,
}

/// The session identity a scripted press is issued for.
#[cfg(test)]
pub(in crate::host) const SCRIPT_OWNER: u64 = 1;

#[cfg(test)]
impl Holds for Script {
    fn session(&self) -> u64 {
        SCRIPT_OWNER
    }
    fn permit(&mut self) -> &mut Option<PressPermit> {
        &mut self.expected
    }
    fn commit(&mut self, pcm: Vec<i16>) -> Result<()> {
        self.recordings.push(pcm);
        Ok(())
    }
}

#[cfg(test)]
impl Runner for Script {
    fn send_event(&mut self, event: Value) -> Result<()> {
        self.sent.push(event);
        Ok(())
    }
}

#[cfg(test)]
#[derive(Default)]
pub(in crate::host) struct TestTalk {
    pub(in crate::host) replying: bool,
}

#[cfg(test)]
impl Talk for TestTalk {
    fn required_through(
        &mut self,
        _: Option<Instant>,
        _: Instant,
        _: Option<Instant>,
    ) -> Option<Requirement> {
        Some(Requirement::Local)
    }
    fn press(&mut self, runner: &mut impl Runner, sink: &mut impl Sink) -> Result<bool> {
        let cut = std::mem::take(&mut self.replying);
        if cut {
            runner.send_event(crate::gaps::cancel(true))?;
        }
        Ok(cut || sink.pending_samples().map_err(playback)? > 0)
    }
    fn take_sent(&mut self, _: Instant) {}
    fn release(&mut self) {}
}

#[cfg(test)]
mod tests;
