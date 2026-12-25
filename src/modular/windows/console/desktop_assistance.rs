//! Action assistance for the game that the desktop app answers: when its files are prepared, when
//! the model is asked for or given up, and what the menu can say about it. Only `Actions` needs
//! Windows.

#[cfg(windows)]
use crate::shared::link::Game;
#[cfg(windows)]
use crate::windows::log::{Event, note};
#[cfg(windows)]
use crate::windows::runner::{self, Owner};
use crate::windows::verify::NoSpace;
#[cfg(windows)]
use crate::windows::verify::prepare;
use anyhow::Result;
#[cfg(windows)]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};

/// The game, as the link sees it.
pub(super) trait Assisted {
    /// Whether assistance is on. `None` unless the game has asked for it, is not paused and has
    /// answered the newest welcome.
    fn assistance(&self) -> Option<bool>;
    /// Whether a request still waits for the runner's answer.
    fn assistance_pending(&self) -> bool;
    /// Asks the runner to load or free the model. False if that is not possible now, for example
    /// because the chat is busy, so ask again.
    fn configure_assistance(&mut self, enable: bool) -> bool;
    /// Takes assistance from the game at once, and drops a request that has not gone out yet.
    fn withdraw_assistance(&mut self);
}

/// The runner that the game talks to. One good check permits one request for the model, in the
/// session that the check began in.
pub(super) trait Checks {
    /// The number of the open session. No two sessions of this process share one.
    fn session(&self) -> Option<u64>;
    /// A job that checks the files and downloads what is missing. It reports how many bytes it
    /// has, of how many.
    fn prepare(
        &mut self,
        progress: impl Fn(u64, u64) + Send + 'static,
    ) -> Result<impl FnOnce() -> Result<()> + Send + 'static>;
    /// Revokes the permission. A job that still runs ends by itself, but a silent connection can
    /// hold it for half a minute.
    fn cancel(&mut self);
}

/// Why a game that asked for action assistance only chats.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ActionsOff {
    NoSpace(NoSpace),
    /// The files could not be downloaded or checked.
    Files,
    /// The runner could not load the model, or lost it.
    Model,
}

/// Keeps only the cause that the error's type proves, because its text can hold private paths.
impl From<anyhow::Error> for ActionsOff {
    fn from(error: anyhow::Error) -> Self {
        match error.downcast_ref::<NoSpace>() {
            Some(space) => Self::NoSpace(*space),
            None => Self::Files,
        }
    }
}

/// What the menu can say.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Status {
    /// Checks the files or loads the model.
    Preparing,
    Downloading {
        done: u64,
        total: u64,
    },
    /// Waits for **Try again** or the next session.
    Failed(ActionsOff),
}

impl Status {
    /// The rows in the menu: what happens, or what is wrong and the one thing to do about it.
    pub(crate) fn lines(self) -> Vec<String> {
        let megabytes = |bytes: u64| bytes / 1_000_000;
        let advice = match self {
            Self::Preparing => return vec!["Preparing actions".into()],
            Self::Downloading { done, total } => {
                let (done, total) = (megabytes(done), megabytes(total));
                return vec![format!("Downloading actions: {done} of {total} MB")];
            }
            Self::Failed(ActionsOff::NoSpace(space)) => {
                return vec![
                    "Chat only. The drive is too full.".into(),
                    space.to_string(),
                ];
            }
            Self::Failed(ActionsOff::Files) => [
                "Chat only. BouBou could not get its action files.",
                "Check your internet connection, then try again.",
            ],
            Self::Failed(ActionsOff::Model) => [
                "Chat only. BouBou could not load its action model.",
                "Close other apps to free memory, then try again.",
            ],
        };
        advice.map(String::from).into()
    }

