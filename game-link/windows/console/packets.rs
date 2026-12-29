//! Hand microphone packets from cpal's audio thread to the console's hold
//! (#181 §3.6). Once open, the stream stays warm until the
//! desktop app's runner session ends. A hold takes only the packets between its
//! edges, in order, and never audio past a key time not yet applied.

use super::super::capture::{
    hold::{Hold, Press},
    mono,
};
use cpal::{FromSample, InputCallbackInfo, InputStreamTimestamp, SizedSample, StreamInstant};
use std::collections::{TryReserveError, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// Seconds of audio the ring keeps, far more than the key takes to arrive. A press may
/// also wait for `held::WAIT`, which must stay shorter.
const RING_SECONDS: usize = 2;
/// Packets the ring keeps. WASAPI delivers about 100 a second.
const SLOTS: usize = 512;
/// Packets whose times set the clock at a press, over a second of them.
const TIMES: usize = 128;
/// Drivers stamp packets unevenly while no audio is missing: Wine was 13
/// milliseconds off. WASAPI flags missing audio itself, and cpal reports it as an
/// xrun. A stamp further off than this counts as missing audio without a report.
const MAX_JITTER: Duration = Duration::from_millis(20);
/// A device may lose audio just after it starts (#707). On a stream that a press opened, a
/// hold goes on after such a gap. It gives up the gap and the audio before it, which is at
/// most this much.
const OPENING: Duration = Duration::from_millis(500);
/// Audio without a gap until the microphone counts as steady. AirPods lost audio several times
/// in the first half second (#707).
const STEADY: Duration = Duration::from_millis(200);
/// Without a packet for this long, a stream that reports no error has stalled. WASAPI delivers
/// one about every 10 milliseconds.
const STALLED: Duration = Duration::from_millis(100);
const NANOS_PER_SECOND: u128 = 1_000_000_000;

/// The packets shared between the audio thread and the console.
pub(in crate::windows) struct Capture {
    ring: Mutex<Ring>,
    /// Taken by every packet and every reported xrun, so audio the ring did not
    /// get leaves a hole in the sequence.
    next: AtomicU64,
    xruns: AtomicU64,
    jumps: AtomicU64,
    lost_at: AtomicU64,
    dead: Arc<AtomicBool>,
    #[cfg(windows)]
    _watch: Option<crate::windows::endpoint::Watch>,
}

/// How often audio went missing since the stream opened.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(in crate::windows) struct Losses {
    /// cpal reported it.
    pub(in crate::windows) xruns: u64,
    /// The driver's time jumped without a report.
    pub(in crate::windows) jumps: u64,
    /// Milliseconds of audio that had arrived before the last of these.
    pub(in crate::windows) after: u64,
}

impl Capture {
    #[cfg(test)]
    pub(in crate::windows) fn new(rate: u32, channels: u16) -> Result<Self, TryReserveError> {
        Self::monitored(
            rate,
            channels,
            Arc::default(),
            #[cfg(windows)]
            None,
        )
    }

    pub(super) fn monitored(
        rate: u32,
        channels: u16,
        dead: Arc<AtomicBool>,
        #[cfg(windows)] watch: Option<crate::windows::endpoint::Watch>,
    ) -> Result<Self, TryReserveError> {
        Ok(Self {
            ring: Mutex::new(Ring::new(rate, channels)?),
            next: AtomicU64::new(0),
            xruns: AtomicU64::new(0),
            jumps: AtomicU64::new(0),
            lost_at: AtomicU64::new(0),
            dead,
            #[cfg(windows)]
            _watch: watch,
        })
    }

    /// The audio thread's callback. Never allocates. It waits for the lock only
    /// while the console copies one packet out, as the speaker's callback does.
    pub(in crate::windows) fn write<T: SizedSample>(&self, pcm: &[T], stamp: InputStreamTimestamp)
    where
        f64: FromSample<T>,
    {
        let mut ring = self.ring();
        if self.dead() {
            return;
        }
        let seq = self.next.fetch_add(1, Ordering::Relaxed);
        if !ring.write(seq, pcm, stamp) {
            // The stamp jumped, so this packet goes after a hole.
            self.jumps.fetch_add(1, Ordering::Relaxed);
            self.lost_at.store(ring.arrived(), Ordering::Relaxed);
            let seq = self.next.fetch_add(1, Ordering::Relaxed);
            ring.write(seq, pcm, stamp);
        }
    }

