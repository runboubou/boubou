//! The talk key (#181 §3.6): level samples of the key become press, release and
//! lost edges with conservative times, handed to the console in order. `raw`
//! follows raw input of the key that the linked app names for the desktop app.

use super::held::{Edge, trace_unsent};
use super::packets::Losses;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::time::{Duration, Instant};

/// How often the key is read while a press can count.
pub(in crate::windows) const POLL: Duration = Duration::from_millis(4);
/// How often the key is read while no press can count, such as while another
/// window has focus.
pub(in crate::windows) const BLOCKED_POLL: Duration = Duration::from_millis(50);
/// A longer span between the ends of two reads while the key is down, such as a
/// suspend or a starved thread, may hide a release, so the hold is lost.
pub(in crate::windows) const MAX_GAP: Duration = Duration::from_millis(100);
/// A span this long between two reads is a suspend, which interrupts play.
const SUSPEND: Duration = Duration::from_secs(2);

/// Evidence that a read observed the key up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::windows) enum Up {
    /// An exhausted, loss-free scan that began at this time.
    Clean(Instant),
    /// An established release returned before the remaining reports were read.
    Release,
    /// No clean up observation is available.
    Unknown,
    /// Input was lost during this scan.
    Loss,
}

/// One read of the key.
#[derive(Clone, Copy)]
pub(in crate::windows) struct Sample {
    /// The console or, for the desktop app, the linked game has focus, so the key
    /// is meant for BouBou.
    pub eligible: bool,
    /// The key is not meant for BouBou, as when another window has focus. A read that
    /// is only unclear is neither this nor eligible.
    pub away: bool,
    pub down: bool,
    /// An established hold disagrees with the asynchronous key state.
    pub checking_release: bool,
    /// Distinct suppressed starts, saturated at two.
    pub skipped: u8,
    /// An incomplete raw scan and whether it has seen input loss.
    pub pending: Option<bool>,
    pub up: Up,
    /// Just before the read.
    pub before: Instant,
    /// Just after the read.
    pub after: Instant,
}

/// What the key thread tells the console.
#[cfg_attr(test, derive(Clone, Copy, Debug))]
pub(in crate::windows) enum Key {
    Edge(Edge),
    /// Lower bound for the immediately following press.
    StartBounds(Option<Instant>),
    /// The key stayed down at least until this time.
    Through(Instant),
    /// Release is being checked; this is the last trusted bound.
    CheckingRelease(Instant),
    /// Input continuity is unknown through this time.
    Barrier(Instant),
    /// History only: one or at least two suppressed starts at this upper bound.
    Skipped {
        at: Instant,
        multiple: bool,
    },
    /// Play was interrupted, as when another window gets focus. Sent once, with the
    /// key up too, after the `Lost` of a key that was down.
    Away,
}

/// Turns samples into edges. A press counts only once the key has been seen up
/// while eligible, so a key already held at start, or held across a loss of
/// focus, needs a fresh press.
pub(in crate::windows) enum Gate {
    Initial,
    Blocked {
        /// The key counted before, and no `Away` has been sent since.
        owes: bool,
    },
    Armed {
        earliest: Option<Instant>,
    },
    Down {
        press: Instant,
        last_before: Instant,
        checking: bool,
    },
}

impl Gate {
    pub(in crate::windows) fn new() -> Self {
        Self::Initial
    }

    /// How long to wait before the next read.
    pub(in crate::windows) fn period(&self) -> Duration {
        match self {
            Self::Initial | Self::Blocked { .. } => BLOCKED_POLL,
            Self::Armed { .. } | Self::Down { .. } => POLL,
        }
    }