    /// Whether the menu offers **Try again**.
    pub(crate) fn can_retry(self) -> bool {
        matches!(self, Self::Failed(_))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Stage {
    /// Nothing is permitted.
    #[default]
    Waiting,
    /// `job` works for the current session.
    Preparing,
    /// The files are good, but the chat is busy.
    Verified,
    Requested,
    On,
    Failed(ActionsOff),
    /// Turned off, but the runner may still hold the model.
    Releasing,
}

struct Job {
    thread: JoinHandle<Result<()>>,
    progress: Arc<Mutex<(u64, u64)>>,
}

/// Keep one for the whole process: its last job can outlive the runner, and two jobs would fight
/// over the files. Dropping it does not wait for the job.
#[derive(Default)]
pub(super) struct Assistance {
    session: Option<u64>,
    stage: Stage,
    /// The next job starts only after this one has ended, even if nobody wants its result.
    job: Option<Job>,
}

impl Assistance {
    /// Runs after each pass of the game. `on` is the person's choice.
    pub(super) fn tick(&mut self, game: &mut impl Assisted, runner: &mut impl Checks, on: bool) {
        let session = runner.session();
        if self.session != session {
            // The last permission and request have ended with their session.
            self.session = session;
            self.stage = Stage::Waiting;
        }
        if !on {
            self.stage = match self.stage {
                Stage::Requested | Stage::On => {
                    // Also takes back a request that still waits in the link. Without its
                    // permission the runner would refuse it, and that ends the session.
                    game.withdraw_assistance();
                    Stage::Releasing
                }
                Stage::Releasing => Stage::Releasing,
                _ => Stage::Waiting,
            };
            runner.cancel();
        }
        if let Some(job) = self.job.take_if(|job| job.thread.is_finished()) {
            let result = job.thread.join();
            // In any other stage, nobody waits for this result.
            if self.stage == Stage::Preparing {
                self.stage = match result {
                    Ok(Ok(())) => Stage::Verified,
                    Ok(Err(error)) => Stage::Failed(error.into()),
                    Err(_) => Stage::Failed(ActionsOff::Files),
                };
            }
        }
        match self.stage {
            Stage::Waiting if on && self.job.is_none() && game.assistance() == Some(false) => {
                self.stage = match start(runner) {
                    Ok(job) => {
                        self.job = Some(job);
                        Stage::Preparing
                    }
                    Err(error) => Stage::Failed(error.into()),
                };
            }
            Stage::Verified if game.configure_assistance(true) => self.stage = Stage::Requested,
            Stage::Requested | Stage::On => match game.assistance() {
                Some(true) => self.stage = Stage::On,
                Some(false) if !game.assistance_pending() => {
                    self.stage = Stage::Failed(ActionsOff::Model);
                }
                _ => {}
            },
            Stage::Releasing if game.configure_assistance(false) => self.stage = Stage::Waiting,
            _ => {}
        }
    }

    /// **Try again** in the menu. A click that comes too late changes nothing.
    pub(super) fn retry(&mut self) {
        if matches!(self.stage, Stage::Failed(_)) {
            self.stage = Stage::Waiting;
        }
    }

    /// `None` if there is nothing to say: assistance is on, turned off, not asked for or not
    /// started yet.
    pub(super) fn status(&self) -> Option<Status> {
        match (self.stage, &self.job) {
            (Stage::Preparing, Some(job)) => {
                let (done, total) = *job.progress.lock().unwrap_or_else(PoisonError::into_inner);
                // Nothing is reported before the download, and it ends with another check.
                Some(if done < total {
                    Status::Downloading { done, total }
                } else {
                    Status::Preparing
                })
            }
            (Stage::Verified | Stage::Requested, _) => Some(Status::Preparing),
            (Stage::Failed(why), _) => Some(Status::Failed(why)),
            _ => None,
        }
    }
}

/// Action assistance in the desktop app. Keep one for the whole process, as its `Assistance`.
#[cfg(windows)]
pub(crate) struct Actions {
    /// Holds one folder for each revision of the files.
    folder: std::path::PathBuf,
    allowed: &'static AtomicBool,
    retry: &'static AtomicBool,
    menu: &'static Mutex<Option<Status>>,
    assistance: Assistance,
}

#[cfg(windows)]
impl Actions {
    /// The files go below `folder`. `allowed` is the person's choice, which may change any time.
    /// They set `retry` to try again after a failure. `menu` gets what the menu can say about the
    /// connected game. It is out of date while no game is.
    #[allow(dead_code)] // Called only by the desktop app.
    pub(crate) fn new(
        folder: std::path::PathBuf,
        allowed: &'static AtomicBool,
        retry: &'static AtomicBool,
        menu: &'static Mutex<Option<Status>>,
    ) -> Self {
        Self {
            folder,
            allowed,
            retry,
            menu,
            assistance: Assistance::default(),
        }
    }

    /// The owner of the next runner, which has to know the folder before it starts.
    pub(super) fn owner(&self) -> Owner {
        Owner::with_decision_model(prepare::folder(&self.folder, &runner::pinned().revision))
    }

    /// Runs after each pass of the game that has the runner.
    pub(super) fn tick(&mut self, game: &mut Game, runner: &mut Owner) {
        let on = self.allowed.load(Ordering::Acquire);
        if self.retry.swap(false, Ordering::AcqRel) {
            self.assistance.retry();
        }
        self.assistance.tick(game, runner, on);
        let status = self.assistance.status();
        let before = std::mem::replace(
            &mut *self.menu.lock().unwrap_or_else(PoisonError::into_inner),
            status,
        );
        if let Some(Status::Failed(why)) = status.filter(|_| before != status) {
            note(Event::ActionsOff(why));
        }
    }
}

#[cfg(windows)]
impl Assisted for Game {
    fn assistance(&self) -> Option<bool> {
        self.assistance()
    }

    fn assistance_pending(&self) -> bool {
        self.assistance_pending()
    }

    fn configure_assistance(&mut self, enable: bool) -> bool {
        self.configure_assistance(enable)
    }

    fn withdraw_assistance(&mut self) {
        self.withdraw_assistance();
    }
}

#[cfg(windows)]
impl Checks for Owner {
    fn session(&self) -> Option<u64> {
        self.session()
    }

    fn prepare(
        &mut self,
        progress: impl Fn(u64, u64) + Send + 'static,
    ) -> Result<impl FnOnce() -> Result<()> + Send + 'static> {
        self.prepare_decision(false, progress)
    }

    fn cancel(&mut self) {
        self.cancel_decision_check();
    }
}

fn start(runner: &mut impl Checks) -> Result<Job> {
    // Each job gets its own, since a cancelled one can still report once.
    let progress = Arc::new(Mutex::new((0, 0)));
    let seen = Arc::clone(&progress);
    let job = runner.prepare(move |done, total| {
        *seen.lock().unwrap_or_else(PoisonError::into_inner) = (done, total);
    })?;
    let thread = thread::Builder::new()
        .name("decision files".into())
        .spawn(job)?;
    Ok(Job { thread, progress })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_menu_says_how_far_a_download_is_or_what_to_do() {
        let (done, total) = (1_999_999, 597_000_000);
        for (status, lines) in [
            (Status::Preparing, vec!["Preparing actions"]),
            (
                Status::Downloading { done, total },
                vec!["Downloading actions: 1 of 597 MB"],
            ),
            (
                Status::Failed(ActionsOff::NoSpace(NoSpace(1_000_001))),
                vec![
                    "Chat only. The drive is too full.",
                    "Free up 2 MB and try again.",
                ],
            ),
            (
                Status::Failed(ActionsOff::Files),
                vec![
                    "Chat only. BouBou could not get its action files.",
                    "Check your internet connection, then try again.",
                ],
            ),
            (
                Status::Failed(ActionsOff::Model),
                vec![
                    "Chat only. BouBou could not load its action model.",
                    "Close other apps to free memory, then try again.",
                ],
            ),
        ] {
            assert_eq!(status.lines(), lines);
            assert_eq!(status.can_retry(), lines.len() == 2);
        }
    }

    use anyhow::{Context, anyhow, ensure};
    use std::mem;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{self, Sender};
    use std::time::{Duration, Instant};

    /// A request that the runner has not answered.
    #[derive(Clone, Copy, Debug, PartialEq)]
    struct Request {
        enable: bool,
        /// The runner has it.
        sent: bool,
    }

    /// The link of a game that has asked for assistance.
    #[derive(Default)]
    struct Game {
        paused: bool,
        /// A reply is on its way.
        busy: bool,
        request: Option<Request>,
        assisted: bool,
    }

    impl Assisted for Game {
        fn assistance(&self) -> Option<bool> {
            (!self.paused).then_some(self.assisted)
        }

        fn assistance_pending(&self) -> bool {
            self.request.is_some()
        }

        fn configure_assistance(&mut self, enable: bool) -> bool {
            let idle = !self.busy && self.request.is_none();
            let asks = idle && (!enable || self.assistance() == Some(false));
            if asks {
                let sent = false;
                self.request = Some(Request { enable, sent });
            }
            asks
        }

        fn withdraw_assistance(&mut self) {
            assert!(self.assisted || self.request.is_some(), "nothing to take");
            self.assisted = false;
            // What the runner answers no longer counts.
            self.request = self.request.filter(|request| request.sent);
            self.request = self.request.map(|request| Request {
                enable: false,
                ..request
            });
        }
    }

    /// After this long, a test fails. A job gives up too, so that nothing hangs.
    const PATIENCE: Duration = Duration::from_secs(10);

    /// What a job does next.
    enum Order {
        Report(u64, u64),
        End(Result<()>),
        Panic,
    }

    /// Gives permissions like the runner's owner.
    #[derive(Default)]
    struct Runner {
        session: u64,
        /// The session is over, and no other has begun.
        gone: bool,
        permission: Option<Arc<AtomicBool>>,
        jobs: Vec<Sender<Order>>,
        refuses: bool,
        /// It still loads the model.
        slow: bool,
        /// It cannot load the model.
        small: bool,
        loaded: bool,
    }

    impl Checks for Runner {
        fn session(&self) -> Option<u64> {
            (!self.gone).then_some(self.session)
        }

        fn prepare(
            &mut self,
            progress: impl Fn(u64, u64) + Send + 'static,
        ) -> Result<impl FnOnce() -> Result<()> + Send + 'static> {
            ensure!(!mem::take(&mut self.refuses), "No decision folder.");
            let permission = Arc::downgrade(self.permission.insert(Arc::default()));
            let (job, orders) = mpsc::channel();
            self.jobs.push(job);
            Ok(move || {
                loop {
                    match orders.recv_timeout(PATIENCE)? {
                        Order::Report(done, total) => progress(done, total),
                        Order::End(result) => {
                            result?;
                            let permission = permission.upgrade().context("Cancelled.")?;
                            permission.store(true, Ordering::Release);
                            return Ok(());
                        }
                        Order::Panic => panic!("expected by this test"),
                    }
                }
            })
        }

        fn cancel(&mut self) {
            self.permission = None;
        }
    }

