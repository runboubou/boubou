//! Prepares the runner that the desktop app downloads: checks the PC, gets the missing files and
//! tries one silent reply. The person can pause it, and a game that waits hears why.

use super::desktop_state::State;
use super::desktop_trouble::{ATTENTION, Trouble};
use crate::gaps::Stats;
use crate::windows::log::{Event, note};
use crate::windows::playback::PlaybackError;
use crate::windows::turn::{Conversation, Runner, Sink};
use anyhow::{Context, Result, anyhow, ensure};
use std::fs;
use std::mem;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// How long Quit waits for a cancelled step. A runner is gone after three seconds. A silent
/// connection can take longer, but a later launch continues any download.
const QUIT_WAIT: Duration = Duration::from_secs(5);

/// How far the setup is, for the menu and the window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Setup {
    /// Checks the PC.
    Checking,
    /// BouBou can run here, but no app has asked for it yet, so it has downloaded nothing.
    Standby,
    CheckingFiles,
    Downloading {
        done: u64,
        total: u64,
    },
    /// Tries one reply, without a microphone or sound.
    Testing,
    Paused,
    Ready,
}

#[allow(dead_code)] // Called only by the desktop app.
impl Setup {
    /// Beside BouBou's name.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Checking | Self::CheckingFiles => "Checking",
            Self::Standby => "Standby",
            Self::Downloading { .. } => "Preparing",
            Self::Testing => "Testing",
            Self::Paused => "Paused",
            Self::Ready => "Ready",
        }
    }

    /// The row below it.
    pub(crate) fn line(self) -> Option<String> {
        match self {
            Self::Downloading { done, total } => {
                Some(format!("Downloading: {}", progress(done, total)))
            }
            Self::Paused => Some("Your progress is saved.".into()),
            _ => None,
        }
    }

    /// What the person can do about it, in the menu and in the window.
    pub(crate) fn action(self) -> Option<(Action, &'static str)> {
        match self {
            Self::Paused => Some((Action::Resume, "Resume")),
            Self::Standby | Self::Ready => None,
            _ => Some((Action::Pause, "Pause")),
        }
    }

    fn heading(self) -> &'static str {
        match self {
            Self::Checking => "Checking your computer",
            Self::Standby => "BouBou is installed.",
            Self::CheckingFiles => "Checking files",
            Self::Downloading { .. } => "Getting ready",
            Self::Testing => "Trying a local reply",
            Self::Paused => "Paused",
            Self::Ready => "BouBou is ready.",
        }
    }
}

/// How far a download is, in the unit of its total.
pub(super) fn progress(done: u64, total: u64) -> String {
    let megabytes = total.div_ceil(1_000_000);
    if megabytes < 1000 {
        return format!("{} of {megabytes} MB", done / 1_000_000);
    }
    format!("{:.1} of {:.1} GB", done as f64 / 1e9, total as f64 / 1e9)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    Pause,
    Resume,
    TryAgain,
}

