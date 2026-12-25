//! Turn talk-key edges and captured audio into one recording per hold
//! (#181 §3.6). A press stops the current reply. Each accepted press becomes one
//! hold on the runner session. A release or the 30-second limit ends it, and the
//! recording is sent once. The key and the microphone sit behind `Hands`.

use super::super::capture::hold::{DRAIN_WAIT, Delivery, Hold, Outcome, Press, PressPermit};
use super::super::turn::{Holds, Output, Requirement, Sink, Talk};
use super::desktop_state::Switch;
use super::live::STOPPED;
use super::packets::Losses;
use crate::shared::link::app::App;
use crate::trace::Refusal;
use crate::windows::log;
use anyhow::Result;
use cpal::StreamInstant;
use std::mem;
use std::time::{Duration, Instant};

/// How long a press may wait until it may talk. Shorter than the capture ring, so the start
/// of the speech is still there.
pub(in crate::windows) const WAIT: Duration = Duration::from_secs(1);
/// The same after the key goes up. Later, a hold could no longer collect its audio.
const WAIT_RELEASED: Duration = DRAIN_WAIT;

/// A talk-key edge with its original time, or the loss of key or audio input.
#[cfg_attr(test, derive(Clone, Copy, Debug))]
pub(in crate::windows) enum Edge {
    Press(Instant),
    Release(Instant),
    Lost,
}

/// The talk key and the microphone.
pub(in crate::windows) trait Hands {
    /// The next edge that happened by `now`, oldest first. An edge stamped after
    /// `now` waits for a later tick. Never blocks.
    fn edge(&mut self, now: Instant) -> Option<Edge>;
    /// The press before the last one that `edge` has returned.
    fn previous(&self) -> Option<Instant>;
    /// Conservative lower bound of the last delivered press, if known.
    fn earliest(&self) -> Option<Instant> {
        None
    }
    /// Last observed down mark for the current press, if one is available.
    fn down_through(&self) -> Option<Instant> {
        None
    }
    /// Whether the current press can be admitted now.
    fn ready(&mut self) -> bool {
        true
    }
    fn disconnected(&self) -> bool {
        false
    }
    /// A desktop stream must close at an abandoned press.
    fn close_on_loss(&self) -> bool {
        false
    }
    fn away(&self) -> bool {
        false
    }
    /// Return the last delivered press to the cold path.
    fn park(&mut self, _at: Instant) {}
    /// Conservative stream bounds for a press: its start and the press plus
    /// 30 seconds. `None` means the clocks cannot be mapped, and the press gets
    /// no hold.
    fn interval(&self, at: Instant) -> Option<(StreamInstant, StreamInstant)>;
    /// A conservative stream bound for a release. `None` cancels the hold.
    fn bound(&self, at: Instant) -> Option<StreamInstant>;
    /// Pushes the captured packets that are ready into the hold. Never blocks.
    fn feed(&mut self, hold: &mut Hold, press: Press, now: Instant);
    /// A line for the player, reported once.
    fn notice(&mut self) -> Option<&'static str>;
    /// The microphone has stopped for good. Only a new session opens one again.
    fn stopped(&self) -> bool {
        false
    }
    /// The microphone delivers audio without gaps.
    fn steady(&self, _now: Instant) -> bool {
        true
    }
    /// How often audio went missing, for the trace.
    fn losses(&self) -> Losses {
        Losses::default()
    }
}

/// A shorter recording, 150 ms at 16 kHz, is a tap. The runner hears no speech in it and
/// would say nothing about it.
const TAP: usize = 2_400;
/// The person is told when a hold of this length comes to nothing. A shorter one may be a tap
/// that stops a reply.
const LONG: Duration = Duration::from_millis(500);
const UNSENT: &str = "Nothing was sent. Hold the key and say that again.";

/// Tells `talk` that the press at `start` ended at `end`, if it was long.
fn end_hold(talk: &mut impl Talk, start: Instant, end: Instant, unsent: Option<&'static str>) {
    if end.saturating_duration_since(start) >= LONG {
        talk.long_hold(unsent);
    }
}

