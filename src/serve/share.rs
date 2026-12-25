//! One private voice that the person at the terminal shares for this run. Apps get a random ID and
//! its language. Where the voice is and what it is called stay on this computer.

use super::{CONFIRMING, Desk, WAITING};
use crate::library::Pinned;
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::{
    fs::{self, DirBuilder, File},
    io::Read,
    os::unix::fs::DirBuilderExt,
    path::PathBuf,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread,
    time::{Duration, Instant},
};

const STOPPED: &str = "Stopped sharing. New requests for the voice are refused.";
const CHANGED: &str = "The shared voice's files changed, so it is no longer shared. Restart with --share-voice to share the new version.";
const REFUSED: &str =
    "The voice runner can no longer read the shared voice, so it is no longer shared.";
const CLEARED: &str =
    "The voice runner has cleared the recording. To share again, restart with --share-voice.";
const UNCONFIRMED: &str =
    "The voice runner did not confirm that it cleared the recording. Boubou is replacing it.";
/// How often to look at the voice's files.
const LOOKING: Duration = Duration::from_secs(1);

pub struct Share {
    id: String,
    voice: Pinned,
    /// Set until the voice is withdrawn. A run shares it only once.
    on: AtomicBool,
    /// Whether the runner refused the voice while it was shared. It then never reads it again.
    refused: AtomicBool,
    /// What the runner needs to find and check the voice.
    pub(crate) runner: String,
}

impl Share {
    pub(crate) fn new(voice: &Pinned) -> Result<Self> {
        let mut random = [0; 4];
        File::open("/dev/urandom")?.read_exact(&mut random)?;
        let id = format!("shared-{}", crate::assets::hex(&random));
        let (code, title) = voice.language;
        let runner = json!({
            "id": id, "code": code, "language": title.to_lowercase(), "files": voice.files()?,
        });
        Ok(Self {
            runner: runner.to_string(),
            id,
            voice: voice.clone(),
            on: AtomicBool::new(true),
            refused: AtomicBool::new(false),
        })
    }

    pub(super) fn on(&self) -> bool {
        self.on.load(Ordering::SeqCst)
    }

    /// Tells the runner whether a request that names the voice may have it.
    pub(super) fn header(&self) -> &'static str {
        if self.on() {
            "Boubou-Shared-Voice: live\r\n"
        } else {
            "Boubou-Shared-Voice: withdrawn\r\n"
        }
    }

    /// Whether the voice was withdrawn from the reading whose reply starts with `head`.
    pub(super) fn withdrawn_from(&self, head: &[u8]) -> bool {
        let id = self.id.as_bytes();
        !self.on() && head.windows(id.len()).any(|part| part == id)
    }

    /// Notes whether the reply that starts with `head` refuses the voice. The runner has no other 409.
    pub(super) fn note_refusal(&self, head: &[u8]) {
        if head.starts_with(b"HTTP/1.1 409 ") {
            self.refused.store(true, Ordering::SeqCst);
        }
    }

    /// The voice list `public` with this voice at its end.
    pub(super) fn listed(&self, public: &str) -> String {
        let (code, title) = self.voice.language;
        let mut list: Value = serde_json::from_str(public).expect("generated voice catalog");
        let voices = list["voices"].as_array_mut().expect("a list of voices");
        voices.push(json!({
            "id": self.id, "name": "Shared voice", "languages": [{"code": code, "title": title}],
        }));
        list.to_string()
    }

    /// What the person at the terminal reads once Boubou is ready.
    pub(super) fn ready(&self) -> [String; 2] {
        [
            format!(
                "Sharing a private voice as {} ({}, read by {}).",
                self.id,
                self.voice.language.1,
                self.voice.reader_name()
            ),
            "Anyone with the key can have it read any text. Press W to stop sharing it.".into(),
        ]
    }
}