    /// cpal reported an xrun: audio is missing here.
    pub(in crate::windows) fn gap(&self) {
        self.xruns.fetch_add(1, Ordering::Relaxed);
        let mut ring = self.ring();
        self.lost_at.store(ring.arrived(), Ordering::Relaxed);
        ring.run = 0;
        self.next.fetch_add(1, Ordering::Relaxed);
    }

    /// The last `STEADY` of audio came without a gap, and more still arrives at `now`.
    pub(in crate::windows) fn steady(&self, now: Instant) -> bool {
        let ring = self.ring();
        !self.dead()
            && ring.run * 1_000 >= STEADY.as_millis() as u64 * u64::from(ring.rate)
            && ring
                .heard
                .is_some_and(|heard| now.saturating_duration_since(heard) < STALLED)
    }

    pub(in crate::windows) fn losses(&self) -> Losses {
        Losses {
            xruns: self.xruns.load(Ordering::Relaxed),
            jumps: self.jumps.load(Ordering::Relaxed),
            after: self.lost_at.load(Ordering::Relaxed),
        }
    }

    /// The stream failed and delivers no more audio.
    pub(in crate::windows) fn fail(&self) {
        self.next.fetch_add(1, Ordering::Relaxed);
        self.dead.store(true, Ordering::Release);
    }

    pub(in crate::windows) fn dead(&self) -> bool {
        self.dead.load(Ordering::Acquire)
    }

    fn ring(&self) -> MutexGuard<'_, Ring> {
        // The audio thread never panics while holding the lock.
        self.ring.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[derive(Clone, Copy)]
struct Slot {
    seq: u64,
    /// The driver's times, with the capture time moved to `start`.
    stamp: InputStreamTimestamp,
    /// When the packet starts on the ring's clock, as in `Clock`.
    start: u128,
    at: usize,
    frames: usize,
    /// The packet came within `OPENING` of the stream's first one, counted in audio.
    opening: bool,
}

/// The last packet kept, on a clock that counts samples. It follows the stamps
/// slowly, so it drifts with the device and ignores uneven stamps. The converter
/// takes 250 ppm between packets, at most a quarter of a sample.
#[derive(Clone, Copy)]
struct Clock {
    seq: u64,
    frames: usize,
    /// Nanoseconds times the sample rate, so that frames add up exactly.
    start: u128,
}

impl Clock {
    /// The packet `seq` after this one, stamped `observed`. `None` if it does not
    /// follow without a gap.
    fn next(self, seq: u64, frames: usize, observed: u128, rate: u32) -> Option<Self> {
        let length = self.frames as u128 * NANOS_PER_SECOND;
        let due = self.start + length;
        let off = observed.abs_diff(due);
        if off > MAX_JITTER.as_nanos() * u128::from(rate) {
            return None;
        }
        let step = off.min(length / 4_000).min(NANOS_PER_SECOND / 4);
        let start = if observed < due {
            due - step
        } else {
            due + step
        };
        Some(Self { seq, frames, start })
    }
}

/// A time on the ring's clock, as in `Clock`.
fn instant(start: u128, rate: u128) -> StreamInstant {
    StreamInstant::from_nanos((start / rate) as u64)
}

/// Mono `f32` packets in a fixed circular buffer.
struct Ring {
    samples: Box<[f32]>,
    slots: VecDeque<Slot>,
    used: usize,
    head: usize,
    rate: u32,
    channels: usize,
    /// The first packet kept since the stream opened.
    first: Option<u64>,
    /// Frames kept since then.
    total: u64,
    /// Frames kept since the last gap.
    run: u64,
    /// When the last packet kept arrived.
    heard: Option<Instant>,
    clock: Option<Clock>,
    /// How late the driver's times were on the clock, for the last packets since it
    /// was set. A hold takes packets out of the ring, but not out of here.
    late: VecDeque<i128>,
}

impl Ring {
    fn new(rate: u32, channels: u16) -> Result<Self, TryReserveError> {
        let length = rate as usize * RING_SECONDS;
        let mut samples = Vec::new();
        samples.try_reserve_exact(length)?;
        samples.resize(length, 0.0);
        let mut slots = VecDeque::new();
        slots.try_reserve_exact(SLOTS)?;
        let mut late = VecDeque::new();
        late.try_reserve_exact(TIMES)?;
        Ok(Self {
            samples: samples.into_boxed_slice(),
            slots,
            used: 0,
            head: 0,
            rate,
            channels: usize::from(channels),
            first: None,
            total: 0,
            run: 0,
            heard: None,
            clock: None,
            late,
        })
    }

