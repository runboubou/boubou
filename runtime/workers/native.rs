//! Verified process launch and bounded, single-owner inference jobs.
use super::{
    budget,
    pool::{Lease, Pool, Unavailable},
    unix::{self, Server},
};
use crate::{
    local::Operations,
    models::{
        catalog::{Model, Selection},
        install,
    },
    tts::native::protocol as pocket,
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    io::{self, Read, Write},
    os::{fd::AsRawFd, unix::net::UnixStream},
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

#[path = "../../engines/frames.rs"]
pub(crate) mod frames;
use frames::{CANCEL, END, FAILED, IDLE, PROGRESS, header, parse};

#[path = "../../engines/whisper/protocol.rs"]
pub(crate) mod whisper;

#[derive(Debug)]
pub enum InferenceError {
    InvalidInput,
    MissingFiles,
    Timeout,
    Failed,
}

impl std::fmt::Display for InferenceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::InvalidInput => "Provide between 1 and 4096 characters.",
            Self::MissingFiles => "Model files are missing or corrupt.",
            Self::Timeout => "The inference worker stopped making progress.",
            Self::Failed => "The selected model could not complete the request.",
        })
    }
}
impl std::error::Error for InferenceError {}

fn ready(server: &Server, model: Model, check: &dyn Fn() -> Result<()>) -> Result<()> {
    let expected = match model {
        Model::Speech(_) => pocket::READY,
        Model::Recognition(_) => whisper::READY,
        Model::Generation(_) => crate::generation::READY,
        _ => unreachable!(),
    };
    // Reject a shorter worker banner at the first mismatch.
    let socket = server.stream()?;
    for &byte in expected {
        let mut status = [0];
        receive(socket, &mut status, check)?;
        ensure!(status[0] == byte, "Incompatible inference worker");
    }
    Ok(())
}

