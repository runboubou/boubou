//! Own one verified T1 process tree and its private Realtime session.
//! Neither a successful handoff nor a live process means the service is ready.

mod key_file;
mod process;
mod socket;

use super::{
    adapter,
    capture::hold::{Delivery, Hold, Press, PressPermit, Recording, next_identity},
    connection::Connection,
    console::desktop_state::Showing,
    decision::Package,
    exit,
    log::{self, Event},
    verify,
};
use anyhow::{Context, Result, bail, ensure};
use cpal::StreamInstant;
pub(crate) use process::random_hex;
pub(in crate::windows) use process::windows_folder;
use process::{Job, Process};
use serde_json::Value;
use socket::Reservation;
use std::{
    fs::File,
    io::{ErrorKind, Write},
    net::{SocketAddr, TcpStream},
    path::{Path, PathBuf, absolute},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

pub(crate) struct Adapter {
    luid: u64,
    node: u8,
}

impl Adapter {
    pub(crate) fn new(luid: u64, node: u8) -> Result<Self> {
        ensure!(luid != 0 && node < 32, "Invalid T1 adapter.");
        Ok(Self { luid, node })
    }
}

#[derive(Clone, Copy)]
pub(crate) enum SelectedMode {
    Speech,
    Transcription,
    SpeechTranscription,
}

enum Launch {
    Realtime(Adapter),
    Selected(SelectedMode),
}

// Borrow credentials for this launch only. Never include these in diagnostics.
pub(crate) struct Endpoint {
    pub(crate) address: SocketAddr,
    pub(crate) runner_key: String,
    pub(crate) link_key: Option<String>,
}

impl Endpoint {
    fn new(address: SocketAddr, link: bool) -> Result<Self> {
        Ok(Self {
            address,
            runner_key: random_hex::<32>()?,
            link_key: link.then(random_hex::<16>).transpose()?,
        })
    }

    fn handoff(&self, adapter: Adapter, share: [u8; 628]) -> [u8; 739] {
        // boubou_runner.HANDOFF uses little-endian fields without padding.
        let mut bytes = [0; 739];
        bytes[..4].copy_from_slice(b"BBR1");
        bytes[4..12].copy_from_slice(&adapter.luid.to_le_bytes());
        bytes[12] = adapter.node;
        bytes[13..15].copy_from_slice(&self.address.port().to_le_bytes());
        bytes[15..79].copy_from_slice(self.runner_key.as_bytes());
        if let Some(link) = &self.link_key {
            bytes[79..111].copy_from_slice(link.as_bytes());
        }
        bytes[111..].copy_from_slice(&share);
        bytes
    }

    fn selected_handoff(&self, mode: SelectedMode, share: [u8; 628]) -> [u8; 739] {
        let mut bytes = [0; 739];
        bytes[..4].copy_from_slice(match mode {
            SelectedMode::Speech => b"BBS1",
            SelectedMode::Transcription => b"BBT1",
            SelectedMode::SpeechTranscription => b"BBC1",
        });
        bytes[13..15].copy_from_slice(&self.address.port().to_le_bytes());
        bytes[15..79].copy_from_slice(self.runner_key.as_bytes());
        bytes[111..].copy_from_slice(&share);
        bytes
    }
}

// Even a new owner in this process must wait for confirmed retirement.
// Leave the slot closed if job accounting fails or the watcher panics.
static OCCUPIED: AtomicBool = AtomicBool::new(false);

fn retire(job: &Job) -> Result<()> {
    job.retire()?;
    OCCUPIED.store(false, Ordering::Release);
    Ok(())
}

/// The caller cancelled the runner, and its processes are gone.
#[derive(Debug)]
pub(crate) struct Cancelled(&'static str);

impl std::fmt::Display for Cancelled {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.0)
    }
}

impl std::error::Error for Cancelled {}

pub(in crate::windows) fn check_startup(cancelled: &AtomicBool) -> Result<()> {
    ensure!(
        !cancelled.load(Ordering::Acquire),
        Cancelled("T1 startup cancelled.")
    );
    Ok(())
}

/// The decision files that this build accepts.
pub(in crate::windows) fn pinned() -> Package {
    // Lets CI use small files that it has put in place.
    #[cfg(debug_assertions)]
    if let Some(list) = std::env::var_os("BOUBOU_TEST_DECISION") {
        let list = std::fs::read(list).expect("the test's list of decision files");
        return serde_json::from_slice(&list).expect("a list like decision-model.json");
    }
    super::decision::package()
}

