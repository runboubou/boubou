//! The first Mac profile accepts typed turns. No audio device or terminal is opened.
use crate::{
    assets,
    audio::Captions,
    check_cancel,
    link::{self, Game, desktop::Waiting},
    live::Speaker,
    modular::{self, ModelFile, Voices, decision_files, needed},
    owner::MailboxWriter,
    profiles::Download,
    talk::Panel,
};
use anyhow::{Context, Result, bail, ensure};
use boubou_runtime::workers::unix::{Server, Session};
use boubou_runtime::{Runtime, models::integrity};
use serde_json::json;
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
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
    Assistance(bool),
    Remove,
    Quit,
}

#[derive(PartialEq, Clone)]
pub enum Status {
    Checking,
    /// No app has asked for BouBou yet, so it has downloaded nothing.
    Standby,
    Download(u64, u64),
    /// The connection was lost. The setup goes on by itself.
    Waiting,
    WaitingForMemory,
    Testing,
    Paused,
    Ready,
    Loading,
    Connected(String),
    PreparingActions(String, u64, u64),
    StoppingDownload,
    ActionsUnavailable(String),
    Attention(String),
    Removed,
}

/// What the loop needs of the installed app. A test puts a stand-in here.
pub(crate) trait Setup: Sync {
    /// The model set of the last setup that began to download.
    fn begun(&self) -> Option<&'static str>;
    /// Downloads what is missing.
    fn prepare(
        &self,
        profile: &'static str,
        stop: &AtomicBool,
        show: &impl Fn(Status),
    ) -> Result<()>;
    fn prepare_actions(&self, cancel: &AtomicBool, progress: &Mutex<(u64, u64)>) -> Result<()>;
    fn launch(
        &self,
        profile: &'static str,
        key: &str,
        stop: &AtomicBool,
    ) -> Result<(Server, Session)>;
    fn remove(&self) -> Result<()>;
}

/// Holds the ID of the model set that `prepare` last began to download.
const CHOSEN: &str = "profile";

struct Installation<'a> {
    runtime: &'a Runtime,
    contents: PathBuf,
    root: PathBuf,
}

/// The progress bar counts the whole transfer. A resumable prefix is already on disk.
fn transfer_size(files: &[(&Path, &Download<'_>)], free: u64) -> Result<u64> {
    let mut total = 0;
    let mut additional = 0;
    for (path, spec) in files {
        let partial = path.with_file_name(format!("{}.part", spec.name));
        total += spec.size;
        additional += spec
            .size
            .saturating_sub(partial.metadata().map_or(0, |meta| meta.len()));
    }
    ensure!(
        free >= additional,
        "Free up {} MB and try again.",
        (additional - free).div_ceil(1_000_000)
    );
    Ok(total)
}

impl Setup for Installation<'_> {
    fn begun(&self) -> Option<&'static str> {
        let id = fs::read_to_string(self.root.join(CHOSEN))
            .ok()
            .or_else(|| {
                // Older installations only had the default model.
                self.root
                    .exists()
                    .then(|| boubou_runtime::offered::default_profile().to_owned())
            })?;
        boubou_runtime::offered::for_app(&[id]).ok()
    }

    fn prepare(
        &self,
        profile: &'static str,
        stop: &AtomicBool,
        show: &impl Fn(Status),
    ) -> Result<()> {
        let app = self.contents.parent().context("Reinstall BouBou.")?;
        ensure!(
            Command::new("/usr/bin/codesign")
                .args(["--verify", "--strict", "--deep"])
                .arg(app)
                .status()?
                .success(),
            "This copy is damaged. Reinstall BouBou."
        );
        check_cancel(stop)?;
        let dir = self.contents.join("Resources/qwen");
        let mut files = needed(profile, &Voices::preset(profile), &dir)?;
        // Nothing here takes held speech.
        files.retain(|file| !file.recognizes());
        // The desktop owner serializes optional writes separately. A retiring
        // transfer cannot hold the next app's base installation lock.
        let _lock = assets::preparation_lock(&self.root)?;
        fs::write(self.root.join(CHOSEN), profile)?;
        self.install(&files, stop, u32::MAX, show)
    }

    fn prepare_actions(&self, cancel: &AtomicBool, progress: &Mutex<(u64, u64)>) -> Result<()> {
        let (_, files) = decision_files();
        self.install(&files, cancel, 1, &|status| {
            if let Status::Download(done, total) = status {
                *progress.lock().unwrap() = (done, total);
            }
        })
    }

    fn launch(
        &self,
        profile: &'static str,
        key: &str,
        stop: &AtomicBool,
    ) -> Result<(Server, Session)> {
        let runtime = self.contents.join("Helpers/BouBou Runtime.app/Contents");
        let dir = self.contents.join("Resources/qwen");
        let cache = self.root.parent().context("Missing model directory.")?;
        let home = dirs::home_dir().context("No home directory.")?;
        self.runtime.open_session(
            || {
                let mut command = modular::conversation(
                    &runtime,
                    &dir,
                    profile,
                    cache,
                    &Voices::preset(profile),
                    false,
                    &[],
                )?;
                // Only a verified game session can use the private connection or the
                // optional action model. Mac games currently accept typed turns.
                command
                    .env("HOME", &home)
                    .env("BOUBOU_LINK_KEY", key)
                    .env("BOUBOU_TYPED_ONLY", "1")
                    .env("BOUBOU_DECISION_MODEL", self.root.join(decision_files().0));
                Ok(command)
            },
            stop,
        )
    }

    fn remove(&self) -> Result<()> {
        if self.root.exists() {
            fs::remove_dir_all(&self.root)?;
        }
        Ok(())
    }
}

