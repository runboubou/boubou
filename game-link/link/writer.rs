//! A blocked Windows reader must not stall presses, cancellation, or another mod.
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
    contents: String,
    deadline: Instant,
}

#[derive(Default)]
struct State {
    wanted: Option<Arc<Snapshot>>,
    stopping: bool,
    first_error: Option<Instant>,
    retry_at: Option<Instant>,
}

impl State {
    fn wants(&self, ticket: &Arc<Snapshot>) -> bool {
        self.wanted
            .as_ref()
            .is_some_and(|wanted| Arc::ptr_eq(wanted, ticket))
    }
}

type Shared = (Mutex<State>, Condvar);

/// One worker per watched folder, with at most one replacement waiting behind a rename.
pub(super) struct Writer {
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
}

impl Writer {
    pub fn new(folder: PathBuf, origin: super::MailboxKind) -> io::Result<Self> {
        Self::start(move |contents, current| {
            if !origin.owns(&folder) {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            attempt(&folder, contents, &|| origin.owns(&folder) && current())
        })
    }

    fn start<F>(attempt: F) -> io::Result<Self>
    where
        F: FnMut(&str, &dyn Fn() -> bool) -> io::Result<bool> + Send + 'static,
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

    pub fn submit(&self, contents: String, deadline: Instant) {
        let (lock, changed) = &*self.shared;
        lock.lock().unwrap_or_else(PoisonError::into_inner).wanted =
            Some(Arc::new(Snapshot { contents, deadline }));
        changed.notify_one();
    }

    pub fn retire(&self) {
        let (lock, changed) = &*self.shared;
        *lock.lock().unwrap_or_else(PoisonError::into_inner) = State::default();
        changed.notify_all();
    }

    pub fn pending(&self) -> bool {
        self.shared
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .wanted
            .is_some()
    }

    pub fn wait_delivered(&self, deadline: Instant) {
        let (lock, changed) = &*self.shared;
        let state = lock.lock().unwrap_or_else(PoisonError::into_inner);
        drop(changed.wait_timeout_while(
            state,
            deadline.saturating_duration_since(Instant::now()),
            |s| s.wanted.is_some(),
        ));
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        let (lock, changed) = &*self.shared;
        lock.lock().unwrap_or_else(PoisonError::into_inner).stopping = true;
        changed.notify_one();
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

fn run(
    (lock, changed): &Shared,
    mut attempt: impl FnMut(&str, &dyn Fn() -> bool) -> io::Result<bool>,
) {
    let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
    while !state.stopping {
        let Some(ticket) = state.wanted.as_ref() else {
            state = changed.wait(state).unwrap_or_else(PoisonError::into_inner);
            continue;
        };
        let now = Instant::now();
        if now >= ticket.deadline {
            state.wanted = None;
            changed.notify_all();
            continue;
        }
        if let Some(delay) = state
            .retry_at
            .and_then(|at| at.min(ticket.deadline).checked_duration_since(now))
        {
            (state, _) = changed
                .wait_timeout(state, delay)
                .unwrap_or_else(PoisonError::into_inner);
            continue;
        }
        let ticket = Arc::clone(ticket);
        drop(state);
        let result = attempt(&ticket.contents, &|| {
            let state = lock.lock().unwrap_or_else(PoisonError::into_inner);
            !state.stopping && state.wants(&ticket) && Instant::now() < ticket.deadline
        });
        state = lock.lock().unwrap_or_else(PoisonError::into_inner);
        match result {
            Ok(_) if state.wants(&ticket) => {
                state.wanted = None;
                state.first_error = None;
                state.retry_at = None;
            }
            Err(error) if state.wanted.is_some() => {
                if state.first_error.is_none() {
                    crate::trace("link.write", format_args!("error={:?}", error.kind()));
                }
                let now = Instant::now();
                let first = *state.first_error.get_or_insert(now);
                let delay = if now - first < BURST {
                    QUICK_RETRY
                } else {
                    SLOW_RETRY
                };
                state.retry_at = Some(now + delay);
            }
            _ => {}
        }
        changed.notify_all();
    }
}

fn attempt(folder: &Path, contents: &str, current: &dyn Fn() -> bool) -> io::Result<bool> {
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
        // A newer snapshot can retire this stage up to rename admission.
        if !current() {
            return Ok(false);
        }
        fs::rename(&temporary, &destination)?;
        Ok(true)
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
    fn superseded_or_expired_stages_never_replace_the_latest_snapshot() {
        let folder = super::super::tests::Folder::new();
        let root = folder.0.clone();
        let (staged, reached) = channel();
        let (release, blocked) = channel();
        let deadline = Instant::now() + Duration::from_secs(5);
        let writer = Writer::start(move |line, current| {
            attempt(&root, line, &|| {
                if line == "old" {
                    staged.send(()).unwrap();
                    blocked.recv_timeout(Duration::from_secs(5)).unwrap();
                }
                current()
            })
        })
        .unwrap();
        writer.submit("old".into(), deadline);
        reached.recv_timeout(Duration::from_secs(5)).unwrap();
        writer.submit("new".into(), deadline);
        release.send(()).unwrap();
        writer.wait_delivered(deadline);
        writer.submit("expired".into(), Instant::now());
        writer.wait_delivered(deadline);
        assert_eq!(
            fs::read_to_string(folder.0.join("to_game.json")).unwrap(),
            "new"
        );
        assert!(!folder.0.join("to_game.json.tmp").exists());
    }

    #[test]
    fn a_reader_holding_the_file_stalls_only_the_writer() {
        let (attempted, attempts) = channel();
        let mut locked = true;
        let writer = Writer::start(move |line, current| {
            attempted.send(line.to_owned()).unwrap();
            if std::mem::take(&mut locked) {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            Ok(current())
        })
        .unwrap();
        let wait = Duration::from_secs(5);
        let deadline = Instant::now() + wait;
        writer.submit("old".into(), deadline);
        assert_eq!(attempts.recv_timeout(wait).unwrap(), "old");
        writer.submit("latest".into(), deadline);
        writer.wait_delivered(deadline);
        assert!(!writer.pending());
        assert_eq!(attempts.try_iter().last().unwrap(), "latest");
    }
}