#[derive(Default)]
pub(crate) struct Owner {
    running: Option<Running>,
    decision_model: Option<PathBuf>,
    /// Whether its clients send no speech. Its files may then lack what recognizes it.
    pub(in crate::windows) typed_only: bool,
    /// What the desktop app's menu says, until this runner is told to stop.
    pub(in crate::windows) showing: Option<Showing>,
}

impl Owner {
    pub(crate) fn with_decision_model(directory: PathBuf) -> Self {
        Self {
            running: None,
            decision_model: Some(directory),
            typed_only: false,
            showing: None,
        }
    }

    /// Verify and send one handoff. The same cancellation flag covers hashing
    /// and model startup without installing a terminal or process-wide handler.
    /// `floors` refuses an unsupported Windows, a card with too little memory or an old driver.
    pub(crate) fn start(
        &mut self,
        root: &Path,
        index: &Path,
        pin: &str,
        link: bool,
        floors: bool,
        cancelled: Arc<AtomicBool>,
    ) -> Result<()> {
        self.start_with(root, index, pin, link, cancelled.clone(), || {
            adapter::select(floors, &|| check_startup(&cancelled))
        })
    }

    fn start_with(
        &mut self,
        root: &Path,
        index: &Path,
        pin: &str,
        link: bool,
        cancelled: Arc<AtomicBool>,
        select: impl FnOnce() -> Result<Adapter>,
    ) -> Result<()> {
        ensure!(self.running.is_none(), "The T1 runner is already started.");
        log::note(Event::Loading(log::version(pin)));
        let root = absolute(root)?;
        let check = || check_startup(&cancelled);
        verify::runner_until(&root, &absolute(index)?, pin, !self.typed_only, check)?;
        // Link can start chatting before its selected folder has any weights.
        // Other launches retain the check before spawning the interpreter.
        let decision = self
            .decision_model
            .as_deref()
            .and_then(|dir| absolute(dir).ok())
            .filter(|dir| link || verify::decision_until(dir, &pinned(), check).is_ok())
            .map(verify::DecisionTarget::new);
        self.start_verified(&root, decision, link, cancelled, || {
            select().map(Launch::Realtime)
        })
    }

    pub(crate) fn start_selected(
        &mut self,
        root: &Path,
        index: &Path,
        pin: &str,
        cancelled: Arc<AtomicBool>,
        mode: SelectedMode,
    ) -> Result<()> {
        ensure!(self.running.is_none(), "The T1 runner is already started.");
        let root = absolute(root)?;
        let index = absolute(index)?;
        let check = || check_startup(&cancelled);
        match mode {
            SelectedMode::Speech => verify::speech_until(&root, &index, pin, check)?,
            SelectedMode::Transcription => verify::transcription_until(&root, &index, pin, check)?,
            SelectedMode::SpeechTranscription => {
                verify::speech_transcription_until(&root, &index, pin, check)?
            }
        };
        self.start_verified(&root, None, false, cancelled, || Ok(Launch::Selected(mode)))
    }

    fn start_verified(
        &mut self,
        root: &Path,
        decision: Option<verify::DecisionTarget>,
        link: bool,
        cancelled: Arc<AtomicBool>,
        select: impl FnOnce() -> Result<Launch>,
    ) -> Result<()> {
        check_startup(&cancelled)?;
        let socket = Reservation::new()?;
        let endpoint = Endpoint::new(socket.address()?, link)?;
        let job = Arc::new(Job::new()?);
        ensure!(
            !OCCUPIED.swap(true, Ordering::AcqRel),
            "A previous T1 job has not retired."
        );
        self.running =
            match Running::launch(&job, root, decision, socket, endpoint, cancelled, select) {
                Ok(running) => Some(running),
                Err(error) => {
                    if !error.is::<Cancelled>() {
                        verify::recheck(root);
                    }
                    retire(&job)?;
                    return Err(error);
                }
            };
        self.check().map(|_| ())
    }

    /// Configure one session on the existing launch. Allow up to five minutes
    /// for local model loading in the caller's startup budget.
    pub(crate) fn connect(&mut self, patience: Duration) -> Result<()> {
        self.check()?;
        let run = self.running.as_mut().unwrap();
        ensure!(
            run.session.is_none(),
            "The T1 session is already connected."
        );
        match run.configure(patience) {
            Ok(()) => Ok(()),
            Err(error) => Err(self.abandon(error)),
        }
    }

