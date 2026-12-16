//! Own one verified T1 process tree and its private Realtime session.
//! Neither a successful handoff nor a live process means the service is ready.

mod process;
mod socket;

use super::{adapter, connection::Connection, verify};
use anyhow::{Context, Result, bail, ensure};
use process::{Job, Process, random_hex};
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
}

// Even a new owner in this process must wait for confirmed retirement.
// Leave the slot closed if job accounting fails or the watcher panics.
static OCCUPIED: AtomicBool = AtomicBool::new(false);

fn retire(job: &Job) -> Result<()> {
    job.retire()?;
    OCCUPIED.store(false, Ordering::Release);
    Ok(())
}

fn check_startup(cancelled: &AtomicBool) -> Result<()> {
    ensure!(!cancelled.load(Ordering::Acquire), "T1 startup cancelled.");
    Ok(())
}

#[derive(Default)]
pub(crate) struct Owner {
    running: Option<Running>,
    decision_model: Option<PathBuf>,
}

impl Owner {
    pub(crate) fn with_decision_model(directory: PathBuf) -> Self {
        Self {
            running: None,
            decision_model: Some(directory),
        }
    }

    /// Verify and send one handoff. The same cancellation flag covers hashing
    /// and model startup without installing a terminal or process-wide handler.
    pub(crate) fn start(
        &mut self,
        root: &Path,
        index: &Path,
        pin: &str,
        link: bool,
        cancelled: Arc<AtomicBool>,
    ) -> Result<()> {
        self.start_with(root, index, pin, link, cancelled.clone(), || {
            adapter::select(&|| check_startup(&cancelled))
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
        let root = absolute(root)?;
        let check = || check_startup(&cancelled);
        verify::runner_until(&root, &absolute(index)?, pin, check)?;
        // An unavailable optional package must not disable native tools or speech.
        let decision = self
            .decision_model
            .as_deref()
            .and_then(|dir| absolute(dir).ok())
            .filter(|dir| verify::decision_until(dir, &super::decision::package(), check).is_ok());
        check()?;
        let socket = Reservation::new()?;
        let endpoint = Endpoint::new(socket.address()?, link)?;
        let job = Arc::new(Job::new()?);
        ensure!(
            !OCCUPIED.swap(true, Ordering::AcqRel),
            "A previous T1 job has not retired."
        );
        self.running = match Running::launch(
            &job,
            &root,
            decision.as_deref(),
            socket,
            endpoint,
            cancelled,
            select,
        ) {
            Ok(running) => Some(running),
            Err(error) => {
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
            run.connection.is_none(),
            "The T1 session is already connected."
        );
        match run.connect(patience) {
            Ok(connection) => {
                run.connection = Some(connection);
                Ok(())
            }
            Err(error) => {
                self.stop()?;
                Err(error)
            }
        }
    }

    /// Check liveness before using the endpoint. Only the owner reads the socket.
    pub(crate) fn check(&mut self) -> Result<&Endpoint> {
        let run = self.running.as_ref().context("No T1 runner.")?;
        if let Err(error) = run.check() {
            self.stop()?;
            return Err(error);
        }
        Ok(&self.running.as_ref().unwrap().endpoint)
    }

    pub(crate) fn read(&mut self) -> Result<Option<Value>> {
        self.exchange(Connection::read)
    }

    pub(crate) fn send_event(&mut self, event: Value) -> Result<()> {
        self.exchange(|connection| connection.send_event(event))
    }

    fn exchange<T>(&mut self, exchange: impl FnOnce(&mut Connection) -> Result<T>) -> Result<T> {
        self.check()?;
        let connection = self
            .running
            .as_mut()
            .unwrap()
            .connection
            .as_mut()
            .context("No configured T1 session.")?;
        let result = exchange(connection);
        if result.is_err() {
            self.stop()?;
        } else {
            self.check()?;
        }
        result
    }

    pub(crate) fn stop(&mut self) -> Result<()> {
        let Some(mut run) = self.running.take() else {
            return Ok(());
        };
        if let Some(connection) = run.connection.take() {
            connection.shutdown();
        }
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

struct Running {
    child: Arc<Child>,
    watcher: JoinHandle<Result<()>>,
    endpoint: Endpoint,
    connection: Option<Connection>,
}

impl Running {
    fn launch(
        job: &Arc<Job>,
        root: &Path,
        decision: Option<&Path>,
        socket: Reservation,
        endpoint: Endpoint,
        cancelled: Arc<AtomicBool>,
        select: impl FnOnce() -> Result<Adapter>,
    ) -> Result<Self> {
        check_startup(&cancelled)?;
        let adapter = select()?;
        check_startup(&cancelled)?;
        let (process, pid, mut control) = job.spawn(root, decision)?;
        let record = endpoint.handoff(adapter, socket.duplicate(pid)?);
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
            child,
            watcher,
            endpoint,
            connection: None,
        })
    }

    fn check(&self) -> Result<()> {
        ensure!(
            !self.child.cancelled.load(Ordering::Acquire),
            "T1 session cancelled."
        );
        ensure!(
            !self.child.stopping()
                && !self.watcher.is_finished()
                && matches!(self.child.process.wait(0), Ok(None)),
            "The T1 runner stopped."
        );
        Ok(())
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
    fn stopping(&self) -> bool {
        self.stop.load(Ordering::Acquire) || self.cancelled.load(Ordering::Acquire)
    }

    fn watch(&self, control: File) -> Result<()> {
        // Retire descendants on an unexpected exit even if the caller never polls.
        while !self.stopping() {
            if let Some(code) = self.process.wait(50)? {
                bail!("The T1 runner exited unexpectedly (status {code}).");
            }
        }
        drop(control);
        match self.process.wait(10_000)? {
            Some(0) => Ok(()),
            Some(code) => bail!("The T1 runner failed to stop cleanly (status {code})."),
            None => bail!("The T1 runner timed out during shutdown."),
        }
    }
}

#[cfg(test)]
mod tests;
