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
use super::super::turn::{Holds, Output, Requirement, Sink, Talk, playback};
use super::desktop_trouble::VoiceOff;
use super::held::{Edge, Held, INTERRUPTED, UNSEEN, Voice, Waiting, trace_unsent};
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
    O: FnMut() -> Result<Option<Microphone<S>>, MicError>,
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
        let resumed = prior.is_some();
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
        let immediate = !resumed && waiting.required == Some(Requirement::Local);
        if covered && (!waiting.expired(now) || immediate) {
            return Some(waiting);
        }
        if waiting.expired(now) {
            keys.drop_press();
            let reason = if covered { "Late" } else { UNSEEN };
            trace_unsent(reason, Losses::default());
            waiting.trace_missed(reason);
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
}

/// Opens the microphone and puts the talk key on it. The key stays in `keys` if that
/// fails.
fn connect<S>(
    keys: &mut Option<Keys>,
    open: impl FnOnce() -> Result<Option<Microphone<S>>, MicError>,
) -> Result<Option<(S, Held<Live>)>, MicError> {
    let Some(Microphone {
        stream,
        capture,
        anchor,
        rate,
        source,
    }) = open()?
    else {
        return Ok(None);
    };
    let hold = Hold::new(source, &hold_config(rate)).map_err(|_| MicError::Storage)?;
    let feeder = Feeder::new(rate).map_err(|_| MicError::Storage)?;
    let mut keys = keys
        .take()
        .expect("the key waits while the microphone is closed");
    keys.stop_when_away();
    let live = Live::new(anchor, capture, keys, feeder).opened_by_press();
    Ok(Some((stream, Held::new(live, hold, source))))
}

impl<O, C, S> Voice for Lazy<O, C, S>
where
    O: FnMut() -> Result<Option<Microphone<S>>, MicError>,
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
        let mut cut = false;
        if self.off.is_some() {
            self.drain(now);
        }
        if self.off.is_none()
            && let Some(waiting) = self.admitted(talk, now)
        {
            // Before the open, which can take long while the player already talks.
            cut = talk.press(runner, sink)?;
            // A game silences its reply only after this tick, which the open delays.
            // The speaker keeps count of what this drops until then.
            sink.clear().map_err(playback)?;
            // A boundary queued by the talker or speaker invalidates this exact press.
            let keys = self.cold.as_mut().expect("cold key");
            let checked = keys.pressed(now);
            if !checked
                .as_ref()
                .is_some_and(|down| down.resumed && waiting.covered(now, down.through))
            {
                if checked.is_some_and(|down| down.resumed) {
                    trace_unsent("Unconfirmed", Losses::default());
                    keys.drop_press();
                }
                talk.release();
                return Ok(cut.then_some(Output::Interrupted));
            }
            keys.drop_press();
            talk.opening();
            match connect(&mut self.cold, &mut self.open) {
                Ok(Some((stream, mut held))) => {
                    held.accept(runner, waiting.press)?;
                    self.warm = Some((stream, held));
                    self.unopened = None;
                    // Refresh the mailbox before applying anything queued during open.
                    return Ok(cut.then_some(Output::Interrupted));
                }
                Ok(None) => {
                    trace_unsent("Withdrawn", Losses::default());
                    talk.release();
                    return Ok(cut.then_some(Output::Interrupted));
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
        let output = match &mut self.warm {
            Some((_, held)) => held.tick(talk, runner, sink, now)?,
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

    fn mic(&self, now: Instant) -> Option<bool> {
        self.warm.as_ref().and_then(|(_, held)| held.mic(now))
    }
}

#[cfg(test)]
mod tests;
