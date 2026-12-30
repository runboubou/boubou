//! The small local log of the desktop app (#181 §3.1). It holds only the fixed events below, so no
//! speech, text, prompt, app name, path or secret can get in. Nothing is uploaded.

use super::console::desktop_status::{Setup, Trouble, VoiceOff};
use crate::LOG_FILES as LOGS;
use std::{
    cell::Cell,
    fmt,
    fs::{self, OpenOptions},
    io::{self, Seek, SeekFrom, Write},
    panic::{self, Location},
    path::{Path, PathBuf},
    sync::{
        OnceLock,
        mpsc::{Receiver, SyncSender, sync_channel},
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

/// The limit of each part of the log.
const PART_SIZE: u64 = 256 << 10;
/// Lines that wait for the disk. While it does not answer, later ones are dropped.
const QUEUED: usize = 64;
/// How long a panic or Quit waits for the disk.
const FLUSH: Duration = Duration::from_secs(1);
/// The threads that a panic may name.
const THREADS: [&str; 8] = [
    "main",
    "game link",
    "link-writer",
    "talk key",
    "microphone check",
    "sound output",
    "voice program",
    "message",
];

/// Everything that the log can say. It is `Copy`, so no field can own text. Add only numbers and
/// names that are fixed in this code.
#[derive(Clone, Copy)]
pub enum Event<'a> {
    Started,
    /// How far the setup of the runner is.
    Setup(Setup),
    Phase(Phase),
    /// Why games get no answer, the connected game has no voice, or it only chats.
    Trouble(Trouble),
    VoiceOff(VoiceOff),
    /// From the release of the talk key to the first sound of the reply.
    FirstAudio(Duration),
    /// Only the compiler makes a `Location`, never from text of a running app.
    Panic(&'a Location<'a>),
    Quit,
}

/// How far the game link is, without the name of the app.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// A runner loads for a game, or the game has not answered yet.
    Preparing,
    Connected {
        sound: bool,
    },
    Released,
}

impl fmt::Display for Event<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Started => write!(f, "started version={}", env!("CARGO_PKG_VERSION")),
            Self::Setup(setup) => write!(f, "setup={setup:?}"),
            Self::Phase(phase) => write!(f, "phase={phase:?}"),
            Self::Trouble(why) => write!(f, "trouble={why:?}"),
            Self::VoiceOff(why) => write!(f, "voice_off={why:?}"),
            Self::FirstAudio(after) => write!(f, "first_audio_ms={}", after.as_millis()),
            Self::Panic(at) => {
                // The compiler names our own files relative to the repository, and the files of
                // other packages by where they were on the machine that built this.
                let file = at.file().replace('\\', "/");
                if ["runtime/", "server/", "desktop/", "game-link/"]
                    .iter()
                    .any(|own| file.starts_with(own))
                {
                    write!(f, "panic={file}:{}", at.line())?;
                } else {
                    f.write_str("panic=elsewhere")?;
                }
                let thread = thread::current();
                match THREADS.iter().find(|own| thread.name() == Some(own)) {
                    Some(own) => write!(f, " thread={own:?}"),
                    None => Ok(()),
                }
            }
            Self::Quit => f.write_str("quit"),
        }
    }
}

enum Message {
    Line(String),
    /// Answered once everything before it is written.
    Flush(SyncSender<()>),
}

struct Log(SyncSender<Message>);

impl Log {
    /// A thread of its own writes, so no caller waits for the disk. `None` without that thread.
    fn open(folder: &Path) -> Option<Self> {
        let (log, messages) = sync_channel(QUEUED);
        let folder = folder.to_owned();
        thread::Builder::new()
            .name("log".into())
            .spawn(move || write_all(&folder, &messages))
            .ok()?;
        Some(Self(log))
    }

    fn note(&self, event: Event) {
        let time = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default();
        // The same time as in the reports of the game link.
        let (seconds, millis) = (time.as_secs(), time.subsec_millis());
        let line = format!("{seconds}.{millis:03} {event}\n");
        let _ = self.0.try_send(Message::Line(line));
    }

