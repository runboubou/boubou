//! AppKit owns the main thread. No UI callback waits for a download or a model.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, RecvTimeoutError},
    },
    thread,
    time::Duration,
};

/// Work on its own thread beside the menu, until the app quits.
pub(crate) struct Background {
    stopped: Arc<AtomicBool>,
    /// Disconnects when the work ends, however it ends.
    ended: Mutex<mpsc::Receiver<()>>,
}

impl Background {
    pub(crate) fn start(work: impl FnOnce(&AtomicBool) + Send + 'static) -> Self {
        let stopped = Arc::new(AtomicBool::new(false));
        let (ended, receiver) = mpsc::channel();
        let flag = stopped.clone();
        thread::spawn(move || {
            let _ended = ended;
            work(&flag);
        });
        let ended = Mutex::new(receiver);
        Self { stopped, ended }
    }

    /// Asks the work to stop and waits up to `wait`, so that it cannot hold up quitting.
    /// Returns whether it ended.
    pub(crate) fn stop(&self, wait: Duration) -> bool {
        self.stopped.store(true, Ordering::Release);
        let ended = self.ended.lock().unwrap_or_else(|e| e.into_inner());
        ended.recv_timeout(wait) == Err(RecvTimeoutError::Disconnected)
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod menu {
    use super::Background;
    use boubou_game_link::macos::{self as host, Action, Status};
    use boubou_runtime::{
        activity::{Activity, Listener},
        trace::trace,
    };
    use std::{
        ffi::{CStr, CString, c_char, c_void},
        process::ExitCode,
        sync::{Arc, Mutex, OnceLock, atomic::Ordering, mpsc},
    };

    unsafe extern "C" {
        fn bou_run();
        fn bou_update(state: *const c_char, detail: *const c_char, done: u64, total: u64);
    }

    static EVENTS: OnceLock<mpsc::Sender<Action>> = OnceLock::new();
    /// One shutdown deadline for the local API and game sessions.
    static BACKGROUND: OnceLock<Background> = OnceLock::new();
    /// The current host's activity. It never keeps the Runtime alive.
    static ACTIVITY: Mutex<Option<Activity>> = Mutex::new(None);

    /// Calls `add` with `rows` once per status row, before returning.
    #[unsafe(no_mangle)]
    extern "C" fn bou_activity(
        rows: *mut c_void,
        add: unsafe extern "C" fn(*mut c_void, *const c_char),
    ) -> bool {
        let Some(activity) = ACTIVITY.lock().unwrap().clone() else {
            return false;
        };
        let snapshot = activity.snapshot();
        for row in crate::activity::rows(&snapshot) {
            let row = CString::new(row).unwrap_or_default();
            // SAFETY: `rows` belongs to the caller's `add`, which copies the string.
            unsafe { add(rows, row.as_ptr()) };
        }
        snapshot.listener == Listener::Listening
    }

    // A refusal leaves the listener running. If the command cannot be delivered,
    // dropping the claim also reopens admission.
    #[unsafe(no_mangle)]
    extern "C" fn bou_remove() -> bool {
        let current = ACTIVITY.lock().unwrap();
        let Some(claim) = current.as_ref().and_then(|host| host.maintenance().ok()) else {
            return false;
        };
        EVENTS
            .get()
            .is_some_and(|sender| sender.send(Action::Remove(claim)).is_ok())
    }

    #[unsafe(no_mangle)]
    extern "C" fn bou_action(action: u8) {
        let action = match action {
            b's' => Action::Start,
            b'p' => Action::Pause,
            b'q' => Action::Quit,
            _ => return,
        };
        let quit = matches!(action, Action::Quit);
        if let Some(sender) = EVENTS.get() {
            let _ = sender.send(action);
        }
        if quit && let Some(background) = BACKGROUND.get() {
            // AppKit exits once this returns.
            background.stop(boubou_server::http::SHUTDOWN_WAIT);
        }
    }

    fn show(status: Status) {
        let (state, detail, done, total) = match status {
            Status::Checking => (c"Checking", "", 0, 0),
            Status::Download(done, total) => (c"Preparing", "", done, total),
            Status::Standby => (
                c"Standby",
                "Open an app that uses BouBou. The download starts then.",
                0,
                0,
            ),
            Status::WaitingForMemory => (
                c"Waiting for memory",
                "BouBou will continue when another session finishes.",
                0,
                0,
            ),
            Status::Paused => (c"Paused", "", 0, 0),
            Status::Ready => (c"Ready", "", 0, 0),
            Status::Loading => (c"Connecting", "", 0, 0),
            Status::Connected(ref name) => (c"Connected", name.as_str(), 0, 0),
            Status::DiskSpace(Some(space)) => return attention(&space.to_string()),
            Status::DiskSpace(None) => return attention("Free up disk space, then try again."),
            Status::ModelFailed => {
                return attention("Could not prepare the selected models. Try again.");
            }
            Status::Interrupted => return attention("The conversation stopped. Try again."),
            Status::Removed => (c"Removed", "", 0, 0),
        };
        update(state, detail, done, total);
    }

    fn attention(message: &str) {
        update(c"Needs attention", message, 0, 0);
    }

    fn update(state: &CStr, detail: &str, done: u64, total: u64) {
        let detail = CString::new(detail).unwrap_or_default();
        // SAFETY: AppKit copies both strings before dispatching to the main queue.
        unsafe { bou_update(state.as_ptr(), detail.as_ptr(), done, total) };
    }

    fn retry(actions: &mpsc::Receiver<Action>) -> bool {
        // Claiming the mailbox can fail before the host reads a saved Pause.
        // Keep the local API and the menu alive until Retry or Quit.
        matches!(
            actions
                .iter()
                .find(|a| matches!(a, Action::Start | Action::Quit)),
            Some(Action::Start)
        )
    }

    #[unsafe(no_mangle)]
    extern "C" fn bou_start(paused: bool) {
        let (send, receive) = mpsc::channel();
        if paused {
            let _ = send.send(Action::Pause);
        }
        if EVENTS.set(send).is_err() {
            return;
        }
        let Some(cache) = dirs::cache_dir().map(|dir| dir.join("boubou")) else {
            attention("Cannot locate the model cache.");
            return;
        };
        let Ok(root) = boubou_runtime::models::install::desktop_root() else {
            attention("Cannot locate the model cache.");
            return;
        };
        let background = Background::start(move |stopped| {
            loop {
                let runtime = Arc::new(boubou_runtime::Runtime::new(root.parent().unwrap(), false));
                *ACTIVITY.lock().unwrap() = Some(runtime.activity.clone());
                let remove = std::thread::scope(|scope| {
                    let api = runtime.clone();
                    let cache = &cache;
                    scope.spawn(move || {
                        if let Err(error) =
                            boubou_server::local::desktop(cache, api.clone(), stopped)
                        {
                            api.activity.set_listener(Listener::Failed);
                            trace("local_server_failed", format_args!("{error:#}"));
                        }
                    });
                    let remove = loop {
                        match host::run(&runtime, &receive, show) {
                            Ok(Action::Remove(claim)) => {
                                claim.commit();
                                break true;
                            }
                            Ok(_) => break false,
                            Err(error) => attention(&error.to_string()),
                        }
                        if !retry(&receive) {
                            break false;
                        }
                    };
                    stopped.store(true, Ordering::Release);
                    remove
                });
                if !remove {
                    break;
                }
                // This host is retired even if removal fails.
                *ACTIVITY.lock().unwrap() = None;
                match runtime.remove_desktop_files() {
                    Ok(()) => {
                        show(Status::Removed);
                        break;
                    }
                    Err(error) => attention(&error.to_string()),
                }
                if !retry(&receive) {
                    break;
                }
                stopped.store(false, Ordering::Release);
            }
        });
        let _ = BACKGROUND.set(background);
    }

    pub fn main() -> ExitCode {
        // SAFETY: called once, on the process's main thread.
        unsafe { bou_run() };
        ExitCode::SUCCESS
    }

    #[test]
    fn the_menu_lists_only_the_current_hosts_activity() {
        unsafe extern "C" fn add(rows: *mut c_void, row: *const c_char) {
            // SAFETY: `listed` passes its own vector and `bou_activity` a C string.
            let (rows, row) = unsafe { (&mut *rows.cast::<Vec<String>>(), CStr::from_ptr(row)) };
            rows.push(row.to_str().unwrap().to_owned());
        }
        fn listed() -> Vec<String> {
            let mut rows = Vec::new();
            bou_activity((&raw mut rows).cast(), add);
            rows
        }
        let activity = Activity::default();
        activity.set_listener(Listener::Listening);
        let call = activity
            .admit(
                boubou_runtime::activity::Source::Http,
                Some("Reader".into()),
            )
            .unwrap();
        call.set_connected(true);
        call.set_active(true);
        *ACTIVITY.lock().unwrap() = Some(activity.clone());
        let rows = listed();
        assert!(rows.iter().any(|row| row.contains("Reader")), "{rows:?}");
        assert_eq!(rows, crate::activity::rows(&activity.snapshot()));

        *ACTIVITY.lock().unwrap() = None;
        assert!(listed().is_empty());
    }

    #[test]
    fn an_unread_pause_does_not_disable_retry_or_quit() {
        let (tx, rx) = mpsc::channel();
        for action in [Action::Pause, Action::Start, Action::Pause, Action::Quit] {
            tx.send(action).unwrap();
        }
        drop(tx);
        assert!(retry(&rx));
        assert!(!retry(&rx));
        assert!(!retry(&rx));
    }
}
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub use menu::main;

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn quitting_stops_the_local_server_without_waiting_for_one_that_hangs() {
        // A server that answers requests until the app quits.
        let (serving, answering) = mpsc::channel();
        let server = Background::start(move |stopped| {
            while !stopped.load(Ordering::Acquire) {
                let _ = serving.send(());
                thread::sleep(Duration::from_millis(5));
            }
        });
        answering.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(server.stop(Duration::from_secs(5)));

        let (release, held) = mpsc::channel::<()>();
        let hung = Background::start(move |_| {
            let _ = held.recv();
        });
        let quit = Instant::now();
        assert!(!hung.stop(Duration::from_millis(50)));
        assert!(quit.elapsed() < Duration::from_secs(5));
        drop(release);
    }
}