    /// Applies one sample. `previous` is the `after` of the sample before.
    /// Returns false once `send` reports the console gone.
    ///
    /// The key was read somewhere between `before` and `after`. So a press is
    /// stamped at `after` of its first down sample, and a release at `before` of
    /// its last one, but never before the press. The span between them never
    /// covers time the key was up. A tap seen by one read alone is empty.
    pub(in crate::windows) fn step(
        &mut self,
        sample: Sample,
        previous: Option<Instant>,
        send: &mut impl FnMut(Key) -> bool,
    ) -> bool {
        let span = previous.map_or(Duration::ZERO, |previous| {
            sample.after.saturating_duration_since(previous)
        });
        if (sample.away || span > SUSPEND)
            && !matches!(self, Self::Initial | Self::Blocked { owes: false })
        {
            let down = matches!(self, Self::Down { .. });
            *self = Self::Blocked { owes: false };
            return send(Key::Barrier(sample.after))
                && (!down || send(Key::Edge(Edge::Lost)))
                && send(Key::Away);
        }
        let interrupted = sample.pending == Some(true)
            || sample.up == Up::Loss
            || (span > MAX_GAP && matches!(self, Self::Armed { .. } | Self::Down { .. }))
            || (!sample.eligible
                && sample.pending.is_none()
                && matches!(self, Self::Armed { .. } | Self::Down { .. }))
            || (sample.down
                && matches!(self, Self::Down { checking: true, .. })
                && !sample.checking_release);
        if interrupted && !send(Key::Barrier(sample.after)) {
            return false;
        }
        if let Some(loss) = sample.pending {
            if matches!(self, Self::Down { .. }) && (loss || span > MAX_GAP) {
                *self = Self::Blocked { owes: true };
                return send(Key::Edge(Edge::Lost));
            }
            if (loss || span > MAX_GAP)
                && let Self::Armed { earliest } = self
            {
                *earliest = None;
            }
            return true;
        }
        if sample.skipped != 0 && matches!(self, Self::Down { .. }) {
            *self = Self::Blocked { owes: true };
            if !send(Key::Edge(Edge::Lost)) {
                return false;
            }
        }
        if sample.skipped != 0 && matches!(self, Self::Blocked { owes: true }) {
            if sample.eligible && !sample.down {
                *self = Self::Armed { earliest: None };
            }
            return send(Key::Skipped {
                at: sample.after,
                multiple: sample.skipped > 1,
            });
        }
        match *self {
            Self::Down {
                press,
                last_before,
                checking,
            } => {
                if !sample.eligible || span > MAX_GAP {
                    *self = Self::Blocked { owes: true };
                    send(Key::Edge(Edge::Lost))
                } else if sample.checking_release {
                    *self = Self::Down {
                        press,
                        last_before,
                        checking: true,
                    };
                    send(Key::CheckingRelease(last_before.max(press)))
                } else if sample.down && checking {
                    // Renewed asynchronous agreement cannot prove that the
                    // original physical hold survived the disagreement.
                    *self = Self::Blocked { owes: true };
                    send(Key::Edge(Edge::Lost))
                } else if sample.down {
                    *self = Self::Down {
                        press,
                        last_before: sample.before,
                        checking: false,
                    };
                    send(Key::Through(sample.before))
                } else {
                    let end = last_before.max(press);
                    *self = Self::Armed {
                        earliest: match sample.up {
                            Up::Clean(before) => Some(before),
                            Up::Release => Some(end),
                            Up::Unknown | Up::Loss => None,
                        },
                    };
                    send(Key::Edge(Edge::Release(end)))
                }
            }
            Self::Armed { .. } if sample.skipped != 0 => {
                if !sample.eligible || sample.down {
                    *self = Self::Blocked { owes: true };
                } else {
                    *self = Self::Armed { earliest: None };
                }
                send(Key::Skipped {
                    at: sample.after,
                    multiple: sample.skipped > 1,
                })
            }
            Self::Armed { .. } if !sample.eligible => {
                *self = Self::Blocked { owes: true };
                true
            }
            Self::Initial | Self::Blocked { .. } => {
                if sample.eligible && !sample.down {
                    let resumed = matches!(self, Self::Blocked { .. });
                    *self = Self::Armed {
                        earliest: match sample.up {
                            Up::Clean(before) => Some(before),
                            Up::Release | Up::Unknown | Up::Loss => None,
                        },
                    };
                    if resumed {
                        return send(Key::Barrier(sample.after));
                    }
                }
                true
            }
            Self::Armed { earliest } => {
                if sample.down {
                    *self = Self::Down {
                        press: sample.after,
                        last_before: sample.before,
                        checking: false,
                    };
                    send(Key::StartBounds(if span > MAX_GAP {
                        None
                    } else {
                        earliest
                    })) && send(Key::Edge(Edge::Press(sample.after)))
                } else {
                    *self = Self::Armed {
                        earliest: match sample.up {
                            Up::Clean(before) => Some(before),
                            Up::Release if span <= MAX_GAP => earliest,
                            Up::Release | Up::Unknown | Up::Loss => None,
                        },
                    };
                    true
                }
            }
        }
    }
}

/// The key thread's end of the link to the console.
pub(in crate::windows) struct Link {
    keys: Sender<Key>,
    gone: Arc<AtomicBool>,
    // A released clip can wait for room even after the microphone closes.
    // Keep real loss observable independently of the consumer's edge queue.
    pub(super) lost: Arc<AtomicBool>,
}

impl Link {
    /// Hands one message to the console. False once the console is gone.
    pub(in crate::windows) fn send(&self, key: Key) -> bool {
        if matches!(key, Key::Away) {
            self.lost.store(true, Ordering::Release);
        }
        self.keys.send(key).is_ok()
    }
}