    /// Milliseconds of audio kept since the stream opened.
    fn arrived(&self) -> u64 {
        self.total * 1_000 / u64::from(self.rate)
    }

    /// Downmixes `pcm` into the ring as the converter does, dropping the oldest
    /// packets to make room. A malformed packet, or one longer than a second, is
    /// not kept. Stamps are evened out, see `Clock`. Returns false, and keeps
    /// nothing, if the stamp jumped although `seq` follows the last packet.
    fn write<T: SizedSample>(
        &mut self,
        seq: u64,
        pcm: &[T],
        mut stamp: InputStreamTimestamp,
    ) -> bool
    where
        f64: FromSample<T>,
    {
        let frames = pcm.len() / self.channels.max(1);
        if self.channels == 0
            || frames == 0
            || !pcm.len().is_multiple_of(self.channels)
            || frames > self.rate as usize
            || pcm
                .chunks_exact(self.channels)
                .any(|frame| mono(frame).is_err())
        {
            self.run = 0;
            return true;
        }
        let observed = stamp.capture.as_nanos() * u128::from(self.rate);
        let clock = match self.clock {
            Some(last) if last.seq + 1 == seq => {
                match last.next(seq, frames, observed, self.rate) {
                    Some(clock) => clock,
                    None => return false,
                }
            }
            // The first packet, or one after a hole, sets the clock.
            _ => {
                self.late.clear();
                self.run = 0;
                Clock {
                    seq,
                    frames,
                    start: observed,
                }
            }
        };
        if self.late.len() == TIMES {
            self.late.pop_front();
        }
        self.late.push_back(observed as i128 - clock.start as i128);
        self.clock = Some(clock);
        stamp.capture = instant(clock.start, u128::from(self.rate));
        stamp.callback = stamp.callback.max(stamp.capture);
        self.first.get_or_insert(seq);
        while self.used + frames > self.samples.len() || self.slots.len() == SLOTS {
            let oldest = self.slots.pop_front().expect("a full ring holds packets");
            self.used -= oldest.frames;
        }
        let length = self.samples.len();
        for (offset, frame) in pcm.chunks_exact(self.channels).enumerate() {
            self.samples[(self.head + offset) % length] = mono(frame).unwrap_or_default();
        }
        self.slots.push_back(Slot {
            seq,
            stamp,
            start: clock.start,
            at: self.head,
            frames,
            opening: u128::from(self.arrived()) <= OPENING.as_millis(),
        });
        self.total += frames as u64;
        self.run += frames as u64;
        self.heard = Some(Instant::now());
        self.head = (self.head + frames) % length;
        self.used += frames;
        true
    }

    /// Moves the clock to the middle of what the driver said about the last
    /// packets since a hole, so that one bad time, such as the first, does not stay
    /// for long. Only before a hold takes a packet: the converter refuses a step.
    /// A press that opened the stream may have only the first packet to go by.
    fn align(&mut self) {
        let Some(mut clock) = self.clock else {
            return;
        };
        let mut late = [0; TIMES];
        let count = self.late.len();
        for (to, from) in late.iter_mut().zip(&self.late) {
            *to = *from;
        }
        let (_, &mut middle, _) = late[..count].select_nth_unstable(count / 2);
        for late in &mut self.late {
            *late -= middle;
        }
        let mut seq = clock.seq;
        clock.start = clock.start.saturating_add_signed(middle);
        self.clock = Some(clock);
        let rate = u128::from(self.rate);
        for slot in self.slots.iter_mut().rev() {
            if slot.seq != seq {
                break;
            }
            seq = seq.wrapping_sub(1);
            slot.start = slot.start.saturating_add_signed(middle);
            slot.stamp.capture = instant(slot.start, rate);
            slot.stamp.callback = slot.stamp.callback.max(slot.stamp.capture);
        }
    }

    /// The packet at `index`, oldest first, and the end of its last frame.
    fn get(&self, index: usize) -> Option<(Slot, StreamInstant)> {
        let slot = *self.slots.get(index)?;
        let nanos = (slot.frames as u64 * 1_000_000_000).div_ceil(u64::from(self.rate));
        Some((
            slot,
            slot.stamp
                .capture
                .checked_add(Duration::from_nanos(nanos))?,
        ))
    }