#[allow(dead_code)] // Called only by the desktop app.
impl Action {
    /// Whether this choice leaves the setup paused, also if it is already. One that ended before
    /// the choice must not start paused the next time.
    pub(crate) fn pauses(self, setup: Option<Setup>) -> bool {
        self == Self::Pause && setup.is_some_and(|setup| setup.action().is_some())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Bar {
    #[default]
    Hidden,
    /// Nobody can tell how long it takes.
    Busy,
    Percent(u8),
}

/// What the window shows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Page {
    /// The graphics card, once it is known.
    pub(crate) card: String,
    pub(crate) heading: &'static str,
    pub(crate) detail: String,
    pub(crate) bar: Bar,
    pub(crate) amount: String,
    /// Whether it offers Start with Windows.
    pub(crate) startup: bool,
    pub(crate) action: Option<(Action, &'static str)>,
    /// Nothing is left to prepare. A window that showed how far that was soon closes by itself.
    pub(crate) done: bool,
}

#[allow(dead_code)] // Called only by the desktop app.
impl Page {
    /// As in the menu, a trouble hides everything else, and a connected app comes after the setup.
    pub(crate) fn new(
        trouble: Option<Trouble>,
        setup: Option<Setup>,
        state: Option<&State>,
        card: Option<String>,
    ) -> Self {
        let mut page = Self {
            card: card.unwrap_or_default(),
            ..Self::default()
        };
        if let Some(trouble) = trouble {
            page.heading = ATTENTION;
            page.detail = format!("{}\n{}", trouble.cause(), trouble.advice());
            page.action = trouble.retry().map(|retry| (Action::TryAgain, retry));
            return page;
        }
        let unfinished = setup.filter(|&setup| setup != Setup::Ready);
        if let (None, Some(setup)) = (state, unfinished) {
            page.heading = setup.heading();
            page.detail = "You can keep using your computer.".into();
            page.bar = Bar::Busy;
            page.startup = setup != Setup::Testing;
            page.action = setup.action();
            match setup {
                Setup::Downloading { done, total } => {
                    let percent = (done.saturating_mul(100) / total.max(1)).min(100) as u8;
                    page.bar = Bar::Percent(percent);
                    page.amount = progress(done, total);
                }
                Setup::Standby => {
                    page.bar = Bar::Hidden;
                    page.detail = "Open an app that uses BouBou. The download starts then.".into();
                }
                Setup::Testing => page.detail = "Sound and microphone are off.".into(),
                Setup::Paused => {
                    page.bar = Bar::Hidden;
                    page.detail = setup.line().unwrap_or_default();
                }
                _ => {}
            }
            return page;
        }
        page.done = true;
        let (heading, detail) = match (state, setup) {
            (Some(State::Connected(app, ..)), _) => (
                "Connected",
                app.as_deref().unwrap_or("An app is using BouBou."),
            ),
            (Some(State::Preparing), _) => ("Preparing", "BouBou is loading for your app."),
            (None, Some(setup)) => (
                setup.heading(),
                "Go back to your app. You can reopen BouBou from the Start menu.",
            ),
            // This launch had nothing to prepare.
            (None, None) => (
                "BouBou is running.",
                "You can reopen it from the Start menu.",
            ),
        };
        page.heading = heading;
        page.detail = detail.into();
        page
    }
}

/// What the menu and the setup share.
#[derive(Clone, Copy)]
pub(crate) struct Controls {
    /// The person's choice, which may change any time.
    pub(crate) paused: &'static AtomicBool,
    pub(crate) menu: &'static Mutex<Option<Setup>>,
    /// Whether the runner was complete and had replied when this was last known.
    pub(crate) complete: &'static AtomicBool,
    /// Why the setup failed. Clearing it tries again.
    pub(crate) trouble: &'static Mutex<Option<Trouble>>,
    /// The graphics card that the setup found, also one that it refuses.
    #[allow(dead_code)] // Read only on Windows.
    pub(crate) card: &'static Mutex<Option<String>>,
}

#[allow(dead_code)] // Called only by the desktop app.
impl Controls {
    /// Says how far the setup in `home` is before its first try, so nothing has to wait for that.
    pub(crate) fn begin(&self, home: &Path, pin: &str) {
        self.complete.store(tested(home, pin), Ordering::Release);
        let paused = self.paused.load(Ordering::Acquire);
        *lock(self.menu) = Some(if paused {
            Setup::Paused
        } else {
            Setup::Checking
        });
    }

    /// Whether there is a setup to show. Each launch checks a complete runner again, which is none.
    pub(crate) fn unfinished(&self) -> bool {
        match *lock(self.menu) {
            None | Some(Setup::Ready) => false,
            Some(Setup::Checking | Setup::CheckingFiles) => !self.complete.load(Ordering::Acquire),
            Some(_) => true,
        }
    }
}

/// Whether the runner with this index digest has replied since its last download.
fn tested(home: &Path, pin: &str) -> bool {
    fs::read_to_string(home.join("tested")).is_ok_and(|tested| tested == pin)
}

/// The step that failed, unless the error itself names a better cause.
#[derive(Clone, Copy, Debug)]
pub(super) enum Failed {
    Download,
    Reply,
}

impl std::fmt::Display for Failed {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Download => "Could not finish the download.",
            Self::Reply => "Could not complete a local reply.",
        })
    }
}