/// Connects a key thread to the console.
pub(in crate::windows) fn link() -> (Link, Keys) {
    let (tx, rx) = mpsc::channel();
    let gone = Arc::new(AtomicBool::new(false));
    let keys = Keys {
        keys: rx,
        read: None,
        gone: Arc::clone(&gone),
        pending: None,
        parked: None,
        through: Through::Open,
        checking_release: false,
        disconnected: false,
        stays: false,
        away: false,
        last: None,
        previous: None,
        next_earliest: None,
        earliest: None,
    };
    (
        Link {
            keys: tx,
            gone,
            lost: Arc::default(),
        },
        keys,
    )
}

/// The key thread's loop: reads, steps the gate and sleeps for its period, until
/// the console is gone or the key can no longer be read.
pub(in crate::windows) fn watch(
    mut read: impl FnMut() -> Option<Sample>,
    mut sleep: impl FnMut(Duration),
    link: &Link,
) {
    let mut gate = Gate::new();
    let mut previous = None;
    while !link.gone.load(Ordering::Relaxed) {
        let Some(sample) = read() else { return };
        // Raw registration announces existing devices. Count loss only
        // after this key has been eligible, including a scan still in progress.
        if !matches!(gate, Gate::Initial | Gate::Blocked { owes: false })
            && (sample.up == Up::Loss || sample.pending == Some(true))
        {
            link.lost.store(true, Ordering::Release);
        }
        if !gate.step(sample, previous, &mut |key| link.send(key)) {
            return;
        }
        if sample.pending.is_some() && !sample.away {
            std::thread::yield_now();
            continue;
        }
        previous = Some(sample.after);
        sleep(gate.period());
    }
}

/// How far key times are known while a hold may be open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::windows) enum Through {
    /// No release can be stamped before this time.
    Until(Instant),
    /// The key is up, so no later edge can end a hold earlier.
    Open,
}

/// A held candidate and the progress observed without applying audio watermarks.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::windows) struct Down {
    pub at: Instant,
    pub through: Option<Instant>,
    pub resumed: bool,
}

/// The console's side of the key thread.
pub(in crate::windows) struct Keys {
    keys: Receiver<Key>,
    /// A mark or boundary `pressed` has left for `edge`.
    read: Option<Key>,
    /// Tells the key thread to stop once the console is done with it.
    gone: Arc<AtomicBool>,
    /// An edge read from the thread but stamped after the last `now`.
    pending: Option<Edge>,
    /// A press already counted by `edge` and parked by `pressed`.
    parked: Option<Instant>,
    through: Through,
    checking_release: bool,
    disconnected: bool,
    /// Whether `edge` stops when the key stops counting.
    stays: bool,
    /// It has stopped at one.
    away: bool,
    /// The last press that `edge` has returned, and the one before it, including presses
    /// that were dropped.
    last: Option<Instant>,
    previous: Option<Instant>,
    /// Bound attached to the next press, including a future press.
    next_earliest: Option<Instant>,
    /// Bound of the most recently delivered press.
    earliest: Option<Instant>,
}

impl Keys {
    /// The next edge that happened by `now`, oldest first. Never blocks.
    /// Watermarks behind an undelivered edge stay unread, so `through` never
    /// passes an edge the console has not applied.
    pub(in crate::windows) fn edge(&mut self, now: Instant) -> Option<Edge> {
        if self.away {
            return None;
        }
        if let Some(at) = self.parked {
            if at > now {
                return None;
            }
            self.parked = None;
            return Some(Edge::Press(at));
        }
        loop {
            if let Some(edge) = self.pending.take() {
                let at = match edge {
                    Edge::Press(at) | Edge::Release(at) => Some(at),
                    Edge::Lost => None,
                };
                if at.is_some_and(|at| at > now) {
                    self.pending = Some(edge);
                    return None;
                }
                self.checking_release = false;
                self.through = match edge {
                    // A release is never stamped before its press.
                    Edge::Press(at) => {
                        self.previous = self.last.replace(at);
                        self.earliest = self.next_earliest.take();
                        Through::Until(at)
                    }
                    Edge::Release(_) | Edge::Lost => Through::Open,
                };
                return Some(edge);
            }
            match self.read.take().map_or_else(|| self.keys.try_recv(), Ok) {
                Ok(Key::Edge(edge)) => self.pending = Some(edge),
                Ok(Key::StartBounds(earliest)) => self.next_earliest = earliest,
                Ok(Key::Through(at)) => self.mark(at, false),
                Ok(Key::CheckingRelease(at)) => self.mark(at, true),
                Ok(Key::Barrier(at)) => {
                    if at > now {
                        self.read = Some(Key::Barrier(at));
                        return None;
                    }
                    self.last = Some(self.last.map_or(at, |last| last.max(at)));
                    if self.stays {
                        self.through = Through::Open;
                        self.checking_release = false;
                        return Some(Edge::Lost);
                    }
                }
                Ok(Key::Skipped { at, multiple }) => {
                    if at > now {
                        self.read = Some(Key::Skipped { at, multiple });
                        return None;
                    }
                    self.previous = self.last.replace(at);
                    if multiple {
                        self.previous = Some(at);
                    }
                    if self.stays {
                        self.away = true;
                        return None;
                    }
                }
                Ok(Key::Away) => {
                    if self.stays {
                        self.away = true;
                        return None;
                    }
                }
                Err(TryRecvError::Empty) => return None,
                // A key thread gone while the key is down loses the hold. The
                // loss opens the watermark, so it is reported once.
                Err(TryRecvError::Disconnected) => {
                    self.disconnected = true;
                    if self.through == Through::Open {
                        return None;
                    }
                    self.pending = Some(Edge::Lost);
                }
            }
        }
    }

