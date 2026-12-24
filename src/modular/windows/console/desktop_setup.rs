//! Prepares the runner that the desktop app downloads: checks the PC, gets the missing files and
//! tries one silent reply. The person can pause it, and a game that waits hears why.

use super::desktop_trouble::Trouble;
use crate::gaps::Stats;
use crate::windows::playback::PlaybackError;
use crate::windows::turn::{Conversation, Runner, Sink};
use anyhow::{Context, Result, anyhow, ensure};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// How long Quit waits for a cancelled step. A runner is gone after three seconds. A silent
/// connection can take longer, but a later launch continues any download.
const QUIT_WAIT: Duration = Duration::from_secs(5);

/// How far the setup is, for the menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Setup {
    /// Checks the PC or the files.
    Checking,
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
            Self::Checking => "Checking",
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
                // Rounded up, so that a small repair is not "0 of 0 MB".
                let (done, total) = (done / 1_000_000, total.div_ceil(1_000_000));
                Some(format!("Downloading: {done} of {total} MB"))
            }
            Self::Paused => Some("Your progress is saved.".into()),
            _ => None,
        }
    }

    /// Whether the menu offers **Pause**.
    pub(crate) fn can_pause(self) -> bool {
        !matches!(self, Self::Paused | Self::Ready)
    }
}

/// What the menu and the setup share.
#[derive(Clone, Copy)]
pub(crate) struct Controls {
    /// The person's choice, which may change any time.
    pub(crate) paused: &'static AtomicBool,
    pub(crate) menu: &'static Mutex<Option<Setup>>,
    /// Why the setup failed. Clearing it tries again.
    pub(crate) trouble: &'static Mutex<Option<Trouble>>,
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
    /// run it, before `download` asks for anything. `reply` tries a runner once, not at every
    /// launch, because that loads its models.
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
        // Holds the index digest of the runner that has replied.
        let tested = home.join("tested");
        let folder = download(&check, &|done, total| {
            let _ = fs::remove_file(&tested);
            // It ends with another check of the files.
            self.show(if done < total {
                Setup::Downloading { done, total }
            } else {
                Setup::Checking
            });
        })
        .context(Failed::Download)?;
        check()?;
        if !fs::read_to_string(&tested).is_ok_and(|tested| tested == pin) {
            self.show(Setup::Testing);
            reply(&folder).context(Failed::Reply)?;
            // Without this file, the next launch only tries again.
            let _ = fs::write(&tested, pin);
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
/// have to wait.
pub(super) fn run<T: Send + 'static>(
    controls: &Controls,
    stop: &AtomicBool,
    work: impl Fn(&Work) -> Result<T> + Send + Sync + 'static,
    mut answer: impl FnMut(Option<&'static str>) -> Result<()>,
) -> Result<Option<T>> {
    let attempt = Arc::new(work);
    let mut job: Option<Job<T>> = None;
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
                    *lock(controls.menu) = Some(Setup::Ready);
                    answer(None)?;
                    return Ok(Some(done));
                }
                Err(error) => {
                    *lock(controls.trouble) = Some(Trouble::from(error).repairable());
                }
            }
        }
        let failed = lock(controls.trouble).is_some();
        if job.is_none() && !paused && !failed {
            let work = Arc::new(Work {
                cancelled: Arc::default(),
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
        *lock(controls.menu) = Some(step);
        answer(if failed {
            Some("Open BouBou to see why it could not get ready.")
        } else if paused {
            Some("Open BouBou to go on with its setup, which is paused.")
        } else {
            None
        })?;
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