/// Why a finished hold sends nothing, for the trace. It tells nothing of the audio
/// but that it was short or silent.
fn unsent(outcome: &Outcome) -> Option<String> {
    Some(match outcome {
        Outcome::Pending => return None,
        Outcome::Recording(recording) if recording.samples() >= TAP => return None,
        Outcome::Recording(_) => "Tap".into(),
        Outcome::Empty(_) => "Silence".into(),
        Outcome::Discarded(_, None) => "Cancelled".into(),
        Outcome::Discarded(_, Some(error)) => format!("{error:?}"),
    })
}

/// The trace's reason for a press that never got to talk.
pub(super) const UNSEEN: &str = "Unseen";
/// The same for one dropped before its time was up.
pub(super) const INTERRUPTED: &str = "Interrupted";

pub(super) fn trace_unsent(
    reason: &str,
    Losses {
        xruns,
        jumps,
        after,
    }: Losses,
) {
    crate::trace(
        "hold.unsent",
        format_args!("reason={reason} xruns={xruns} jumps={jumps} after={after}ms"),
    );
}

enum State {
    Idle,
    /// The key is down and the hold is open.
    Holding(PressPermit),
    /// The key is up. The hold waits for captured audio to reach the release.
    Released(PressPermit),
    /// The 30-second limit sent the hold. The next press needs this release.
    Limited(Press),
}

/// A press that may not talk yet. Audio from its start stays in the capture ring.
#[derive(Clone, Copy)]
pub(super) struct Waiting {
    pub(super) press: Instant,
    pub(super) earliest: Option<Instant>,
    pub(super) previous: Option<Instant>,
    pub(super) release: Option<Instant>,
    pub(super) required: Option<Requirement>,
    /// Why nothing matched it yet, while the trace is on.
    pub(super) refusal: Option<Refusal>,
}

const MAX_OBSERVATION: Duration = Duration::from_millis(500);

impl Waiting {
    pub(super) fn expired(&self, now: Instant) -> bool {
        let past = |at, wait| now.saturating_duration_since(at) >= wait;
        past(self.press, WAIT) || self.release.is_some_and(|at| past(at, WAIT_RELEASED))
    }

    pub(super) fn ask(&mut self, talk: &mut impl Talk) {
        if self.required.is_none() {
            self.required = talk.required_through(self.earliest, self.press, self.previous);
            if self.required.is_none()
                && crate::trace::tracing()
                && let Some(now) = talk.refusal(self.earliest, self.press, self.previous)
            {
                // The report may expire before the press is given up.
                self.refusal = Some(self.refusal.map_or(now, |before| now.nearer(before)));
            }
        }
    }

    /// Traces why no report of the game matched this press, once it is given up. After a match
    /// there is nothing to tell.
    pub(super) fn trace_missed(&self, reason: &str) {
        if self.required.is_none()
            && let Some(refusal) = self.refusal
        {
            if reason == INTERRUPTED && refusal == Refusal::NoReport {
                // Its report could still have come, so that is not why.
                crate::trace("key.missed", format_args!("reason={reason}"));
            } else {
                crate::trace("key.missed", format_args!("reason={reason} {refusal}"));
            }
        }
    }

    pub(super) fn covered(&self, now: Instant, through: Option<Instant>) -> bool {
        match self.required {
            None => false,
            Some(Requirement::Local) => {
                self.press <= now && through.is_some_and(|end| self.press <= end)
            }
            Some(Requirement::Observed(required)) => {
                self.earliest.is_some_and(|earliest| {
                    earliest <= self.press
                        && required >= self.press
                        && required
                            .checked_duration_since(earliest)
                            .is_some_and(|age| age <= MAX_OBSERVATION)
                }) && required <= now
                    && through.is_some_and(|end| required <= end)
            }
        }
    }
}