// Tests wait a tenth of the time.
const STEP: Duration = Duration::from_millis(if cfg!(test) { 10 } else { 100 });

impl Installation<'_> {
    /// After a lost connection, tries again up to `retries` times without a new byte. A bad
    /// digest, a full drive or a refusal needs the person, not another automatic download.
    fn install(
        &self,
        files: &[ModelFile],
        stop: &AtomicBool,
        retries: u32,
        show: &impl Fn(Status),
    ) -> Result<()> {
        let root = &self.root;
        let mut specs = Vec::new();
        for file in files {
            integrity::safe_destination(root, &file.path)?;
            specs.push((root.join(&file.path), file.download()?));
        }
        let mut missing = Vec::new();
        for ((path, spec), valid) in specs.iter().zip(assets::verified_all(&specs)?) {
            if !valid {
                missing.push((path.as_path(), spec));
            }
        }
        let total = transfer_size(&missing, fs2::available_space(root)?)?;
        if total != 0 {
            show(Status::Download(0, total));
        }
        let cache = dirs::cache_dir().map(|dir| dir.join("boubou/qwen"));
        let mut done = 0;
        for (path, spec) in missing {
            check_cancel(stop)?;
            let folder = path.parent().context("Missing model folder.")?;
            fs::create_dir_all(folder)?;
            let partial = folder.join(format!("{}.part", spec.name));
            if !partial.exists()
                && let Some(cache) = &cache
            {
                let relative = path.strip_prefix(root)?;
                let old = cache.join(relative);
                // Clone only pinned, verified files. Never share a writable inode with the CLI.
                if integrity::safe_destination(cache, relative).is_ok()
                    && assets::verified(&old, spec).unwrap_or(false)
                {
                    fs::copy(old, &partial)?;
                }
            }
            check_cancel(stop)?;
            let mut tries = 0;
            let mut kept = None;
            while let Err(error) = assets::fetch_observed(spec, folder, false, &|bytes| {
                check_cancel(stop)?;
                if let Some(bytes) = bytes {
                    show(Status::Download(done + bytes, total));
                }
                Ok(())
            }) {
                check_cancel(stop)?;
                let size = Some(fs::metadata(&partial).map_or(0, |meta| meta.len()));
                if size > kept {
                    (tries, kept) = (0, size);
                }
                if tries == retries || !assets::stream::disconnected(&error) {
                    return Err(error.context(
                        "Could not finish the download. Check your connection and free space, then retry.",
                    ));
                }
                show(Status::Waiting);
                // 2, 4, 8, 16 and then always 32 seconds.
                for _ in 0..20 << tries.min(4) {
                    thread::sleep(STEP);
                    check_cancel(stop)?;
                }
                tries += 1;
            }
            done += spec.size;
        }
        check_cancel(stop)?;
        let paths: Vec<_> = files.iter().map(|file| file.path.as_path()).collect();
        integrity::model_snapshots(root, &paths, &paths)?;
        Ok(())
    }
}

