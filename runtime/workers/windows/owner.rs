//! Own one verified T1 process tree and its private Realtime session.
//! Neither a successful handoff nor a live process means the service is ready.

use super::{
    adapter, exit, key_file,
    process::{Job, Process, random_hex},
    socket::Reservation,
};
use crate::{
    models::{
        decision::{self, Package},
        windows as verify,
    },
    workers::{
        connection::Connection,
        pool::{Pool, Unavailable},
    },
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use std::{
    fs::File,
    io::{ErrorKind, Write},
    net::{SocketAddr, TcpStream},
    path::{Path, PathBuf, absolute},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

pub struct Adapter {
    luid: u64,
    node: u8,
}

impl Adapter {
    pub fn new(luid: u64, node: u8) -> Result<Self> {
        ensure!(luid != 0 && node < 32, "Invalid T1 adapter.");
        Ok(Self { luid, node })
    }
}

#[derive(Clone, Copy)]
pub enum SelectedMode {
    Speech,
    Transcription,
    SpeechTranscription,
}

enum Launch {
    Realtime(Adapter),
    Selected(SelectedMode),
}

// Borrow credentials for this launch only. Never include these in diagnostics.
pub struct Endpoint {
    pub address: SocketAddr,
    pub runner_key: String,
    pub link_key: Option<String>,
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

// Even a new owner in this process must wait for confirmed retirement of its role's job.
// A watcher panic leaves the slot active. A timeout keeps the exact job for a later check.
enum Slot {
    Free,
    Active(Footprint),
    Retiring(Arc<Job>),
}

impl Slot {
    fn occupied(&mut self) -> bool {
        if let Self::Retiring(job) = self
            && job.exited()
        {
            *self = Self::Free;
        }
        !matches!(self, Self::Free)
    }
}

static OCCUPIED: Mutex<Slot> = Mutex::new(Slot::Free);
static SPEECH: Mutex<Slot> = Mutex::new(Slot::Free);
static TRANSCRIPTION: Mutex<Slot> = Mutex::new(Slot::Free);

fn component_slot(component: verify::Component) -> &'static Mutex<Slot> {
    match component {
        verify::Component::Speech => &SPEECH,
        verify::Component::Transcription => &TRANSCRIPTION,
    }
}

fn retire(job: &Arc<Job>, slot: &Mutex<Slot>) -> Result<()> {
    let result = job.retire();
    *slot.lock().unwrap() = if result.is_ok() {
        Slot::Free
    } else {
        Slot::Retiring(job.clone())
    };
    result
}

/// Whether the Realtime or selected T1 job of this process has not been retired yet.
pub fn occupied() -> bool {
    OCCUPIED.lock().unwrap().occupied()
}

/// Before spawn, account for the entire foreground worker. Afterwards the OS
/// has already charged its resident bytes against available memory.
pub(in crate::workers) fn foreground() -> Option<u64> {
    let mut slot = OCCUPIED.lock().unwrap();
    slot.occupied().then(|| match &*slot {
        Slot::Active(footprint) => footprint.resident(),
        _ => 0,
    })
}

/// Whether this component's T1 job of this process has not been retired yet.
pub fn component_occupied(component: verify::Component) -> bool {
    component_slot(component).lock().unwrap().occupied()
}

/// The caller cancelled the runner, and its processes are gone.
#[derive(Debug)]
pub struct Cancelled(&'static str);

impl std::fmt::Display for Cancelled {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.0)
    }
}

impl std::error::Error for Cancelled {}

pub fn check_startup(cancelled: &AtomicBool) -> Result<()> {
    ensure!(
        !cancelled.load(Ordering::Acquire),
        Cancelled("T1 startup cancelled.")
    );
    Ok(())
}

/// The decision files that this build accepts.
pub fn pinned() -> Package {
    // Lets CI use small files that it has put in place.
    #[cfg(debug_assertions)]
    if let Some(list) = std::env::var_os("BOUBOU_TEST_DECISION") {
        let list = std::fs::read(list).expect("the test's list of decision files");
        return serde_json::from_slice(&list).expect("a list like decision-model.json");
    }
    decision::package()
}

/// The number of a new session, which no other session of this process has.
fn next_session() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

pub struct Owner<S = ()> {
    running: Option<Running>,
    decision_model: Option<PathBuf>,
    ended: fn(Option<u32>),
    /// Dropped before waiting for the worker, even if it exits unexpectedly.
    pub stop_guard: Option<S>,
}

impl<S> Default for Owner<S> {
    fn default() -> Self {
        Self::new(None, |_| {})
    }
}

impl<S> Owner<S> {
    /// `decision_model` is the folder of the decision package. `ended` is told each runner's
    /// exit status, or `None` if it had to be killed.
    pub fn new(decision_model: Option<PathBuf>, ended: fn(Option<u32>)) -> Self {
        Self {
            running: None,
            decision_model,
            ended,
            stop_guard: None,
        }
    }

    /// Verify and send one handoff. The same cancellation flag covers hashing
    /// and model startup without installing a terminal or process-wide handler.
    /// Check the GPU and the active speech workers before loading T1.
    pub fn start(
        &mut self,
        root: &Path,
        index: &Path,
        pin: &str,
        link: bool,
        pool: &Pool,
        cancelled: Arc<AtomicBool>,
    ) -> Result<()> {
        self.start_with(root, index, pin, link, cancelled.clone(), || {
            let check = || check_startup(&cancelled);
            let card = adapter::select(true, &check)?;
            // start_verified has reserved the foreground slot, so every new
            // component will account for this start even before spawn.
            pool.admit_game(&check)?;
            Ok(card)
        })
    }

    /// `start` on the card that `select` picks.
    pub fn start_with(
        &mut self,
        root: &Path,
        index: &Path,
        pin: &str,
        link: bool,
        cancelled: Arc<AtomicBool>,
        select: impl FnOnce() -> Result<Adapter>,
    ) -> Result<()> {
        ensure!(self.running.is_none(), "The T1 runner is already started.");
        let root = absolute(root)?;
        let check = || check_startup(&cancelled);
        verify::runner_until(&root, &absolute(index)?, pin, check)?;
        // A session may start before its optional model has any weights.
        // Other launches retain the check before spawning the interpreter.
        let decision = self
            .decision_model
            .as_deref()
            .and_then(|dir| absolute(dir).ok())
            .filter(|dir| link || verify::decision_until(dir, &pinned(), check).is_ok())
            .map(verify::DecisionTarget::new);
        self.start_verified(&root, decision, link, &OCCUPIED, cancelled, || {
            select().map(Launch::Realtime)
        })
    }

    pub fn start_selected(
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
        self.start_verified(&root, None, false, &OCCUPIED, cancelled, || {
            Ok(Launch::Selected(mode))
        })
    }

    pub(in crate::workers) fn footprint(&self) -> Footprint {
        Footprint(Arc::downgrade(&self.running.as_ref().unwrap().child))
    }

    /// Start one component's runner in its own job, independent of the Realtime or selected
    /// runner. It writes no key file.
    pub fn start_component(
        &mut self,
        root: &Path,
        index: &Path,
        pin: &str,
        cancelled: Arc<AtomicBool>,
        component: verify::Component,
    ) -> Result<()> {
        ensure!(self.running.is_none(), "The T1 runner is already started.");
        let root = absolute(root)?;
        let check = || check_startup(&cancelled);
        let files = verify::install::hold(&root, pin)?;
        verify::component_until(&root, &absolute(index)?, pin, check, component)?;
        let slot = component_slot(component);
        self.start_verified(&root, None, false, slot, cancelled, || {
            Ok(Launch::Selected(match component {
                verify::Component::Speech => SelectedMode::Speech,
                verify::Component::Transcription => SelectedMode::Transcription,
            }))
        })?;
        self.running.as_mut().unwrap()._files = files;
        Ok(())
    }

    fn start_verified(
        &mut self,
        root: &Path,
        decision: Option<verify::DecisionTarget>,
        link: bool,
        slot: &'static Mutex<Slot>,
        cancelled: Arc<AtomicBool>,
        select: impl FnOnce() -> Result<Launch>,
    ) -> Result<()> {
        check_startup(&cancelled)?;
        let socket = Reservation::new()?;
        let endpoint = Endpoint::new(socket.address()?, link)?;
        let job = Arc::new(Job::new()?);
        {
            let mut state = slot.lock().unwrap();
            ensure!(!state.occupied(), "A previous T1 job has not retired.");
            *state = Slot::Active(Footprint::default());
        }
        let launched = Running::launch(
            &job, root, decision, socket, endpoint, slot, cancelled, self.ended, select,
        );
        self.running = match launched {
            Ok(running) => Some(running),
            Err(error) => {
                if !error.is::<Cancelled>() && !error.is::<Unavailable>() {
                    verify::recheck(root);
                }
                retire(&job, slot)?;
                return Err(error);
            }
        };
        self.check().map(|_| ())
    }

    /// Configure one session on the existing launch. Allow up to five minutes
    /// for local model loading in the caller's startup budget.
    pub fn connect(&mut self, patience: Duration) -> Result<()> {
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
    pub fn session(&self) -> Option<u64> {
        let session = self.running.as_ref()?.session.as_ref()?;
        Some(session.identity)
    }

    pub fn disconnect_session(&mut self) {
        self.cancel_decision_check();
        if let Some(run) = &mut self.running {
            run.disconnect();
        }
    }

    /// Replace the session without reloading the models, for another client or
    /// save. Nothing carries over: decision checks that began in the old session
    /// are refused. The runner holds one session at a time and takes a moment to
    /// let go of the last one, so retry the whole handshake.
    pub fn reconnect(&mut self, patience: Duration) -> Result<()> {
        const RETRY: Duration = Duration::from_millis(200);
        let deadline = Instant::now()
            .checked_add(patience)
            .context("Invalid T1 session budget.")?;
        self.disconnect_session();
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
    pub fn check(&mut self) -> Result<&Endpoint> {
        let run = self.running.as_ref().context("No T1 runner.")?;
        if let Err(error) = run.check() {
            return Err(self.abandon(error));
        }
        Ok(&self.running.as_ref().unwrap().endpoint)
    }

    pub fn write_speech_key(&mut self) -> Result<PathBuf> {
        self.check()?;
        let running = self.running.as_ref().unwrap();
        ensure!(running.speech, "No speech runner.");
        key_file::write(&running.work_dir, &running.endpoint.runner_key)
    }

    pub fn read(&mut self) -> Result<Option<Value>> {
        self.exchange(|connection, _| connection.read())
    }

    /// Run the returned job on the setup worker. Progress reports received
    /// bytes and the repair total. The caller owns the request and idle check.
    pub fn prepare_decision<P: Fn(u64, u64) + Send>(
        &mut self,
        offline: bool,
        progress: P,
    ) -> Result<impl FnOnce() -> Result<()> + use<P, S>> {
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

    pub fn cancel_decision_check(&mut self) {
        if let Some(target) = self.running.as_mut().and_then(|run| run.decision.as_mut()) {
            target.cancel();
        }
    }

    /// The decision folder of this launch, bypassing the session checks.
    #[cfg(feature = "test-support")]
    pub fn decision_target(&mut self) -> Option<&mut verify::DecisionTarget> {
        self.running.as_mut()?.decision.as_mut()
    }

    pub fn send_event(&mut self, event: Value) -> Result<()> {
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
        self.exchange(|connection, _| connection.send_event(event))
    }

    /// Use the configured session. `check` fails once the runner has gone. Any error stops
    /// the runner.
    pub fn exchange<T>(
        &mut self,
        exchange: impl FnOnce(&mut Connection, &dyn Fn() -> Result<()>) -> Result<T>,
    ) -> Result<T> {
        self.check()?;
        let run = self.running.as_mut().unwrap();
        let session = run.session.as_mut().context("No configured T1 session.")?;
        let result = exchange(&mut session.connection, &|| run.child.check(&run.watcher));
        match result {
            Ok(value) => self.check().map(|_| value),
            Err(error) => Err(self.abandon(error)),
        }
    }

    // A discarded component lease may still be running inference after its client left.
    pub(in crate::workers) fn cancel_component(&self) {
        if let Some(run) = &self.running {
            run.child.cancelled.store(true, Ordering::Release);
        }
    }

    pub fn stop(&mut self) -> Result<()> {
        // First, because the runner can take ten seconds to stop.
        self.stop_guard = None;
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

impl<S> Drop for Owner<S> {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

struct Session {
    connection: Connection,
    identity: u64,
}

struct Running {
    root: PathBuf,
    child: Arc<Child>,
    watcher: JoinHandle<Result<()>>,
    endpoint: Endpoint,
    decision: Option<verify::DecisionTarget>,
    session: Option<Session>,
    work_dir: PathBuf,
    speech: bool,
    _files: Option<File>,
}

impl Running {
    #[allow(clippy::too_many_arguments)]
    fn launch(
        job: &Arc<Job>,
        root: &Path,
        decision: Option<verify::DecisionTarget>,
        socket: Reservation,
        endpoint: Endpoint,
        slot: &'static Mutex<Slot>,
        cancelled: Arc<AtomicBool>,
        ended: fn(Option<u32>),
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
            ended,
        });
        *slot.lock().unwrap() = Slot::Active(Footprint(Arc::downgrade(&child)));
        let watcher = thread::Builder::new().spawn({
            let child = child.clone();
            let job = job.clone();
            move || {
                let result = child.watch(control);
                retire(&job, slot)?;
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
            _files: None,
        })
    }

    fn check(&self) -> Result<()> {
        self.child.check(&self.watcher)
    }

    fn configure(&mut self, patience: Duration) -> Result<()> {
        let identity = next_session();
        self.session = Some(Session {
            connection: self.connect(patience)?,
            identity,
        });
        Ok(())
    }

    fn disconnect(&mut self) {
        if let Some(session) = self.session.take() {
            session.connection.shutdown();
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

/// The pool can measure a borrowed worker without keeping it alive.
#[derive(Default)]
pub(in crate::workers) struct Footprint(std::sync::Weak<Child>);

impl Footprint {
    pub(in crate::workers) fn resident(&self) -> u64 {
        self.0.upgrade().map_or(0, |child| child.process.resident())
    }
}

struct Child {
    process: Process,
    cancelled: Arc<AtomicBool>,
    stop: AtomicBool,
    ended: fn(Option<u32>),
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
                (self.ended)(Some(status));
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
        (self.ended)(status);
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
