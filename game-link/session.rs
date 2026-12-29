//! Keep polling every mailbox while a selected game opens its conversation.
#[cfg(not(windows))]
use crate::link::Game;
#[cfg(windows)]
use crate::windows::{Audio, Options};
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
use crate::{
    link::desktop::DesktopGroup,
    macos::{Audio, Input},
};
use crate::{
    link::{Host, Playback, desktop::Waiting},
    owner::MailboxWriter,
};
use anyhow::{Context, Result};
use boubou_runtime::{
    Runtime,
    activity::{Operation, Phase},
    assets::NoSpace,
    check_cancel,
    models::catalog::Selection,
    realtime::{AssetAccess, Session},
    workers::{InferenceError, pool::Unavailable},
};
use std::{
    io,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::Receiver,
    },
    thread,
    time::{Duration, Instant},
};

pub enum Action {
    Start,
    Pause,
    #[cfg(not(windows))]
    Remove(boubou_runtime::activity::Maintenance),
    Quit,
}

#[derive(PartialEq, Clone)]
pub enum Status {
    Standby,
    Checking,
    Download(u64, u64),
    WaitingForMemory,
    Paused,
    Ready,
    Loading,
    Connected(String),
    DiskSpace(Option<NoSpace>),
    ModelFailed,
    Interrupted,
    Removed,
}

pub(crate) struct Live {
    // Silence local audio before waiting for any blocked model to exit.
    pub(crate) audio: Audio,
    pub(crate) session: Session,
    // Dropped last, so maintenance waits until the session has stopped.
    pub(crate) operation: Operation,
}

impl Host for Live {
    fn session(&self) -> &Session {
        &self.session
    }

    fn check(&mut self) -> Result<Vec<Playback>> {
        self.audio.check()
    }

    fn silence(&mut self) -> Result<Vec<Playback>> {
        self.audio.silence()
    }

    #[cfg(windows)]
    fn capture_after(&self) -> Option<Instant> {
        self.audio.capture_after()
    }

    fn play(&mut self, item: &str, pcm: Vec<i16>, rate: u32) -> Result<()> {
        anyhow::ensure!(
            rate == crate::playback::RATE,
            "Unexpected device sample rate"
        );
        self.audio.play(item, pcm);
        Ok(())
    }

    fn finish(&mut self, _item: &str) -> Result<()> {
        self.audio.finish();
        Ok(())
    }

    fn playing(&self) -> bool {
        self.audio.playing()
    }

    fn full(&self) -> bool {
        self.audio.full()
    }
}

impl Live {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    fn poll(&mut self, game: &mut Game, input: &mut Input) -> Result<()> {
        let direct = game.direct_input();
        game.offer_desktop_voice(|app| direct && Input::available(app));
        if let Some(pcm) = input.poll(game, self)? {
            game.commit(&self.session, pcm)?;
        }
        Ok(())
    }
}

struct Cancel<'a>(&'a AtomicBool);
impl Drop for Cancel<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