/// The talk key as the console loop drives it.
pub(in crate::windows) trait Voice {
    /// A hold is open or its recording is unsent. Typed input waits meanwhile.
    fn busy(&self) -> bool;
    /// Applies key edges and captured audio. Reports `Interrupted` when a press
    /// cut a reply off.
    fn tick(
        &mut self,
        talk: &mut impl Talk,
        runner: &mut impl Holds,
        sink: &mut impl Sink,
        now: Instant,
    ) -> Result<Option<Output>>;
    /// A line for the console, reported once. The desktop app has none.
    fn notice(&mut self) -> Option<&'static str> {
        None
    }
    /// A game took the runner, or the session was replaced. Drops every edge so far
    /// and the open hold with its audio. A key still down needs a fresh press.
    fn discard(&mut self, now: Instant);
    /// Held speech cannot work any more, as when the microphone has stopped for good.
    fn stopped(&self) -> bool {
        false
    }
    /// While an accepted press is held: whether the microphone delivers audio without gaps.
    fn mic(&self, _now: Instant) -> Option<bool> {
        None
    }
    /// The effective desktop grant, including a microphone-opening extension.
    #[cfg(windows)]
    fn grant_until(&self) -> Option<Instant> {
        None
    }
    /// Whether to offer held speech to `app`. Only the desktop app asks.
    fn offers(&mut self, _app: App) -> bool {
        false
    }
    /// What the menu can say about voice in `app`, if the person decides about that there.
    fn switch(&self, _app: App) -> Option<Switch> {
        None
    }
    /// The same as `offers` for a conversation that begins. `app` may run as another program than
    /// the one before it.
    fn offers_first(&mut self, _app: App) -> bool {
        false
    }
}

/// `None` is no talk key: typed input only.
impl<V: Voice> Voice for Option<V> {
    fn busy(&self) -> bool {
        self.as_ref().is_some_and(V::busy)
    }

    fn tick(
        &mut self,
        talk: &mut impl Talk,
        runner: &mut impl Holds,
        sink: &mut impl Sink,
        now: Instant,
    ) -> Result<Option<Output>> {
        match self {
            Some(voice) => voice.tick(talk, runner, sink, now),
            None => Ok(None),
        }
    }

    fn notice(&mut self) -> Option<&'static str> {
        self.as_mut().and_then(V::notice)
    }

    fn stopped(&self) -> bool {
        self.as_ref().is_some_and(V::stopped)
    }

    fn mic(&self, now: Instant) -> Option<bool> {
        self.as_ref().and_then(|voice| voice.mic(now))
    }

    #[cfg(windows)]
    fn grant_until(&self) -> Option<Instant> {
        self.as_ref().and_then(V::grant_until)
    }

    fn offers(&mut self, app: App) -> bool {
        self.as_mut().is_some_and(|voice| voice.offers(app))
    }

    fn switch(&self, app: App) -> Option<Switch> {
        self.as_ref().and_then(|voice| voice.switch(app))
    }

    fn offers_first(&mut self, app: App) -> bool {
        self.as_mut().is_some_and(|voice| voice.offers_first(app))
    }

    fn discard(&mut self, now: Instant) {
        if let Some(voice) = self {
            voice.discard(now);
        }
    }
}

impl<H: Hands> Voice for Held<H> {
    fn busy(&self) -> bool {
        Self::busy(self)
    }

    fn tick(
        &mut self,
        talk: &mut impl Talk,
        runner: &mut impl Holds,
        sink: &mut impl Sink,
        now: Instant,
    ) -> Result<Option<Output>> {
        Self::tick(self, talk, runner, sink, now)
    }

    fn notice(&mut self) -> Option<&'static str> {
        self.hands.notice()
    }

    fn stopped(&self) -> bool {
        self.hands.stopped()
    }

    fn mic(&self, now: Instant) -> Option<bool> {
        matches!(self.state, State::Holding(_)).then(|| self.hands.steady(now))
    }

    fn discard(&mut self, now: Instant) {
        while let Some(edge) = self.hands.edge(now) {
            if let Edge::Press(_) = edge {
                trace_unsent(INTERRUPTED, self.hands.losses());
            }
        }
        if let State::Limited(press) = self.state {
            self.rearm(press, now);
        }
        self.trace_open(INTERRUPTED);
        self.drop_hold();
        self.muted = false;
        self.pressed = None;
        self.drop_waiting(INTERRUPTED);
        self.refused = false;
    }
}

