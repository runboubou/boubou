//! Right Ctrl from raw keyboard input, for the desktop app (#181 §3.6). Raw
//! input is on only while the caller allows it, such as while the linked game
//! is in front. Right Ctrl is matched by its scan code and E0 prefix; every
//! other key is dropped unread, and nothing is logged.

use super::{Sample, Up};
use std::time::Instant;

/// Ctrl's scan code. Right Ctrl has the E0 prefix; Left Ctrl, and the Left
/// Ctrl that AltGr sends, do not.
const CONTROL: u16 = 0x1D;
/// The code a keyboard sends once keystrokes were lost
/// (`KEYBOARD_OVERRUN_MAKE_CODE`).
const OVERRUN: u16 = 0xFF;
/// `RI_KEY_BREAK`: the key went up.
const BREAK: u16 = 1;
/// `RI_KEY_E0`: the scan code had the E0 prefix.
const E0: u16 = 2;
/// `RI_KEY_E1`: the scan code had the E1 prefix, as Pause has.
const E1: u16 = 4;
/// Reads in a row that find the key up, with no report left, before its release
/// counts as missed. The key state can run a little ahead of the reports.
const MISSED_RELEASE: u8 = 3;
/// Refused starts in a row that make the key count as unreadable. They take
/// about a second at `BLOCKED_POLL`.
const REFUSED_STARTS: u8 = 20;
const MESSAGES_PER_READ: usize = 64;

struct Scan {
    before: Instant,
    down: bool,
    starts: u8,
    loss: bool,
    up_after_loss: bool,
}

/// What one keyboard report says about Right Ctrl.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::windows) enum Report {
    Down,
    Up,
    /// Keystrokes may be missing, as after an overrun or a keyboard change.
    Unknown,
}

/// Reads a report's scan code and flags. `None` for every key but Right Ctrl.
pub(in crate::windows) fn decode(code: u16, flags: u16) -> Option<Report> {
    if code == OVERRUN {
        Some(Report::Unknown)
    } else if code == CONTROL && flags & (E0 | E1) == E0 {
        Some(if flags & BREAK == 0 {
            Report::Down
        } else {
            Report::Up
        })
    } else {
        None
    }
}

/// One consumed native message and any device change observed while polling.
pub(in crate::windows) struct Message {
    pub changed: bool,
    pub report: Option<Report>,
}

impl From<Report> for Message {
    fn from(report: Report) -> Self {
        Self {
            changed: false,
            report: Some(report),
        }
    }
}

/// This process's raw keyboard input.
pub(in crate::windows) trait Keyboard {
    /// Starts taking raw keyboard input, also while another app is in front.
    /// False if Windows refuses.
    fn start(&mut self) -> bool;
    /// Stops taking raw keyboard input. False if Windows refuses, and it
    /// stays on.
    fn stop(&mut self) -> bool;
    /// Right Ctrl is down, as Windows last saw it.
    fn held(&self) -> bool;
    /// The next native message, or None only when the queue is empty.
    fn take(&mut self) -> Option<Message>;
}

/// Follows Right Ctrl through raw keyboard reports, for `key::watch`.
pub(in crate::windows) struct Reader<K> {
    keyboard: K,
    /// Raw input is on.
    on: bool,
    /// `down` has followed every report since a start. A pause ends this, even
    /// if raw input could not be turned off.
    following: bool,
    /// Starts refused since the last read that was not allowed.
    refused: u8,
    down: bool,
    /// An ambiguous batch needs an actual raw release before it can rearm.
    blocked: bool,
    /// Preserve a release latch while discarding input across focus changes.
    discard_guard: bool,
    scan: Option<Scan>,
    /// The key state has agreed that the key is down since `down` last became
    /// true. Until it does, it cannot say that a release was missed.
    seen_down: bool,
    /// Reads in a row that found a key believed down to be up.
    up_reads: u8,
}

impl<K: Keyboard> Reader<K> {
    pub(in crate::windows) fn new(keyboard: K) -> Self {
        Self {
            keyboard,
            on: false,
            following: false,
            refused: 0,
            down: false,
            blocked: false,
            discard_guard: false,
            scan: None,
            seen_down: false,
            up_reads: 0,
        }
    }

    /// One read of the key. `allowed` is asked before the read and after it,
    /// and raw input is on only while it holds. The read that starts raw input
    /// counts from the next read, so a key already down needs a fresh press.
    /// `None` once Windows has refused `REFUSED_STARTS` times in a row.
    pub(in crate::windows) fn read(
        &mut self,
        allowed: &mut impl FnMut() -> bool,
    ) -> Option<Sample> {
        let before = Instant::now();
        let mut known = false;
        let mut skipped = 0;
        let mut pending = None;
        let mut up = Up::Unknown;
        let mut meant = allowed();
        if !meant {
            self.invalidate_scan();
            self.following = false;
            self.refused = 0;
            // A refused stop is tried again at the next read.
            if self.on {
                self.on = !self.keyboard.stop();
            }
            // Reports left from before say nothing about later reads.
            self.drain();
        } else if !self.following {
            if !self.drain() {
                pending = Some(false);
            } else if self.keyboard.start() {
                self.on = true;
                self.following = true;
                self.follow_key_state();
                self.discard_guard = false;
            } else {
                self.refused += 1;
                if self.refused >= REFUSED_STARTS {
                    return None;
                }
            }
        } else {
            (known, skipped, pending, up) = self.apply(before);
        }
        meant = meant && allowed();
        if !meant {
            self.invalidate_scan();
            if self.down && !self.seen_down {
                self.blocked = true;
            }
        }
        Some(Sample {
            eligible: known && meant,
            away: !meant,
            down: self.down,
            checking_release: known && meant && self.up_reads != 0,
            skipped,
            pending,
            up: if meant { up } else { Up::Unknown },
            before,
            after: Instant::now(),
        })
    }