/// Downloads a test's files the way `prepare` and `prepare_actions` download theirs.
#[cfg(test)]
pub(crate) fn fetch_files(
    root: &Path,
    files: serde_json::Value,
    stop: &AtomicBool,
    retries: u32,
    show: &impl Fn(Status),
) -> Result<()> {
    let files: Vec<ModelFile> = serde_json::from_value(files)?;
    let (contents, root) = (PathBuf::new(), root.to_owned());
    Installation {
        runtime: &Runtime::new(&root, true),
        contents,
        root,
    }
    .install(&files, stop, retries, show)
}

/// Starts a test's runner script the way `launch` starts the packaged one.
#[cfg(test)]
pub(crate) fn launch_script(
    script: &Path,
    key: &str,
    stop: &AtomicBool,
) -> Result<(Server, Session)> {
    let mut command = Server::command("python3");
    command.env("BOUBOU_LINK_KEY", key).arg(script);
    Server::start(command, Duration::from_secs(30), true, stop)
}

fn self_test(session: &mut Session, stop: &AtomicBool) -> Result<()> {
    session.send_event(json!({"type":"conversation.item.create","item":{
        "type":"message","role":"user","content":[{"type":"input_text","text":"Please say hello in English."}]
    }}))?;
    session.send_event(json!({"type":"response.create"}))?;
    let deadline = Instant::now() + Duration::from_secs(180);
    let mut text = false;
    let mut audio = false;
    while Instant::now() < deadline {
        check_cancel(stop)?;
        let Some(event) = session.read()? else {
            thread::sleep(Duration::from_millis(10));
            continue;
        };
        match event["type"].as_str() {
            Some("error") => bail!("The local reply failed."),
            Some("response.output_audio_transcript.delta") => {
                text |= event["delta"]
                    .as_str()
                    .is_some_and(|s| !s.trim().is_empty());
            }
            Some("response.output_audio.delta") => {
                use base64::{Engine, engine::general_purpose::STANDARD};
                let pcm = STANDARD.decode(event["delta"].as_str().unwrap_or_default())?;
                audio |= pcm.len() >= 2 && pcm.iter().any(|b| *b != 0);
            }
            Some("response.done") => {
                ensure!(
                    text && audio && event["response"]["status"] == "completed",
                    "Incomplete local reply."
                );
                return Ok(());
            }
            _ => {}
        }
    }
    bail!("The local reply timed out.")
}

/// One preparation for the selected app. The download can outlive the
/// selection briefly, but its result cannot authorize another session.
#[derive(Clone, Copy, PartialEq)]
enum Assistance {
    Waiting,
    Preparing,
    Verified,
    Requested,
    Failed,
    Releasing,
}

pub fn run(
    runtime: &Runtime,
    actions: &Receiver<Action>,
    retry: bool,
    automatic: &mut bool,
    show: impl Fn(Status) + Sync,
) -> Result<()> {
    let _owner = MailboxWriter::claim()?.context("Quit the other copy of BouBou and try again.")?;
    let data = dirs::data_dir()
        .context("Cannot locate Application Support.")?
        .join("boubou");
    integrity::safe_destination(&data, Path::new("desktop/qwen/install.lock"))?;
    let install = Installation {
        runtime,
        contents: env::current_exe()?
            .parent()
            .and_then(Path::parent)
            .context("Open BouBou from Applications.")?
            .to_owned(),
        root: data.join("desktop/qwen"),
    };
    let mailboxes = link::Mailboxes::new(Vec::new());
    answer(&install, mailboxes, actions, retry, automatic, show)
}

