//! Own one verified T1 process tree below the Realtime session.
//! Neither a successful handoff nor a live process means the service is ready.

mod process;
mod socket;

use super::verify;
use anyhow::{Context, Result, bail, ensure};
use process::{Job, Process, random_hex};
use socket::Reservation;
use std::{
    fs::File,
    io::Write,
    net::SocketAddr,
    path::{Path, absolute},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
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

#[derive(Default)]
pub(crate) struct Owner {
    running: Option<Running>,
}

impl Owner {
    /// Verify and send one handoff. The same cancellation flag covers hashing
    /// and model startup without installing a terminal or process-wide handler.
    pub(crate) fn start(
        &mut self,
        root: &Path,
        index: &Path,
        pin: &str,
        adapter: Adapter,
        link: bool,
        cancelled: Arc<AtomicBool>,
    ) -> Result<()> {
        ensure!(self.running.is_none(), "The T1 runner is already started.");
        let root = absolute(root)?;
        verify::runner_until(&root, &absolute(index)?, pin, || {
            ensure!(!cancelled.load(Ordering::Acquire), "T1 startup cancelled.");
            Ok(())
        })?;
        let socket = Reservation::new()?;
        let endpoint = Endpoint::new(socket.address()?, link)?;
        let job = Arc::new(Job::new()?);
        ensure!(
            !OCCUPIED.swap(true, Ordering::AcqRel),
            "A previous T1 job has not retired."
        );
        self.running = match Running::launch(&job, &root, socket, endpoint, adapter, cancelled) {
            Ok(running) => Some(running),
            Err(error) => {
                retire(&job)?;
                return Err(error);
            }
        };
        self.check().map(|_| ())
    }

    /// Check liveness before using the endpoint. Only the session reads the socket.
    pub(crate) fn check(&mut self) -> Result<&Endpoint> {
        let run = self.running.as_ref().context("No T1 runner.")?;
        if run.child.stopping()
            || run.watcher.is_finished()
            || !matches!(run.child.process.wait(0), Ok(None))
        {
            self.stop()?;
            bail!("The T1 runner stopped.");
        }
        Ok(&self.running.as_ref().unwrap().endpoint)
    }

    pub(crate) fn stop(&mut self) -> Result<()> {
        let Some(run) = self.running.take() else {
            return Ok(());
        };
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
}

impl Running {
    fn launch(
        job: &Arc<Job>,
        root: &Path,
        socket: Reservation,
        endpoint: Endpoint,
        adapter: Adapter,
        cancelled: Arc<AtomicBool>,
    ) -> Result<Self> {
        ensure!(!cancelled.load(Ordering::Acquire), "T1 startup cancelled.");
        let (process, pid, mut control) = job.spawn(root)?;
        let record = endpoint.handoff(adapter, socket.duplicate(pid)?);
        ensure!(!cancelled.load(Ordering::Acquire), "T1 startup cancelled.");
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
        })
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