    /// A new down is provisional until all currently available reports have
    /// been inspected. Established holds still return at their first release.
    fn apply(&mut self, before: Instant) -> (bool, u8, Option<bool>, Up) {
        let established = self.down && !self.blocked;
        let mut scan = self.scan.take().unwrap_or(Scan {
            before,
            down: self.down,
            starts: 0,
            loss: false,
            up_after_loss: false,
        });
        for _ in 0..MESSAGES_PER_READ {
            let Some(message) = self.keyboard.take() else {
                let clean =
                    !scan.loss && !self.blocked && !established && !scan.down && scan.starts == 0;
                let before = scan.before;
                let loss = scan.loss;
                let (known, skipped, pending) = self.finish(scan, established);
                return (
                    known,
                    skipped,
                    pending,
                    if clean {
                        Up::Clean(before)
                    } else if loss {
                        Up::Loss
                    } else {
                        Up::Unknown
                    },
                );
            };
            if message.changed {
                scan.loss = true;
                scan.up_after_loss = false;
            }
            match message.report {
                Some(Report::Unknown) => {
                    scan.loss = true;
                    scan.up_after_loss = false;
                }
                Some(Report::Up) if self.down && !scan.loss => {
                    let up = if self.blocked {
                        Up::Unknown
                    } else {
                        Up::Release
                    };
                    self.down = false;
                    self.blocked = false;
                    self.seen_down = false;
                    self.up_reads = 0;
                    return (true, 0, None, up);
                }
                Some(Report::Up) => {
                    scan.down = false;
                    scan.up_after_loss = scan.loss;
                }
                Some(Report::Down) if !scan.down => {
                    scan.down = true;
                    scan.starts = (scan.starts + 1).min(2);
                }
                Some(Report::Down) | None => {}
            }
        }
        let loss = scan.loss;
        self.scan = Some(scan);
        (false, 0, Some(loss), Up::Unknown)
    }

    fn finish(&mut self, scan: Scan, established: bool) -> (bool, u8, Option<bool>) {
        if scan.loss {
            if scan.down {
                self.down = true;
                self.blocked = true;
            } else if scan.up_after_loss {
                self.down = false;
                self.blocked = false;
            } else {
                self.follow_key_state();
                self.blocked = self.down;
            }
            self.seen_down = false;
            self.up_reads = 0;
            return (!established && !self.down, scan.starts, None);
        }
        if self.blocked {
            return (false, scan.starts, None);
        }
        if established {
            return (self.check_release(), 0, None);
        }
        self.down = scan.down;
        self.seen_down = scan.down && self.keyboard.held();
        self.up_reads = 0;
        if scan.starts > 1 || (scan.starts > 0 && !scan.down) {
            self.blocked = scan.down;
            (true, scan.starts, None)
        } else {
            (true, 0, None)
        }
    }

    /// Takes the level from the key state.
    fn follow_key_state(&mut self) {
        self.down = self.blocked || self.keyboard.held();
        self.seen_down = self.down;
        self.up_reads = 0;
    }

    /// False once a release went unreported. Earlier mismatches keep the hold
    /// alive but do not confirm it. A state that never showed down says nothing.
    fn check_release(&mut self) -> bool {
        let held = self.down && self.keyboard.held();
        self.seen_down |= held;
        if held || !self.down || !self.seen_down {
            self.up_reads = 0;
            return true;
        }
        self.up_reads += 1;
        if self.up_reads < MISSED_RELEASE {
            return true;
        }
        self.down = false;
        self.up_reads = 0;
        false
    }

    fn invalidate_scan(&mut self) {
        if let Some(scan) = self.scan.take() {
            if scan.down {
                let trusted_hold =
                    self.down && self.seen_down && !self.blocked && !scan.loss && scan.starts == 0;
                self.down = true;
                self.blocked = !trusted_hold;
            } else if scan.up_after_loss || !scan.loss {
                self.down = false;
                self.blocked = false;
            }
        }
    }

    fn drain(&mut self) -> bool {
        self.discard_guard |= self.blocked;
        for _ in 0..MESSAGES_PER_READ {
            let Some(message) = self.keyboard.take() else {
                return true;
            };
            if self.discard_guard {
                if message.changed || message.report == Some(Report::Unknown) {
                    self.blocked = true;
                    self.down = true;
                }
                match message.report {
                    Some(Report::Up) => {
                        self.blocked = false;
                        self.down = false;
                    }
                    Some(Report::Down) => {
                        self.blocked = true;
                        self.down = true;
                    }
                    Some(Report::Unknown) | None => {}
                }
            }
        }
        false
    }
}

#[cfg(windows)]
pub(in crate::windows) mod win;

#[cfg(test)]
mod tests;