pub fn run(
    runtime: &Runtime,
    actions: &Receiver<Action>,
    show: impl Fn(Status),
    #[cfg(windows)] options: Options,
) -> Result<Action> {
    let _owner = MailboxWriter::claim()?.context("Quit the other copy of BouBou and try again.")?;
    #[cfg(not(windows))]
    let mut group = DesktopGroup::new(crate::link::Mailboxes::new(Vec::new()), |_| false);
    #[cfg(windows)]
    let mut group = options.group();
    let mut live: Option<Live> = None;
    #[cfg(not(windows))]
    let mut input = Input::default();
    #[cfg(windows)]
    let mut input: Option<crate::windows::Input> = None;
    let mut paused = false;
    let mut failed = None;
    let mut ready = false;
    let mut previous = None;
    let stop = AtomicBool::new(false);
    let preparation = Mutex::new((Waiting::Loading, Status::Checking));
    thread::scope(|scope| {
        let _cancel = Cancel(&stop);
        let mut opening: Option<(Operation, thread::ScopedJoinHandle<'_, Result<Session>>)> = None;
        loop {
            for action in actions.try_iter() {
                match action {
                    Action::Quit => {
                        stop.store(true, Ordering::Release);
                        drop(input);
                        drop(live);
                        group.finish(Duration::from_secs(2));
                        return Ok(Action::Quit);
                    }
                    Action::Pause => {
                        // A click racing a completed load still pauses the next
                        // preparation. An already connected game keeps running.
                        stop.store(true, Ordering::Release);
                        paused = true;
                    }
                    Action::Start => {
                        paused = false;
                        failed = None;
                        previous = None;
                    }
                    #[cfg(not(windows))]
                    remove @ Action::Remove(_) => return Ok(remove),
                }
            }
            #[cfg(windows)]
            if options.approvals_changed() {
                group.look_again();
            }
            let (reason, progress) = preparation.lock().unwrap().clone();
            let waiting = if paused {
                Waiting::Paused
            } else if let Some(failure) = failed {
                failure
            } else {
                reason
            };
            let activity = failed.is_none().then_some(&runtime.activity);
            let started = live.is_some() || opening.is_some();
            group.poll(activity, waiting, started, |game| {
                let Some(session) = &mut live else {
                    return game.wait();
                };
                let operation = session.operation.clone();
                #[cfg(not(windows))]
                let ticked = operation.run(|| session.poll(game, &mut input));
                #[cfg(windows)]
                let ticked =
                    operation.run(|| input.as_mut().expect("live input").poll(game, session));
                if ticked.is_err() {
                    game.reset();
                    input = Default::default();
                    live = None;
                    show(Status::Interrupted);
                    previous = Some(Status::Interrupted);
                }
                Ok(())
            })?;
            #[cfg(windows)]
            if let (Some(input), Some(live)) = (&input, &live) {
                input.show(&group, &live.audio);
            }
            let mut selected = group.active();
            if selected.is_none() {
                stop.store(true, Ordering::Release);
                input = Default::default();
                live = None;
                failed = None;
            }
            if let Some((operation, task)) = opening.take_if(|(_, task)| task.is_finished()) {
                let result = task.join().expect("session preparation");
                operation.set_phase(Phase::Waiting);
                *preparation.lock().unwrap() = (Waiting::Loading, Status::Checking);
                if !stop.load(Ordering::Acquire)
                    && let Some(game) = &mut selected
                {
                    match result {
                        Ok(session) => {
                            let direct = game.direct_input();
                            #[cfg(not(windows))]
                            game.activate(|app| direct && Input::available(app));
                            #[cfg(windows)]
                            {
                                let mut keys = options.input(game)?;
                                game.activate(|app| direct && keys.available(app));
                                input = Some(keys);
                            }
                            operation.set_phase(Phase::Idle);
                            live = Some(Live {
                                session,
                                operation,
                                #[cfg(not(windows))]
                                audio: Audio::default(),
                                #[cfg(windows)]
                                audio: Audio::new(game.selection().unwrap().tts.is_some()),
                            });
                            ready = true;
                        }
                        Err(error) => {
                            failed = Some(
                                if matches!(
                                    error.downcast_ref(),
                                    Some(InferenceError::MissingFiles)
                                ) {
                                    Waiting::MissingFiles
                                } else {
                                    Waiting::Failed
                                },
                            );
                            let status = preparation_failure(&error);
                            show(status.clone());
                            previous = Some(status);
                        }
                    }
                }
            }
            if failed.is_none()
                && !paused
                && live.is_none()
                && opening.is_none()
                && let Some(game) = &selected
                && game.eligible()
                && let Some(models) = game.selection()
                && let Some(operation) = game.operation()
            {
                stop.store(false, Ordering::Release);
                let (stop, preparation) = (&stop, &preparation);
                let current = operation.clone();
                let task = scope.spawn(move || {
                    current.run(|| open(runtime, models, &current, stop, preparation))
                });
                opening = Some((operation, task));
            }
            if failed.is_none() {
                let status = if paused && live.is_none() {
                    Status::Paused
                } else if let Some(game) = &selected {
                    if live.is_some() {
                        game.connected_app()
                            .map_or(Status::Loading, |name| Status::Connected(name.to_owned()))
                    } else {
                        progress
                    }
                } else if let Some(
                    status @ (Status::DiskSpace(_) | Status::ModelFailed | Status::Interrupted),
                ) = &previous
                {
                    status.clone()
                } else if ready {
                    Status::Ready
                } else {
                    Status::Standby
                };
                if previous.as_ref() != Some(&status) {
                    show(status.clone());
                    previous = Some(status);
                }
            }
            thread::sleep(Duration::from_millis(if live.is_some() { 10 } else { 80 }));
        }
    })
}

fn preparation_failure(error: &anyhow::Error) -> Status {
    if let Some(space) = error.chain().find_map(|e| e.downcast_ref::<NoSpace>()) {
        Status::DiskSpace(Some(*space))
    } else if error
        .chain()
        .filter_map(|e| e.downcast_ref::<io::Error>())
        .any(|e| e.kind() == io::ErrorKind::StorageFull)
    {
        Status::DiskSpace(None)
    } else {
        Status::ModelFailed
    }
}

fn open(
    runtime: &Runtime,
    models: Selection,
    operation: &Operation,
    stop: &AtomicBool,
    preparation: &Mutex<(Waiting, Status)>,
) -> Result<Session> {
    // Runtime reports loading, verification and transfer through this operation.
    operation.set_phase(Phase::Loading);
    // Poll file sizes at the menu's cadence, on the preparation thread.
    // Don't publish a new checking state for an immediately refused retry.
    let refresh = std::cell::Cell::new(Instant::now());
    let progress = || {
        check_cancel(stop)?;
        if Instant::now() >= refresh.get() {
            let (done, total) = runtime.download_progress(models)?;
            *preparation.lock().unwrap() = if done < total {
                (
                    Waiting::Download(done, total),
                    Status::Download(done, total),
                )
            } else {
                (Waiting::Loading, Status::Checking)
            };
            refresh.set(Instant::now() + Duration::from_millis(80));
        }
        Ok(())
    };
    loop {
        check_cancel(stop)?;
        // Only the Windows desktop may prepare a consented download when
        // the shared host otherwise runs offline.
        let access = if cfg!(windows) {
            AssetAccess::AllowDownload
        } else {
            AssetAccess::Host
        };
        let result = runtime.open(models, access, &progress);
        let error = match result {
            Ok(session) => return Ok(session),
            Err(error) => error,
        };
        *preparation.lock().unwrap() = match error.downcast_ref::<Unavailable>() {
            Some(Unavailable::Capacity) => (Waiting::Memory, Status::WaitingForMemory),
            Some(Unavailable::Busy) => (Waiting::Busy, Status::Checking),
            None => return Err(error),
        };
        operation.set_phase(Phase::Waiting);
        for _ in 0..10 {
            check_cancel(stop)?;
            thread::sleep(Duration::from_millis(100));
        }
        refresh.set(Instant::now() + Duration::from_millis(80));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::anyhow;

    #[test]
    fn preparation_failures_keep_their_cause_through_context() {
        let space = NoSpace::fixture(2_000_000);
        let full = || io::Error::from(io::ErrorKind::StorageFull);
        for (error, expected) in [
            (anyhow!(space), Status::DiskSpace(Some(space))),
            (anyhow!(full()), Status::DiskSpace(None)),
            (
                anyhow!(io::Error::from(io::ErrorKind::NotFound)),
                Status::ModelFailed,
            ),
            // Display text is never evidence of the cause.
            (anyhow!(space.to_string()), Status::ModelFailed),
        ] {
            assert!(preparation_failure(&error) == expected, "{error:#}");
            let wrapped = error
                .context(InferenceError::MissingFiles)
                .context("Cannot prepare the model");
            assert!(preparation_failure(&wrapped) == expected, "{wrapped:#}");
        }
    }
}