pub(in crate::windows) struct Held<H> {
    hands: H,
    hold: Hold,
    source: u64,
    state: State,
    /// A press cancels replies, with or without a hold, until its recording is
    /// sent or it ends without one.
    muted: bool,
    /// The accepted press, until its hold is over.
    pressed: Option<Instant>,
    /// When its key went up or was lost.
    released: Option<Instant>,
    /// The newest press, while it may not talk. An earlier recording still finishes.
    waiting: Option<Waiting>,
    /// A press was given up unseen, and none has talked since.
    refused: bool,
}

impl<H: Hands> Held<H> {
    pub(in crate::windows) fn new(hands: H, hold: Hold, source: u64) -> Self {
        Self {
            hands,
            hold,
            source,
            state: State::Idle,
            muted: false,
            pressed: None,
            released: None,
            waiting: None,
            refused: false,
        }
    }

    pub(in crate::windows) fn hands(&self) -> &H {
        &self.hands
    }

    /// Drops any open hold with its audio.
    pub(in crate::windows) fn into_hands(mut self) -> H {
        self.drop_waiting("Stopped");
        self.drop_hold();
        self.hands
    }

    /// The last press that may talk still cancels replies. Typed input waits meanwhile.
    pub(in crate::windows) fn busy(&self) -> bool {
        self.muted
    }

    /// A press waits until it may talk.
    pub(in crate::windows) fn waiting(&self) -> bool {
        self.waiting.is_some()
    }

    /// A press was given up unseen, and none has talked since.
    pub(in crate::windows) fn refused(&self) -> bool {
        self.refused
    }

    /// Applies every queued edge before any captured audio, so a release that
    /// arrives with later audio still ends the hold where the key went up. Then
    /// feeds the hold and sends its recording once it is complete. Reports
    /// `Interrupted` when a press cut a reply off.
    pub(in crate::windows) fn tick(
        &mut self,
        talk: &mut impl Talk,
        runner: &mut impl Holds,
        sink: &mut impl Sink,
        now: Instant,
    ) -> Result<Option<Output>> {
        if let Some(waiting) = &mut self.waiting {
            waiting.ask(talk);
        }
        let mut cut = false;
        while let Some(edge) = self.hands.edge(now) {
            match edge {
                Edge::Press(press) => {
                    let boundary = self.hands.earliest();
                    let can_resolve = self.waiting.is_some_and(|waiting| match waiting.required {
                        Some(Requirement::Observed(required)) => {
                            boundary.is_some_and(|at| required <= at)
                        }
                        _ => true,
                    });
                    if can_resolve {
                        cut |= self.resolve(talk, runner, sink, now, None)?;
                    }
                    self.refuse();
                    if self.refused && self.hands.close_on_loss() {
                        self.hands.park(press);
                        break;
                    }
                    let mut waiting = Waiting {
                        press,
                        earliest: self.hands.earliest(),
                        previous: self.hands.previous(),
                        release: None,
                        required: None,
                        refusal: None,
                    };
                    waiting.ask(talk);
                    let immediate = waiting.required == Some(Requirement::Local);
                    self.waiting = Some(waiting);
                    if immediate && self.hands.ready() {
                        cut |= self.start_waiting(talk, runner, sink)?;
                    }
                }
                Edge::Release(at) => match &mut self.waiting {
                    Some(waiting) => waiting.release = Some(at),
                    None => self.release(talk, at),
                },
                Edge::Lost => {
                    let waiting = self.drop_waiting("Lost");
                    if self.hands.close_on_loss() {
                        self.refused = true;
                    }
                    if !waiting
                        && (!self.hands.close_on_loss()
                            || !matches!(self.state, State::Released(_)))
                    {
                        self.lost(talk, now);
                    }
                }
            }
        }
        if self.hands.close_on_loss() && self.hands.away() {
            self.refuse();
        }
        let through = self.waiting.and_then(|waiting| {
            (waiting.release.is_none() && self.hands.ready()).then(|| {
                self.hands
                    .down_through()
                    .unwrap_or(waiting.press)
                    .max(waiting.press)
            })
        });
        let ready = self
            .waiting
            .is_none_or(|waiting| waiting.release.is_none() || self.hands.ready());
        if self.hands.close_on_loss() && self.hands.disconnected() {
            self.refuse();
        } else if ready {
            cut |= self.resolve(talk, runner, sink, now, through)?;
        } else if self.waiting.is_some_and(|waiting| waiting.expired(now)) {
            self.refuse();
        }
        if let State::Holding(permit) | State::Released(permit) = &self.state {
            self.hands.feed(&mut self.hold, permit.press(), now);
        }
        self.settle(talk, runner, now)?;
        Ok(cut.then_some(Output::Interrupted))
    }

