//! Game Link binds each desktop session to a fresh pair of file identities.
//! The mailbox owns delivery. Realtime owns the conversation.
pub(crate) mod app;
pub(crate) mod desktop;
mod events;
mod finder;
mod press;
mod protocol;
mod report;
mod requests;
#[cfg(test)]
mod tests;
mod writer;

use anyhow::{Context, Result};
use app::{App, Button};
#[cfg(windows)]
use boubou_runtime::platform::random_hex as token;
use boubou_runtime::{
    Unavailable,
    activity::{Activity, Operation, Phase, Source},
    models::catalog::Selection,
    realtime::{
        Command, Event, Heard, Interrupt, Item, Output, Response, Session, Status, Target, Update,
    },
};
use desktop::{Setup, Waiting};
use finder::MailboxKind;
pub(crate) use finder::Mailboxes;
use press::Voice;
use protocol::{APP_BYTES, Frame, HOST_BYTES, Input, MAX, Outbox, Request, refusal};
#[cfg(windows)]
pub use report::reports_folder;
use requests::{Pending, Requests};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs,
    io::Read,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime},
};
#[cfg(all(test, windows))]
pub(crate) use tests::DesktopKeyFixture;
use writer::Writer;

const HEARTBEAT: Duration = Duration::from_secs(1);
const STALE: Duration = Duration::from_secs(2);
const SILENT: Duration = Duration::from_secs(5);

fn is_recent(modified: SystemTime) -> bool {
    !modified.elapsed().is_ok_and(|age| age > SILENT)
}

#[cfg(unix)]
fn token<const N: usize>() -> Result<String> {
    let mut bytes = [0; N];
    fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(boubou_runtime::hex(&bytes))
}

#[derive(Debug, Clone, Copy, serde::Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DeliveryStatus {
    Completed,
    Interrupted,
    TextOnly,
    Failed,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Playback {
    pub item: String,
    pub samples: u64,
    pub rate: u32,
    pub status: DeliveryStatus,
}

/// Native players report a final, absolute sample count for every item.
pub(crate) trait Host {
    fn session(&self) -> &Session;
    fn check(&mut self) -> Result<Vec<Playback>>;
    fn silence(&mut self) -> Result<Vec<Playback>>;
    /// Earliest usable sample in a warm microphone after local playback.
    #[cfg(windows)]
    fn capture_after(&self) -> Option<Instant> {
        None
    }
    fn play(&mut self, item: &str, pcm: Vec<i16>, rate: u32) -> Result<()>;
    fn finish(&mut self, item: &str) -> Result<()>;
    fn playing(&self) -> bool;
    fn blocks_capture(&self, press: Instant) -> bool;
    fn full(&self) -> bool;
}

pub(crate) struct Game {
    folder: PathBuf,
    origin: MailboxKind,
    watching: bool,
    writer: Writer,
    prefix: String,
    retired: HashSet<String>,
    waiting: Waiting,
    binding: Option<Binding>,
}

#[derive(Clone, Copy, PartialEq)]
enum Files {
    Unchecked,
    Needed,
    Probing,
    Preparing,
    Ready,
}

#[derive(PartialEq)]
enum Connection {
    Idle,
    Starting,
    Linked,
}

struct Binding {
    load: String,
    host: String,
    setup: Result<Setup, Value>,
    confirmed: bool,
    connection: Connection,
    ready: Option<Value>,
    position: Option<String>,
    publication: u64,
    received: u64,
    through: u64,
    cut: u64,
    foreground: u64,
    stop: bool,
    heard: Instant,
    next_beat: Instant,
    input: Input,
    pending: VecDeque<Pending>,
    out: Outbox,
    voice: Voice,
    requests: Requests,
    caption: Option<protocol::Caption>,
    caption_changed: bool,
    playing: bool,
    playback: &'static str,
    waiting: Waiting,
    dirty: bool,
    operation: Option<Operation>,
    /// A terminal preparation outcome belongs to this binding until an explicit retry.
    halted: Option<Waiting>,
    retry: Option<u64>,
    /// This load has used its one automatic retry after verification.
    retried: bool,
    files: Files,
    deferred: Option<(Instant, Waiting)>,
    /// A record awaits its first write. Heartbeats alone never set this.
    delivering: bool,
}

impl Game {
    fn at(folder: PathBuf, origin: MailboxKind) -> Result<Self> {
        let writer = Writer::new(folder.clone(), origin.clone())?;
        Ok(Self {
            folder,
            origin,
            writer,
            watching: true,
            prefix: String::new(),
            retired: HashSet::new(),
            waiting: Waiting::Loading,
            binding: None,
        })
    }