    /// Copies the samples of the packet at `index` into `into`.
    fn copy(&self, index: usize, into: &mut Vec<f32>) -> Option<Slot> {
        let slot = *self.slots.get(index)?;
        into.clear();
        let length = self.samples.len();
        let first = (length - slot.at).min(slot.frames);
        into.extend_from_slice(&self.samples[slot.at..slot.at + first]);
        into.extend_from_slice(&self.samples[..slot.frames - first]);
        Some(slot)
    }

    fn pop(&mut self) {
        if let Some(slot) = self.slots.pop_front() {
            self.used -= slot.frames;
        }
    }
}

/// How far audio may go into the hold.
#[derive(Clone, Copy)]
pub(in crate::windows) enum Upto {
    /// Key times up to this point have been applied. See `Anchor::gate`.
    Gate(StreamInstant),
    /// The release has been applied, so no later key time can end the hold.
    Any,
}

/// Moves packets from the ring into the hold on the console's thread.
pub(in crate::windows) struct Feeder {
    scratch: Vec<f32>,
    press: Option<Press>,
    /// The last packet taken for this press.
    last: Option<u64>,
}

impl Feeder {
    pub(in crate::windows) fn new(rate: u32) -> Result<Self, TryReserveError> {
        let mut scratch = Vec::new();
        scratch.try_reserve_exact(rate as usize)?;
        Ok(Self {
            scratch,
            press: None,
            last: None,
        })
    }

    /// Pushes the ready packets of `capture` into the open hold of `press`,
    /// oldest first. Packets that end by the hold's start are dropped. A packet
    /// that ends past `upto` waits. Audio missing inside the hold discards it
    /// as lost input, unless the stream is still `OPENING`.
    /// Then the hold goes on with the audio after the gap. A packet that reaches
    /// past the hold's end stays for the next press, which may begin inside it.
    /// Returns true when it stopped for want of a packet.
    pub(in crate::windows) fn feed(
        &mut self,
        capture: &Capture,
        hold: &mut Hold,
        press: Press,
        upto: Upto,
        now: Instant,
    ) -> bool {
        if self.press != Some(press) {
            self.press = Some(press);
            self.last = None;
        }
        if self.last.is_none() {
            capture.ring().align();
        }
        // The hold can end inside the loop, by its release or a discard.
        while let Some((start, end)) = hold.span(press) {
            // Audio past the hold's end can only spoil it. The converter may
            // place the packet before the end a little early, short of the end.
            // Then the next packet carries the hold to it.
            if hold.reached(press) {
                return false;
            }
            let mut ring = capture.ring();
            // Packets this press took stay in front while they reach past its end.
            let index = self.last.map_or(0, |last| {
                ring.slots
                    .iter()
                    .take_while(|slot| slot.seq <= last)
                    .count()
            });
            let Some((slot, finish)) = ring.get(index) else {
                return true;
            };
            if finish <= start {
                if index == 0 {
                    ring.pop();
                }
                self.last = Some(slot.seq);
                continue;
            }
            // Audio before this packet reaches the hold only if it starts after
            // the hold does. Then the packet before it must be the last one taken.
            let follows = self.last.and_then(|last| last.checked_add(1)) == Some(slot.seq);
            // Nothing was captured before the stream's first packet, so a press
            // that opened the stream misses nothing there.
            let opens = ring.first == Some(slot.seq);
            if let Upto::Gate(gate) = upto
                && finish > gate
            {
                return false;
            }
            ring.copy(index, &mut self.scratch);
            if index == 0 && finish <= end {
                ring.pop();
            }
            drop(ring);
            self.last = Some(slot.seq);
            if !follows && !opens {
                // A gap that reaches the hold's end leaves nothing to go on with.
                if slot.opening && slot.stamp.capture < end {
                    hold.restart(press);
                    let Losses {
                        xruns,
                        jumps,
                        after,
                    } = capture.losses();
                    crate::trace(
                        "hold.restarted",
                        format_args!("xruns={xruns} jumps={jumps} after={after}ms"),
                    );
                } else if slot.stamp.capture > start {
                    hold.input_lost(press);
                    return false;
                }
            }
            hold.push(
                press,
                &self.scratch,
                &InputCallbackInfo::new(slot.stamp),
                now,
            );
        }
        false
    }
}

#[cfg(test)]
mod tests;
