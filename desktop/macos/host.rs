//! The first Mac profile accepts typed turns. No audio device or terminal is opened.
use super::*;
use crate::{
    audio::Device,
    check_cancel,
    link::{self, Game},
    live::Speaker,
    owner::MailboxWriter,
    talk::Panel,
};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver},
    },
    thread,
    time::Instant,
};

const PROFILE: &str = "pocket-tts:english_2026-10";

pub enum Action {
    Start,
    Pause,
    Remove,
    Quit,
}

#[derive(PartialEq, Clone)]
pub enum Status {
    Checking,
    Download(u64, u64),
    Testing,
    Paused,
    Ready(u64),
    Loading,
    Connected(String),
    Attention(String),
    Removed,
}

struct Installation {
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

impl Installation {
    fn prepare(&self, stop: &AtomicBool, show: &impl Fn(Status), offline: bool) -> Result<u64> {
        if !offline {
            show(Status::Checking);
        }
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
        let files = needed(PROFILE, &Voices::default(), &dir)?;
        let root = &self.root;
        let _lock = assets::preparation_lock(root)?;
        let mut specs = Vec::new();
        for file in &files {
            integrity::safe_destination(root, &file.path)?;
            specs.push((root.join(&file.path), file.download()?));
        }
        let mut missing = Vec::new();
        for ((path, spec), valid) in specs.iter().zip(assets::verified_all(&specs)?) {
            if !valid {
                missing.push((path.as_path(), spec));
            }
        }
        ensure!(
            !offline || missing.is_empty(),
            "Open BouBou to finish setup."
        );
        let total = transfer_size(&missing, fs2::available_space(root)?)?;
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
            assets::fetch_observed(spec, folder, offline, &|bytes| {
                check_cancel(stop)?;
                show(Status::Download(done + bytes, total));
                Ok(())
            })
            .context("Could not finish the download. Check your connection and retry.")?;
            done += spec.size;
        }
        let paths: Vec<_> = files.iter().map(|file| file.path.as_path()).collect();
        integrity::model_snapshots(root, &paths, &paths)?;
        Ok(files.iter().map(|file| file.size).sum())
    }

