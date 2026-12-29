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
    use boubou_desktop::{Action, Activity, App, Client, DOCS, Menu, Page, Row, macos};
    use boubou_game_link::macos::{self as host, Action as Command, Status};
    use boubou_runtime::trace::trace;
    use std::{
        ffi::{CString, c_char},
        process::ExitCode,
        sync::{Arc, Mutex, PoisonError, atomic::Ordering, mpsc},
    };

    unsafe extern "C" {
        fn bou_prepare();
        fn bou_installed() -> bool;
        fn bou_paused() -> bool;
        fn bou_pause(paused: bool);
        fn bou_login() -> bool;
        fn bou_toggle_login();
        fn bou_open(url: *const c_char);
        fn bou_reports();
    }

    // Only the latest display value crosses threads. Game Link owns preparation.
    type Display = Result<Status, &'static str>;

    fn snapshot(display: &Display, page: Page, login: bool) -> Menu {
        let mut menu = Menu::desktop(page, login);
        let activity = match display {
            Ok(Status::Ready | Status::Standby | Status::Removed) => return menu,
            Ok(Status::Connected(name)) => {
                menu.clients.push(Client::new(0, name, Activity::Connected));
                return menu;
            }
            Ok(Status::Checking | Status::WaitingForMemory) => {
                menu.preparing(if matches!(display, Ok(Status::Checking)) {
                    Activity::Checking
                } else {
                    Activity::WaitingForMemory
                });
                return menu;
            }
            Ok(Status::Loading) => Activity::Checking,
            Ok(Status::Paused) => {
                menu.details.push(Row::item("Resume", Action::Resume(0)));
                return menu;
            }
            Ok(Status::Download(done, total)) => Activity::Transfer {
                done: *done,
                total: *total,
                paused: false,
            },
            Ok(Status::DiskSpace(space)) => {
                let message = space.map_or_else(
                    || "Free up disk space, then try again.".to_owned(),
                    |space| space.to_string(),
                );
                menu.problem(&message, "", Some("Retry"));
                return menu;
            }
            Ok(Status::ModelFailed) => {
                menu.problem(
                    "Could not prepare the selected models. Try again.",
                    "",
                    Some("Retry"),
                );
                return menu;
            }
            Ok(Status::Interrupted) => {
                menu.problem("The conversation stopped. Try again.", "", Some("Retry"));
                return menu;
            }
            Err(reason) => {
                menu.problem(reason, "", Some("Retry"));
                return menu;
            }
        };
        menu.clients.push(Client::new(0, "", activity));
        menu
    }

    fn retry(actions: &mpsc::Receiver<Command>) -> bool {
        // Claiming the mailbox can fail before the host reads a saved Pause.
        matches!(
            actions
                .iter()
                .find(|a| matches!(a, Command::Start | Command::Quit)),
            Some(Command::Start)
        )
    }

    struct Desktop {
        page: Page,
        display: Arc<Mutex<Display>>,
        commands: mpsc::Sender<Command>,
        background: Option<Background>,
        closed: bool,
    }

    impl Desktop {
        fn start(&mut self, receive: mpsc::Receiver<Command>) {
            let display = self.display.clone();
            let publish =
                move |value| *display.lock().unwrap_or_else(PoisonError::into_inner) = value;
            // SAFETY: these functions read the main bundle and its user defaults.
            if !unsafe { bou_installed() } {
                publish(Err(
                    "Move BouBou to Applications or your own Applications folder, then open it there.",
                ));
                return;
            }
            let (Some(cache), Ok(root)) = (
                dirs::cache_dir(),
                boubou_runtime::models::install::desktop_root(),
            ) else {
                publish(Err("Cannot locate the model cache."));
                return;
            };
            if unsafe { bou_paused() } {
                let _ = self.commands.send(Command::Pause);
                publish(Ok(Status::Paused));
            }
            self.background = Some(Background::start(move |stopped| {
                let runtime = Arc::new(boubou_runtime::Runtime::new(root.parent().unwrap(), false));
                std::thread::scope(|scope| {
                    let api = runtime.clone();
                    scope.spawn(move || {
                        if let Err(error) =
                            boubou_server::local::desktop(&cache.join("boubou"), api, stopped)
                        {
                            trace("local_server_failed", format_args!("{error:#}"));
                        }
                    });
                    while host::run(&runtime, &receive, |status| publish(Ok(status))).is_err() {
                        publish(Err("BouBou stopped answering games."));
                        if !retry(&receive) {
                            break;
                        }
                    }
                    stopped.store(true, Ordering::Release);
                });
            }));
        }
    }

    impl App for Desktop {
        fn rows(&self) -> Vec<Row> {
            // SAFETY: the AppKit main thread reads the login item when More is visible.
            let login = self.page == Page::More && unsafe { bou_login() };
            let display = self.display.lock().unwrap_or_else(PoisonError::into_inner);
            if self.background.is_none()
                && let Err(message) = *display
            {
                return vec![
                    Row::new(boubou_desktop::Kind::Header, "BouBou", "Needs attention"),
                    Row::separator(),
                    Row::new(boubou_desktop::Kind::Text, message, ""),
                    Row::separator(),
                    Row::new(boubou_desktop::Kind::Item, "Quit BouBou", "⌘Q").on(Action::Quit),
                ];
            }
            snapshot(&display, self.page, login).rows()
        }

        fn more(&self) -> Vec<Row> {
            // SAFETY: the login item belongs to the AppKit main thread.
            Menu::desktop(Page::More, unsafe { bou_login() }).rows()
        }

        fn activate(&mut self, action: Action) {
            if !self.rows().iter().any(|row| row.action == Some(action)) {
                return;
            }
            // SAFETY: AppKit dispatches on the main thread. The URL is a static
            // destination, copied before this call returns.
            unsafe {
                match action {
                    Action::Show(page) => self.page = page,
                    Action::Pause(_) | Action::Resume(_) | Action::Retry(_) => {
                        let pause = matches!(action, Action::Pause(_));
                        if self
                            .commands
                            .send(if pause {
                                Command::Pause
                            } else {
                                Command::Start
                            })
                            .is_ok()
                        {
                            bou_pause(pause);
                        }
                    }
                    Action::Login => bou_toggle_login(),
                    Action::Docs => bou_open(CString::new(DOCS).unwrap().as_ptr()),
                    Action::Reports => bou_reports(),
                    Action::Licenses => bou_open(std::ptr::null()),
                    Action::Quit => self.closed = true,
                    _ => {}
                }
            }
        }

        fn back(&mut self) -> bool {
            std::mem::replace(&mut self.page, Page::Home) != Page::Home
        }

        fn quit(&mut self) {
            if self.background.is_some() {
                self.page = Page::Quit;
            } else {
                self.closed = true;
            }
        }

        fn closed(&self) -> bool {
            self.closed
        }

        fn shutdown(&mut self) {
            if let Some(background) = self.background.take() {
                let _ = self.commands.send(Command::Quit);
                background.stop(boubou_server::http::SHUTDOWN_WAIT);
            }
        }
    }

    pub fn main() -> ExitCode {
        // SAFETY: run once before launching any threads.
        unsafe { bou_prepare() };
        let (commands, receive) = mpsc::channel();
        let mut app = Desktop {
            page: Page::Home,
            display: Arc::new(Mutex::new(Ok(Status::Standby))),
            commands,
            background: None,
            closed: false,
        };
        app.start(receive);
        macos::run(&mut app, false);
        app.shutdown();
        ExitCode::SUCCESS
    }

    #[test]
    fn link_rows_keep_typed_failures_and_drop_expired_controls() {
        use boubou_desktop::Kind;
        let rows = |status| snapshot(&Ok(status), Page::Home, false).rows();
        assert_eq!(rows(Status::Ready)[2].kind, Kind::More);
        assert_eq!(
            rows(Status::Connected(" A\tTest\0App ".into()))[2].title,
            "A Test App"
        );
        let progress = rows(Status::Download(12, 30));
        assert_eq!(progress[2].title, "Local App");
        assert_eq!(progress[2].action, Some(Action::Pause(0)));
        let full = boubou_runtime::assets::NoSpace::fixture(1_000_001);
        for (status, cause) in [
            (Status::DiskSpace(Some(full)), "2 MB"),
            (Status::DiskSpace(None), "disk space"),
            (Status::ModelFailed, "prepare"),
            (Status::Interrupted, "conversation stopped"),
        ] {
            let failure = rows(status);
            assert_eq!(failure[0].detail, "Needs attention");
            assert!(failure[2].title.contains(cause));
            assert_eq!(failure[3].action, Some(Action::Retry(0)));
        }
        let home = rows(Status::Standby);
        assert!(!home.iter().any(|row| row.action == progress[2].action));
        let more = snapshot(&Ok(Status::Download(12, 30)), Page::More, true).rows();
        assert!(!more.iter().any(|row| matches!(
            row.action,
            Some(Action::Show(Page::Cancel(_) | Page::Storage))
        )));
    }

    #[test]
    fn an_unread_pause_does_not_disable_retry_or_quit() {
        let (tx, rx) = mpsc::channel();
        for action in [
            Command::Pause,
            Command::Start,
            Command::Pause,
            Command::Quit,
        ] {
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
