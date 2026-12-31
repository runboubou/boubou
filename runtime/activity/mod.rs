//! Facts about this host. Only admission, never a snapshot, can authorize maintenance.
use std::{
    cell::RefCell,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Listener {
    #[default]
    Starting,
    Listening,
    Occupied,
    Failed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Source {
    Http,
    Realtime,
    Game,
    Preparation,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Phase {
    Waiting,
    Consent(u64),
    Paused,
    Loading,
    Verifying,
    Downloading(u64, u64),
    Idle,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Command {
    Approve,
    Pause,
    Resume,
    Cancel,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Control {
    pub token: u64,
    pub action: Command,
}

fn next_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub id: u64,
    pub source: Source,
    pub name: Option<String>,
    pub connected: bool,
    pub active: bool,
    pub phase: Phase,
    pub control: Option<Control>,
}

pub struct Snapshot {
    pub listener: Listener,
    pub entries: Vec<Entry>,
}

#[derive(Clone, Default)]
pub struct Activity(Arc<Mutex<Host>>);

#[derive(Default)]
struct Host {
    listener: Listener,
    closing: bool,
    detached: bool,
    operations: Vec<Weak<Mutex<Work>>>,
}

struct Work {
    entry: Entry,
    /// The token on the button. Detaching replaces it and leaves the writer's ticket alone.
    shown: u64,
    detached: bool,
    processing: usize,
    retired: bool,
    cancelled: bool,
    controls_until: Option<Instant>,
}

impl Work {
    /// A stopped publisher cannot authorize new work. Keep the shown token so
    /// that a pending cancellation still reaches this operation.
    fn expire_controls(&mut self, now: Instant) {
        if self.controls_until.is_some_and(|end| now >= end)
            && let Some(control) = &mut self.entry.control
            && matches!(control.action, Command::Approve | Command::Resume)
        {
            control.action = Command::Cancel;
        }
    }

    fn offer(&mut self, phase: Phase, action: Command) {
        self.entry.phase = phase;
        self.shown = next_id();
        self.entry.control = Some(Control {
            token: self.shown,
            action,
        });
    }

    fn cancel(&mut self) {
        self.cancelled = true;
        self.entry.control = None;
        self.entry.phase = Phase::Waiting;
    }
}

/// Keep a claim until the last owner, including a cancelled worker, has left.
#[derive(Clone)]
pub struct Operation(Arc<Mutex<Work>>);

#[derive(Debug, PartialEq, Eq)]
pub enum Busy {
    Game,
    Other,
}

pub struct Maintenance(Option<Activity>);

impl Activity {
    pub fn set_listener(&self, listener: Listener) {
        self.0.lock().unwrap().listener = listener;
    }

    /// Whether someone at this computer can answer a download question.
    pub fn controls_available(&self) -> bool {
        !self.0.lock().unwrap().detached
    }

    /// Detaching ends unanswered questions and revokes every shown button.
    /// Approved work continues, and a panel attached later gets new buttons.
    pub fn set_controls_available(&self, available: bool) {
        let mut host = self.0.lock().unwrap();
        host.detached = !available;
        for op in host.operations.iter().filter_map(Weak::upgrade) {
            let mut work = op.lock().unwrap();
            work.detached = !available;
            if !available {
                work.shown = next_id();
                if matches!(work.entry.phase, Phase::Consent(_)) {
                    work.cancel();
                }
            }
        }
    }

    pub fn admit(&self, source: Source, name: Option<String>) -> Option<Operation> {
        let mut host = self.0.lock().unwrap();
        if host.closing {
            return None;
        }
        host.operations.retain(|op| op.strong_count() != 0);
        let work = Arc::new(Mutex::new(Work {
            entry: Entry {
                id: next_id(),
                source,
                name: label(name),
                connected: false,
                active: false,
                phase: Phase::Waiting,
                control: None,
            },
            shown: 0,
            detached: host.detached,
            processing: 0,
            retired: false,
            cancelled: false,
            controls_until: None,
        }));
        host.operations.push(Arc::downgrade(&work));
        Some(Operation(work))
    }

    /// Menus can outlive a prompt, a connection or an entire Runtime.
    pub fn control(&self, token: u64, action: Command) -> bool {
        let host = self.0.lock().unwrap();
        for op in host.operations.iter().filter_map(Weak::upgrade) {
            let mut work = op.lock().unwrap();
            work.expire_controls(Instant::now());
            let Some(control) = work.entry.control else {
                continue;
            };
            if work.detached || work.retired || work.shown != token {
                continue;
            }
            if action != control.action && action != Command::Cancel {
                return false;
            }
            match action {
                Command::Approve | Command::Resume => work.offer(Phase::Waiting, Command::Pause),
                Command::Pause => work.offer(Phase::Paused, Command::Resume),
                Command::Cancel => work.cancel(),
            }
            return true;
        }
        false
    }

    pub fn snapshot(&self) -> Snapshot {
        let host = self.0.lock().unwrap();
        let entries = host
            .operations
            .iter()
            .filter_map(Weak::upgrade)
            .filter_map(|op| {
                let mut work = op.lock().unwrap();
                if work.retired {
                    return None;
                }
                work.expire_controls(Instant::now());
                let mut entry = work.entry.clone();
                entry.active |= work.processing != 0;
                entry.control = entry.control.filter(|_| !work.detached).map(|c| Control {
                    token: work.shown,
                    ..c
                });
                Some(entry)
            })
            .collect();
        Snapshot {
            listener: host.listener,
            entries,
        }
    }

    /// Reserve the idle host in the same critical section that admits new work.
    pub fn maintenance(&self) -> Result<Maintenance, Busy> {
        let mut host = self.0.lock().unwrap();
        let mut busy = host.closing;
        for op in host.operations.iter().filter_map(Weak::upgrade) {
            if op.lock().unwrap().entry.source == Source::Game {
                return Err(Busy::Game);
            }
            busy = true;
        }
        if busy {
            return Err(Busy::Other);
        }
        host.closing = true;
        Ok(Maintenance(Some(self.clone())))
    }
}

impl Maintenance {
    pub fn commit(mut self) {
        // A committed shutdown never reopens this instance.
        self.0.take();
    }
}

impl Drop for Maintenance {
    fn drop(&mut self) {
        if let Some(activity) = &self.0 {
            activity.0.lock().unwrap().closing = false;
        }
    }
}

fn label(name: Option<String>) -> Option<String> {
    name.filter(|s| s.len() <= 64 && !s.trim().is_empty() && !s.contains(char::is_control))
}

thread_local! {
    static CURRENT: RefCell<Option<Operation>> = const { RefCell::new(None) };
}

pub fn current() -> Option<Operation> {
    CURRENT.with_borrow(Clone::clone)
}

impl Operation {
    /// Renew a publisher's control lease. Even a gap between two menu snapshots
    /// must invalidate the original button.
    pub fn controls_until(&self, deadline: Instant) {
        let mut work = self.0.lock().unwrap();
        let now = Instant::now();
        work.expire_controls(now);
        work.controls_until = Some(deadline);
        if now < deadline
            && work
                .entry
                .control
                .is_some_and(|c| c.action == Command::Cancel)
        {
            let phase = work.entry.phase;
            let action = match phase {
                Phase::Consent(_) => Command::Approve,
                Phase::Paused => Command::Resume,
                _ => return,
            };
            work.offer(phase, action);
        }
    }

    /// Carry the adapter's claim across synchronous Runtime calls. A thread
    /// doing work for the caller binds its own clone at the thread boundary.
    pub fn run<T>(&self, f: impl FnOnce() -> T) -> T {
        struct Restore(Option<Operation>);
        impl Drop for Restore {
            fn drop(&mut self) {
                CURRENT.set(self.0.take());
            }
        }
        let _restore = Restore(CURRENT.replace(Some(self.clone())));
        f()
    }

    pub fn set_connected(&self, connected: bool) {
        self.0.lock().unwrap().entry.connected = connected;
    }

    pub fn set_active(&self, active: bool) {
        self.0.lock().unwrap().entry.active = active;
    }

    pub fn set_phase(&self, phase: Phase) {
        let mut work = self.0.lock().unwrap();
        if !work.cancelled
            && !work.retired
            && !matches!(work.entry.phase, Phase::Consent(_) | Phase::Paused)
        {
            work.entry.phase = phase;
        }
    }

    pub fn phase(&self) -> Phase {
        self.0.lock().unwrap().entry.phase
    }

    pub fn cancelled(&self) -> bool {
        let work = self.0.lock().unwrap();
        work.cancelled || work.retired
    }

    pub fn retire(&self) {
        self.0.lock().unwrap().retired = true;
    }
}

mod preparation;
pub(crate) use preparation::Transition;

/// Processing and result delivery can overlap, even within a single reply.
#[must_use]
pub fn processing() -> impl Drop {
    struct Interval(Option<Operation>);
    impl Drop for Interval {
        fn drop(&mut self) {
            if let Some(op) = &self.0 {
                op.0.lock().unwrap().processing -= 1;
            }
        }
    }
    let op = current();
    if let Some(op) = &op {
        op.0.lock().unwrap().processing += 1;
    }
    Interval(op)
}

pub(crate) fn phase(phase: Phase) {
    if let Some(operation) = current() {
        operation.set_phase(phase);
    }
}

/// Clears the reported phase once preparation succeeds or fails.
pub(crate) struct Preparing;

impl Drop for Preparing {
    fn drop(&mut self) {
        phase(Phase::Idle);
    }
}

#[cfg(test)]
mod tests;
