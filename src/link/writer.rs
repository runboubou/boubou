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

struct Snapshot {
    folder: Arc<PathBuf>,
    contents: String,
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

    fn completed(&mut self, ticket: &Arc<Snapshot>, result: io::Result<bool>, now: Instant) {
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
            !Arc::ptr_eq(folder, &wanted.folder) || wanted.contents != contents
        });
        if new {
            state.wanted = Some(Arc::new(Snapshot {
                folder: Arc::clone(folder),
                contents,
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

    /// Join the worker while keeping the latest snapshot available for final delivery.
    pub(super) fn stop(&mut self) {
        let Some(worker) = self.worker.take() else {
            return;
        };
        let (lock, changed) = &*self.shared;
        lock.lock().unwrap_or_else(PoisonError::into_inner).stopping = true;
        changed.notify_one();
        let _ = worker.join();
    }

    /// Stop the worker before handing the latest undelivered line back to the game.
    pub(super) fn finish(&mut self) -> Option<String> {
        self.stop();
        let mut state = self.shared.0.lock().unwrap_or_else(PoisonError::into_inner);
        let wanted = state.wanted.take();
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
        if let Some(at) = state.retry_at
            && let Some(delay) = at.checked_duration_since(Instant::now())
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
            !state.stopping && state.wants(&ticket)
        });
        let now = Instant::now();
        state = lock.lock().unwrap_or_else(PoisonError::into_inner);
        state.completed(&ticket, result, now);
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
    let mut file = fs::File::create(&temporary)?;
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
    fn retry_backoff_follows_the_selected_folder_and_resets_on_current_success() {
        let folder = Arc::new(PathBuf::from("mailbox"));
        let snapshot = |folder: &Arc<PathBuf>, contents: &str| {
            Arc::new(Snapshot {
                folder: Arc::clone(folder),
                contents: contents.into(),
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