impl Operations {
    fn command(
        &self,
        model: Model,
        executable: std::path::PathBuf,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Command> {
        let mut command = Server::command(executable);
        command.env_clear();
        let files =
            self.files
                .native_files(model, Some(self.offline), Duration::from_secs(300), check)?;
        for (asset, file) in files {
            let fd = unix::inherit(&mut command, file.as_raw_fd(), None)?;
            command
                .arg(fd.to_string())
                .arg(asset.size.to_string())
                .arg(asset.sha256);
        }
        if let Model::Recognition(binding) = model {
            command.arg(binding.languages.to_string());
        }
        if let Model::Generation(binding) = model {
            command
                .arg(binding.context_tokens.to_string())
                .arg(binding.defaults.total.to_string());
        }
        Ok(command)
    }

    /// A live caller has to remain interruptible even when a file request
    /// hangs. Keep a separate, fully charged slot for each selected model.
    pub(crate) fn session(
        &self,
        choices: Selection,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Self> {
        let peak = choices.required_memory();
        check()?;
        ensure!(choices.fits(), Unavailable::Capacity);
        self.with_capacity(|| budget::check(peak, check))?;
        // Check the whole build before downloading any of the selection.
        let executables = choices
            .models()
            .map(|m| Ok((m, install::native_worker(m).context(m)?)))
            .collect::<Result<Vec<_>>>()?;
        let mut commands = executables
            .into_iter()
            .map(|(m, exe)| Ok((m, self.command(m, exe, check).context(m)?)))
            .collect::<Result<Vec<_>>>()?;
        check()?;
        let records = self.with_capacity(|| {
            let mut claims: Vec<_> = commands
                .iter_mut()
                .map(|(m, c)| (c, m.peak_for(choices.context_tokens())))
                .collect();
            budget::reserve_all(&mut claims, check)
        })?;
        let session = Self {
            pool: Arc::new(Pool::new(peak)),
            standalone: Some(Arc::downgrade(&self.pool)),
            offline: self.offline,
            files: self.files.clone(),
        };
        // Start the independent model loads together. Failure drops the
        // entire private pool and every unconsumed reservation.
        let mut workers = Vec::new();
        for ((model, command), record) in commands.into_iter().zip(records) {
            check()?;
            workers.push((model, Server::native(command, record).context(model)?));
        }
        for (model, worker) in workers {
            session
                .pool
                .acquire_ready(
                    model,
                    model.peak(),
                    || Ok(worker),
                    |s| ready(s, model, check),
                )
                .context(model)?
                .release();
        }
        self.with_capacity(|| budget::check(0, check))?;
        check()?;
        // An earlier worker can exit while a later stage is still loading.
        for model in choices.models() {
            session.pool.loaded(model).then_some(()).context(model)?;
        }
        Ok(session)
    }

    fn acquire(
        &self,
        model: Model,
        peak: u64,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Lease<'_>> {
        check()?;
        self.pool.acquire_ready(
            model,
            // The pool owns one slot per binding. Dynamic context growth
            // is charged to the worker across all sessions and processes.
            model.peak(),
            || {
                self.with_capacity(|| budget::check(peak, check))?;
                let mut command = self.command(model, install::native_worker(model)?, check)?;
                let mut records =
                    self.with_capacity(|| budget::reserve_all(&mut [(&mut command, peak)], check))?;
                check()?;
                Server::native(command, records.pop().unwrap())
            },
            |s| ready(s, model, check),
        )
    }

    pub(crate) fn lease(&self, model: Model, check: &dyn Fn() -> Result<()>) -> Result<Lease<'_>> {
        let lease = self.acquire(model, model.peak(), check)?;
        if let Err(error) = self
            .with_capacity(|| budget::check(0, check))
            .and_then(|_| check())
        {
            lease.release_unused();
            return Err(error);
        }
        Ok(lease)
    }

    pub(crate) fn language_request(
        &self,
        model: Model,
        context: u32,
        request: &[u8],
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Job<'_>> {
        let peak = model.peak_for(context);
        let lease = self.acquire(model, peak, check)?;
        let record = lease.worker().reservation();
        let previous = match self.with_capacity(|| budget::grow(record, peak, check)) {
            // A cold direct request reserved the full proposed size before
            // launch. Its decoder still has only the default if counting fails.
            Ok(_) if lease.fresh => model.peak(),
            Ok(bytes) => bytes,
            Err(error) => {
                lease.release_unused();
                return Err(error);
            }
        };
        Job::start(
            lease,
            request,
            check,
            (previous != peak).then_some((previous, peak)),
        )
    }
}

// Keep partial reads across timeouts. Invalid framing retires the lease.
fn receive(
    mut socket: &UnixStream,
    mut bytes: &mut [u8],
    mut check: impl FnMut() -> Result<()>,
) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !bytes.is_empty() {
        ensure!(Instant::now() < deadline, InferenceError::Timeout);
        match socket.read(bytes) {
            Ok(0) => bail!("Inference worker exited"),
            Ok(n) => bytes = &mut bytes[n..],
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::Interrupted
                        | io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                ) => {}
            Err(e) => return Err(e.into()),
        }
        // Continuous short reads never hit the socket timeout. Check even
        // the last read before handing a frame or reset back to the caller.
        check()?;
    }
    Ok(())
}

pub(crate) struct Job<'a> {
    lease: Option<Lease<'a>>,
    id: u32,
    resize: Option<(u64, u64)>,
}