    /// How far assistance has come.
    #[derive(Clone, Copy, Debug, PartialEq, PartialOrd)]
    enum Moment {
        Downloading,
        /// The job has ended, but nobody has looked yet.
        Ended,
        /// The chat is busy.
        Verified,
        /// The request waits in the link.
        Requested,
        Loading,
        On,
    }

    const MOMENTS: [Moment; 6] = [
        Moment::Downloading,
        Moment::Ended,
        Moment::Verified,
        Moment::Requested,
        Moment::Loading,
        Moment::On,
    ];

    const HALF: Option<Status> = Some(Status::Downloading { done: 5, total: 10 });

    struct Desk {
        assistance: Assistance,
        game: Game,
        runner: Runner,
        on: bool,
    }

    impl Desk {
        fn new() -> Self {
            Self {
                assistance: Assistance::default(),
                game: Game::default(),
                runner: Runner::default(),
                on: true,
            }
        }

        fn at(moment: Moment) -> Self {
            let mut desk = Self::new();
            desk.pass();
            desk.order(Order::Report(5, 10));
            desk.until(|desk| desk.assistance.status() == HALF);
            if moment >= Moment::Ended {
                desk.order(Order::End(Ok(())));
                wait(|| {
                    let job = desk.assistance.job.as_ref();
                    job.unwrap().thread.is_finished()
                });
            }
            if moment >= Moment::Verified {
                desk.game.busy = true;
                desk.pass();
            }
            if moment >= Moment::Requested {
                desk.game.busy = false;
                desk.pass();
            }
            if moment >= Moment::Loading {
                desk.runner.slow = true;
                desk.pass();
            }
            if moment >= Moment::On {
                desk.runner.slow = false;
                desk.pass();
            }
            desk
        }