    /// The number of the open session, which no other session of this process has.
    pub(in crate::windows) fn session(&self) -> Option<u64> {
        let session = self.running.as_ref()?.session.as_ref()?;
        Some(session.identity)
    }

    pub(crate) fn disconnect_game_session(&mut self) {
        self.cancel_decision_check();
        if let Some(run) = &mut self.running {
            run.disconnect();
        }
    }

    /// Replace the session without reloading the models, for another client or
    /// save. Nothing carries over: recordings and decision checks that began in
    /// the old session are refused. The runner holds one session at a time and
    /// takes a moment to let go of the last one, so retry the whole handshake.
    pub(crate) fn reconnect(&mut self, patience: Duration) -> Result<()> {
        const RETRY: Duration = Duration::from_millis(200);
        let deadline = Instant::now()
            .checked_add(patience)
            .context("Invalid T1 session budget.")?;
        self.cancel_decision_check();
        if let Some(run) = &mut self.running {
            run.disconnect();
        }
        loop {
            self.check()?;
            let run = self.running.as_mut().unwrap();
            match run.configure(deadline.saturating_duration_since(Instant::now())) {
                Ok(()) => return Ok(()),
                Err(_) if !run.child.cancelled() && Instant::now() + RETRY < deadline => {
                    thread::sleep(RETRY);
                }
                Err(error) => return Err(self.abandon(error)),
            }
        }
    }

    /// Stop after `error`. A cancelled runner may close the session before the
    /// owner sees the flag, so the cancellation replaces the error it caused.
    /// So does a stopped model, which only the runner's exit status names.
    fn abandon(&mut self, error: anyhow::Error) -> anyhow::Error {
        let cancelled = self
            .running
            .as_ref()
            .is_some_and(|run| run.child.cancelled());
        if !cancelled && let Some(run) = &self.running {
            // A damaged file may be the cause.
            verify::recheck(&run.root);
        }
        match self.stop() {
            Err(error) if cancelled => error,
            Ok(()) if cancelled => Cancelled("T1 session cancelled.").into(),
            stopped => exit::settle(Err(error), stopped).unwrap_err(),
        }
    }

    /// Check liveness before using the endpoint. Only the owner reads the socket.
    pub(crate) fn check(&mut self) -> Result<&Endpoint> {
        let run = self.running.as_ref().context("No T1 runner.")?;
        if let Err(error) = run.check() {
            return Err(self.abandon(error));
        }
        Ok(&self.running.as_ref().unwrap().endpoint)
    }

    pub(crate) fn write_speech_key(&mut self) -> Result<PathBuf> {
        self.check()?;
        let running = self.running.as_ref().unwrap();
        ensure!(running.speech, "No speech runner.");
        key_file::write(&running.work_dir, &running.endpoint.runner_key)
    }

    pub(crate) fn read(&mut self) -> Result<Option<Value>> {
        self.exchange(|session, _| session.connection.read())
    }

    /// Run the returned job on the setup worker. Progress reports received
    /// bytes and the repair total. Link still owns the request and idle check.
    pub(crate) fn prepare_decision<P: Fn(u64, u64) + Send>(
        &mut self,
        offline: bool,
        progress: P,
    ) -> Result<impl FnOnce() -> Result<()> + use<P>> {
        self.check()?;
        let run = self.running.as_mut().unwrap();
        ensure!(
            run.endpoint.link_key.is_some() && run.session.is_some(),
            "No linked T1 session."
        );
        let prepare = run
            .decision
            .as_mut()
            .context("No decision folder.")?
            .prepare(offline);
        Ok(move || prepare(&pinned(), &progress))
    }

    pub(crate) fn cancel_decision_check(&mut self) {
        if let Some(target) = self.running.as_mut().and_then(|run| run.decision.as_mut()) {
            target.cancel();
        }
    }

    pub(crate) fn send_event(&mut self, event: Value) -> Result<()> {
        // Reject before exchange: a missing check must leave chat connected.
        if event["type"] == "session.update"
            && let Some(run) = self.running.as_mut()
            && run.endpoint.link_key.is_some()
        {
            match event["session"]["decision_model"].as_str() {
                // Without a package, the runner itself answers that the model is unavailable.
                Some("enabled") => ensure!(
                    run.decision
                        .as_mut()
                        .is_none_or(verify::DecisionTarget::take_ready),
                    "The decision package has not been verified."
                ),
                Some("disabled") => self.cancel_decision_check(),
                _ => {}
            }
        }
        self.exchange(|session, _| session.connection.send_event(event))
    }