    fn flush(&self) {
        let (done, written) = sync_channel(1);
        if self.0.try_send(Message::Flush(done)).is_ok() {
            let _ = written.recv_timeout(FLUSH);
        }
    }
}

fn write_all(folder: &Path, messages: &Receiver<Message>) {
    for message in messages {
        match message {
            // Without a log, BouBou works the same.
            Message::Line(line) => drop(write(folder, &line)),
            Message::Flush(done) => drop(done.try_send(())),
        }
    }
}

/// Opens the file for each line, so it can be read, moved or deleted any time.
fn write(folder: &Path, line: &str) -> io::Result<()> {
    fs::create_dir_all(folder)?;
    let [path, old, oldest] = LOGS.map(|part| folder.join(part));
    let open = |path: &PathBuf| {
        let mut file = (OpenOptions::new().write(true).create(true).truncate(false)).open(path)?;
        let size = file.seek(SeekFrom::End(0))?;
        io::Result::Ok((file, size))
    };
    let (mut file, mut size) = open(&path)?;
    if size + line.len() as u64 > PART_SIZE {
        drop(file);
        if old.exists() {
            fs::rename(&old, oldest)?;
        }
        // If a part cannot move, the line is lost, and the log does not grow.
        fs::rename(&path, old)?;
        (file, size) = open(&path)?;
    }
    file.write_all(line.as_bytes()).inspect_err(|_| {
        // A full disk can take a part of the line, and the next one must not follow that.
        let _ = file.set_len(size);
    })
}

/// Only the desktop app opens it. Everywhere else, `note` does nothing.
static LOG: OnceLock<Log> = OnceLock::new();

/// Notes Quit when it is dropped.
pub struct Open(());

/// Opens the log in `folder` for the rest of the process, and notes every panic.
pub fn open(folder: &Path) -> Open {
    if let Some(log) = Log::open(folder)
        && LOG.set(log).is_ok()
    {
        let before = panic::take_hook();
        panic::set_hook(Box::new(move |panic| {
            if let Some(at) = panic.location() {
                note(Event::Panic(at));
                flush();
            }
            before(panic);
        }));
    }
    note(Event::Started);
    Open(())
}

impl Drop for Open {
    fn drop(&mut self) {
        if !thread::panicking() {
            note(Event::Quit);
        }
        flush();
    }
}

/// Adds `event` to the log, without waiting for it. A line that finds no room is lost.
pub fn note(event: Event) {
    #[cfg(test)]
    tests::HERE.with_borrow(|log| log.iter().for_each(|log| log.note(event)));
    if let Some(log) = LOG.get() {
        log.note(event);
    }
}

fn flush() {
    if let Some(log) = LOG.get() {
        log.flush();
    }
}

// The game thread handles both the recording and playback. Only an explicit
// transcript source identifies the answer whose first sound we can time.
#[derive(Clone, Copy)]
struct Release {
    at: Instant,
    answer: Option<u64>,
    playing: bool,
}

thread_local! {
    static RELEASED: Cell<Option<Release>> = const { Cell::new(None) };
}

pub(crate) fn released(at: Option<Instant>) {
    RELEASED.set(at.map(|at| Release {
        at,
        answer: None,
        playing: false,
    }));
}

pub(crate) fn answering(request: u64) {
    if let Some(mut release) = RELEASED.get() {
        release.answer = Some(request);
        RELEASED.set(Some(release));
    }
}

pub(crate) fn audio(request: u64, alone: bool) {
    // The device reports first sound without an item ID. Skip ambiguous
    // overlaps instead of attributing queued speech to the wrong question.
    if let Some(mut release) = RELEASED.get() {
        release.playing = alone && release.answer == Some(request);
        RELEASED.set(Some(release));
    }
}

pub(super) fn first_audio(now: Instant) {
    if let Some(release) = RELEASED.get()
        && release.playing
    {
        RELEASED.set(None);
        note(Event::FirstAudio(now.saturating_duration_since(release.at)));
    }
}

#[cfg(test)]
pub(super) mod tests;
