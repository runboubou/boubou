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
    InferenceError, Runtime,
    activity::{Operation, Phase},
    check_cancel,
    models::{cache::NoSpace, catalog::Selection},
    realtime::Session,
};
use std::{
    io,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::Receiver,
    },
    thread,
    time::Duration,
};

pub enum Action {
    Start,
    Retry(u64),
    Pause,
    Quit,
}

#[derive(PartialEq, Clone)]
pub enum Status {
    /// Current retry targets, independent of a connected game's status.
    Retries(Vec<(u64, String)>),
    Standby,
    Checking,
    Download(u64, u64),
    WaitingForMemory,
    MissingFiles,
    Paused,
    Ready,
    Loading,
    Connected(String),
    DiskSpace(Option<NoSpace>),
    ModelFailed,
    Interrupted,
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
    fn capture_after(&self) -> Option<std::time::Instant> {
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

struct Preparation<'scope> {
    host: String,
    operation: Operation,
    local_only: bool,
    task: thread::ScopedJoinHandle<'scope, Result<Waiting>>,
}

pub fn run(
    runtime: &Runtime,
    actions: &Receiver<Action>,
    show: impl Fn(Status),
    #[cfg(windows)] options: Options,
) -> Result<()> {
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
    let mut ready = false;
    let mut previous = None;
    let mut retries = Vec::new();
    let stop = AtomicBool::new(false);
    let closing = AtomicBool::new(false);
    thread::scope(|scope| {
        let _cancel = Cancel(&stop);
        let _close = Cancel(&closing);
        let mut files = Vec::<Preparation>::new();
        let mut opening: Option<(
            Operation,
            thread::ScopedJoinHandle<'_, Result<Option<Session>>>,
        )> = None;
        loop {
            for action in actions.try_iter() {
                match action {
                    Action::Quit => {
                        stop.store(true, Ordering::Release);
                        drop(input);
                        drop(live);
                        group.finish(Duration::from_secs(2));
                        return Ok(());
                    }
                    Action::Pause => {
                        // A click racing a completed load still pauses the next
                        // preparation. An already connected game keeps running.
                        stop.store(true, Ordering::Release);
                        paused = true;
                    }
                    Action::Retry(token) => group.retry(token),
                    Action::Start => {
                        paused = false;
                        previous = None;
                    }
                }
            }
            #[cfg(windows)]
            if options.approvals_changed() {
                group.look_again();
            }
            let waiting = if paused {
                Waiting::Paused
            } else if let Some((operation, _)) = &opening {
                match operation.phase() {
                    Phase::Verifying => Waiting::Verifying,
                    Phase::Loading => Waiting::Loading,
                    _ => Waiting::Resource,
                }
            } else if live.is_some() {
                Waiting::Loading
            } else {
                Waiting::Resource
            };
            let started = live.is_some() || opening.is_some();
            group.poll(&runtime.activity, waiting, started, |game| {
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
            // File approval belongs to a binding, independently of who owns
            // the session. Retiring the binding invalidates its operation.
            while let Some(index) = files.iter().position(|job| job.task.is_finished()) {
                let job = files.swap_remove(index);
                let result = job.task.join().expect("game file preparation");
                job.operation.set_phase(Phase::Waiting);
                let result = match result {
                    _ if job.operation.cancelled() => Waiting::MissingFiles,
                    Ok(state) => state,
                    Err(error) => {
                        if let Some(game) = group.file_game(&job.host)
                            && game.admission_refused(&error)
                        {
                            continue;
                        }
                        preparation_failure(&error)
                    }
                };
                group.finish_files(&job.host, result);
            }
            // Two preparations may wait for a person. The last slot can only
            // verify local files, so unanswered offers never block complete setups.
            const TRANSFERS: usize = 2;
            while !paused && files.len() <= TRANSFERS {
                let local_only = files.iter().filter(|job| !job.local_only).count() == TRANSFERS;
                let Some((host, models, operation)) = group.prepare(local_only) else {
                    break;
                };
                let current = operation.clone();
                let closing = &closing;
                let task = scope
                    .spawn(move || prepare_files(runtime, models, &current, closing, local_only));
                files.push(Preparation {
                    host,
                    operation,
                    local_only,
                    task,
                });
            }
            let available = group.retries();
            if retries != available {
                retries = available;
                show(Status::Retries(retries.clone()));
            }
            let mut selected = group.active();
            if opening.is_some() && selected.as_ref().is_some_and(|g| !g.eligible()) {
                stop.store(true, Ordering::Release);
            }
            if selected.is_none() {
                stop.store(true, Ordering::Release);
                input = Default::default();
                live = None;
            }
            if let Some((operation, task)) = opening.take_if(|(_, task)| task.is_finished()) {
                let result = task.join().expect("session preparation");
                operation.set_phase(Phase::Waiting);
                // The selection cannot move to another binding while this one opens.
                if let Some(game) = &mut selected {
                    match result {
                        // A pause cannot erase a refusal that already completed.
                        Err(error) if game.admission_refused(&error) => {}
                        _ if stop.load(Ordering::Acquire) || !game.eligible() => {}
                        Ok(None) => game.request_files(),
                        Ok(Some(session)) => {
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
                            let reason = preparation_failure(&error);
                            game.halt(
                                if reason == Waiting::Failed
                                    && matches!(
                                        error.downcast_ref(),
                                        Some(InferenceError::MissingFiles)
                                    )
                                {
                                    Waiting::MissingFiles
                                } else {
                                    reason
                                },
                            );
                            selected = None;
                        }
                    }
                }
            }
            if !paused
                && live.is_none()
                && opening.is_none()
                && let Some(game) = &selected
                && game.eligible()
                && let Some(models) = game.selection().cloned()
                && let Some(operation) = game.operation()
            {
                stop.store(false, Ordering::Release);
                let stop = &stop;
                let prepared = game.files_ready();
                let current = operation.clone();
                let task =
                    scope.spawn(move || current.run(|| open(runtime, models, prepared, stop)));
                opening = Some((operation, task));
            }
            {
                let status = if paused && live.is_none() {
                    Status::Paused
                } else if live.is_some() {
                    selected
                        .as_ref()
                        .and_then(|game| game.connected_app())
                        .map_or(Status::Loading, |name| Status::Connected(name.to_owned()))
                } else if opening.is_some()
                    && !selected
                        .as_ref()
                        .is_some_and(|game| game.waiting_for_memory())
                {
                    Status::Checking
                } else if group.waiting_for_memory() {
                    Status::WaitingForMemory
                } else if let Some(status) =
                    files.iter().find_map(|job| match job.operation.phase() {
                        Phase::Downloading(done, total) => Some(Status::Download(done, total)),
                        Phase::Verifying => Some(Status::Checking),
                        _ => None,
                    })
                {
                    status
                } else if let Some(reason) = group.failure() {
                    match reason {
                        Waiting::DiskSpace(space) => Status::DiskSpace(space),
                        Waiting::Failed => Status::ModelFailed,
                        _ => Status::MissingFiles,
                    }
                } else if previous == Some(Status::Interrupted) && files.is_empty() {
                    Status::Interrupted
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

fn preparation_failure(error: &anyhow::Error) -> Waiting {
    if let Some(space) = error.chain().find_map(|e| e.downcast_ref::<NoSpace>()) {
        Waiting::DiskSpace(Some(*space))
    } else if error
        .chain()
        .filter_map(|e| e.downcast_ref::<io::Error>())
        .any(|e| e.kind() == io::ErrorKind::StorageFull)
    {
        Waiting::DiskSpace(None)
    } else {
        Waiting::Failed
    }
}

fn available_locally(runtime: &Runtime, models: &Selection) -> bool {
    models.models().all(|m| runtime.can_reuse(&m))
}

/// A size match permits a check, never a files_ready response. Return misses
/// to the normal queue where preparation may ask for the missing pins.
fn prepare_files(
    runtime: &Runtime,
    models: Selection,
    operation: &Operation,
    closing: &AtomicBool,
    local_only: bool,
) -> Result<Waiting> {
    let check = || {
        check_cancel(closing)?;
        anyhow::ensure!(!operation.cancelled(), boubou_runtime::Cancelled);
        Ok(())
    };
    if !local_only {
        let models: Vec<_> = models.models().collect();
        runtime.prepare_for(&models, operation, &check)?;
        return Ok(Waiting::FilesReady);
    }
    if !runtime.is_desktop() || !available_locally(runtime, &models) {
        return Ok(Waiting::Busy);
    }
    for model in models.models() {
        match operation.run(|| runtime.prepare(&model, &check)) {
            Err(e) if matches!(e.downcast_ref(), Some(InferenceError::MissingFiles)) => {
                return Ok(Waiting::Busy);
            }
            result => result?,
        }
    }
    Ok(Waiting::FilesReady)
}

/// Try the local-only session path first for likely hits. Presence is just
/// a hint. Attachment still verifies files and may find a missing or busy pin.
fn open(
    runtime: &Runtime,
    models: Selection,
    prepared: bool,
    stop: &AtomicBool,
) -> Result<Option<Session>> {
    // A cached GGUF may have failed the reader probe. Let a file job
    // validate it before starting a full decoder, even on a local hit.
    if !prepared {
        let needs_probe = models
            .llm
            .as_ref()
            .is_some_and(|m| m.text_only() && runtime.record(m.id()).is_err());
        if needs_probe || !available_locally(runtime, &models) {
            return Ok(None);
        }
    }
    match runtime.open(models, &|| check_cancel(stop)) {
        Err(e) if !prepared && matches!(e.downcast_ref(), Some(InferenceError::MissingFiles)) => {
            Ok(None)
        }
        result => result.map(Some),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::anyhow;

    #[cfg(unix)]
    #[test]
    fn a_cached_gguf_without_a_published_record_goes_to_file_preparation() -> Result<()> {
        let Some(dir) = crate::test_support::isolated_host()? else {
            return Ok(());
        };
        let runtime = Runtime::desktop(&dir);
        let blobs = dir.join("qwen/blobs");
        std::fs::create_dir_all(&blobs)?;
        let manifest = boubou_runtime::test_support::gguf();
        std::fs::write(blobs.join(&manifest.files[0].sha256), b"gguf")?;
        let record = manifest.record()?;
        let models = Selection::resolve_pins([("llm", record.pin.as_str())])?;
        assert!(available_locally(&runtime, &models));
        assert!(open(&runtime, models, false, &AtomicBool::new(false))?.is_none());
        Ok(())
    }

    #[test]
    fn preparation_failures_keep_their_cause_through_context() {
        let space = NoSpace::fixture(2_000_000);
        let full = || io::Error::from(io::ErrorKind::StorageFull);
        for (error, expected) in [
            (anyhow!(space), Waiting::DiskSpace(Some(space))),
            (anyhow!(full()), Waiting::DiskSpace(None)),
            (
                anyhow!(io::Error::from(io::ErrorKind::NotFound)),
                Waiting::Failed,
            ),
            // Display text is never evidence of the cause.
            (anyhow!(space.to_string()), Waiting::Failed),
        ] {
            assert!(preparation_failure(&error) == expected, "{error:#}");
            let wrapped = error
                .context(InferenceError::MissingFiles)
                .context("Cannot prepare the model");
            assert!(preparation_failure(&wrapped) == expected, "{wrapped:#}");
        }
    }
}
