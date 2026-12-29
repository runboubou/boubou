//! Facts about this host. Only admission, never a snapshot, can authorize maintenance.
use std::{
    cell::RefCell,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicU64, Ordering},
    },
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
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Phase {
    Waiting,
    Loading,
    Verifying,
    Downloading(u64, u64),
    Idle,
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub id: u64,
    pub source: Source,
    pub name: Option<String>,
    pub connected: bool,
    pub active: bool,
    pub phase: Phase,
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
    operations: Vec<Weak<Mutex<Work>>>,
}

struct Work {
    entry: Entry,
    processing: usize,
    retired: bool,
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

    pub fn admit(&self, source: Source, name: Option<String>) -> Option<Operation> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let mut host = self.0.lock().unwrap();
        if host.closing {
            return None;
        }
        host.operations.retain(|op| op.strong_count() != 0);
        let work = Arc::new(Mutex::new(Work {
            entry: Entry {
                id: NEXT.fetch_add(1, Ordering::Relaxed),
                source,
                name: label(name),
                connected: false,
                active: false,
                phase: Phase::Waiting,
            },
            processing: 0,
            retired: false,
        }));
        host.operations.push(Arc::downgrade(&work));
        Some(Operation(work))
    }

    pub fn snapshot(&self) -> Snapshot {
        let host = self.0.lock().unwrap();
        let entries = host
            .operations
            .iter()
            .filter_map(Weak::upgrade)
            .filter_map(|op| {
                let work = op.lock().unwrap();
                if work.retired {
                    return None;
                }
                let mut entry = work.entry.clone();
                entry.active |= work.processing != 0;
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
        if host.closing {
            return Err(Busy::Other);
        }
        if let Some(op) = host.operations.iter().find_map(Weak::upgrade) {
            return Err(if op.lock().unwrap().entry.source == Source::Game {
                Busy::Game
            } else {
                Busy::Other
            });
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
        self.0.lock().unwrap().entry.phase = phase;
    }

    pub fn retire(&self) {
        self.0.lock().unwrap().retired = true;
    }
}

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

#[cfg(test)]
mod tests;