/// Sets up, and answers the apps, also while there is no runner.
pub(crate) fn answer(
    install: &impl Setup,
    mut mailboxes: link::Mailboxes,
    actions: &Receiver<Action>,
    retry: bool,
    automatic: &mut bool,
    show: impl Fn(Status) + Sync,
) -> Result<()> {
    let mut games: Vec<Game> = Vec::new();
    let mut panel = Panel::default();
    let mut speaker = Speaker::default();
    let stop = AtomicBool::new(false);
    // Whether the job sets BouBou up, which goes on after its app has left.
    let setting_up = AtomicBool::new(false);
    let cancel = AtomicBool::new(false);
    let progress = Mutex::new((0, 0));
    thread::scope(|scope| {
        // Signal both workers before the scope joins them, including on a Link error.
        struct Stop<'a>(&'a AtomicBool);
        impl Drop for Stop<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        let _cleanup = (Stop(&stop), Stop(&cancel));
        type Work = Result<(Server, Session, String)>;
        let mut job: Option<thread::ScopedJoinHandle<'_, Work>> = None;
        let mut download: Option<thread::ScopedJoinHandle<'_, Result<()>>> = None;
        let mut assistance = Assistance::Waiting;
        let mut running = None;
        // A runner can take over ten seconds to go. The apps still need answers meanwhile.
        let mut stopping: Option<thread::ScopedJoinHandle<'_, ()>> = None;
        let mut selected: Option<(usize, String)> = None;
        let mut previous = None;
        let mut ready = false;
        let mut paused = false;
        let mut requested = retry;
        let mut failed = false;
        // The model set of the last job here, or of an earlier launch.
        let mut profile = install.begun();
        loop {
            let mut unused: Option<(Server, Session)> = None;
            for action in actions.try_iter() {
                match action {
                    Action::Quit => return Ok(()),
                    Action::Assistance(on) => {
                        *automatic = on;
                        if !on {
                            cancel.store(true, Ordering::Release);
                            if let Some((index, _)) = &selected
                                && assistance == Assistance::Requested
                            {
                                games[*index].withdraw_assistance();
                                assistance = Assistance::Releasing;
                            } else if assistance != Assistance::Releasing {
                                assistance = Assistance::Waiting;
                            }
                        }
                    }
                    Action::Pause if !ready => {
                        stop.store(true, Ordering::Release);
                        paused = true;
                        failed = false;
                        requested = false;
                        show(Status::Paused);
                    }
                    Action::Start => {
                        if assistance == Assistance::Failed {
                            assistance = Assistance::Waiting;
                        }
                        paused = false;
                        failed = false;
                        requested = !ready;
                        if setting_up.load(Ordering::Acquire) {
                            // It can be waiting for a connection. A new setup tries at once.
                            stop.store(true, Ordering::Release);
                        }
                        if requested {
                            // The setup itself can still have to wait for the last runner to go.
                            show(Status::Checking);
                        }
                    }
                    Action::Remove
                        if ready
                            && selected.is_none()
                            && job.is_none()
                            && download.is_none()
                            && games.iter().all(|game| game.reserved().is_none()) =>
                    {
                        if let Some(task) = stopping.take() {
                            task.join().expect("runner stop");
                        }
                        install.remove()?;
                        show(Status::Removed);
                        return Ok(());
                    }
                    _ => {}
                }
            }

            // Keep finding, reading and acknowledging mailboxes even during a cold download or load.
            link::desktop::find_games(
                &mut mailboxes,
                &mut games,
                [selected.as_ref().map(|s| s.0), None],
            );
            let mut lost = None;
            for (index, game) in games.iter_mut().enumerate() {
                let owns = selected.as_ref().is_some_and(|(i, _)| *i == index);
                game.waits(if failed {
                    Waiting::Failed
                } else if paused {
                    Waiting::Paused
                } else if selected.is_some() && !owns {
                    Waiting::Busy
                } else {
                    Waiting::Loading
                });
                let talk = running
                    .as_mut()
                    .filter(|_| owns)
                    .map(|(server, session)| (server, session));
                let talks = talk.is_some();
                let result = game.tick(
                    talk,
                    true,
                    false,
                    &mut speaker,
                    &mut Captions,
                    &mut panel,
                    &stop,
                );
                speaker.forget();
                match result {
                    Err(error) if talks => lost = Some(error),
                    result => _ = result?,
                }
            }
            if let Some((server, _)) = &mut running
                && let Err(error) = server.check()
            {
                lost = Some(error);
            }
            if let Some(error) = lost
                && let Some((index, _)) = &selected
            {
                games[*index].runner_lost(Instant::now());
                cancel.store(true, Ordering::Release);
                assistance = Assistance::Waiting;
                unused = running.take();
                ready = false;
                failed = true;
                show(Status::Attention(error.to_string()));
            }
            if let Some((index, epoch)) = &selected
                && games[*index].reserved() != Some(epoch)
            {
                cancel.store(true, Ordering::Release);
                assistance = Assistance::Waiting;
                if !setting_up.load(Ordering::Acquire) {
                    stop.store(true, Ordering::Release);
                }
                unused = unused.or(running.take());
                selected = None;
            }
            if download.as_ref().is_some_and(|t| t.is_finished()) {
                let result = download.take().unwrap().join().expect("action preparation");
                if !cancel.load(Ordering::Acquire) {
                    assistance = if result.is_ok() {
                        Assistance::Verified
                    } else {
                        Assistance::Failed
                    };
                }
            }
            if job.as_ref().is_some_and(|task| task.is_finished()) {
                let result = job.take().unwrap().join().expect("desktop worker");
                let wanted = !stop.load(Ordering::Acquire);
                // Only the person can end a setup for good.
                requested |= setting_up.swap(false, Ordering::AcqRel) && !wanted && !paused;
                match result {
                    Ok((server, session, key)) => {
                        unused = Some((server, session));
                        if wanted {
                            (ready, requested) = (true, false);
                            previous = None;
                            if let Some((index, _)) = &selected
                                && Some(games[*index].profile()) == profile
                            {
                                // Game::tick opens a fresh conversation before sending any app input.
                                games[*index].runner_key = key;
                                running = unused.take();
                            }
                        }
                    }
                    Err(error) if wanted => {
                        failed = true;
                        ready = false;
                        show(Status::Attention(error.to_string()));
                    }
                    Err(_) => {}
                }
            }
            if let Some(runner) = unused {
                stopping = Some(scope.spawn(move || drop(runner)));
            }
            if selected.is_none() && (job.is_none() || setting_up.load(Ordering::Acquire)) {
                selected = games.iter().enumerate().find_map(|(index, game)| {
                    if game.eligible() {
                        Some((index, game.reserved()?.to_owned()))
                    } else {
                        None
                    }
                });
            }
            let eligible = selected
                .as_ref()
                .filter(|(index, _)| games[*index].eligible());
            // This app can need another model set than the last one.
            let other = eligible
                .map(|(index, _)| games[*index].profile())
                .filter(|needed| profile != Some(needed));
            // What failed for one set says nothing about another.
            failed &= other.is_none();
            if paused || failed {
                thread::sleep(Duration::from_millis(100));
                continue;
            }
            // The first download waits until an app asks for BouBou. From then on, each launch
            // completes or updates what is there.
            if job.is_none() && profile.is_none() {
                let opened = requested;
                let first = games.iter().find(|game| game.reserved().is_some());
                profile = first.map(Game::profile);
                requested = profile.is_some();
                if opened && !requested {
                    show(Status::Standby);
                }
            }
            if other.is_some() {
                if job.is_none() {
                    (profile, ready, requested) = (other, false, true);
                } else if setting_up.load(Ordering::Acquire) {
                    stop.store(true, Ordering::Release);
                }
            }
            // Two runners at once could need more memory than the Mac has.
            let stopped = stopping.as_ref().is_none_or(|task| task.is_finished());
            if job.is_none() && running.is_none() && stopped && (requested || eligible.is_some()) {
                let (stop, setting_up, show) = (&stop, &setting_up, &show);
                stop.store(false, Ordering::Release);
                let setup = requested;
                setting_up.store(setup, Ordering::Release);
                requested = false;
                let key = match eligible {
                    Some((index, _)) => games[*index].runner_key.clone(),
                    None => link::runner_key()?,
                };
                let profile = profile.expect("an app or an earlier setup chose it");
                job = Some(scope.spawn(move || {
                    if setup {
                        show(Status::Checking);
                    }
                    install.prepare(profile, stop, &|status| {
                        // An earlier setup or an update left files to download.
                        if matches!(status, Status::Download(..)) {
                            setting_up.store(true, Ordering::Release);
                        }
                        show(status);
                    })?;
                    check_cancel(stop)?;
                    let setup = setting_up.load(Ordering::Acquire);
                    if setup {
                        show(Status::Testing);
                    }
                    let mut waited = false;
                    let (server, mut session) = loop {
                        match install.launch(profile, &key, stop) {
                            Err(error)
                                if matches!(
                                    error.downcast_ref(),
                                    Some(boubou_runtime::workers::pool::Unavailable::Capacity)
                                ) =>
                            {
                                // A CLI or API session can release the memory on its own.
                                // Keep the verified files and this game's position in line.
                                if !waited {
                                    show(Status::WaitingForMemory);
                                    waited = true;
                                }
                                for _ in 0..10 {
                                    thread::sleep(Duration::from_millis(100));
                                    check_cancel(stop)?;
                                }
                            }
                            result => {
                                break result.context("Could not start BouBou. Try again.")?;
                            }
                        }
                    };
                    if waited {
                        show(if setup {
                            Status::Testing
                        } else {
                            Status::Loading
                        });
                    }
                    if setup {
                        self_test(&mut session, stop)
                            .context("BouBou could not complete a local reply. Try again.")?;
                    }
                    Ok((server, session, key))
                }));
            }
            // The runner can release the weights even if the app is paused.
            if assistance == Assistance::Releasing
                && let Some((index, _)) = &selected
                && games[*index].configure_assistance(false)
            {
                assistance = Assistance::Waiting;
            }
            if let Some((index, _)) = eligible
                && running.is_some()
            {
                let game = &mut games[*index];
                if !game.linked() {
                    game.activate_text();
                }
                if game.assistance() == Some(false) {
                    match assistance {
                        Assistance::Waiting if *automatic && download.is_none() => {
                            cancel.store(false, Ordering::Release);
                            *progress.lock().unwrap() = (0, 0);
                            download =
                                Some(scope.spawn(|| install.prepare_actions(&cancel, &progress)));
                            assistance = Assistance::Preparing;
                        }
                        Assistance::Verified if game.configure_assistance(true) => {
                            assistance = Assistance::Requested;
                        }
                        Assistance::Requested if !game.assistance_pending() => {
                            assistance = Assistance::Failed;
                        }
                        _ => {}
                    }
                }
            }
            if ready {
                let state = match selected.as_ref() {
                    None if download.is_some() => Status::StoppingDownload,
                    None => Status::Ready,
                    Some((index, _)) => {
                        games[*index]
                            .connected_app()
                            .map_or(Status::Loading, |name| match assistance {
                                Assistance::Preparing => {
                                    let (done, total) = *progress.lock().unwrap();
                                    Status::PreparingActions(name.to_owned(), done, total)
                                }
                                Assistance::Verified | Assistance::Requested
                                    if games[*index].assistance() == Some(false) =>
                                {
                                    Status::PreparingActions(name.to_owned(), 0, 0)
                                }
                                Assistance::Failed => Status::ActionsUnavailable(name.to_owned()),
                                _ => Status::Connected(name.to_owned()),
                            })
                    }
                };
                if previous.as_ref() != Some(&state) {
                    show(state.clone());
                    previous = Some(state);
                }
            }
            thread::sleep(Duration::from_millis(if running.is_some() {
                12
            } else {
                100
            }));
        }
    })
}

#[test]
fn resume_requires_only_space_for_the_remaining_bytes() {
    let folder = env::temp_dir().join(format!("boubou-space-{}", std::process::id()));
    fs::create_dir(&folder).unwrap();
    let file = folder.join("model.bin");
    let spec = Download {
        name: "model.bin",
        size: 100,
        url: "",
        sha256: "",
    };
    let files = [(file.as_path(), &spec)];
    assert!(transfer_size(&files, 40).is_err());
    fs::write(folder.join("model.bin.part"), [0; 60]).unwrap();
    assert!(transfer_size(&files, 39).is_err());
    assert_eq!(transfer_size(&files, 40).unwrap(), 100);
    fs::remove_dir_all(folder).unwrap();
}
