//! Bind a captured press to one live conversation and account for playback on Windows.

use super::capture::hold::{Delivery, Hold, Press, PressPermit, Recording};
use super::playback::PlaybackError;
use crate::link::app::{App, Button};
#[cfg(windows)]
use crate::link::{Game, Host};
#[cfg(test)]
use crate::playback::gaps::Meter;
use crate::playback::gaps::Stats;
use crate::trace::Refusal;
use anyhow::{Result, anyhow};
use boubou_runtime::audio::MAX_TURN_SAMPLES;
use cpal::StreamInstant;
use std::time::Instant;

pub(in crate::windows) mod device;
pub(in crate::windows) mod queue;

/// Where reply audio goes: the Windows speaker, or a recorder in tests.
pub(in crate::windows) trait Sink {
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
    fn capture_after(&self) -> Option<Instant> {
        None
    }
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

    fn capture_after(&self) -> Option<Instant> {
        Self::capture_after(self)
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
pub(in crate::windows) trait Holds {
    fn session(&self) -> u64;
    fn permit(&mut self) -> &mut Option<PressPermit>;
    fn commit(&mut self, pcm: Vec<i16>) -> Result<()>;
    /// All audio so far of a hold that is still open. A `commit` need not follow.
    fn preview(&mut self, _pcm: &[i16]) {}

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

    /// Offers what the open hold of `press` has taken, cut off where its recording would be.
    fn preview_hold(&mut self, hold: &Hold, press: Press) {
        let permit = self.permit().as_ref();
        if permit.is_some_and(|permit| permit.press() == press && !permit.revoked())
            && let Some(samples) = hold.taken(press)
        {
            self.preview(&samples[..samples.len().min(MAX_TURN_SAMPLES)]);
        }
    }

    fn send_recording(&mut self, recording: Recording<'_>, current: Press) -> Result<Delivery> {
        let (press, samples) = recording.into_audio();
        let Some(permit) = self.permit().take_if(|expected| expected.press() == press) else {
            return Ok(Delivery::Discarded);
        };
        if current != press || permit.revoked() {
            return Ok(Delivery::Discarded);
        }
        // A fast microphone clock can yield slightly more than 30 seconds of PCM.
        self.commit(samples[..samples.len().min(MAX_TURN_SAMPLES)].to_vec())?;
        Ok(Delivery::Written)
    }
}

/// Who a held key talks to.
pub(in crate::windows) trait Talk: Holds {
    /// A requirement may be given only once; `None` means still waiting.
    fn required_through(
        &mut self,
        earliest: Option<Instant>,
        press: Instant,
        previous: Option<Instant>,
    ) -> Option<Instant>;
    /// Why the last answer for this press was `None`. Asked only while the trace is on.
    fn refusal(
        &self,
        _earliest: Option<Instant>,
        _press: Instant,
        _previous: Option<Instant>,
    ) -> Option<Refusal> {
        None
    }
    /// The key went down. Stops the current reply before any audio of the hold. `false`
    /// refuses the press, which then records nothing.
    fn press(&mut self) -> Result<bool>;
    /// Earliest usable sample after interrupting device playback.
    fn capture_after(&self) -> Option<Instant> {
        None
    }
    /// The accepted press opens the microphone now, which can block for long.
    fn opening(&mut self) {}
    fn capture_limit(&mut self) {}
    /// The microphone closed because it stopped or the key stopped counting. The next press
    /// needs a new grant.
    fn revoke(&mut self) {}
    /// The press is over, with or without a recording. Can come twice for one press.
    fn release(&mut self);
    /// The game that takes held speech now, its talk key, and until when without a newer
    /// status. `None` keeps the talk key off. Only the desktop app asks.
    fn talk_until(&self) -> Option<(App<'_>, Button, Instant)> {
        None
    }
}

/// The selected game, and the host whose session takes its recordings.
#[cfg(windows)]
pub(in crate::windows) struct Talker<'a, H> {
    pub(in crate::windows) game: &'a mut Game,
    pub(in crate::windows) host: &'a mut H,
    /// The session's identity in each `Press`.
    pub(in crate::windows) id: u64,
    pub(in crate::windows) permit: &'a mut Option<PressPermit>,
}

#[cfg(windows)]
impl<H: Host> Holds for Talker<'_, H> {
    fn session(&self) -> u64 {
        self.id
    }

    fn permit(&mut self) -> &mut Option<PressPermit> {
        self.permit
    }

    fn commit(&mut self, pcm: Vec<i16>) -> Result<()> {
        self.game.commit(self.host.session(), pcm)
    }

    fn preview(&mut self, pcm: &[i16]) {
        self.game.preview(self.host.session(), pcm);
    }
}