/// One try, as its thread sees it.
pub(super) struct Work {
    pub(super) cancelled: Arc<AtomicBool>,
    /// Whether an app has asked for BouBou since this launch.
    asked: Arc<AtomicBool>,
    step: Mutex<Setup>,
}

impl Work {
    fn check(&self) -> Result<()> {
        ensure!(!self.cancelled.load(Ordering::Acquire), "Setup cancelled.");
        Ok(())
    }

    fn show(&self, step: Setup) {
        *lock(&self.step) = step;
    }

    /// Prepares the runner in `home`, and returns its folder. `select` refuses a PC that cannot
    /// run it, before `download` asks for anything. The first download waits until an app asks for
    /// BouBou. From then on `home` exists, and each launch completes or updates what is there.
    /// `reply` tries a runner once, not at every launch, because that loads its models.
    pub(super) fn prepare(
        &self,
        home: &Path,
        pin: &str,
        select: impl FnOnce(&(dyn Fn() -> Result<()> + Sync)) -> Result<()>,
        download: impl FnOnce(&(dyn Fn() -> Result<()> + Sync), &dyn Fn(u64, u64)) -> Result<PathBuf>,
        reply: impl FnOnce(&Path) -> Result<()>,
    ) -> Result<PathBuf> {
        let check = || self.check();
        select(&check)?;
        if !home.exists() {
            while !self.asked.load(Ordering::Acquire) {
                self.show(Setup::Standby);
                check()?;
                thread::sleep(Duration::from_millis(100));
            }
        }
        self.show(Setup::CheckingFiles);
        // Holds the index digest of the runner that has replied.
        let proof = home.join("tested");
        let folder = download(&check, &|done, total| {
            let _ = fs::remove_file(&proof);
            // It ends with another check of the files.
            self.show(if done < total {
                Setup::Downloading { done, total }
            } else {
                Setup::CheckingFiles
            });
        })
        .context(Failed::Download)?;
        check()?;
        if !tested(home, pin) {
            self.show(Setup::Testing);
            reply(&folder).context(Failed::Reply)?;
            // Without this file, the next launch only tries again.
            let _ = fs::write(&proof, pin);
        }
        Ok(folder)
    }
}

/// A try that ends soon after this is dropped.
struct Job<T> {
    thread: JoinHandle<Result<T>>,
    work: Cancel,
}

struct Cancel(Arc<Work>);

impl Drop for Cancel {
    fn drop(&mut self) {
        self.0.cancelled.store(true, Ordering::Release);
    }
}