    fn app(&self) -> Option<App<'_>> {
        Some(App::of(
            &self.origin,
            &self.binding.as_ref()?.setup.as_ref().ok()?.game,
        ))
    }

    /// A mod folder is a display label only. Input authority still belongs to the game.
    fn label(&self) -> Option<String> {
        let setup = self.binding.as_ref()?.setup.as_ref().ok()?;
        if matches!(self.origin, MailboxKind::Mod { .. })
            && let Some(name) = self.folder.file_name().and_then(|s| s.to_str())
            && !name.trim().is_empty()
            && name.len() <= 64
            && !name.contains(char::is_control)
        {
            return Some(name.to_owned());
        }
        Some(setup.game.clone())
    }

    fn reserved(&self) -> Option<&str> {
        let b = self.binding.as_ref()?;
        (b.confirmed && b.setup.is_ok() && b.halted.is_none()).then_some(&b.host)
    }

    /// Gives up the reservation. Heartbeats, a pause or a gap cannot ask again.
    pub(crate) fn halt(&mut self, reason: Waiting) {
        if let Some(b) = &mut self.binding {
            b.halted = Some(reason);
            b.retry = None;
            b.release();
        }
    }

    pub(crate) fn operation(&self) -> Option<Operation> {
        self.binding.as_ref()?.operation.clone()
    }

    /// Protects a confirmed reservation, even while paused, and reports its state.
    /// While maintenance refuses admission, the game keeps waiting.
    fn track(&mut self, activity: &Activity) {
        // A file-only result lives on the binding. It owns no more Desktop work.
        let reserved = self.reserved().is_some()
            && !self
                .binding
                .as_ref()
                .is_some_and(|b| b.prepare_only() && b.files == Files::Ready);
        let label = self
            .binding
            .as_ref()
            .filter(|b| reserved && b.operation.is_none())
            .and_then(|_| self.label());
        let Some(b) = &mut self.binding else { return };
        if !reserved {
            if b.confirmed && b.halted.is_some() && b.retry.is_none() && b.heard.elapsed() < STALE {
                use std::sync::atomic::{AtomicU64, Ordering};
                static RETRY: AtomicU64 = AtomicU64::new(1);
                b.retry = Some(RETRY.fetch_add(1, Ordering::Relaxed));
            }
            b.release();
            return;
        }
        if let Some(name) = label {
            b.operation = activity.admit(Source::Game, Some(name));
        }
        b.delivering &= b.out.unpublished() || self.writer.pending();
        if let Some(operation) = &b.operation {
            operation.controls_until(b.heard + STALE);
            operation.set_connected(b.ready.is_some());
            operation.set_active(b.playing || b.voice.recording() || b.delivering);
        }
    }

    pub(crate) fn eligible(&self) -> bool {
        self.binding.as_ref().is_some_and(|b| {
            let now = Instant::now();
            b.usable(now)
                && matches!(b.files, Files::Unchecked | Files::Ready)
                && b.deferred.is_none_or(|(until, _)| now >= until)
        })
    }

    pub(crate) fn selection(&self) -> Option<&Selection> {
        Some(&self.binding.as_ref()?.setup.as_ref().ok()?.models)
    }

    pub(crate) fn connected_app(&self) -> Option<&str> {
        let b = self.binding.as_ref()?;
        b.ready.as_ref()?;
        Some(&b.setup.as_ref().ok()?.game)
    }

    pub(crate) fn linked(&self) -> bool {
        self.binding
            .as_ref()
            .is_some_and(|b| b.connection == Connection::Linked)
    }

    pub(crate) fn activate(&mut self, available: impl FnOnce(App) -> bool) {
        if self.reserved().is_some()
            && let Some(b) = &mut self.binding
            && !b.prepare_only()
            && b.connection == Connection::Idle
        {
            b.connection = Connection::Starting;
            if let Some(operation) = &b.operation {
                operation.set_phase(Phase::Loading);
            }
            self.offer_desktop_voice(available);
        }
    }

    fn close(&mut self) {
        self.writer.retire();
        // Recheck even an unchanged foreign publication after the owner exits.
        self.prefix.clear();
        if let Some(mut b) = self.binding.take() {
            b.release();
            self.retired.insert(b.load);
        }
    }

    /// A lost session never resumes from the last acknowledged request.
    pub(crate) fn reset(&mut self) {
        if let Some(b) = &self.binding {
            let load = b.load.clone();
            self.close();
            self.reset_load(&load);
        }
    }

    fn reset_load(&self, load: &str) {
        if let Ok(host) = token::<16>() {
            let state = json!({"status":"reset","ready":false,"app_bytes":APP_BYTES,"host_bytes":HOST_BYTES});
            let mut reset = protocol::header(load, 1, &host, 0, 0, &state);
            reset.push_str(",\"records\":[]}\n");
            self.writer.submit(reset, Instant::now() + SILENT);
        }
    }

    fn receive(&mut self, now: Instant) -> Result<()> {
        if !self.watching {
            return Ok(());
        }
        if !self.origin.owns(&self.folder) {
            self.close();
            return Ok(());
        }
        if let Some(b) = &mut self.binding
            && now.duration_since(b.heard) >= STALE
        {
            // A fresh frame can prove the game is still alive after a slow
            // device open, but can never extend the old recording grant.
            b.revoke_key(now);
            b.retry = None;
        }
        let path = self.folder.join("to_boubou.txt");
        if let Some(frame) = Frame::read(&path, &mut self.prefix)
            && !self.retired.contains(&frame.load)
        {
            // A final publication withdraws even unacknowledged work.
            if frame.state.leave {
                if self.binding.as_ref().is_some_and(|b| {
                    b.load == frame.load && b.host == frame.host && frame.publication > b.received
                }) {
                    self.close();
                }
            } else if let Some(b) = &mut self.binding
                && b.load == frame.load
            {
                // An unread echo can predate a handoff. After a polling gap
                // require fresh evidence before promoting a waiting client.
                let window = if b.connection != Connection::Idle {
                    SILENT
                } else {
                    STALE
                };
                if now.duration_since(b.heard) < window
                    || path
                        .metadata()
                        .and_then(|m| m.modified())
                        .is_ok_and(|time| time.elapsed().is_ok_and(|age| age < window))
                {
                    b.receive(frame, now);
                }
            } else if frame.host.is_empty() {
                if let Some(b) = Binding::open(frame, &self.origin, now)? {
                    self.close();
                    self.binding = Some(b);
                }
            } else if self.binding.is_none() {
                // The other writer is still bound to a host that has gone away.
                self.reset_load(&frame.load);
                self.retired.insert(frame.load);
            }
        }
        if self
            .binding
            .as_ref()
            .is_some_and(|b| now.duration_since(b.heard) >= SILENT || b.out.stalled(now))
        {
            self.reset();
        }
        Ok(())
    }

    pub(crate) fn wait(&mut self) -> Result<()> {
        self.receive(Instant::now())?;
        if let Some(b) = &mut self.binding {
            b.publish(&self.writer, self.waiting, Instant::now());
        }
        Ok(())
    }

    /// Run control first, including while playback or file output is blocked.
    pub(crate) fn tick_with(&mut self, host: &mut impl Host, held: bool) -> Result<bool> {
        let linked = self.linked();
        self.receive(Instant::now())?;
        if linked && !self.linked() {
            host.silence()?;
        }
        if let Some(b) = &mut self.binding {
            if b.connection == Connection::Starting {
                // A manual retry opens a fresh session with the original settings.
                let update = b.setup.as_ref().unwrap().update.clone();
                host.session().send(None, Command::Update(update))?;
                b.connection = Connection::Linked;
            }
            if b.connection == Connection::Linked {
                b.tick(host, held, &self.folder, &self.origin)?;
            }
            b.publish(
                &self.writer,
                b.halted.unwrap_or(self.waiting),
                Instant::now(),
            );
        }
        Ok(linked != self.linked())
    }
}