    /// Issue authority only for a genuine press accepted by the hold on the
    /// configured session. The input owner applies invalidations before polling.
    pub(in crate::windows) fn begin_hold(
        &mut self,
        hold: &mut Hold,
        source: u64,
        started_at: Instant,
        start: StreamInstant,
        ceiling: StreamInstant,
    ) -> Result<Option<PressPermit>> {
        self.check()?;
        self.running
            .as_mut()
            .unwrap()
            .session
            .as_mut()
            .context("No configured T1 session.")?
            .begin_hold(hold, source, started_at, start, ceiling)
    }

    /// The input owner tracks the current press through release and capture
    /// drain. This check must be nonblocking. The live loop consumes replies.
    pub(in crate::windows) fn send_recording(
        &mut self,
        recording: Recording<'_>,
        current: impl Fn() -> Option<Press>,
    ) -> Result<Delivery> {
        self.exchange(|session, check| session.send_recording(recording, current, check))
    }

    fn exchange<T>(
        &mut self,
        exchange: impl FnOnce(&mut Configured, &dyn Fn() -> Result<()>) -> Result<T>,
    ) -> Result<T> {
        self.check()?;
        let run = self.running.as_mut().unwrap();
        let session = run.session.as_mut().context("No configured T1 session.")?;
        let result = exchange(session, &|| run.child.check(&run.watcher));
        match result {
            Ok(value) => self.check().map(|_| value),
            Err(error) => Err(self.abandon(error)),
        }
    }