/// Runs `work` on another thread until one try succeeds, and returns its result. `None` once `stop`
/// is set. A pause cancels the try, and the next one waits until its thread has ended. Calls
/// `answer` ten times a second to answer the games, with what they need to know unless they only
/// have to wait. It returns whether one of them waits for BouBou.
pub(super) fn run<T: Send + 'static>(
    controls: &Controls,
    stop: &AtomicBool,
    work: impl Fn(&Work) -> Result<T> + Send + Sync + 'static,
    mut answer: impl FnMut(Option<&'static str>) -> Result<bool>,
) -> Result<Option<T>> {
    let attempt = Arc::new(work);
    let asked = Arc::new(AtomicBool::new(false));
    let mut job: Option<Job<T>> = None;
    // The last step in the log.
    let mut noted = None;
    loop {
        let stopping = stop.load(Ordering::Acquire);
        let paused = controls.paused.load(Ordering::Acquire);
        if let Some(job) = job.as_ref().filter(|_| stopping || paused) {
            job.work.0.cancelled.store(true, Ordering::Release);
        }
        if stopping {
            let deadline = Instant::now() + QUIT_WAIT;
            while job.as_ref().is_some_and(|job| !job.thread.is_finished())
                && Instant::now() < deadline
            {
                thread::sleep(Duration::from_millis(20));
            }
            return Ok(None);
        }
        if let Some(Job { thread, work }) = job.take_if(|job| job.thread.is_finished()) {
            let result = (thread.join()).unwrap_or_else(|_| Err(anyhow!("The setup panicked.")));
            match result {
                // It may have failed only because of that.
                _ if work.0.check().is_err() => {}
                Ok(done) => {
                    controls.complete.store(true, Ordering::Release);
                    *lock(controls.menu) = Some(Setup::Ready);
                    note(Event::Setup(Setup::Ready));
                    answer(None)?;
                    return Ok(Some(done));
                }
                Err(error) => {
                    let trouble = Trouble::from(error).repairable();
                    note(Event::Trouble(trouble));
                    *lock(controls.trouble) = Some(trouble);
                }
            }
        }
        let failed = lock(controls.trouble).is_some();
        if job.is_none() && !paused && !failed {
            let work = Arc::new(Work {
                cancelled: Arc::default(),
                asked: asked.clone(),
                step: Mutex::new(Setup::Checking),
            });
            let (attempt, own) = (attempt.clone(), work.clone());
            job = Some(Job {
                work: Cancel(work),
                thread: thread::Builder::new()
                    .name("setup".into())
                    .spawn(move || attempt(&own))?,
            });
        }
        let step = match &job {
            _ if paused => Setup::Paused,
            Some(job) if job.work.0.check().is_ok() => *lock(&job.work.0.step),
            _ => Setup::Checking,
        };
        if matches!(step, Setup::Downloading { .. } | Setup::Testing) {
            controls.complete.store(false, Ordering::Release);
        }
        *lock(controls.menu) = Some(step);
        // After a failure, the next try begins again.
        let kind = (!failed).then(|| mem::discriminant(&step));
        if kind.is_some() && noted != kind {
            note(Event::Setup(step));
        }
        noted = kind;
        let waits = answer(if failed {
            Some("Open BouBou to see why it could not get ready.")
        } else if paused {
            Some("Open BouBou to go on with its setup, which is paused.")
        } else {
            None
        })?;
        asked.fetch_or(waits, Ordering::AcqRel);
        thread::sleep(Duration::from_millis(100));
    }
}

fn lock<T>(shared: &Mutex<T>) -> MutexGuard<'_, T> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Plays nothing, and tells whether there was anything to hear.
#[derive(Default)]
struct Silent {
    heard: bool,
}

impl Sink for Silent {
    fn enqueue(&mut self, pcm: &[i16]) -> Result<(), PlaybackError> {
        self.heard |= pcm.iter().any(|&sample| sample != 0);
        Ok(())
    }

    fn finish(&mut self) -> Result<(), PlaybackError> {
        Ok(())
    }

    fn take_stats(&mut self) -> Option<Stats> {
        None
    }

    fn clear(&mut self) -> Result<(), PlaybackError> {
        Ok(())
    }

    fn take_dropped(&mut self) -> Option<usize> {
        None
    }

    fn pending_samples(&self) -> Result<usize, PlaybackError> {
        Ok(0)
    }

    fn check(&self) -> Result<(), PlaybackError> {
        Ok(())
    }
}

/// Asks for one reply, which must have words and sound.
pub(super) fn reply(runner: &mut impl Runner) -> Result<()> {
    let mut sink = Silent::default();
    let said = Conversation::new(Instant::now()).speak(
        runner,
        &mut sink,
        "Please say hello in English.",
    )?;
    ensure!(
        !said.text.trim().is_empty() && sink.heard,
        "Incomplete local reply."
    );
    Ok(())
}

#[cfg(test)]
mod tests;