impl Binding {
    fn prepare_only(&self) -> bool {
        self.setup.as_ref().is_ok_and(|s| s.prepare_only)
    }

    fn open(mut frame: Frame, origin: &MailboxKind, now: Instant) -> Result<Option<Self>> {
        if !frame.records.is_empty() || frame.cut != 0 || frame.through != 0 {
            return Ok(None);
        }
        let Some(config) = frame.config.take() else {
            return Ok(None);
        };
        let host = token::<16>()?;
        let setup = Setup::parse(&frame.load, &host, config, origin);
        let files = if setup.as_ref().is_ok_and(|s| s.prepare_only) {
            if !frame.idle() {
                return Ok(None);
            }
            Files::Needed
        } else {
            Files::Unchecked
        };
        let mut binding = Self {
            load: frame.load,
            host,
            setup,
            confirmed: false,
            connection: Connection::Idle,
            ready: None,
            position: None,
            publication: 0,
            received: frame.publication,
            through: 0,
            cut: 0,
            foreground: 0,
            stop: false,
            heard: now,
            next_beat: now,
            input: frame.state,
            pending: VecDeque::new(),
            out: Outbox::default(),
            voice: Voice::default(),
            requests: Requests::default(),
            caption: None,
            caption_changed: false,
            playing: false,
            playback: "off",
            waiting: Waiting::Loading,
            dirty: true,
            operation: None,
            halted: None,
            retry: None,
            retried: false,
            files,
            deferred: None,
            delivering: false,
        };
        binding.check_capacity();
        Ok(Some(binding))
    }

    fn check_capacity(&mut self) {
        if let Ok(setup) = &self.setup
            && let Err(error) = setup.models.check_capacity()
        {
            self.refuse_capacity(&error);
        }
    }