    /// The press by `now` that is still held, if any. It stays for `edge`. Earlier
    /// edges, which nobody held, are dropped. So is a press that has already ended.
    pub(in crate::windows) fn pressed(&mut self, now: Instant) -> Option<Down> {
        let mut resumed = self.parked.is_some();
        while let Some(edge) = self.edge(now) {
            if let Edge::Press(at) = edge {
                let mut through = at;
                let mut checking = self.checking_release;
                loop {
                    match self.read.take().map_or_else(|| self.keys.try_recv(), Ok) {
                        Ok(Key::Through(mark)) => {
                            through = through.max(mark);
                            checking = false;
                        }
                        Ok(Key::CheckingRelease(mark)) => {
                            through = through.max(mark);
                            checking = true;
                        }
                        Ok(boundary) => {
                            self.read = Some(boundary);
                            break;
                        }
                        Err(TryRecvError::Empty) => {
                            self.checking_release = checking;
                            self.read = Some(if checking {
                                Key::CheckingRelease(through)
                            } else {
                                Key::Through(through)
                            });
                            self.parked = Some(at);
                            return Some(Down {
                                at,
                                through: (!checking).then_some(through.min(now)),
                                resumed,
                            });
                        }
                        Err(TryRecvError::Disconnected) => break,
                    }
                }
                trace_unsent("Ended", Losses::default());
            }
            resumed = false;
        }
        None
    }

    fn mark(&mut self, at: Instant, checking: bool) {
        if let Through::Until(known) = self.through {
            self.through = Through::Until(known.max(at));
            self.checking_release = checking;
        }
    }

    /// Consume current-press marks without crossing the next edge.
    pub(in crate::windows) fn ready(&mut self) -> bool {
        if self.pending.is_some() {
            return false;
        }
        loop {
            match self.read.take().map_or_else(|| self.keys.try_recv(), Ok) {
                Ok(Key::Through(at)) => self.mark(at, false),
                Ok(Key::CheckingRelease(at)) => self.mark(at, true),
                Ok(boundary) => {
                    self.read = Some(boundary);
                    return false;
                }
                Err(TryRecvError::Disconnected) => {
                    self.disconnected = true;
                    return false;
                }
                Err(TryRecvError::Empty) => break,
            }
        }
        !self.checking_release
    }

    pub(in crate::windows) fn disconnected(&self) -> bool {
        self.disconnected
    }

    /// Park the last delivered press without changing its identity or history.
    pub(in crate::windows) fn park(&mut self, at: Instant) {
        self.parked = Some(at);
    }

    /// Drops the press that `pressed` has returned.
    pub(in crate::windows) fn drop_press(&mut self) {
        self.parked = None;
    }

    /// The conservative lower bound of the last delivered press.
    pub(in crate::windows) fn earliest(&self) -> Option<Instant> {
        self.earliest
    }

    /// The press before the last one that `edge` or `pressed` has returned.
    pub(in crate::windows) fn previous(&self) -> Option<Instant> {
        self.previous
    }

    /// From now on, `edge` returns nothing once the key has stopped counting, so a
    /// later press waits until `go_on`.
    pub(in crate::windows) fn stop_when_away(&mut self) {
        self.stays = true;
    }

    /// The key has stopped counting since `stop_when_away`.
    pub(in crate::windows) fn away(&self) -> bool {
        self.away
    }

    pub(in crate::windows) fn go_on(&mut self) {
        self.stays = false;
        self.away = false;
    }

    /// How far key times are known, as of the edges returned so far.
    pub(in crate::windows) fn through(&self) -> Through {
        self.through
    }
}

impl Drop for Keys {
    fn drop(&mut self) {
        self.gone.store(true, Ordering::Relaxed);
    }
}

pub(in crate::windows) mod front;
pub(in crate::windows) mod raw;

#[cfg(test)]
mod tests;
