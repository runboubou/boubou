//! The talk key for the desktop app, with the microphone closed until it is
//! first held (#181 §3.6). The first accepted press opens the microphone and is
//! also its first hold, which starts at the first captured packet. The
//! microphone then stays open for later holds until this is dropped. One that
//! does not open, or stops, turns held speech off, and a notice says so once.

use super::super::capture::hold::Hold;
use super::super::turn::{Holds, Output, Runner, Sink, Talk, playback};
use super::held::{Held, Voice};
use super::key::Keys;
use super::live::Live;
use super::mic::{MicError, Microphone, hold_config, message};
use anyhow::Result;
use std::time::Instant;

const STOPPED: &str = "The microphone stopped or the default one changed. Typing still works.";

/// Held speech is off once neither `cold` nor `warm` is left.
pub(in crate::windows) struct Lazy<O, S> {
    /// Before the first press: the talk key, and what opens the microphone.
    cold: Option<(Keys, O)>,
    /// After it: the stream, which captures until dropped, and its holds.
    warm: Option<(S, Held<Live>)>,
    /// Why held speech is off, until the player has been told.
    notice: Option<&'static str>,
}

impl<O, S> Lazy<O, S>
where
    O: FnOnce() -> Result<Microphone<S>, MicError>,
{
    /// `open` runs at most once, on the thread that calls `tick`. That thread
    /// waits for it, while key edges and their times queue in `keys`.
    pub(in crate::windows) fn new(keys: Keys, open: O) -> Self {
        Self {
            cold: Some((keys, open)),
            warm: None,
            notice: None,
        }
    }

    /// Closes a microphone that has stopped, and keeps the notice for it.
    fn close_stopped(&mut self) {
        // Not while a press is open: its release must still reach `talk`.
        if let Some((_, held)) = &self.warm
            && held.stopped()
            && !held.busy()
        {
            self.warm = None;
            self.notice = Some(STOPPED);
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

/// Opens the microphone and puts the talk key on it.
fn connect<S>(
    keys: Keys,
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
    let live = Live::new(anchor, capture, keys, rate)
        .map_err(|_| MicError::Storage)?
        .opened_by_press();
    Ok((stream, Held::new(live, hold, source)))
}

impl<O, S> Voice for Lazy<O, S>
where
    O: FnOnce() -> Result<Microphone<S>, MicError>,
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
        if let Some((keys, open)) = self.cold.take_if(|(keys, _)| keys.pressed(now)) {
            // Before the open, which can take long while the player already talks.
            cut = talk.press(runner, sink)?;
            // A game silences its reply only on the next pass, which the open delays.
            sink.clear().map_err(playback)?;
            told = true;
            match connect(keys, open) {
                Ok(warm) => self.warm = Some(warm),
                Err(error) => {
                    self.notice = Some(message(error));
                    // The keys are gone, so no release will come.
                    talk.release();
                }
            }
        }
        // The press that opened the microphone is still queued and starts its hold here.
        let output = match &mut self.warm {
            Some((_, held)) => held.tick(&mut Told { talk, press: told }, runner, sink, now)?,
            None => None,
        };
        self.close_stopped();
        Ok(output.or(cut.then_some(Output::Interrupted)))
    }

    fn notice(&mut self) -> Option<&'static str> {
        self.notice.take()
    }

    fn discard(&mut self, now: Instant) {
        // A press that nobody could take must not open the microphone later.
        if let Some((keys, _)) = &mut self.cold {
            while keys.edge(now).is_some() {}
        }
        if let Some((_, held)) = &mut self.warm {
            held.discard(now);
        }
        self.close_stopped();
    }

    fn stopped(&self) -> bool {
        match &self.warm {
            Some((_, held)) => held.stopped(),
            None => self.cold.is_none(),
        }
    }
}

#[cfg(test)]
mod tests;