        /// One pass of the link: the runner answers a request, or gets it.
        fn pass(&mut self) {
            match self.game.request {
                Some(Request { enable, sent: true }) if !self.runner.slow => {
                    self.game.assisted = enable && self.runner.loaded;
                    self.game.request = None;
                }
                Some(Request {
                    enable,
                    sent: false,
                }) => {
                    let permission = self.runner.permission.take();
                    let permitted = permission.is_some_and(|ready| ready.load(Ordering::Acquire));
                    assert!(permitted || !enable, "this request ends the session");
                    self.runner.loaded = enable && !self.runner.small;
                    self.game.request = Some(Request { enable, sent: true });
                }
                _ => {}
            }
            self.assistance
                .tick(&mut self.game, &mut self.runner, self.on);
        }

        fn passes(&mut self) {
            for _ in 0..4 {
                self.pass();
            }
        }

        fn until(&mut self, done: impl Fn(&Self) -> bool) {
            wait(|| {
                self.pass();
                done(self)
            });
        }

        fn order(&self, order: Order) {
            self.runner.jobs.last().unwrap().send(order).unwrap();
        }

        /// The game says hello again, or another one does.
        fn reconnect(&mut self) {
            self.game = Game::default();
            self.runner.session += 1;
            self.runner.cancel();
            (self.runner.slow, self.runner.loaded) = (false, false);
        }