/// Withdraws the shared voice, for the person at the terminal, because its files changed or
/// because the runner cannot read it.
#[derive(Clone)]
pub(super) struct Sharing {
    share: Arc<Share>,
    desk: Weak<Desk>,
    /// What the person should read. Only the thread that reads the keys writes to the terminal.
    news: Sender<&'static str>,
}

impl Sharing {
    /// Withdraws the voice as soon as one of its files changes, even if nothing reads it, or the
    /// runner refuses it.
    pub(super) fn watch(share: Arc<Share>, desk: &Arc<Desk>) -> (Self, Receiver<&'static str>) {
        let (news, told) = mpsc::channel();
        let desk = Arc::downgrade(desk);
        let sharing = Self { share, desk, news };
        let watching = sharing.clone();
        // A folder that does not answer holds up only this thread.
        thread::spawn(move || {
            while watching.share.on() && watching.desk().is_some() {
                // First, because a change of the files can also be why the runner refused.
                let refused = watching.share.refused.load(Ordering::SeqCst);
                if watching.share.voice.changed() {
                    watching.withdraw(CHANGED);
                } else if refused {
                    watching.withdraw(REFUSED);
                }
                thread::sleep(LOOKING);
            }
        });
        (sharing, told)
    }

    /// `None` once Boubou is stopping, which ends the runner and all it holds.
    fn desk(&self) -> Option<Arc<Desk>> {
        self.desk.upgrade().filter(|desk| !desk.closing())
    }

    /// What W does.
    pub(super) fn stop(&self) {
        if !self.withdraw(STOPPED) {
            let _ = self.news.send("The voice is no longer shared.");
        }
    }

    /// Refuses the voice from now on and has the runner clear it. False if it was withdrawn before.
    fn withdraw(&self, why: &'static str) -> bool {
        // Before looking for the runner. A request that still found the voice shared uses this
        // runner or an earlier one, and a later runner is told that the voice was withdrawn.
        if !self.share.on.swap(false, Ordering::SeqCst) {
            return false;
        }
        let _ = self.news.send(why);
        let clearing = self.clone();
        thread::spawn(move || clearing.clear());
        true
    }

    /// Asks the runner to clear the voice until one confirms it. One that does not is replaced.
    fn clear(&self) {
        let mut replacing = false;
        while let Some(desk) = self.desk() {
            let service = desk.service();
            let api = service.api().expect("a service with a voice");
            let until = Instant::now() + CONFIRMING;
            if let Ok(true) = api.ask("POST /private/forget", &desk.closing, until) {
                let _ = self.news.send(CLEARED);
                return;
            }
            // A runner that has stopped holds nothing. The next one confirms it.
            if !replacing && api.runner_reserved() && !desk.closing() {
                replacing = true;
                let _ = self.news.send(UNCONFIRMED);
                if let Some(stuck) = &api.stuck {
                    stuck.store(true, Ordering::SeqCst);
                }
            }
            drop((service, desk));
            thread::sleep(WAITING);
        }
    }
}

/// The temporary folder of the runners that read a shared voice. A runner that crashes or is killed
/// cannot delete its copy of the recording, so Boubou does.
pub(crate) struct Temporary(pub(crate) PathBuf);

impl Temporary {
    pub(crate) fn new() -> Result<Self> {
        let mut random = [0; 16];
        File::open("/dev/urandom")?.read_exact(&mut random)?;
        let name = format!("boubou-shared-{}", crate::assets::hex(&random));
        let folder = Self(std::env::temp_dir().join(name));
        folder.create()?;
        Ok(folder)
    }

    fn create(&self) -> Result<()> {
        let made = DirBuilder::new().mode(0o700).create(&self.0);
        made.context("Cannot create a temporary folder for the shared voice")
    }

    /// Deletes what a stopped runner left, for the next one.
    pub(crate) fn clear(&self) -> Result<()> {
        fs::remove_dir_all(&self.0)
            .context("Cannot delete the temporary folder of the shared voice")?;
        self.create()
    }
}

impl Drop for Temporary {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.0) {
            eprintln!("Cannot delete the temporary folder of the shared voice: {error}\r");
        }
    }
}