impl<'a> Job<'a> {
    pub(crate) fn begin(
        lease: Lease<'a>,
        input: &[u8],
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Self> {
        Self::start(lease, input, check, None)
    }

    fn start(
        lease: Lease<'a>,
        mut input: &[u8],
        check: &dyn Fn() -> Result<()>,
        resize: Option<(u64, u64)>,
    ) -> Result<Self> {
        static NEXT: AtomicU32 = AtomicU32::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let mut socket = lease.worker().stream()?;
        if let Err(error) = check() {
            if let Some((old, new)) = resize
                && old < new
            {
                budget::write_peak(lease.worker().reservation(), old)?;
            }
            lease.release_unused();
            return Err(error);
        }
        socket.write_all(&header(id, input.len().try_into()?))?;
        // A stalled decoder may not have read a long recording. Retire
        // the lease on a partial write, before the stream can be reused.
        let until = Instant::now() + Duration::from_secs(30);
        while !input.is_empty() {
            check()?;
            ensure!(Instant::now() < until, InferenceError::Timeout);
            match socket.write(input) {
                Ok(0) => bail!(InferenceError::Failed),
                Ok(n) => input = &input[n..],
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::Interrupted
                            | io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                    ) => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(Self {
            lease: Some(lease),
            id,
            resize,
        })
    }

    /// The decoder keeps its previous cache when the counted prompt
    /// cannot fit. Undo a tentative growth only after the worker is idle.
    pub(crate) fn refused_context(&mut self) {
        self.resize = self.resize.map(|(old, new)| (new, old));
    }

    pub(crate) fn retire(&mut self) {
        self.lease = None;
    }

    /// A cancelled decode may have changed recurrent state. Reuse requires
    /// a matching END and a separate reset receipt within the grace period.
    pub(crate) fn next(
        &mut self,
        frame: &mut [u8],
        can_end: bool,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Option<usize>> {
        let Some(lease) = self.lease.take() else {
            return Ok(None);
        };
        let socket = lease.worker().stream()?;
        let mut message = [0; 8];
        let mut cancelled = None;
        loop {
            let mut active = || {
                if let Some((_, until)) = &cancelled {
                    ensure!(Instant::now() < *until, crate::Cancelled);
                } else if let Err(e) = check() {
                    let mut control = socket;
                    control.write_all(&header(self.id, CANCEL))?;
                    cancelled = Some((e, Instant::now() + Duration::from_millis(500)));
                }
                Ok(())
            };
            active()?;
            receive(socket, &mut message, &mut active)?;
            let (id, size) = parse(message);
            ensure!(id == self.id, "Unexpected inference job");
            match size {
                END => {
                    receive(socket, &mut message, &mut active)?;
                    ensure!(can_end || cancelled.is_some(), InferenceError::Failed);
                    ensure!(parse(message) == (id, IDLE), "Missing worker reset");
                    if let Some((old, new)) = self.resize {
                        // A cancelled count may have discarded the only
                        // evidence of which size the decoder kept.
                        if let Some((error, _)) = cancelled.take() {
                            return Err(error);
                        }
                        if new < old {
                            budget::write_peak(lease.worker().reservation(), new)?;
                        }
                    }
                    lease.release();
                    if let Some((error, _)) = cancelled {
                        return Err(error);
                    }
                    return Ok(None);
                }
                FAILED => bail!(InferenceError::Failed),
                PROGRESS => continue,
                size => {
                    let n = size as usize;
                    ensure!(n <= frame.len(), "Oversized inference frame");
                    receive(socket, &mut frame[..n], &mut active)?;
                    if cancelled.is_none() {
                        self.lease = Some(lease);
                        return Ok(Some(n));
                    }
                }
            }
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) fn ready_reader(server: &Server, check: &dyn Fn() -> Result<()>) -> Result<()> {
    ready(
        server,
        Model::Speech(&crate::models::catalog::POCKET),
        check,
    )
}

impl crate::Runtime {
    /// Fetch and verify the selected binding. Offline inspection is read-only.
    pub fn prepare(&self, model: Model, check: &dyn Fn() -> Result<()>) -> Result<()> {
        ensure!(
            !model.assets().is_empty(),
            "Select a native inference model"
        );
        install::native_worker(model)?;
        self.ops.files.native_files(
            model,
            (!self.ops.offline).then_some(false),
            Duration::from_secs(300),
            check,
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancellation_during_a_split_frame_discards_the_completed_bytes() -> Result<()> {
        let (socket, mut peer) = UnixStream::pair()?;
        socket.set_read_timeout(Some(Duration::from_millis(40)))?;
        peer.write_all(b"a")?;
        let mut frame = [0; 2];
        let mut sent = false;
        let result = receive(&socket, &mut frame, || {
            ensure!(!sent, crate::Cancelled);
            sent = true;
            peer.write_all(b"b")?;
            Ok(())
        });
        assert!(result.unwrap_err().is::<crate::Cancelled>());
        assert_eq!(&frame, b"ab");
        Ok(())
    }
}