        /// Job number `job` is new, and leads to assistance.
        fn succeeds(&mut self, job: usize) {
            self.until(|desk| desk.runner.jobs.len() == job);
            assert_eq!(self.assistance.status(), Some(Status::Preparing));
            assert!(!self.runner.loaded);
            self.order(Order::End(Ok(())));
            self.until(|desk| desk.game.assisted);
            self.passes();
            assert_eq!(self.assistance.status(), None);
            assert_eq!(self.runner.jobs.len(), job);
        }
    }

    /// Waits for what a job's thread does.
    fn wait(mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + PATIENCE;
        while !done() {
            assert!(Instant::now() < deadline, "nothing more happens");
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn a_good_check_leads_to_one_request_once_the_chat_is_idle() {
        let mut desk = Desk::new();
        desk.game.paused = true;
        desk.passes();
        assert!(desk.runner.jobs.is_empty(), "the game has not asked yet");
        assert_eq!(desk.assistance.status(), None);
        desk.game.paused = false;
        desk.succeeds(1);

        let preparing = Some(Status::Preparing);
        for (moment, status, request) in [
            (Moment::Downloading, HALF, None),
            (Moment::Verified, preparing, None),
            (Moment::Requested, preparing, Some(false)),
            (Moment::Loading, preparing, Some(true)),
            (Moment::On, None, None),
        ] {
            let mut desk = Desk::at(moment);
            assert_eq!(desk.assistance.status(), status, "{moment:?}");
            let asked = request.map(|sent| Request { enable: true, sent });
            assert_eq!(desk.game.request, asked, "{moment:?}");
            // Neither a click that comes too late nor a pause changes anything.
            desk.assistance.retry();
            desk.game.paused = true;
            desk.passes();
            assert_eq!(desk.assistance.status(), status, "{moment:?}");
            assert_eq!(desk.runner.jobs.len(), 1, "{moment:?}");
        }

        let mut desk = Desk::at(Moment::Downloading);
        desk.order(Order::Report(10, 10));
        desk.until(|desk| desk.assistance.status() == preparing);
    }

    #[test]
    fn turning_it_off_works_at_every_moment() {
        for moment in MOMENTS {
            for paused in [false, true] {
                let mut desk = Desk::at(moment);
                desk.game.busy = true;
                desk.game.paused = paused;
                desk.on = false;
                // Before the link sends a request that still waits there.
                desk.assistance
                    .tick(&mut desk.game, &mut desk.runner, false);
                // A click on **Try again** does not stop the release.
                desk.assistance.retry();
                assert!(!desk.game.assisted, "{moment:?}");
                assert!(desk.runner.permission.is_none(), "{moment:?}");
                assert_eq!(desk.assistance.status(), None, "{moment:?}");
                desk.runner.slow = false;
                desk.passes();
                let asked = moment >= Moment::Loading;
                assert_eq!(desk.runner.loaded, asked, "{moment:?}: the chat is busy");
                desk.game.busy = false;
                desk.passes();
                assert!(!desk.runner.loaded, "{moment:?}");
                assert_eq!(desk.runner.jobs.len(), 1, "{moment:?}");

                desk.game.paused = false;
                desk.on = true;
                if moment == Moment::Downloading {
                    desk.passes();
                    assert_eq!(desk.runner.jobs.len(), 1, "the old job has the files");
                    desk.order(Order::End(Ok(())));
                }
                desk.succeeds(2);
            }
        }
    }

    #[test]
    fn a_new_session_starts_over_without_the_old_result() {
        for moment in MOMENTS {
            let mut desk = Desk::at(moment);
            desk.reconnect();
            (desk.runner.gone, desk.game.paused) = (true, true);
            desk.pass();
            assert_eq!(desk.assistance.status(), None, "{moment:?}");
            (desk.runner.gone, desk.game.paused) = (false, false);
            if moment == Moment::Downloading {
                desk.passes();
                assert_eq!(desk.assistance.status(), None);
                assert_eq!(desk.runner.jobs.len(), 1, "the old job has the files");
                desk.order(Order::End(Err(anyhow!("No connection."))));
            }
            desk.succeeds(2);
        }
    }

    #[test]
    fn a_failure_waits_for_another_try_or_a_new_session() {
        const SPACE: NoSpace = NoSpace(312_000_000);
        type Fail = fn(&mut Desk);
        let cases: [(ActionsOff, Fail); 6] = [
            (ActionsOff::NoSpace(SPACE), |desk| {
                let error = anyhow!(SPACE).context("Cannot download.");
                desk.order(Order::End(Err(error)));
            }),
            (ActionsOff::Files, |desk| {
                desk.order(Order::End(Err(anyhow!("No connection."))));
            }),
            (ActionsOff::Files, |desk| desk.order(Order::Panic)),
            (ActionsOff::Files, |desk| {
                desk.order(Order::End(Err(anyhow!("Late."))));
                desk.reconnect();
                desk.runner.refuses = true;
            }),
            (ActionsOff::Model, |desk| {
                desk.runner.small = true;
                desk.order(Order::End(Ok(())));
            }),
            (ActionsOff::Model, |desk| {
                desk.order(Order::End(Ok(())));
                desk.until(|desk| desk.game.assisted);
                desk.pass();
                desk.game.assisted = false;
                desk.runner.loaded = false;
            }),
        ];
        for (why, fail) in cases {
            for retry in [false, true] {
                let mut desk = Desk::at(Moment::Downloading);
                fail(&mut desk);
                desk.until(|desk| desk.assistance.status() == Some(Status::Failed(why)));
                desk.passes();
                assert_eq!(desk.assistance.status(), Some(Status::Failed(why)));
                assert_eq!(desk.runner.jobs.len(), 1, "{why:?}");
                desk.runner.small = false;
                if retry {
                    desk.assistance.retry();
                } else {
                    desk.reconnect();
                }
                desk.succeeds(2);
            }
        }
    }
}