    pub(crate) fn stop(&mut self) -> Result<()> {
        // First, because the runner can take ten seconds to stop.
        self.showing = None;
        let Some(mut run) = self.running.take() else {
            return Ok(());
        };
        run.disconnect();
        run.child.stop.store(true, Ordering::Release);
        run.watcher
            .join()
            .map_err(|_| anyhow::anyhow!("The T1 watcher failed."))?
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

struct Configured {
    connection: Connection,
    identity: u64,
    expected: Option<PressPermit>,
}

impl Configured {
    fn begin_hold(
        &mut self,
        hold: &mut Hold,
        source: u64,
        started_at: Instant,
        start: StreamInstant,
        ceiling: StreamInstant,
    ) -> Result<Option<PressPermit>> {
        let press = Press::issue(self.identity, source)?;
        let accepted = hold.begin(press, started_at, start, ceiling);
        if matches!(accepted, Ok(false)) {
            return Ok(None);
        }
        if let Some(previous) = self.expected.take() {
            previous.revoke();
        }
        accepted.map_err(|error| anyhow::anyhow!("Cannot begin the T1 audio hold ({error:?})."))?;
        let permit = PressPermit::new(press);
        self.expected = Some(permit.clone());
        Ok(Some(permit))
    }

    fn send_recording(
        &mut self,
        recording: Recording<'_>,
        current: impl Fn() -> Option<Press>,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Delivery> {
        let (press, samples) = recording.into_audio();
        let Some(permit) = self.expected.take_if(|expected| expected.press() == press) else {
            return Ok(Delivery::Discarded);
        };
        let written = self.connection.send_recorded_audio(samples, || {
            check()?;
            Ok(current() == Some(press) && !permit.revoked())
        })?;
        Ok(if written {
            Delivery::Written
        } else {
            Delivery::Discarded
        })
    }
}

struct Running {
    root: PathBuf,
    child: Arc<Child>,
    watcher: JoinHandle<Result<()>>,
    endpoint: Endpoint,
    decision: Option<verify::DecisionTarget>,
    session: Option<Configured>,
    work_dir: PathBuf,
    speech: bool,
}

impl Running {
    fn launch(
        job: &Arc<Job>,
        root: &Path,
        decision: Option<verify::DecisionTarget>,
        socket: Reservation,
        endpoint: Endpoint,
        cancelled: Arc<AtomicBool>,
        select: impl FnOnce() -> Result<Launch>,
    ) -> Result<Self> {
        check_startup(&cancelled)?;
        let launch = select()?;
        check_startup(&cancelled)?;
        let (process, pid, mut control) =
            job.spawn(root, decision.as_ref().map(verify::DecisionTarget::root))?;
        let share = socket.duplicate(pid)?;
        let speech = matches!(launch, Launch::Selected(_));
        let record = match launch {
            Launch::Realtime(adapter) => endpoint.handoff(adapter, share),
            Launch::Selected(mode) => endpoint.selected_handoff(mode, share),
        };
        check_startup(&cancelled)?;
        ensure!(
            control.write(&record)? == record.len(),
            "Incomplete T1 handoff."
        );
        let child = Arc::new(Child {
            process,
            cancelled,
            stop: AtomicBool::new(false),
        });
        let watcher = thread::Builder::new().spawn({
            let child = child.clone();
            let job = job.clone();
            move || {
                let result = child.watch(control);
                retire(&job)?;
                result
            }
        })?;
        Ok(Self {
            root: root.to_owned(),
            child,
            watcher,
            endpoint,
            decision,
            session: None,
            work_dir: job.work_dir().to_owned(),
            speech,
        })
    }

    fn check(&self) -> Result<()> {
        self.child.check(&self.watcher)
    }

    fn configure(&mut self, patience: Duration) -> Result<()> {
        let identity = next_identity()?;
        self.session = Some(Configured {
            connection: self.connect(patience)?,
            identity,
            expected: None,
        });
        Ok(())
    }

    fn disconnect(&mut self) {
        if let Some(session) = self.session.take() {
            session.connection.shutdown();
            if let Some(expected) = session.expected {
                expected.revoke();
            }
        }
    }

    fn connect(&self, patience: Duration) -> Result<Connection> {
        let deadline = Instant::now()
            .checked_add(patience)
            .context("Invalid T1 startup budget.")?;
        let address = self.endpoint.address;
        let attempt = Duration::from_millis(200);
        let stream = loop {
            self.check()?;
            let remaining = deadline.saturating_duration_since(Instant::now());
            ensure!(
                !remaining.is_zero(),
                "Timed out waiting for the T1 listener."
            );
            match TcpStream::connect_timeout(&address, remaining.min(attempt)) {
                Ok(stream) => break stream,
                Err(error)
                    if matches!(
                        error.kind(),
                        ErrorKind::ConnectionRefused | ErrorKind::TimedOut
                    ) =>
                {
                    thread::sleep(attempt.min(deadline.saturating_duration_since(Instant::now())));
                }
                Err(_) => bail!("Cannot connect to the private T1 listener."),
            }
        };
        let negotiation = deadline.min(Instant::now() + Duration::from_secs(10));
        Connection::connect(
            stream,
            address,
            &self.endpoint.runner_key,
            Some(30_000),
            Some(negotiation),
            || self.check(),
        )
    }
}

struct Child {
    process: Process,
    cancelled: Arc<AtomicBool>,
    stop: AtomicBool,
}

impl Child {
    fn check(&self, watcher: &JoinHandle<Result<()>>) -> Result<()> {
        ensure!(!self.cancelled(), Cancelled("T1 session cancelled."));
        let stopping = self.stopping();
        let exited = self.process.wait(0);
        if !stopping && let Ok(Some(status)) = exited {
            return Err(exit::unexpected(status));
        }
        ensure!(
            !stopping && !watcher.is_finished() && exited.is_ok(),
            "The T1 runner stopped."
        );
        Ok(())
    }

    fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    fn stopping(&self) -> bool {
        self.stop.load(Ordering::Acquire) || self.cancelled()
    }

    fn watch(&self, control: File) -> Result<()> {
        // Retire descendants on an unexpected exit even if the caller never polls.
        while !self.stopping() {
            if let Some(status) = self.process.wait(50)? {
                log::note(Event::Ended(Some(status)));
                return Err(exit::unexpected(status));
            }
        }
        drop(control);
        // A runner that is loading its models ignores the stop. Once cancelled,
        // it may be killed. Windows allows a closing console about five seconds.
        // The caller can still cancel during an ordinary stop.
        let started = Instant::now();
        let status = loop {
            let patience = Duration::from_secs(if self.cancelled() { 3 } else { 10 });
            let status = self.process.wait(50)?;
            if status.is_some() || started.elapsed() >= patience {
                break status;
            }
        };
        log::note(Event::Ended(status));
        match status {
            Some(0) => Ok(()),
            _ if self.cancelled() => Ok(()),
            Some(status) => Err(exit::unclean(status)),
            None => bail!("The T1 runner timed out during shutdown."),
        }
    }
}

#[cfg(test)]
mod tests;
