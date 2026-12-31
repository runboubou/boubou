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

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod bundle;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod install;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub(crate) use install::apply_update;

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
    use super::{Background, install};
    use crate::activity::Navigation;
    use boubou_desktop::{Action, Activity, App, DOCS, Kind, Menu, Page, Row, macos};
    use boubou_game_link::macos::{self as host, Action as Command, Status};
    use boubou_runtime::{
        activity::{Activity as Host, Listener, Snapshot},
        trace::trace,
    };
    use std::{
        ffi::{CString, c_char},
        process::ExitCode,
        sync::{Arc, Mutex, PoisonError, atomic::Ordering, mpsc},
    };

    unsafe extern "C" {
        fn bou_prepare();
        fn bou_path_error(text: *const c_char);
        fn bou_paused() -> bool;
        fn bou_pause(paused: bool);
        fn bou_login() -> bool;
        fn bou_toggle_login();
        fn bou_open(url: *const c_char);
    }

    fn report(message: &str) {
        // SAFETY: AppKit copies the string and posts the alert on its main queue.
        unsafe { bou_path_error(CString::new(message).unwrap_or_default().as_ptr()) };
    }

    // Only the latest display value crosses threads. Game Link owns preparation.
    type Display = Result<Status, &'static str>;

    struct State {
        display: Display,
        retries: Vec<(u64, String)>,
    }

    impl State {
        fn publish(&mut self, value: Display) {
            match value {
                Ok(Status::Retries(retries)) => self.retries = retries,
                other => {
                    if other.is_err() {
                        self.retries.clear();
                    }
                    self.display = other;
                }
            }
        }
    }

    fn snapshot(host: Snapshot, display: &Display, page: Page, login: bool) -> Menu {
        let setup = match display {
            Ok(Status::Checking | Status::Download(..)) => Some(Activity::Checking),
            Ok(Status::WaitingForMemory) => Some(Activity::WaitingForMemory),
            Ok(Status::Paused) => Some(Activity::Paused),
            _ => None,
        };
        let mut menu = crate::activity::menu(host, page, login, setup);
        let problem = match display {
            Ok(Status::MissingFiles) => "Game files needed".into(),
            Ok(Status::DiskSpace(Some(space))) => space.to_string(),
            Ok(Status::DiskSpace(None)) => "Not enough disk space".into(),
            Ok(Status::ModelFailed) => "Setup failed".into(),
            Ok(Status::Interrupted) => "Conversation stopped".into(),
            Err(reason) => {
                menu.details.push(Row::retry(reason, 0));
                return menu;
            }
            _ => return menu,
        };
        menu.details.push(Row::new(Kind::Text, &problem, ""));
        menu
    }

    struct Desktop {
        navigation: Navigation,
        display: Arc<Mutex<State>>,
        activity: Host,
        commands: mpsc::Sender<Command>,
        restart: Option<mpsc::Sender<()>>,
        background: Option<Background>,
        installed: Option<install::Installed>,
        closed: bool,
    }

    impl Desktop {
        fn new(installed: Option<install::Installed>) -> (Self, mpsc::Receiver<Command>) {
            let (commands, receive) = mpsc::channel();
            let app = Self {
                installed,
                navigation: Navigation::default(),
                display: Arc::new(Mutex::new(State {
                    display: Ok(Status::Standby),
                    retries: Vec::new(),
                })),
                activity: Host::default(),
                commands,
                restart: None,
                background: None,
                closed: false,
            };
            (app, receive)
        }

        fn retry_host(&self, paused: bool) {
            let mut state = self.display.lock().unwrap_or_else(PoisonError::into_inner);
            if state.display.is_err()
                && let Some(restart) = &self.restart
            {
                // A failure after the claim may already have consumed the saved Pause.
                if paused {
                    let _ = self.commands.send(Command::Pause);
                }
                state.display = Ok(if paused {
                    Status::Paused
                } else {
                    Status::Standby
                });
                let _ = restart.send(());
            }
        }

        fn start(&mut self, receive: mpsc::Receiver<Command>) {
            let display = self.display.clone();
            let publish = move |value| {
                display
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .publish(value)
            };
            let Ok(root) = boubou_runtime::models::cache::account_root() else {
                publish(Err("Cannot locate the model cache."));
                return;
            };
            // SAFETY: read application preferences on the main thread.
            if unsafe { bou_paused() } {
                let _ = self.commands.send(Command::Pause);
                publish(Ok(Status::Paused));
            }
            // A failed claim may leave Pause unread. Wait for Retry without draining game commands.
            let (restart, retries) = mpsc::channel();
            self.restart = Some(restart);
            let runtime = Arc::new(boubou_runtime::Runtime::desktop(&root));
            self.activity = runtime.activity.clone();
            self.background = Some(Background::start(move |stopped| {
                std::thread::scope(|scope| {
                    let api = runtime.clone();
                    scope.spawn(move || {
                        if let Err(error) = boubou_server::desktop(&root, api.clone(), stopped) {
                            api.activity.set_listener(Listener::Failed);
                            trace("local_server_failed", format_args!("{error:#}"));
                        }
                    });
                    while host::run(&runtime, &receive, |status| publish(Ok(status))).is_err() {
                        publish(Err("Game Link stopped"));
                        if retries.recv().is_err() {
                            break;
                        }
                    }
                    stopped.store(true, Ordering::Release);
                });
            }));
        }
    }

    impl App for Desktop {
        fn open(&mut self) {
            self.navigation.open(&self.activity.snapshot());
        }

        fn rows(&mut self) -> Vec<Row> {
            // SAFETY: the AppKit main thread reads the login item when More is visible.
            let login = self.navigation.page == Page::More && unsafe { bou_login() };
            let display = self.display.lock().unwrap_or_else(PoisonError::into_inner);
            if self.background.is_none()
                && let Err(message) = display.display
            {
                return vec![
                    Row::new(Kind::Header, "BouBou", "Offline"),
                    Row::separator(),
                    Row::new(Kind::Text, message, ""),
                    Row::separator(),
                    Row::new(Kind::Item, "Quit BouBou", "⌘Q").on(Action::Quit),
                ];
            }
            let mut menu = snapshot(
                self.activity.snapshot(),
                &display.display,
                self.navigation.page,
                login,
            );
            if let Some(app) = &self.installed {
                app.settings(&mut menu);
            }
            self.navigation.rows(menu, &display.retries)
        }

        fn more(&self) -> Vec<Row> {
            // SAFETY: the login item belongs to the AppKit main thread.
            let mut menu = crate::activity::menu(
                self.activity.snapshot(),
                Page::More,
                unsafe { bou_login() },
                None,
            );
            if let Some(app) = &self.installed {
                app.settings(&mut menu);
            }
            menu.rows()
        }

        fn activate(&mut self, action: Action) {
            let Some(action) = crate::activity::current(&self.rows(), action) else {
                return;
            };
            if self.navigation.activate(&self.activity, action) {
                return;
            }
            // SAFETY: AppKit dispatches on the main thread. The URL is a static
            // destination, copied before this call returns.
            unsafe {
                match action {
                    Action::Retry(0) => self.retry_host(bou_paused()),
                    Action::PauseGame | Action::ResumeGame => {
                        let pause = matches!(action, Action::PauseGame);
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
                    Action::Retry(id) => {
                        let _ = self.commands.send(Command::Retry(id));
                    }
                    Action::AddPath => {
                        if let Some(app) = &mut self.installed
                            && let Err(error) = app.add_path()
                        {
                            report(&format!("{error:#}"));
                        }
                        self.navigation.back();
                    }
                    Action::Updates => crate::updates::toggle(),
                    Action::UpdateNow => {
                        if self.activity.maintenance().is_ok() {
                            crate::updates::now(report, crate::unix::BUSY);
                        } else {
                            report(crate::unix::BUSY);
                        }
                    }
                    Action::Login => bou_toggle_login(),
                    Action::Docs => bou_open(CString::new(DOCS).unwrap().as_ptr()),
                    Action::Quit => self.closed = true,
                    _ => {}
                }
            }
        }

        fn back(&mut self) -> bool {
            self.navigation.back()
        }

        fn closed(&self) -> bool {
            self.closed
        }

        fn can_stop(&mut self) -> bool {
            self.activity.maintenance().is_ok_and(|claim| {
                claim.commit();
                true
            })
        }

        fn shutdown(&mut self) {
            if let Some(background) = self.background.take() {
                self.restart = None;
                let _ = self.commands.send(Command::Quit);
                background.stop(boubou_server::SHUTDOWN_WAIT);
            }
        }
    }

    pub fn main() -> ExitCode {
        let args: Vec<_> = std::env::args_os().skip(1).collect();
        // Earlier versions start this one with `--update`. Keep its flags and exit status.
        let mode = if args == ["--install", "--silent"] {
            install::Mode::Silent
        } else if args.first().is_some_and(|arg| arg == "--update") {
            install::Mode::Update {
                stop: args.iter().any(|arg| arg == "--stop"),
                background: args.iter().any(|arg| arg == "--background"),
            }
        } else {
            install::Mode::Open
        };
        // The installer runs the first check. Homebrew runs the other two.
        let check = match args.as_slice() {
            [option] if option == "--setup-check" => Some(install::trial()),
            [option, app] if option == "--activate" => Some(install::activate(app.as_ref())),
            [option] if option == "--stop" => Some(install::stop()),
            _ => None,
        };
        if let Some(result) = check {
            return match result {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    install::report(&e, true);
                    ExitCode::FAILURE
                }
            };
        }
        let updated = args.first().is_some_and(|arg| arg == "--updated");
        let relaunched = updated || args.first().is_some_and(|arg| arg == "--installed");
        let installed = match install::Installed::start(mode, relaunched) {
            Ok(Some(installed)) => installed,
            Ok(None) => return ExitCode::SUCCESS,
            Err(e) => {
                // The updater is waiting to recover. Never hold it up for a modal alert.
                install::report(&e, updated || !matches!(mode, install::Mode::Open));
                let deferred = match mode {
                    install::Mode::Update { .. } => install::deferred(&e),
                    _ => e.is::<crate::unix::Busy>(),
                };
                return if deferred {
                    ExitCode::from(2)
                } else {
                    ExitCode::FAILURE
                };
            }
        };
        // SAFETY: run once before launching any threads.
        unsafe { bou_prepare() };
        installed.start_updates();
        let (mut app, receive) = Desktop::new(Some(installed));
        app.start(receive);
        macos::run(&mut app, false);
        app.shutdown();
        ExitCode::SUCCESS
    }

    #[test]
    fn link_rows_keep_typed_failures_and_drop_expired_controls() {
        use boubou_runtime::activity::{Phase, Source};
        let host = Host::default();
        host.set_listener(Listener::Listening);
        let rows = |status| snapshot(host.snapshot(), &Ok(status), Page::Home, false).rows();
        assert_eq!(rows(Status::Ready)[2].kind, Kind::More);
        let game = host.admit(Source::Game, None).unwrap();
        game.set_phase(Phase::Downloading(12, 30));
        let progress = rows(Status::Download(12, 30));
        assert_eq!(progress[2].title, "Local App");
        assert!(progress[2].action.is_none());
        assert_eq!(progress[2].detail, "12 / 30 B");
        game.retire();
        assert_eq!(rows(Status::Connected("old".into()))[2].kind, Kind::More);
        let full = boubou_runtime::models::cache::NoSpace::fixture(1_000_001);
        for (status, cause) in [
            (Status::MissingFiles, "Game files needed"),
            (Status::DiskSpace(Some(full)), "2 MB"),
            (Status::DiskSpace(None), "disk space"),
            (Status::ModelFailed, "Setup failed"),
            (Status::Interrupted, "Conversation stopped"),
        ] {
            let failure = rows(status);
            assert_eq!(failure[0].detail, "Ready");
            assert!(failure[2].title.contains(cause));
            assert_eq!(failure[2].action, None);
        }
        assert_eq!(rows(Status::Standby)[2].kind, Kind::More);
        let more = snapshot(
            host.snapshot(),
            &Ok(Status::Download(12, 30)),
            Page::More,
            true,
        )
        .rows();
        assert!(!more.iter().any(|row| matches!(
            row.action,
            Some(Action::Show(Page::Cancel(_) | Page::Storage))
        )));
    }

    #[test]
    fn retry_follows_the_failed_binding_while_a_different_game_is_playing() {
        let (mut app, receive) = Desktop::new(None);
        let display = app.display.clone();
        let game = app
            .activity
            .admit(boubou_runtime::activity::Source::Game, Some("Game".into()))
            .unwrap();
        game.set_connected(true);
        let publish = |status| display.lock().unwrap().publish(status);
        publish(Ok(Status::Retries(vec![
            (2, "Mod".into()),
            (7, "Mod".into()),
        ])));
        publish(Ok(Status::Connected("Game".into())));
        let rows = app.rows();
        assert_eq!(rows[2].kind, Kind::Connected);
        assert_ne!(rows[3].title, rows[4].title);
        assert_eq!(rows[3].action, Some(Action::Retry(2)));
        assert_eq!(rows[4].action, Some(Action::Retry(7)));
        publish(Ok(Status::Retries(vec![(7, "Mod".into())])));
        app.activate(rows[3].action.unwrap());
        app.activate(rows[4].action.unwrap());
        assert!(matches!(receive.try_recv(), Ok(Command::Retry(7))));
        assert!(receive.try_recv().is_err());
        publish(Err("Game Link stopped"));
        let state = display.lock().unwrap();
        assert!(state.retries.is_empty());
        let menu = snapshot(app.activity.snapshot(), &state.display, Page::Home, false);
        assert_eq!(menu.rows()[3].action, Some(Action::Retry(0)));
    }

    #[test]
    fn retrying_the_host_preserves_pause_and_only_wakes_one_attempt() {
        let (mut app, game) = Desktop::new(None);
        let (restart, attempts) = mpsc::channel();
        app.restart = Some(restart);
        app.background = Some(Background::start(|_| {}));
        for (saved, unread) in [(true, true), (true, false), (false, false)] {
            if unread {
                app.commands.send(Command::Pause).unwrap();
            }
            app.display
                .lock()
                .unwrap()
                .publish(Err("Game Link stopped"));
            app.retry_host(saved);
            app.retry_host(saved);
            assert_eq!(attempts.try_iter().count(), 1);
            assert_eq!(
                matches!(app.display.lock().unwrap().display, Ok(Status::Paused)),
                saved
            );
            let pending: Vec<_> = game.try_iter().collect();
            assert_eq!(!pending.is_empty(), saved);
            assert!(pending.iter().all(|c| matches!(c, Command::Pause)));
        }
        app.shutdown();
        assert!(matches!(game.try_recv(), Ok(Command::Quit)));
        assert!(matches!(
            attempts.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        ));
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
