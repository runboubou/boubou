use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, PoisonError},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const QUICK_RETRY: Duration = Duration::from_millis(20);
const BURST: Duration = Duration::from_millis(500);
const SLOW_RETRY: Duration = Duration::from_millis(200);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Receipt {
    Pending,
    Admitted,
    Delivered,
    Retired,
}

pub(super) struct Ticket(Arc<Mutex<Receipt>>);

impl Ticket {
    pub(super) fn status(&self) -> Receipt {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

struct Guard {
    not_after: Instant,
    receipt: Arc<Mutex<Receipt>>,
}

struct Snapshot {
    folder: Arc<PathBuf>,
    contents: String,
    guard: Option<Guard>,
}

impl Snapshot {
    fn eligible(&self, now: Instant) -> bool {
        self.guard
            .as_ref()
            .is_none_or(|guard| now < guard.not_after)
    }

    fn transition(&self, from: Receipt, to: Receipt) -> bool {
        if let Some(guard) = &self.guard {
            let mut status = guard.receipt.lock().unwrap_or_else(PoisonError::into_inner);
            if *status == from {
                *status = to;
                return true;
            }
        }
        false
    }

    fn settle(&self, receipt: Receipt) {
        self.transition(Receipt::Pending, receipt);
    }
}

#[derive(Default)]
struct State {
    selected: Option<Arc<PathBuf>>,
    wanted: Option<Arc<Snapshot>>,
    delivered: bool,
    stopping: bool,
    first_error: Option<Instant>,
    retry_at: Option<Instant>,
    notice: Option<io::ErrorKind>,
}

impl State {
    fn wants(&self, ticket: &Arc<Snapshot>) -> bool {
        self.wanted
            .as_ref()
            .is_some_and(|wanted| Arc::ptr_eq(wanted, ticket))
    }

    fn admit(&self, ticket: &Arc<Snapshot>, now: Instant) -> bool {
        if self.stopping || self.delivered || !self.wants(ticket) || !ticket.eligible(now) {
            return false;
        }
        ticket.guard.is_none() || ticket.transition(Receipt::Pending, Receipt::Admitted)
    }

    fn completed(&mut self, ticket: &Arc<Snapshot>, result: io::Result<bool>, now: Instant) {
        if ticket.guard.is_some() {
            let current = self.wants(ticket);
            if matches!(result, Ok(true)) {
                let delivered = ticket.transition(Receipt::Admitted, Receipt::Delivered);
                if current && delivered {
                    self.delivered = true;
                    self.first_error = None;
                    self.retry_at = None;
                }
                return;
            }
            if !current || self.stopping || !ticket.eligible(now) {
                ticket.transition(Receipt::Admitted, Receipt::Retired);
                ticket.settle(Receipt::Retired);
                if current {
                    self.delivered = true;
                    self.retry_at = None;
                }
                return;
            }
            ticket.transition(Receipt::Admitted, Receipt::Pending);
            if matches!(result, Ok(false)) {
                self.retry_at = Some(now + QUICK_RETRY);
                return;
            }
        }
        match result {
            Ok(true) if self.wants(ticket) => {
                self.delivered = true;
                self.first_error = None;
                self.retry_at = None;
            }
            Err(error)
                if !self.stopping
                    && self
                        .selected
                        .as_ref()
                        .is_some_and(|folder| Arc::ptr_eq(folder, &ticket.folder)) =>
            {
                if self.first_error.is_none() {
                    self.notice = Some(error.kind());
                }
                let first = *self.first_error.get_or_insert(now);
                let delay = if now.duration_since(first) < BURST {
                    QUICK_RETRY
                } else {
                    SLOW_RETRY
                };
                self.retry_at = Some(now + delay);
            }
            _ => {}
        }
    }
}

type Shared = (Mutex<State>, Condvar);

/// One writer owns the staging file and keeps only the latest desired snapshot.
pub(super) struct Writer {
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
}

impl Writer {
    pub(super) fn start<F>(attempt: F) -> io::Result<Self>
    where
        F: FnMut(&Path, &str, &dyn Fn() -> bool) -> io::Result<bool> + Send + 'static,
    {
        let shared = Arc::new(Shared::default());
        let state = Arc::clone(&shared);
        let worker = thread::Builder::new()
            .name("link-writer".into())
            .spawn(move || run(&state, attempt))?;
        Ok(Self {
            shared,
            worker: Some(worker),
        })
    }

    pub(super) fn select(&self, folder: &Path) {
        let (lock, changed) = &*self.shared;
        let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
        if !state.stopping {
            if let Some(wanted) = &state.wanted {
                wanted.settle(Receipt::Retired);
            }
            *state = State {
                selected: Some(Arc::new(folder.to_owned())),
                ..State::default()
            };
            drop(state);
            changed.notify_one();
        }
    }

    pub(super) fn submit(&self, contents: String) -> Option<io::ErrorKind> {
        let (lock, changed) = &*self.shared;
        let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
        let folder = state.selected.as_ref().filter(|_| !state.stopping)?;
        let new = state.wanted.as_ref().is_none_or(|wanted| {
            !Arc::ptr_eq(folder, &wanted.folder)
                || wanted.guard.is_some()
                || wanted.contents != contents
        });
        if new {
            let folder = Arc::clone(folder);
            if let Some(wanted) = &state.wanted {
                wanted.settle(Receipt::Retired);
            }
            state.wanted = Some(Arc::new(Snapshot {
                folder,
                contents,
                guard: None,
            }));
            state.delivered = false;
        }
        let notice = state.notice.take();
        drop(state);
        if new {
            changed.notify_one();
        }
        notice
    }

    /// A guarded snapshot is admitted only before its deadline. A successful admission
    /// cannot be revoked while the filesystem rename is in progress.
    pub(super) fn submit_guarded(&self, contents: String, not_after: Instant) -> Option<Ticket> {
        let (lock, changed) = &*self.shared;
        let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
        let folder = Arc::clone(state.selected.as_ref().filter(|_| !state.stopping)?);
        if let Some(wanted) = &state.wanted {
            wanted.settle(Receipt::Retired);
        }
        let receipt = Arc::new(Mutex::new(Receipt::Pending));
        state.wanted = Some(Arc::new(Snapshot {
            folder,
            contents,
            guard: Some(Guard {
                not_after,
                receipt: Arc::clone(&receipt),
            }),
        }));
        state.delivered = false;
        drop(state);
        changed.notify_one();
        Some(Ticket(receipt))
    }

    /// Retire only a pending current ticket; an admitted rename must report its outcome.
    pub(super) fn retire_guarded(&self, ticket: &Ticket) -> bool {
        let (lock, changed) = &*self.shared;
        let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
        let retired = state.wanted.as_ref().is_some_and(|wanted| {
            wanted
                .guard
                .as_ref()
                .is_some_and(|guard| Arc::ptr_eq(&guard.receipt, &ticket.0))
                && wanted.transition(Receipt::Pending, Receipt::Retired)
        });
        if retired {
            state.delivered = true;
            state.retry_at = None;
            drop(state);
            changed.notify_one();
        }
        retired
    }

    /// Whether the latest snapshot has yet to reach the game.
    #[cfg(any(windows, all(target_os = "macos", target_arch = "aarch64"), test))]
    pub(super) fn pending(&self) -> bool {
        let state = self.shared.0.lock().unwrap_or_else(PoisonError::into_inner);
        state.wanted.is_some() && !state.delivered
    }

    /// Waits at most until `deadline` for the worker to deliver the latest snapshot.
    #[cfg(any(windows, all(target_os = "macos", target_arch = "aarch64"), test))]
    pub(super) fn wait_delivered(&mut self, deadline: Instant) {
        let (lock, changed) = &*self.shared;
        let state = lock.lock().unwrap_or_else(PoisonError::into_inner);
        let left = deadline.saturating_duration_since(Instant::now());
        drop(changed.wait_timeout_while(state, left, |state| {
            state.wanted.is_some() && !state.delivered
        }));
    }

    /// Join the worker while keeping the latest snapshot available for final delivery.
    pub(super) fn stop(&mut self) {
        let Some(worker) = self.worker.take() else {
            return;
        };
        let (lock, changed) = &*self.shared;
        lock.lock().unwrap_or_else(PoisonError::into_inner).stopping = true;
        changed.notify_one();
        let _ = worker.join();
        let state = lock.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(ticket) = &state.wanted {
            ticket.settle(Receipt::Retired);
        }
    }

    /// Stop the worker before handing the latest undelivered line back to the game.
    pub(super) fn finish(&mut self) -> Option<String> {
        self.stop();
        let mut state = self.shared.0.lock().unwrap_or_else(PoisonError::into_inner);
        let wanted = state.wanted.take();
        if let Some(ticket) = &wanted
            && ticket.guard.is_some()
        {
            ticket.settle(Receipt::Retired);
            return None;
        }
        if state.delivered {
            None
        } else {
            wanted
                .and_then(Arc::into_inner)
                .map(|ticket| ticket.contents)
        }
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

fn run(
    (lock, changed): &Shared,
    mut attempt: impl FnMut(&Path, &str, &dyn Fn() -> bool) -> io::Result<bool>,
) {
    let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
    while !state.stopping {
        let Some(ticket) = state.wanted.as_ref().filter(|_| !state.delivered) else {
            state = changed.wait(state).unwrap_or_else(PoisonError::into_inner);
            continue;
        };
        let now = Instant::now();
        if !ticket.eligible(now) {
            ticket.settle(Receipt::Retired);
            state.delivered = true;
            state.retry_at = None;
            changed.notify_all();
            continue;
        }
        let retry_at = match (state.retry_at, ticket.guard.as_ref()) {
            (Some(at), Some(guard)) => Some(at.min(guard.not_after)),
            (at, _) => at,
        };
        if let Some(at) = retry_at
            && let Some(delay) = at.checked_duration_since(now)
        {
            (state, _) = changed
                .wait_timeout(state, delay)
                .unwrap_or_else(PoisonError::into_inner);
            continue;
        }
        let ticket = Arc::clone(ticket);
        drop(state);
        let result = attempt(&ticket.folder, &ticket.contents, &|| {
            let state = lock.lock().unwrap_or_else(PoisonError::into_inner);
            state.admit(&ticket, Instant::now())
        });
        let now = Instant::now();
        state = lock.lock().unwrap_or_else(PoisonError::into_inner);
        state.completed(&ticket, result, now);
        changed.notify_all();
    }
}

pub(super) fn attempt(
    folder: &Path,
    contents: &str,
    current: &dyn Fn() -> bool,
) -> io::Result<bool> {
    replace(folder, contents, current, Duration::ZERO)
}

pub(super) fn flush(folder: &Path, contents: &str, runner_failed: bool) {
    // On Windows a game that is reading the file blocks its replacement.
    let budget = if runner_failed || cfg!(windows) {
        BURST
    } else {
        Duration::ZERO
    };
    let _ = replace(folder, contents, &|| true, budget);
}

fn replace(
    folder: &Path,
    contents: &str,
    current: &dyn Fn() -> bool,
    budget: Duration,
) -> io::Result<bool> {
    let temporary = folder.join("to_game.json.tmp");
    let destination = folder.join("to_game.json");
    // A mod can leave a staging file behind. Replace it without following links.
    let mut file = match fs::File::create_new(&temporary) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            fs::remove_file(&temporary)?;
            fs::File::create_new(&temporary)?
        }
        result => result?,
    };
    let written = file.write_all(contents.as_bytes());
    drop(file);
    let result = written.and_then(|()| {
        let deadline = Instant::now() + budget;
        // A newer snapshot can retire this stage up to the point where rename is admitted.
        if !current() {
            return Ok(false);
        }
        loop {
            match fs::rename(&temporary, &destination) {
                Err(_) if !budget.is_zero() && Instant::now() < deadline => {
                    thread::sleep(QUICK_RETRY);
                }
                result => return result.map(|()| true),
            }
        }
    });
    if !matches!(result, Ok(true)) {
        let _ = fs::remove_file(&temporary);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;

    #[test]
    fn expiry_boundary_retires_without_admission_or_retry() {
        let deadline = Instant::now();
        let receipt = Arc::new(Mutex::new(Receipt::Pending));
        let folder = Arc::new(PathBuf::from("mailbox"));
        let ticket = Arc::new(Snapshot {
            folder: folder.clone(),
            contents: "old".into(),
            guard: Some(Guard {
                not_after: deadline,
                receipt: receipt.clone(),
            }),
        });
        let mut state = State {
            selected: Some(folder),
            wanted: Some(ticket.clone()),
            ..State::default()
        };
        let path =
            std::env::temp_dir().join(format!("boubou-writer-boundary-{}", std::process::id()));
        fs::create_dir(&path).unwrap();
        fs::write(path.join("to_game.json"), "old").unwrap();
        assert!(!attempt(&path, "new", &|| state.admit(&ticket, deadline)).unwrap());
        assert_eq!(
            fs::read_to_string(path.join("to_game.json")).unwrap(),
            "old"
        );
        assert!(!path.join("to_game.json.tmp").exists());
        fs::remove_dir_all(path).unwrap();
        state.completed(&ticket, Ok(false), deadline);
        assert_eq!(*receipt.lock().unwrap(), Receipt::Retired);
        assert!(state.delivered);
        assert_eq!(state.retry_at, None);

        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = attempts.clone();
        let mut writer = Writer::start(move |_, _, _| {
            count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(false)
        })
        .unwrap();
        writer.select(Path::new("mailbox"));
        let expired = writer.submit_guarded("expired".into(), deadline).unwrap();
        let (lock, changed) = &*writer.shared;
        let state = lock.lock().unwrap();
        let (state, _) = changed
            .wait_timeout_while(state, Duration::from_secs(5), |state| !state.delivered)
            .unwrap();
        assert!(state.delivered);
        drop(state);
        assert_eq!(expired.status(), Receipt::Retired);
        assert_eq!(writer.finish(), None);
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn admitted_superseded_ticket_reports_the_actual_rename_result() {
        for succeeds in [true, false] {
            let folder = std::env::temp_dir().join(format!(
                "boubou-writer-admitted-{}-{succeeds}",
                std::process::id()
            ));
            fs::create_dir(&folder).unwrap();
            let destination = folder.join("to_game.json");
            if succeeds {
                fs::write(&destination, "old").unwrap();
            } else {
                fs::create_dir(&destination).unwrap();
            }
            let (staged, reached) = channel();
            let (release, blocked) = channel();
            let mut writer = Writer::start(move |folder, contents, current| {
                attempt(folder, contents, &|| {
                    if contents == "first" {
                        let admitted = current();
                        staged.send(admitted).unwrap();
                        blocked.recv_timeout(Duration::from_secs(5)).unwrap();
                        admitted
                    } else {
                        staged.send(false).unwrap();
                        blocked.recv_timeout(Duration::from_secs(5)).unwrap();
                        current()
                    }
                })
            })
            .unwrap();
            writer.select(&folder);
            let deadline = Instant::now() + Duration::from_secs(60);
            let first = writer.submit_guarded("first".into(), deadline).unwrap();
            assert!(reached.recv_timeout(Duration::from_secs(5)).unwrap());
            assert_eq!(first.status(), Receipt::Admitted);
            assert!(!writer.retire_guarded(&first));
            assert_eq!(first.status(), Receipt::Admitted);
            let second = writer.submit_guarded("second".into(), deadline).unwrap();
            assert_eq!(first.status(), Receipt::Admitted);
            release.send(()).unwrap();
            assert!(!reached.recv_timeout(Duration::from_secs(5)).unwrap());
            assert_eq!(
                first.status(),
                if succeeds {
                    Receipt::Delivered
                } else {
                    Receipt::Retired
                }
            );
            assert_eq!(second.status(), Receipt::Pending);
            assert!(!writer.shared.0.lock().unwrap().delivered);
            if succeeds {
                assert_eq!(fs::read_to_string(&destination).unwrap(), "first");
            } else {
                assert!(destination.is_dir());
            }
            release.send(()).unwrap();
            writer.finish();
            fs::remove_dir_all(folder).unwrap();
        }
    }

    #[test]
    fn retire_pending_guard_prevents_rename_and_stale_ticket_cannot_retire_new() {
        let folder =
            std::env::temp_dir().join(format!("boubou-writer-retire-{}", std::process::id()));
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("to_game.json"), "old").unwrap();
        let (staged, reached) = channel();
        let (release, blocked) = channel();
        let mut writer = Writer::start(move |folder, contents, current| {
            attempt(folder, contents, &|| {
                staged.send(()).unwrap();
                blocked.recv_timeout(Duration::from_secs(5)).unwrap();
                current()
            })
        })
        .unwrap();
        writer.select(&folder);
        let deadline = Instant::now() + Duration::from_secs(60);
        let first = writer.submit_guarded("first".into(), deadline).unwrap();
        reached.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(first.status(), Receipt::Pending);
        assert!(writer.retire_guarded(&first));
        assert_eq!(first.status(), Receipt::Retired);
        assert!(!writer.retire_guarded(&first));
        release.send(()).unwrap();

        let second = writer.submit_guarded("second".into(), deadline).unwrap();
        reached.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(!writer.retire_guarded(&first));
        let unrelated = Ticket(Arc::new(Mutex::new(Receipt::Pending)));
        assert!(!writer.retire_guarded(&unrelated));
        assert_eq!(second.status(), Receipt::Pending);
        assert!(writer.retire_guarded(&second));
        release.send(()).unwrap();
        assert_eq!(writer.finish(), None);
        assert_eq!(second.status(), Receipt::Retired);
        assert_eq!(
            fs::read_to_string(folder.join("to_game.json")).unwrap(),
            "old"
        );
        assert!(!folder.join("to_game.json.tmp").exists());
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn admitted_failure_retries_only_while_current_and_unexpired() {
        let now = Instant::now();
        let receipt = Arc::new(Mutex::new(Receipt::Pending));
        let folder = Arc::new(PathBuf::from("mailbox"));
        let ticket = Arc::new(Snapshot {
            folder: folder.clone(),
            contents: "line".into(),
            guard: Some(Guard {
                not_after: now + Duration::from_secs(1),
                receipt: receipt.clone(),
            }),
        });
        let mut state = State {
            selected: Some(folder),
            wanted: Some(ticket.clone()),
            ..State::default()
        };
        assert!(state.admit(&ticket, now));
        assert_eq!(*receipt.lock().unwrap(), Receipt::Admitted);
        state.completed(&ticket, Err(io::ErrorKind::PermissionDenied.into()), now);
        assert_eq!(*receipt.lock().unwrap(), Receipt::Pending);
        assert_eq!(state.notice, Some(io::ErrorKind::PermissionDenied));
        assert_eq!(state.retry_at, Some(now + QUICK_RETRY));
        assert!(state.admit(&ticket, now));
        state.completed(&ticket, Ok(false), now);
        assert_eq!(*receipt.lock().unwrap(), Receipt::Pending);
        assert_eq!(state.retry_at, Some(now + QUICK_RETRY));
        assert!(state.admit(&ticket, now));
        state.completed(
            &ticket,
            Err(io::ErrorKind::PermissionDenied.into()),
            now + Duration::from_secs(1),
        );
        assert_eq!(*receipt.lock().unwrap(), Receipt::Retired);
        assert!(state.delivered);
        assert_eq!(state.retry_at, None);
    }

    #[test]
    fn guarded_receipts_track_success_supersession_and_finish() {
        let (staged, reached) = channel();
        let (release, blocked) = channel();
        let mut writer = Writer::start(move |_, _, current| {
            staged.send(()).unwrap();
            blocked.recv().unwrap();
            Ok(current())
        })
        .unwrap();
        let folder = Path::new("mailbox");
        writer.select(folder);
        let deadline = Instant::now() + Duration::from_secs(60);
        let first = writer.submit_guarded("one".into(), deadline).unwrap();
        reached.recv_timeout(Duration::from_secs(5)).unwrap();
        let second = writer.submit_guarded("two".into(), deadline).unwrap();
        assert_eq!(first.status(), Receipt::Retired);
        release.send(()).unwrap();
        reached.recv_timeout(Duration::from_secs(5)).unwrap();
        release.send(()).unwrap();
        let (lock, changed) = &*writer.shared;
        let state = lock.lock().unwrap();
        let (state, _) = changed
            .wait_timeout_while(state, Duration::from_secs(5), |state| !state.delivered)
            .unwrap();
        assert!(state.delivered);
        drop(state);
        writer.stop();
        assert_eq!(second.status(), Receipt::Delivered);
        assert_eq!(writer.finish(), None);

        let mut writer =
            Writer::start(|_, _, _| Err(io::ErrorKind::PermissionDenied.into())).unwrap();
        writer.select(folder);
        let ticket = writer.submit_guarded("unsafe".into(), deadline).unwrap();
        assert_eq!(writer.finish(), None);
        assert_eq!(ticket.status(), Receipt::Retired);
    }

    #[test]
    fn stale_guarded_success_and_folder_reselection_cannot_report_delivery() {
        let folder = Arc::new(PathBuf::from("mailbox"));
        let receipt = Arc::new(Mutex::new(Receipt::Pending));
        let old = Arc::new(Snapshot {
            folder: Arc::clone(&folder),
            contents: "old".into(),
            guard: Some(Guard {
                not_after: Instant::now() + Duration::from_secs(60),
                receipt: Arc::clone(&receipt),
            }),
        });
        let mut state = State {
            selected: Some(Arc::clone(&folder)),
            wanted: Some(Arc::new(Snapshot {
                folder,
                contents: "new".into(),
                guard: None,
            })),
            ..State::default()
        };
        old.settle(Receipt::Retired);
        state.completed(&old, Ok(true), Instant::now());
        assert_eq!(*receipt.lock().unwrap(), Receipt::Retired);
        assert!(!state.delivered);

        let (staged, reached) = channel();
        let (release, blocked) = channel();
        let mut writer = Writer::start(move |_, _, current| {
            staged.send(()).unwrap();
            blocked.recv().unwrap();
            Ok(current())
        })
        .unwrap();
        writer.select(Path::new("mailbox"));
        let ticket = writer
            .submit_guarded("old".into(), Instant::now() + Duration::from_secs(60))
            .unwrap();
        reached.recv_timeout(Duration::from_secs(5)).unwrap();
        writer.select(Path::new("mailbox"));
        assert_eq!(ticket.status(), Receipt::Retired);
        release.send(()).unwrap();
        assert_eq!(writer.finish(), None);
        assert_eq!(ticket.status(), Receipt::Retired);
    }

    #[test]
    fn retry_backoff_follows_the_selected_folder_and_resets_on_current_success() {
        let folder = Arc::new(PathBuf::from("mailbox"));
        let snapshot = |folder: &Arc<PathBuf>, contents: &str| {
            Arc::new(Snapshot {
                folder: Arc::clone(folder),
                contents: contents.into(),
                guard: None,
            })
        };
        let old = snapshot(&folder, "[1]\n");
        let latest = snapshot(&folder, "[]\n");
        let mut state = State {
            selected: Some(folder.clone()),
            wanted: Some(latest.clone()),
            ..State::default()
        };
        let now = Instant::now();
        let kind = io::ErrorKind::PermissionDenied;
        state.completed(&old, Err(kind.into()), now);
        assert_eq!(state.notice.take(), Some(kind));
        for (elapsed, delay) in [(0, 20), (499, 20), (500, 200), (800, 200)] {
            let at = now + Duration::from_millis(elapsed);
            state.completed(&latest, Err(kind.into()), at);
            assert_eq!(state.first_error, Some(now));
            assert_eq!(state.retry_at, Some(at + Duration::from_millis(delay)));
            assert_eq!(state.notice, None);
        }
        state.completed(&old, Ok(true), now);
        assert!(!state.delivered);
        assert!(state.retry_at.is_some());
        state.completed(&latest, Ok(true), now);
        assert!(state.delivered);
        assert_eq!(state.first_error, None);
        assert_eq!(state.retry_at, None);
        let next = snapshot(&folder, "[2]\n");
        state.wanted = Some(next.clone());
        state.delivered = false;
        state.completed(&next, Err(kind.into()), now + BURST);
        assert_eq!(state.notice, Some(kind));
        assert_eq!(state.retry_at, Some(now + BURST + QUICK_RETRY));

        // A mailbox selection has its own identity, even when the path returns to the same value.
        let selected = Arc::new((*folder).clone());
        let current = snapshot(&selected, "[]\n");
        let mut state = State {
            selected: Some(selected),
            wanted: Some(current.clone()),
            ..State::default()
        };
        state.completed(&latest, Err(kind.into()), now);
        assert_eq!(state.retry_at, None);
        assert_eq!(state.notice, None);
        state.completed(&current, Err(kind.into()), now);
        assert_eq!(state.notice, Some(kind));
        assert_eq!(state.retry_at, Some(now + QUICK_RETRY));

        state.stopping = true;
        state.completed(&current, Ok(true), now);
        assert!(state.delivered);
    }

    #[test]
    fn stopping_interrupts_a_pending_retry_without_another_attempt() {
        let (attempted, attempts) = channel();
        let mut writer = Writer::start(move |_, _, _| {
            attempted.send(()).unwrap();
            Err(io::ErrorKind::PermissionDenied.into())
        })
        .unwrap();
        writer.select(Path::new("mailbox"));
        let retry = Instant::now() + Duration::from_secs(60);
        writer.shared.0.lock().unwrap().retry_at = Some(retry);
        for i in 0..2000 {
            writer.submit(format!("[{i}]\n"));
        }
        writer.submit("[]\n".into());
        writer.submit("[]\n".into());
        assert_eq!(writer.shared.0.lock().unwrap().retry_at, Some(retry));
        let watchdog = Duration::from_secs(5);
        let (finished, result) = channel();
        let shutdown = thread::spawn(move || {
            finished.send(writer.finish()).unwrap();
            assert!(writer.submit("[1]\n".into()).is_none());
            assert!(writer.finish().is_none());
        });
        assert_eq!(
            result.recv_timeout(watchdog).unwrap().as_deref(),
            Some("[]\n")
        );
        shutdown.join().unwrap();
        assert!(attempts.try_recv().is_err());
    }

    /// A mailbox folder that holds an empty `to_game.json`.
    #[cfg(windows)]
    struct Mailbox(PathBuf);

    #[cfg(windows)]
    impl Mailbox {
        fn new(name: &str) -> Self {
            let folder = std::env::temp_dir().join(format!("boubou-{name}-{}", std::process::id()));
            fs::create_dir_all(&folder).unwrap();
            let mailbox = Self(folder);
            assert!(attempt(&mailbox.0, "[]\n", &|| true).unwrap());
            mailbox
        }

        /// Opens the file like a game that lets others read and write it, but not
        /// delete or replace it.
        fn reader(&self) -> fs::File {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};

            fs::OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                .open(self.0.join("to_game.json"))
                .unwrap()
        }

        fn contents(&self) -> String {
            fs::read_to_string(self.0.join("to_game.json")).unwrap()
        }
    }

    #[cfg(windows)]
    impl Drop for Mailbox {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(windows)]
    #[test]
    fn an_open_reader_blocks_the_replacement_and_keeps_the_old_line() {
        let mailbox = Mailbox::new("blocked");
        let reader = mailbox.reader();
        assert!(attempt(&mailbox.0, "[1]\n", &|| true).is_err());
        assert_eq!(mailbox.contents(), "[]\n");
        assert!(!mailbox.0.join("to_game.json.tmp").exists());
        drop(reader);
        assert!(attempt(&mailbox.0, "[1]\n", &|| true).unwrap());
        assert_eq!(mailbox.contents(), "[1]\n");
    }

    #[cfg(windows)]
    #[test]
    fn the_latest_line_arrives_once_the_reader_closes() {
        let mailbox = Mailbox::new("latest");
        let reader = mailbox.reader();
        let (attempted, attempts) = channel();
        let mut writer = Writer::start(move |folder, contents, current| {
            let result = attempt(folder, contents, current);
            let _ = attempted.send(result.as_ref().is_ok_and(|written| *written));
            result
        })
        .unwrap();
        let watchdog = Duration::from_secs(5);
        writer.select(&mailbox.0);
        writer.submit("[1]\n".into());
        assert!(!attempts.recv_timeout(watchdog).unwrap());
        writer.submit("[2]\n".into());
        drop(reader);
        // The first line may still land before the second.
        while mailbox.contents() != "[2]\n" {
            attempts.recv_timeout(watchdog).unwrap();
        }
        assert!(writer.finish().is_none());
    }

    #[cfg(windows)]
    #[test]
    fn the_last_line_waits_for_a_short_read() {
        let mailbox = Mailbox::new("last");
        assert!(attempt(&mailbox.0, "[1]\n", &|| true).unwrap());
        let reader = mailbox.reader();
        let game = thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            drop(reader);
        });
        flush(&mailbox.0, "[]\n", false);
        assert_eq!(mailbox.contents(), "[]\n");
        game.join().unwrap();
    }
}