#[cfg(windows)]
impl<H: Host> Talk for Talker<'_, H> {
    fn required_through(
        &mut self,
        earliest: Option<Instant>,
        press: Instant,
        previous: Option<Instant>,
    ) -> Option<Instant> {
        self.game.claim_talk_key(earliest, press, previous)
    }

    fn refusal(
        &self,
        earliest: Option<Instant>,
        press: Instant,
        previous: Option<Instant>,
    ) -> Option<Refusal> {
        Some(self.game.key_refusal(earliest, press, previous))
    }

    fn press(&mut self) -> Result<bool> {
        let accepted = self.game.accept_press(self.host)?;
        if accepted {
            super::log::released(None);
        }
        Ok(accepted)
    }

    fn capture_after(&self) -> Option<Instant> {
        self.host.capture_after()
    }

    fn opening(&mut self) {
        self.game.mic_opening();
    }

    fn capture_limit(&mut self) {
        self.game.capture_limit();
    }

    fn revoke(&mut self) {
        self.game.revoke_key();
    }

    fn release(&mut self) {
        self.game.unspoken();
    }

    fn talk_until(&self) -> Option<(App<'_>, Button, Instant)> {
        self.game.talk_until()
    }
}

pub(in crate::windows) fn playback(error: PlaybackError) -> anyhow::Error {
    anyhow!(error)
}

#[cfg(test)]
#[derive(Default)]
pub(in crate::windows) struct FakeSink {
    pub(in crate::windows) played: Vec<i16>,
    pub(in crate::windows) writes: Vec<usize>,
    pub(in crate::windows) pending: usize,
    pub(in crate::windows) dropped: usize,
    pub(in crate::windows) play_on_look: bool,
    pub(in crate::windows) lost: bool,
    pub(in crate::windows) capture_after: Option<Instant>,
    pub(in crate::windows) meter: Meter,
}

#[cfg(test)]
impl Sink for FakeSink {
    fn look(&mut self, _now: Instant) -> bool {
        // Simulate a device callback between checking the stream and reading its depth.
        if self.play_on_look {
            self.meter.played(std::mem::take(&mut self.pending), 0);
        }
        false
    }

    fn capture_after(&self) -> Option<Instant> {
        self.capture_after
    }

    fn enqueue(&mut self, pcm: &[i16]) -> Result<(), PlaybackError> {
        self.check()?;
        self.played.extend_from_slice(pcm);
        self.writes.push(pcm.len());
        self.dropped = 0;
        self.meter.push(pcm);
        self.pending += pcm.len();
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

/// Lets every press talk, and records what the talk key tells it.
#[cfg(test)]
#[derive(Default)]
pub(in crate::windows) struct Script {
    pub(in crate::windows) expected: Option<PressPermit>,
    pub(in crate::windows) recordings: Vec<Vec<i16>>,
    /// The last audio offered from an open hold.
    pub(in crate::windows) previewed: Vec<i16>,
    pub(in crate::windows) log: Vec<&'static str>,
    /// Refuses each press at the last moment.
    pub(in crate::windows) refuses: bool,
    /// Runs once, as the next press is asked about.
    pub(in crate::windows) on_press: Option<Box<dyn FnOnce()>>,
}

/// The session identity a scripted press is issued for.
#[cfg(test)]
pub(in crate::windows) const SCRIPT_OWNER: u64 = 1;

#[cfg(test)]
impl Holds for Script {
    fn session(&self) -> u64 {
        SCRIPT_OWNER
    }
    fn permit(&mut self) -> &mut Option<PressPermit> {
        &mut self.expected
    }
    fn commit(&mut self, pcm: Vec<i16>) -> Result<()> {
        self.log.push("sent");
        self.recordings.push(pcm);
        Ok(())
    }
    fn preview(&mut self, pcm: &[i16]) {
        self.previewed.clear();
        self.previewed.extend_from_slice(pcm);
    }
}

#[cfg(test)]
impl Talk for Script {
    fn required_through(
        &mut self,
        _: Option<Instant>,
        press: Instant,
        _: Option<Instant>,
    ) -> Option<Instant> {
        Some(press)
    }
    fn press(&mut self) -> Result<bool> {
        if let Some(action) = self.on_press.take() {
            action();
        }
        self.log.push(if self.refuses { "refuse" } else { "press" });
        Ok(!self.refuses)
    }
    fn capture_limit(&mut self) {
        self.log.push("limit");
    }
    fn revoke(&mut self) {
        self.log.push("revoke");
    }
    fn release(&mut self) {
        self.log.push("end");
    }
}

#[cfg(test)]
mod tests;
