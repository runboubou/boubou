//! The talk key for the desktop app, with the microphone closed until the key is
//! held (#181 §3.6). An accepted press opens the microphone and is also its first
//! hold, which starts at the first captured packet. A press that may not talk yet
//! opens nothing while it waits. The microphone then stays open for later holds while
//! play goes on. It closes once the key stops counting, as when another window gets
//! focus or the game pauses, and after a press that was given up unseen. A fresh press
//! opens it again (#620). One that does not open, or stops, turns held speech off, and
//! `off` says why. It comes back once `check` finds a microphone, which only looks and
//! never opens one.

use super::super::capture::hold::{Hold, MAX_HOLD};
use super::super::turn::Talk;
use super::desktop_status::VoiceOff;
use super::held::{Edge, Held, INTERRUPTED, UNSEEN, Waiting, trace_unsent};
use super::key::Keys;
use super::live::Live;
use super::mic::{MicError, Microphone, Opening, hold_config};
use super::packets::{Feeder, Losses};
use anyhow::Result;
use std::time::{Duration, Instant};

/// How often to look for a microphone while held speech is off.
const LOOK: Duration = Duration::from_secs(1);

pub(in crate::windows) struct Lazy<O, C, S> {
    /// Opens the microphone.
    open: O,
    /// Whether one could be opened. `None` while it still looks.
    check: C,
    /// While the microphone is closed: the talk key.
    cold: Option<Keys>,
    /// The press waiting for permission or for its own microphone.
    waiting: Option<Waiting>,
    /// A single device open. Clearing `waiting` retires it, even if the driver is still busy.
    opening: Option<Opening<S>>,
    /// While it is open: the stream, which captures until dropped, and its holds.
    warm: Option<(S, Held<Live>)>,
    /// Why held speech is off, and when to look for a microphone again.
    off: Option<(VoiceOff, Instant)>,
    /// Why the last press opened no microphone, until one does.
    unopened: Option<VoiceOff>,
}