    /// A known limit is a setup error. A failed measurement offers a retry.
    fn refuse_capacity(&mut self, error: &Unavailable) {
        if matches!(error, Unavailable::Limit(_)) {
            self.refuse_selection("insufficient_capacity");
        } else {
            self.halted = Some(Waiting::Failed);
            self.release();
        }
    }

    fn refuse_selection(&mut self, code: &'static str) {
        self.setup = Err(json!({"code":code,"field":"selection"}));
        self.dirty = true;
        self.release();
    }

    /// Hides this binding at once. A worker that is still stopping keeps its own copy.
    fn release(&mut self) {
        if let Some(operation) = self.operation.take() {
            operation.retire();
        }
    }

    fn usable(&self, now: Instant) -> bool {
        self.confirmed
            && self.setup.as_ref().is_ok_and(|s| !s.prepare_only)
            && self.halted.is_none()
            && !self.input.paused
            && now.duration_since(self.heard) < STALE
    }

    fn receive(&mut self, frame: Frame, now: Instant) {
        if self.prepare_only() && !frame.idle() {
            return;
        }
        // Retry the initial challenge without replacing its selection.
        if !self.confirmed
            && frame.host.is_empty()
            && frame.config.is_some()
            && frame.publication > self.received
        {
            self.heard = now;
            self.received = frame.publication;
            return;
        }
        if frame.host != self.host
            || frame.publication <= self.received
            || frame.config.is_some()
            || frame.cut < self.cut
            || frame.state.input < self.input.input
        {
            return;
        }
        let last_seen = self.pending.back().map_or(self.through, |p| p.seq);
        let last = frame
            .records
            .back()
            .map_or(self.through, |r| r["seq"].as_u64().unwrap());
        let queued = self.out.queued();
        if last < last_seen
            || frame.cut > last
            || frame
                .records
                .front()
                .is_some_and(|r| r["seq"].as_u64().unwrap() > self.through + 1)
            || !self.out.acknowledge(frame.through, now)
        {
            return;
        }
        self.dirty |= !self.confirmed || self.out.queued() != queued;
        self.confirmed = true;
        self.received = frame.publication;
        self.heard = now;
        if self.input.paused != frame.state.paused
            || self.input.input != frame.state.input
            || self.input.key != frame.state.key
            || (self.voice.armed() && self.voice.grant != frame.state.grant)
        {
            self.revoke_key(now);
        }
        self.input = frame.state;
        if frame.cut > self.cut {
            self.cut = frame.cut;
            self.stop = true;
            self.dirty = true;
        }
        for record in frame.records {
            let seq = record["seq"].as_u64().unwrap();
            if seq > last_seen {
                self.pending.push_back(Pending::new(seq, now, record));
            }
        }
    }

    fn state(&self) -> Value {
        let mut state = if let Err(error) = &self.setup {
            let mut state = error.clone();
            state["status"] = "failed".into();
            state
        } else if !self.confirmed {
            json!({"status":"setup"})
        } else if let Some(session) = &self.ready {
            json!({"status":"ready","session":session,"position":self.position,"playing":self.playing,
                "playback":if self.playing {"playing"} else {self.playback}})
        } else {
            self.waiting.state()
        };
        state["ready"] = self.ready.is_some().into();
        state["foreground"] = self.foreground.into();
        state["app_bytes"] = APP_BYTES.into();
        state["host_bytes"] = HOST_BYTES.into();
        self.voice.describe(&mut state, self.input.input);
        state
    }

    fn publish(&mut self, writer: &Writer, waiting: Waiting, now: Instant) {
        let replaceable = waiting == self.waiting
            || matches!(
                (waiting, self.waiting),
                (Waiting::Download(..), Waiting::Download(..))
            );
        if !self.dirty
            && now < self.next_beat
            && replaceable
            && ((!self.caption_changed && waiting == self.waiting) || writer.pending())
        {
            return;
        }
        self.caption_changed = false;
        self.waiting = waiting;
        self.next_beat = now + HEARTBEAT;
        self.dirty = false;
        self.publication += 1;
        let header = protocol::header(
            &self.load,
            self.publication,
            &self.host,
            self.through,
            self.cut,
            &self.state(),
        );
        let deadline = self.heard
            + if self.voice.grant.is_some() {
                STALE
            } else {
                SILENT
            };
        if let Some(line) = self.out.snapshot(header, self.caption.as_ref()) {
            writer.submit(line, deadline);
        }
    }

    fn queue(&mut self, request: u64, result: Value, now: Instant) {
        if !self.out.push(request, result, now)
            && self.voice.source.is_some_and(|(n, _)| n == request)
        {
            self.voice.source = None;
        }
        self.dirty = true;
    }

    fn deliver(&mut self, request: u64, result: Value, now: Instant) {
        self.delivering = true;
        self.queue(request, result, now);
    }
}