    /// Resolve only against this press's release or its own observed progress.
    fn resolve(
        &mut self,
        talk: &mut impl Talk,
        runner: &mut impl Holds,
        sink: &mut impl Sink,
        now: Instant,
        through: Option<Instant>,
    ) -> Result<bool> {
        let Some(waiting) = self.waiting else {
            return Ok(false);
        };
        let covered = waiting.covered(now, waiting.release.or(through));
        if waiting.expired(now) {
            if covered && !self.hands.close_on_loss() {
                self.drop_waiting("Late");
                self.refused = false;
            } else {
                self.refuse();
            }
            return Ok(false);
        }
        if covered {
            return self.start_waiting(talk, runner, sink);
        }
        Ok(false)
    }

    fn start_waiting(
        &mut self,
        talk: &mut impl Talk,
        runner: &mut impl Holds,
        sink: &mut impl Sink,
    ) -> Result<bool> {
        let Some(Waiting { press, release, .. }) = self.waiting.take() else {
            return Ok(false);
        };
        self.refused = false;
        let cut = self.press(talk, runner, sink, press)?;
        if let Some(at) = release {
            self.release(talk, at);
        }
        Ok(cut)
    }

    /// Gives up the press that waits, if any.
    fn refuse(&mut self) {
        self.refused |= self.drop_waiting(UNSEEN);
    }

    /// Tells the person that the accepted press ends without a hold.
    fn tell_unopened(&mut self, talk: &mut impl Talk, end: Instant) {
        if let Some(start) = self.pressed.take() {
            let line = if self.hands.stopped() {
                STOPPED
            } else {
                UNSENT
            };
            end_hold(talk, start, end, Some(line));
        }
    }

    /// Drops the press that waits and traces why. False if none does.
    fn drop_waiting(&mut self, reason: &str) -> bool {
        let dropped = self.waiting.take();
        if let Some(waiting) = &dropped {
            trace_unsent(reason, self.hands.losses());
            waiting.trace_missed(reason);
        }
        dropped.is_some()
    }

    fn press(
        &mut self,
        talk: &mut impl Talk,
        runner: &mut impl Holds,
        sink: &mut impl Sink,
        at: Instant,
    ) -> Result<bool> {
        let cut = talk.press(runner, sink)?;
        self.accept(runner, at)?;
        Ok(cut)
    }

    /// Starts a hold whose talk permission was already committed before opening.
    pub(super) fn accept(&mut self, runner: &mut impl Holds, at: Instant) -> Result<()> {
        self.muted = true;
        (self.pressed, self.released) = (Some(at), None);
        log::released(None);
        let Some((start, ceiling)) = self.hands.interval(at) else {
            // A new press ends any earlier hold, as an accepted press would.
            self.trace_open("Superseded");
            trace_unsent("NoClockOrMicrophone", self.hands.losses());
            self.drop_hold();
            return Ok(());
        };
        // An accepted press supersedes the earlier hold, and the runner revokes
        // its permit. A press it does not accept leaves the state as it is.
        if let Some(permit) = runner.begin_hold(&mut self.hold, self.source, at, start, ceiling)? {
            self.trace_open("Superseded");
            self.state = State::Holding(permit);
        } else {
            trace_unsent("Refused", self.hands.losses());
        }
        Ok(())
    }

