//! The live talk key and microphone (#181 §3.6): key edges from the key
//! thread, packets from the capture stream, and the anchor between their
//! clocks, behind `Hands`.

use super::super::capture::hold::{Hold, Press};
use super::clock::Anchor;
use super::held::{Edge, Hands};
use super::key::{Keys, Through};
use super::packets::{Capture, Feeder, Losses, Upto};
use cpal::StreamInstant;
use std::mem;
use std::sync::Arc;
use std::time::Instant;

/// What a console tells the player when the microphone fails.
pub(super) const STOPPED: &str = "The microphone stopped or the default one changed. \
     Restart boubou run to talk again. Typing still works.";

pub(in crate::windows) struct Live {
    anchor: Anchor,
    capture: Arc<Capture>,
    keys: Keys,
    feeder: Feeder,
    /// The microphone failed. Edges still reach the console, so a press still
    /// cuts a reply and a release lets replies play, but no hold opens.
    lost: bool,
    /// The player has been told about the failure.
    told: bool,
    close_on_loss: bool,
}

impl Live {
    /// `feeder` is for the capture stream's sample rate.
    pub(in crate::windows) fn new(
        anchor: Anchor,
        capture: Arc<Capture>,
        keys: Keys,
        feeder: Feeder,
    ) -> Self {
        Self {
            anchor,
            capture,
            keys,
            feeder,
            lost: false,
            told: false,
            close_on_loss: false,
        }
    }

    /// A press opened the microphone, so the hold of that press starts at the
    /// first captured packet instead of being lost for want of earlier audio.
    pub(in crate::windows) fn opened_by_press(mut self) -> Self {
        self.feeder.opened_by_press = true;
        self.close_on_loss = true;
        self
    }

    /// The talk key has stopped counting, see `Keys::stop_when_away`.
    pub(in crate::windows) fn away(&self) -> bool {
        self.keys.away()
    }

    /// Lets go of the microphone and keeps the talk key.
    pub(in crate::windows) fn into_keys(self) -> Keys {
        self.keys
    }
}

impl Hands for Live {
    fn edge(&mut self, now: Instant) -> Option<Edge> {
        self.lost |= self.capture.dead();
        self.keys.edge(now)
    }

    fn previous(&self) -> Option<Instant> {
        self.keys.previous()
    }

    fn earliest(&self) -> Option<Instant> {
        self.keys.earliest()
    }

    fn down_through(&self) -> Option<Instant> {
        match self.keys.through() {
            Through::Until(at) => Some(at),
            Through::Open => None,
        }
    }

    fn ready(&mut self) -> bool {
        self.keys.ready(self.close_on_loss)
    }

    fn disconnected(&self) -> bool {
        self.keys.disconnected()
    }

    fn close_on_loss(&self) -> bool {
        self.close_on_loss
    }

    fn away(&self) -> bool {
        self.keys.away()
    }

    fn park(&mut self, at: Instant) {
        self.keys.park(at);
    }

    fn interval(&self, at: Instant) -> Option<(StreamInstant, StreamInstant)> {
        if self.lost {
            return None;
        }
        self.anchor.interval(at)
    }

    fn bound(&self, at: Instant) -> Option<StreamInstant> {
        self.anchor.bound(at)
    }

    /// Pushes audio only as far as key times are known, so a release that
    /// reaches the console late never finds audio past it already pushed. Once
    /// the microphone has failed, a hold the audio already captured can still
    /// complete, and one that needs more is lost at once.
    fn feed(&mut self, hold: &mut Hold, press: Press, now: Instant) {
        let upto = match self.keys.through() {
            Through::Open => Upto::Any,
            Through::Until(at) => match self.anchor.gate(at) {
                Some(gate) => Upto::Gate(gate),
                None => return,
            },
        };
        // Read first: every packet written before the failure is then in the ring.
        let dead = self.capture.dead();
        // A drained feed left the hold short of its end. Up to a gate, any later
        // release is stamped after the gate, so the hold needs audio past it.
        if self.feeder.feed(&self.capture, hold, press, upto, now) && dead {
            hold.input_lost(press);
        }
    }

    fn notice(&mut self) -> Option<&'static str> {
        (self.lost && !mem::replace(&mut self.told, true)).then_some(STOPPED)
    }

    fn stopped(&self) -> bool {
        self.lost || self.capture.dead()
    }

    fn steady(&self, now: Instant) -> bool {
        self.capture.steady(now)
    }

    fn losses(&self) -> Losses {
        self.capture.losses()
    }
}

#[cfg(test)]
mod tests;