    fn launch(&self, key: &str, stop: &AtomicBool) -> Result<(Server, Session)> {
        let runtime = self.contents.join("Helpers/BouBou Runtime.app/Contents");
        let dir = self.contents.join("Resources/qwen");
        let mut command = Server::command(runtime.join("MacOS/python3.11"));
        // Only the sealed Python home and package scripts participate in imports.
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", dirs::home_dir().context("No home directory.")?)
            .env("TMPDIR", env::temp_dir())
            .env("PYTHONHOME", runtime.join("Resources"))
            .env("HF_HUB_OFFLINE", "1")
            .env("BOUBOU_LINK_KEY", key)
            .args(["-s", "-P", "-B"])
            .arg(dir.join("mac.py"))
            .arg(PROFILE)
            .arg(&self.root)
            .arg(dir.join("models.json"));
        Server::start(command, Duration::from_secs(300), true, stop)
    }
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

struct Captions;

impl Device for Captions {
    fn enqueue(&mut self, _: &[i16]) -> Result<()> {
        Ok(())
    }
    fn clear(&mut self) -> Result<()> {
        Ok(())
    }
    fn pending_samples(&self) -> usize {
        0
    }
    fn check_error(&self) -> Result<()> {
        Ok(())
    }
}

pub fn run(actions: &Receiver<Action>, retry: bool, show: impl Fn(Status) + Sync) -> Result<()> {
    let _owner = MailboxWriter::claim()?.context("Quit the other copy of BouBou and try again.")?;
    let data = dirs::data_dir()
        .context("Cannot locate Application Support.")?
        .join("boubou");
    integrity::safe_destination(&data, Path::new("desktop/qwen/install.lock"))?;
    let install = Installation {
        contents: env::current_exe()?
            .parent()
            .and_then(Path::parent)
            .context("Open BouBou from Applications.")?
            .to_owned(),
        root: data.join("desktop/qwen"),
    };
    let mut games = link::folders(Vec::new())
        .into_iter()
        .map(Game::waiting)
        .collect::<Result<Vec<_>>>()?;
    let mut panel = Panel::new(true);
    let mut speaker = Speaker::new();
    let (_sender, captured) = mpsc::channel();
    let stop = AtomicBool::new(false);
    thread::scope(|scope| {
        type Work = Result<(Server, Session, String, u64)>;
        let mut job: Option<thread::ScopedJoinHandle<'_, Work>> = None;
        let mut running = None;
        let mut selected: Option<(usize, String)> = None;
        let mut previous = None;
        let mut ready = None;
        let mut paused = false;
        let mut requested = retry;
        let mut setting_up = false;
        let mut failed = false;
        loop {
            for action in actions.try_iter() {
                match action {
                    Action::Quit => {
                        stop.store(true, Ordering::Release);
                        return Ok(());
                    }
                    Action::Pause if ready.is_none() => {
                        stop.store(true, Ordering::Release);
                        paused = true;
                        requested = false;
                        show(Status::Paused);
                    }
                    Action::Start => {
                        paused = false;
                        failed = false;
                        requested = ready.is_none();
                    }
                    Action::Remove
                        if ready.is_some()
                            && selected.is_none()
                            && job.is_none()
                            && games.iter().all(|game| game.reserved().is_none()) =>
                    {
                        if install.root.exists() {
                            fs::remove_dir_all(&install.root)?;
                        }
                        show(Status::Removed);
                        return Ok(());
                    }
                    _ => {}
                }
            }

            // Keep reading and acknowledging each mailbox even during a cold download or load.
            for (index, game) in games.iter_mut().enumerate() {
                let owns = selected.as_ref().is_some_and(|(i, _)| *i == index);
                game.busy(selected.is_some() && !owns);
                let talk = running
                    .as_mut()
                    .filter(|_| owns)
                    .map(|(server, session)| (server, session, &captured));
                game.tick(
                    talk,
                    true,
                    false,
                    &mut speaker,
                    &mut Captions,
                    &mut panel,
                    &stop,
                )?;
                speaker.chunks.clear();
            }
            if let Some((index, epoch)) = &selected
                && games[*index].reserved() != Some(epoch)
            {
                if !setting_up {
                    stop.store(true, Ordering::Release);
                }
                running = None;
                selected = None;
            }
            if job.as_ref().is_some_and(|task| task.is_finished()) {
                setting_up = false;
                let result = job.take().unwrap().join().expect("desktop worker");
                if !stop.load(Ordering::Acquire) {
                    match result {
                        Ok((server, session, key, size)) => {
                            ready = Some(size);
                            previous = None;
                            if let Some((index, _)) = &selected {
                                // Game::tick opens a fresh conversation before sending any app input.
                                games[*index].runner_key = key;
                                running = Some((server, session));
                            }
                        }
                        Err(error) => {
                            failed = true;
                            ready = None;
                            show(Status::Attention(error.to_string()));
                        }
                    }
                }
            }
            if selected.is_none() && (job.is_none() || setting_up) {
                selected = games.iter().enumerate().find_map(|(index, game)| {
                    if game.eligible() {
                        Some((index, game.reserved()?.to_owned()))
                    } else {
                        None
                    }
                });
            }
            if paused || failed {
                thread::sleep(Duration::from_millis(100));
                continue;
            }
            let eligible = selected
                .as_ref()
                .filter(|(index, _)| games[*index].eligible());
            if job.is_none() && running.is_none() && (requested || eligible.is_some()) {
                let stop = &stop;
                stop.store(false, Ordering::Release);
                let install = &install;
                let show = &show;
                let setup = requested;
                setting_up = setup;
                requested = false;
                let key = games[eligible.map_or(0, |(index, _)| *index)]
                    .runner_key
                    .clone();
                job = Some(scope.spawn(move || {
                    let size = install.prepare(stop, show, !setup)?;
                    check_cancel(stop)?;
                    if setup {
                        show(Status::Testing);
                    }
                    let (server, mut session) = install
                        .launch(&key, stop)
                        .context("Could not start BouBou. Try again.")?;
                    if setup {
                        self_test(&mut session, stop)
                            .context("BouBou could not complete a local reply. Try again.")?;
                    }
                    Ok((server, session, key, size))
                }));
            }
            if let Some((index, _)) = eligible
                && let Some((server, _)) = &mut running
            {
                server.check()?;
                let game = &mut games[*index];
                if !game.linked() {
                    game.activate_text(PROFILE);
                }
            }
            if let Some(size) = ready {
                let state = match selected.as_ref() {
                    None => Status::Ready(size),
                    Some((index, _)) => games[*index]
                        .connected_app()
                        .map_or(Status::Loading, |name| Status::Connected(name.to_owned())),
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