    fn release(&mut self, talk: &mut impl Talk, at: Instant) {
        self.state = match mem::replace(&mut self.state, State::Idle) {
            State::Holding(permit) => {
                match self.hands.bound(at) {
                    Some(bound) => self.hold.release(permit.press(), at, bound),
                    None => self.hold.cancel(permit.press()),
                }
                self.released = Some(at);
                // Replies stay cancelled until the recording is sent.
                State::Released(permit)
            }
            State::Released(permit) => State::Released(permit),
            State::Limited(press) => {
                self.rearm(press, at);
                self.tell_unopened(talk, at);
                self.unmute(talk);
                State::Idle
            }
            State::Idle => {
                self.tell_unopened(talk, at);
                self.unmute(talk);
                State::Idle
            }
        };
    }

    /// The hold reports the loss on the next poll, and `settle` drops it there.
    fn lost(&mut self, talk: &mut impl Talk, now: Instant) {
        crate::trace("key.lost", format_args!(""));
        match &self.state {
            State::Holding(permit) | State::Released(permit) => {
                self.hold.input_lost(permit.press());
                // No release may follow.
                self.released.get_or_insert(now);
            }
            State::Limited(press) => {
                self.rearm(*press, now);
                self.state = State::Idle;
                self.tell_unopened(talk, now);
                self.unmute(talk);
            }
            // No release may follow a loss, so a press without a hold lets go too.
            State::Idle => {
                self.tell_unopened(talk, now);
                self.unmute(talk);
            }
        }
    }

    fn unmute(&mut self, talk: &mut impl Talk) {
        self.muted = false;
        talk.release();
    }

    /// The release of a press the limit already sent. Its times do not matter.
    fn rearm(&mut self, press: Press, at: Instant) {
        self.hold.release(press, at, StreamInstant::ZERO);
    }

    /// Traces the hold that is open, if any, before it is given up.
    fn trace_open(&self, reason: &str) {
        if matches!(self.state, State::Holding(_) | State::Released(_)) {
            trace_unsent(reason, self.hands.losses());
        }
    }

    fn drop_hold(&mut self) {
        if let State::Holding(permit) | State::Released(permit) =
            mem::replace(&mut self.state, State::Idle)
        {
            self.hold.cancel(permit.press());
            permit.revoke();
        }
    }

    fn settle(
        &mut self,
        talk: &mut impl Talk,
        runner: &mut impl Holds,
        now: Instant,
    ) -> Result<()> {
        let outcome = self.hold.poll(now);
        if matches!(outcome, Outcome::Pending) {
            return Ok(());
        }
        // The hold reports only the press it was last given, which is this one.
        let (State::Holding(permit) | State::Released(permit)) = &self.state else {
            return Ok(());
        };
        let permit = permit.clone();
        let press = permit.press();
        if let Some(reason) = unsent(&outcome) {
            trace_unsent(&reason, self.hands.losses());
        }
        // The hold finishes without a release only at the limit. The key must
        // then go up before the next press.
        let limited =
            matches!(self.state, State::Holding(_)) && !matches!(outcome, Outcome::Discarded(..));
        let mut sent = false;
        if let Outcome::Recording(recording) = outcome
            && recording.samples() >= TAP
        {
            // Nothing else runs during the send, so the press stays current. The
            // runner checks the permit's revocation itself.
            if runner.send_recording(recording, || Some(press))? == Delivery::Written {
                talk.take_sent(now);
                log::released(self.released);
                sent = true;
            } else {
                trace_unsent("Revoked", self.hands.losses());
            }
        } else {
            // A tap, digital silence, lost input or invalid timing sends nothing.
            permit.revoke();
        }
        let end = self.released.unwrap_or(now);
        let stopped = self.hands.stopped();
        // A gap can end a hold early while the key is down. Then its release tells the person.
        let over = |start: &mut Instant| {
            self.released.is_some() || stopped || end.saturating_duration_since(*start) >= LONG
        };
        // A microphone that stopped has its own notice.
        if let Some(start) = self.pressed.take_if(over)
            && (sent || !stopped)
        {
            end_hold(talk, start, end, (!sent).then_some(UNSENT));
        }
        self.state = if limited {
            State::Limited(press)
        } else {
            State::Idle
        };
        self.unmute(talk);
        Ok(())
    }
}