impl<O, C, S> Lazy<O, C, S>
where
    O: FnMut() -> Result<Option<Opening<S>>, MicError>,
    C: FnMut() -> Option<Result<(), MicError>>,
{
    /// `open` starts one attempt without waiting on the device.
    pub(in crate::windows) fn new(keys: Keys, open: O, check: C) -> Self {
        Self {
            open,
            check,
            cold: Some(keys),
            waiting: None,
            opening: None,
            warm: None,
            off: None,
            unopened: None,
        }
    }

    /// Why held speech is off, or `None` while it can work.
    pub(in crate::windows) fn off(&self) -> Option<VoiceOff> {
        match &self.warm {
            Some((_, held)) => held.stopped().then_some(VoiceOff::Stopped),
            // A cancelled driver call still owns the only open attempt.
            None if self.waiting.is_none() && self.opening.is_some() => Some(VoiceOff::Unopened),
            None => self.off.map(|(why, _)| why),
        }
    }

    /// Whether the microphone is open.
    pub(in crate::windows) fn captures(&self) -> bool {
        self.warm.is_some()
    }

    /// What to tell the player: why held speech is off, or why the last press did not
    /// work although the next one may.
    pub(in crate::windows) fn trouble(&self) -> Option<VoiceOff> {
        self.off().or(self.unopened)
    }

    /// Closes a microphone that has stopped.
    fn close_stopped(&mut self, now: Instant) {
        // Not while a press is open: its release must still reach `talk`.
        if let Some((_, held)) = &self.warm
            && held.stopped()
            && !held.busy()
        {
            self.close();
            self.off = Some((VoiceOff::Stopped, now));
        }
    }

    /// A press that nobody could take must not open the microphone later.
    fn drain(&mut self, now: Instant) {
        if let Some(waiting) = self.waiting.take() {
            trace_unsent(INTERRUPTED, Losses::default());
            waiting.trace_missed(INTERRUPTED);
            if let Some(keys) = &mut self.cold {
                keys.drop_press();
            }
        }
        let reason = if self.off.is_some() {
            "Off"
        } else {
            INTERRUPTED
        };
        if let Some(keys) = &mut self.cold {
            while let Some(edge) = keys.edge(now) {
                if let Edge::Press(_) = edge {
                    trace_unsent(reason, Losses::default());
                }
            }
        }
    }

    /// Whether a held press may open the microphone. One that never may is dropped.
    fn admitted(&mut self, talk: &mut impl Talk, now: Instant) -> Option<Waiting> {
        let Some(keys) = &mut self.cold else {
            return None;
        };
        let mut prior = self.waiting.take();
        let down = keys.pressed(now);
        if !down.as_ref().is_some_and(|down| down.resumed)
            && let Some(ended) = prior.take()
        {
            ended.trace_missed("Ended");
        }
        let down = down?;
        let mut waiting = prior.unwrap_or_else(|| Waiting {
            press: down.at,
            earliest: keys.earliest(),
            previous: keys.previous(),
            release: None,
            required: None,
            refusal: None,
        });
        waiting.ask(talk);
        // Asking can enqueue an end or a different press.
        let Some(checked) = keys.pressed(now).filter(|down| down.resumed) else {
            waiting.trace_missed("Ended");
            return None;
        };
        let covered = waiting.covered(now, checked.through);
        if waiting.expired(now) {
            keys.drop_press();
            let reason = if covered { "Late" } else { UNSEEN };
            trace_unsent(reason, Losses::default());
            waiting.trace_missed(reason);
        } else if covered {
            return Some(waiting);
        } else {
            self.waiting = Some(waiting);
        }
        None
    }

    /// Looks for a microphone while held speech is off. The next press opens it.
    fn look(&mut self, now: Instant) {
        if let Some((_, at)) = self.off
            && self.warm.is_none()
            && now >= at
        {
            match (self.check)() {
                None => {}
                Some(Err(why)) => self.off = Some((why.into(), now + LOOK)),
                Some(Ok(())) => {
                    self.off = None;
                    // These are settled. Only a press can tell about the others.
                    self.unopened
                        .take_if(|why| matches!(why, VoiceOff::Missing | VoiceOff::Format));
                }
            }
        }
    }

    /// Closes the microphone and waits for the next press.
    fn close(&mut self) {
        if let Some((stream, held)) = self.warm.take() {
            drop(stream);
            let mut keys = held.into_hands().into_keys();
            keys.go_on();
            self.cold = Some(keys);
        }
    }

    /// Bind the key to the started microphone only after allocating its buffers.
    fn connect(&mut self, mic: Microphone<S>) -> Result<(S, Held<Live>), MicError> {
        let Microphone {
            stream,
            capture,
            anchor,
            rate,
            source,
        } = mic;
        let hold = Hold::new(source, &hold_config(rate)).map_err(|_| MicError::Storage)?;
        let feeder = Feeder::new(rate).map_err(|_| MicError::Storage)?;
        let keys = self
            .cold
            .take()
            .expect("the key waits while the microphone is closed");
        let live = Live::new(anchor, capture, keys, feeder);
        Ok((stream, Held::new(live, hold, source)))
    }

    pub(super) fn busy(&self) -> bool {
        self.opening.is_some() && self.waiting.is_some()
            || self.warm.as_ref().is_some_and(|(_, held)| held.busy())
    }

    pub(super) fn tick(&mut self, talk: &mut impl Talk, now: Instant) -> Result<()> {
        if self.off.is_some() {
            self.drain(now);
        }
        // Drain keys while the driver unwinds. A later press needs its own grant.
        if self.waiting.is_none() && self.opening.is_some() {
            self.discard(now);
            return Ok(());
        }
        let waiting = if self.opening.is_some() {
            self.waiting.take()
        } else if self.off.is_none() {
            self.admitted(talk, now)
        } else {
            None
        };
        if let Some(waiting) = waiting {
            let first = self.opening.is_none();
            let keys = self.cold.as_mut().expect("cold key");
            if first && !talk.press()? {
                trace_unsent("Refused", Losses::default());
                keys.drop_press();
                return Ok(());
            }
            // Check again after the cut and while the device opens. Never start
            // a paused stream on behalf of a different press.
            let checked = keys.pressed(now);
            if now.duration_since(waiting.press) >= MAX_HOLD
                || !checked
                    .as_ref()
                    .is_some_and(|down| down.resumed && waiting.covered(now, down.through))
            {
                if checked.is_some_and(|down| down.resumed) {
                    trace_unsent("Unconfirmed", Losses::default());
                    keys.drop_press();
                }
                self.opening.take_if(|job| job.ready());
                if keys.away() || self.opening.is_some() {
                    talk.revoke();
                }
                keys.go_on();
                talk.release();
                return Ok(());
            }
            let opening = match self.opening.take() {
                Some(job) => Ok(Some(job)),
                None => {
                    talk.opening();
                    (self.open)()
                }
            };
            let result = match opening {
                // Read a new mailbox snapshot before consuming any native completion.
                Ok(Some(job)) if !job.ready() || first && matches!(job, Opening::Worker(..)) => {
                    keys.stop_when_away();
                    self.waiting = Some(waiting);
                    self.opening = Some(job);
                    return Ok(());
                }
                Ok(Some(job)) => job.start(),
                Ok(None) => {
                    trace_unsent("Withdrawn", Losses::default());
                    keys.drop_press();
                    talk.release();
                    return Ok(());
                }
                Err(error) => Err(error),
            };
            keys.drop_press();
            match result.and_then(|mic| self.connect(mic)) {
                Ok(warm) => {
                    self.unopened = None;
                    let (_, held) = self.warm.insert(warm);
                    return held.accept(talk, waiting.press);
                }
                Err(error) => {
                    crate::trace("hold.unsent", format_args!("reason={error:?}"));
                    self.unopened = Some(error.into());
                    self.off = Some((error.into(), now.max(Instant::now()) + LOOK));
                    self.cold.as_mut().unwrap().go_on();
                    self.drain(now);
                    talk.release();
                }
            }
        }
        if let Some((_, held)) = &mut self.warm {
            held.tick(talk, now)?;
        }
        let lost = self
            .warm
            .as_ref()
            .is_some_and(|(_, held)| held.stopped() || held.hands().away());
        self.close_stopped(now);
        // A hold that was released before the key stopped counting is sent first. One that
        // waits may still get to talk. After one that never did, something else may have
        // the keyboard.
        if let Some((_, held)) = &self.warm
            && (held.hands().away() || held.refused())
            && !held.busy()
            && !held.waiting()
        {
            self.close();
        }
        if lost && self.warm.is_none() {
            talk.revoke();
        }
        self.look(now);
        Ok(())
    }

    pub(super) fn discard(&mut self, now: Instant) {
        if self.opening.is_some() {
            self.cold.as_mut().unwrap().go_on();
            self.opening.take_if(|job| job.ready());
        }
        if let Some((_, held)) = &mut self.warm {
            held.discard(now);
        }
        self.close_stopped(now);
        self.close();
        self.drain(now);
        self.look(now);
    }

    pub(super) fn stopped(&self) -> bool {
        self.off().is_some()
    }

    pub(super) fn mic(&self, now: Instant) -> Option<bool> {
        if self.opening.is_some() && self.waiting.is_some() {
            return Some(false);
        }
        self.warm.as_ref().and_then(|(_, held)| held.mic(now))
    }
}

#[cfg(test)]
mod tests;
