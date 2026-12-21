//! The talk key for the desktop app, with the microphone closed until the key is
//! held (#181 §3.6). An accepted press opens the microphone and is also its first
//! hold, which starts at the first captured packet. A press that may not talk yet
//! opens nothing while it waits. The microphone then stays open for later holds while
//! play goes on. It closes once the key stops counting, as when another window gets
//! focus or the game pauses, and after a press that was given up unseen. A fresh press
//! opens it again (#620). One that does not open, or stops, turns held speech off, and
//! `off` says why. It comes back once `check` finds a microphone, which only looks and
//! never opens one.

use super::super::capture::hold::Hold;
use super::super::turn::{Holds, Output, Requirement, Runner, Sink, Talk, playback};
use super::desktop_trouble::VoiceOff;
use super::held::{Held, UNSEEN, Voice, Waiting, trace_unsent};
use super::key::Keys;
use super::live::Live;
use super::mic::{MicError, Microphone, hold_config};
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
    /// The press that waits there until it may talk.
    waiting: Option<Waiting>,
    /// While it is open: the stream, which captures until dropped, and its holds.
    warm: Option<(S, Held<Live>)>,
    /// Why held speech is off, and when to look for a microphone again.
    off: Option<(VoiceOff, Instant)>,
    /// Why the last press opened no microphone, until one does.
    unopened: Option<VoiceOff>,
}

impl<O, C, S> Lazy<O, C, S>
where
    O: FnMut() -> Result<Microphone<S>, MicError>,
    C: FnMut() -> Option<Result<(), MicError>>,
{
    /// `open` runs on the thread that calls `tick`. That thread waits for it, while key edges and their times queue in `keys`.
    pub(in crate::windows) fn new(keys: Keys, open: O, check: C) -> Self {
        Self {
            open,
            check,
            cold: Some(keys),
            waiting: None,
            warm: None,
            off: None,
            unopened: None,
        }
    }

    /// Why held speech is off, or `None` while it can work.
    pub(in crate::windows) fn off(&self) -> Option<VoiceOff> {
        match &self.warm {
            Some((_, held)) => held.stopped().then_some(VoiceOff::Stopped),
            None => self.off.map(|(why, _)| why),
        }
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
        if self.waiting.take().is_some() {
            trace_unsent("Interrupted", Losses::default());
        }
        if let Some(keys) = &mut self.cold {
            while keys.edge(now).is_some() {}
        }
    }

    /// Whether a held press may open the microphone. One that never may is dropped.
    fn admitted(&mut self, talk: &mut impl Talk, now: Instant) -> bool {
        let Some(keys) = &mut self.cold else {
            return false;
        };
        let prior = self.waiting.take();
        let Some(down) = keys.pressed(now) else {
            return false;
        };
        let resumed = down.resumed && prior.is_some();
        let mut waiting = if resumed {
            prior.expect("a resumed wait exists")
        } else {
            Waiting {
                press: down.at,
                earliest: keys.earliest(),
                previous: keys.previous(),
                release: None,
                required: None,
            }
        };
        waiting.ask(talk);
        // Asking can enqueue an end or a different press.
        let Some(checked) = keys.pressed(now) else {
            return false;
        };
        if !checked.resumed {
            return false;
        }
        let covered = waiting.covered(now, checked.through);
        let immediate = !resumed && waiting.required == Some(Requirement::Local);
        if covered && (!waiting.expired(now) || immediate) {
            return true;
        }
        if waiting.expired(now) {
            keys.drop_press();
            trace_unsent(if covered { "Late" } else { UNSEEN }, Losses::default());
        } else {
            self.waiting = Some(waiting);
        }
        false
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
}

/// `talk` for the tick that opens the microphone. It has had the opening press,
/// so it does not get it again: a game would take that for another turn.
struct Told<'a, T> {
    talk: &'a mut T,
    press: bool,
}

impl<T: Talk> Talk for Told<'_, T> {
    fn required_through(
        &mut self,
        earliest: Option<Instant>,
        press: Instant,
        previous: Option<Instant>,
    ) -> Option<Requirement> {
        // The opening press already may, which its game says only once.
        if self.press {
            Some(Requirement::Local)
        } else {
            self.talk.required_through(earliest, press, previous)
        }
    }

    fn press(&mut self, runner: &mut impl Runner, sink: &mut impl Sink) -> Result<bool> {
        if std::mem::take(&mut self.press) {
            return Ok(false);
        }
        self.talk.press(runner, sink)
    }

    fn take_sent(&mut self, now: Instant) {
        self.talk.take_sent(now);
    }

    fn release(&mut self) {
        self.talk.release();
    }
}

/// Opens the microphone and puts the talk key on it. The key stays in `keys` if that
/// fails.
fn connect<S>(
    keys: &mut Option<Keys>,
    open: impl FnOnce() -> Result<Microphone<S>, MicError>,
) -> Result<(S, Held<Live>), MicError> {
    let Microphone {
        stream,
        capture,
        anchor,
        rate,
        source,
    } = open()?;
    let hold = Hold::new(source, &hold_config(rate)).map_err(|_| MicError::Storage)?;
    let feeder = Feeder::new(rate).map_err(|_| MicError::Storage)?;
    let mut keys = keys
        .take()
        .expect("the key waits while the microphone is closed");
    keys.stop_when_away();
    let live = Live::new(anchor, capture, keys, feeder).opened_by_press();
    Ok((stream, Held::new(live, hold, source)))
}

impl<O, C, S> Voice for Lazy<O, C, S>
where
    O: FnMut() -> Result<Microphone<S>, MicError>,
    C: FnMut() -> Option<Result<(), MicError>>,
{
    fn busy(&self) -> bool {
        self.warm.as_ref().is_some_and(|(_, held)| held.busy())
    }

    fn tick(
        &mut self,
        talk: &mut impl Talk,
        runner: &mut impl Holds,
        sink: &mut impl Sink,
        now: Instant,
    ) -> Result<Option<Output>> {
        let (mut cut, mut told) = (false, false);
        if self.off.is_some() {
            self.drain(now);
        }
        if self.off.is_none() && self.admitted(talk, now) {
            // Before the open, which can take long while the player already talks.
            cut = talk.press(runner, sink)?;
            // A game silences its reply only on the next pass, which the open delays.
            sink.clear().map_err(playback)?;
            told = true;
            match connect(&mut self.cold, &mut self.open) {
                Ok(warm) => {
                    self.warm = Some(warm);
                    self.unopened = None;
                }
                Err(error) => {
                    crate::trace("hold.unsent", format_args!("reason={error:?}"));
                    self.unopened = Some(error.into());
                    // The open may have taken long, so count from its end.
                    self.off = Some((error.into(), now.max(Instant::now()) + LOOK));
                    self.drain(now);
                    talk.release();
                }
            }
        }
        // The press that opened the microphone is still queued and starts its hold here.
        let output = match &mut self.warm {
            Some((_, held)) => held.tick(&mut Told { talk, press: told }, runner, sink, now)?,
            None => None,
        };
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
        self.look(now);
        Ok(output.or(cut.then_some(Output::Interrupted)))
    }

    fn discard(&mut self, now: Instant) {
        if let Some((_, held)) = &mut self.warm {
            held.discard(now);
        }
        self.close_stopped(now);
        self.close();
        self.drain(now);
        self.look(now);
    }

    fn stopped(&self) -> bool {
        self.off().is_some()
    }
}

#[cfg(test)]
mod tests;