/// Scripted key edges and 16 kHz packets. Stream time is the time since `base`.
#[cfg(test)]
pub(in crate::windows) struct Scripted {
    pub(in crate::windows) base: Instant,
    pub(in crate::windows) edges: std::collections::VecDeque<Edge>,
    /// Captured packets as (capture offset from `base`, samples), in order. A
    /// packet is fed once its last sample was captured.
    pub(in crate::windows) packets: std::collections::VecDeque<(std::time::Duration, Vec<i16>)>,
    /// The clocks cannot be mapped.
    pub(in crate::windows) unmapped: bool,
    pub(in crate::windows) notice: Option<&'static str>,
    /// The last press returned and the one before it.
    presses: (Option<Instant>, Option<Instant>),
}

#[cfg(test)]
impl Scripted {
    pub(in crate::windows) const PERIOD: std::time::Duration =
        std::time::Duration::from_nanos(62_500);

    pub(in crate::windows) fn new(base: Instant) -> Self {
        Self {
            base,
            edges: Default::default(),
            packets: Default::default(),
            unmapped: false,
            notice: None,
            presses: (None, None),
        }
    }

    fn map(&self, at: Instant) -> Option<StreamInstant> {
        let offset = at.checked_duration_since(self.base)?;
        (!self.unmapped).then(|| StreamInstant::from_nanos(offset.as_nanos() as u64))
    }

    /// Queues contiguous packets of `size` samples from `offset`.
    pub(in crate::windows) fn capture(
        &mut self,
        offset: std::time::Duration,
        pcm: &[i16],
        size: usize,
    ) {
        for (i, chunk) in pcm.chunks(size).enumerate() {
            let start = offset + Self::PERIOD * (i * size) as u32;
            self.packets.push_back((start, chunk.to_vec()));
        }
    }
}

#[cfg(test)]
impl Hands for Scripted {
    fn edge(&mut self, now: Instant) -> Option<Edge> {
        let due = match self.edges.front()? {
            Edge::Press(at) | Edge::Release(at) => *at <= now,
            Edge::Lost => true,
        };
        let edge = due.then(|| self.edges.pop_front()).flatten()?;
        if let Edge::Press(at) = edge {
            self.presses = (Some(at), self.presses.0);
        }
        Some(edge)
    }

    fn previous(&self) -> Option<Instant> {
        self.presses.1
    }

    fn earliest(&self) -> Option<Instant> {
        self.presses.0
    }

    fn interval(&self, at: Instant) -> Option<(StreamInstant, StreamInstant)> {
        let start = self.map(at)?;
        Some((
            start,
            start.checked_add(std::time::Duration::from_secs(30))?,
        ))
    }

    fn bound(&self, at: Instant) -> Option<StreamInstant> {
        self.map(at)
    }

    fn feed(&mut self, hold: &mut Hold, press: Press, now: Instant) {
        use cpal::{InputCallbackInfo, InputStreamTimestamp};

        while let Some((offset, pcm)) = self.packets.front() {
            let end = *offset + Self::PERIOD * pcm.len() as u32;
            if self.base + end > now {
                break;
            }
            let info = InputCallbackInfo::new(InputStreamTimestamp {
                capture: StreamInstant::from_nanos(offset.as_nanos() as u64),
                callback: StreamInstant::from_nanos(end.as_nanos() as u64),
            });
            hold.push(press, pcm, &info, now);
            self.packets.pop_front();
        }
    }

    fn notice(&mut self) -> Option<&'static str> {
        self.notice.take()
    }
}

#[cfg(test)]
mod tests;
