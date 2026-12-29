//! Verified process launch and bounded, single-owner inference jobs.
use super::{
    Server,
    budget::{self, Peak},
    pool::{Lease, Pool, Unavailable},
};
use crate::{
    activity::{Phase, processing},
    local::Operations,
    models::catalog::{Model, Selection},
    progress::{Preparing, phase},
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    fs::File,
    io::{self, Read, Write},
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

#[cfg(windows)]
use super::windows::Pipe as Stream;
#[cfg(windows)]
use crate::models::windows::worker::Guard;
#[cfg(windows)]
use std::os::windows::io::AsRawHandle;
#[cfg(unix)]
use std::os::{fd::AsRawFd, unix::net::UnixStream as Stream};

struct Launch {
    #[cfg(target_os = "macos")]
    scratch: Option<tempfile::TempDir>,
    command: Command,
    #[cfg(windows)]
    files: Vec<File>,
    #[cfg(windows)]
    guard: Option<Guard>,
}

impl Launch {
    fn start(self, record: File) -> Result<Server> {
        let server = Server::native(
            self.command,
            record,
            #[cfg(windows)]
            self.files,
            #[cfg(windows)]
            self.guard,
        );
        #[cfg(target_os = "macos")]
        let server = server.map(|mut worker| {
            worker.scratch = self.scratch;
            worker
        });
        server
    }
}

#[path = "../../engines/frames.rs"]
pub(crate) mod frames;
use frames::{CANCEL, END, FAILED, IDLE, INVALID_INPUT, PROGRESS, header, parse};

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
            Self::InvalidInput => "Provide 1 to 4096 characters the selected model can read.",
            Self::MissingFiles => "Model files are missing or corrupt.",
            Self::Timeout => "The inference worker stopped making progress.",
            Self::Failed => "The selected model could not complete the request.",
        })
    }
}
impl std::error::Error for InferenceError {}

fn ready(server: &Server, model: Model, check: &dyn Fn() -> Result<()>) -> Result<()> {
    phase(Phase::Loading);
    let expected = model.ready();
    // Readiness includes hashing and loading the selected weights. Allow
    // 128 MiB/s of cold I/O on top of startup, once for the entire banner.
    let bytes = model.assets().iter().map(|a| a.size).sum::<u64>();
    let deadline = Instant::now() + Duration::from_secs(30 + bytes.div_ceil(128 << 20));
    // Reject a shorter worker banner at the first mismatch.
    let socket = server.stream();
    for &byte in expected {
        let mut status = [0];
        receive_until(socket, &mut status, deadline, check)?;
        ensure!(status[0] == byte, "Incompatible inference worker");
    }
    #[cfg(windows)]
    if let Some(guard) = &server.guard {
        guard.loaded();
    }
    Ok(())
}

impl Operations {
    fn executable(&self, model: Model, check: &dyn Fn() -> Result<()>) -> Result<Launch> {
        phase(Phase::Verifying);
        let command = self.files.worker(model, check)?;
        Ok(Launch {
            #[cfg(windows)]
            guard: Guard::verify(model, &command)?,
            command,
            #[cfg(windows)]
            files: Vec::new(),
            #[cfg(target_os = "macos")]
            scratch: None,
        })
    }

    fn attach_files(
        &self,
        model: Model,
        launch: &mut Launch,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        // A content request must not wait for another consumer's download.
        let wait = if self.files.desktop {
            Duration::ZERO
        } else {
            Duration::from_secs(300)
        };
        let files = match self
            .files
            .native_files(model, Some(self.files.offline), wait, check)
        {
            Err(e) if self.files.desktop && matches!(e.downcast_ref(), Some(Unavailable::Busy)) => {
                bail!(InferenceError::MissingFiles)
            }
            result => result?,
        };
        for (asset, file) in files {
            #[cfg(unix)]
            let fd = super::unix::inherit(&mut launch.command, file.as_raw_fd(), None)?;
            #[cfg(windows)]
            let fd = {
                let handle = file.as_raw_handle() as usize;
                launch.files.push(file);
                handle
            };
            launch
                .command
                .arg(fd.to_string())
                .arg(asset.size.to_string())
                .arg(asset.sha256);
        }
        #[cfg(target_os = "macos")]
        if model.needs_scratch() {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::Builder::new()
                .permissions(std::fs::Permissions::from_mode(0o700))
                .tempdir()?;
            launch.command.env("BOUBOU_MODEL_SCRATCH", dir.path());
            launch.scratch = Some(dir);
        }
        Ok(())
    }

    fn check_session_capacity(
        &self,
        choices: Selection,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        check()?;
        ensure!(choices.check_capacity().is_ok(), Unavailable::Capacity);
        let needed = choices
            .models()
            .map(|m| Peak::new(m, m.peak_for(choices.context_tokens())))
            .sum();
        budget::check(needed, self.pool.reclaimable()?, check)
    }

    /// A live caller has to remain interruptible even when a file request
    /// hangs. Keep a separate, fully charged slot for each selected model.
    pub(crate) fn session(
        &self,
        choices: Selection,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Self> {
        let peak = choices.required_memory();
        self.check_session_capacity(choices, check)?;
        let cost = |model: Model| Peak::new(model, model.peak_for(choices.context_tokens()));
        let _preparing = Preparing;
        // Pin every executable and its libraries before preparing any assets.
        let mut commands = choices
            .models()
            .map(|m| Ok((m, self.executable(m, check).context(m)?)))
            .collect::<Result<Vec<_>>>()?;
        if !self.files.offline {
            self.files.check_space(choices)?;
        }
        for (model, launch) in &mut commands {
            self.attach_files(*model, launch, check).context(*model)?;
        }
        check()?;
        let records = self.with_capacity(|| {
            let mut claims: Vec<_> = commands
                .iter_mut()
                .map(|(m, c)| (&mut c.command, cost(*m)))
                .collect();
            budget::reserve_all(&mut claims, check)
        })?;
        let mut pool = Pool::new(peak);
        // Start the independent model loads together. Failure drops the
        // entire private pool and every unconsumed reservation.
        let mut workers = Vec::new();
        for ((model, command), record) in commands.into_iter().zip(records) {
            check()?;
            if matches!(model, Model::Speech(_)) {
                pool.voice = Some((model, record.try_clone()?));
            }
            workers.push((model, command.start(record).context(model)?));
        }
        for (model, worker) in workers {
            pool.acquire_ready(
                model,
                model.host_peak(0),
                || Ok(()),
                |_| Ok(worker),
                |s| ready(s, model, check),
            )
            .context(model)?
            .release();
        }
        self.with_capacity(|| {
            budget::check(
                choices.models().map(|m| Peak::new(m, 0)).sum(),
                Peak::default(),
                check,
            )
        })?;
        check()?;
        // An earlier worker can exit while a later stage is still loading.
        for model in choices.models() {
            pool.loaded(model).then_some(()).context(model)?;
        }
        Ok(Self {
            pool: Arc::new(pool),
            standalone: Some(Arc::downgrade(&self.pool)),
            files: self.files.clone(),
        })
    }

    fn acquire(
        &self,
        model: Model,
        peak: u64,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Lease<'_>> {
        check()?;
        let slot = self.pool.speech_slot(model);
        let needed = Peak::new(model, if slot.is_some() { 0 } else { peak });
        self.pool.acquire_ready(
            model,
            // The pool owns one slot per binding. Dynamic context growth
            // is charged to the worker across all sessions and processes.
            model.host_peak(0),
            || {
                let mut launch = self.executable(model, check)?;
                if !self.files.offline && self.standalone.is_none() {
                    budget::check(needed, self.pool.reclaimable()?, check)?;
                }
                self.attach_files(model, &mut launch, check)?;
                check()?;
                Ok(launch)
            },
            |mut launch| {
                let record = if let Some(record) = slot {
                    // The previous process has exited. Keep its claim locked
                    // while starting the new reader.
                    self.with_capacity(|| budget::grow(record, model, peak, check))?;
                    #[cfg(unix)]
                    budget::attach(&mut launch.command, record)?;
                    record.try_clone()?
                } else {
                    self.with_capacity(|| {
                        budget::reserve_all(&mut [(&mut launch.command, needed)], check)
                    })?
                    .pop()
                    .unwrap()
                };
                check()?;
                launch.start(record)
            },
            |s| ready(s, model, check),
        )
    }

    pub(crate) fn lease(&self, model: Model, check: &dyn Fn() -> Result<()>) -> Result<Lease<'_>> {
        let lease = self.acquire(model, model.peak(), check)?;
        if let Err(error) = self
            .with_capacity(|| budget::check(Peak::new(model, 0), Peak::default(), check))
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
        let previous = match self.with_capacity(|| budget::grow(record, model, peak, check)) {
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
fn receive(socket: &Stream, bytes: &mut [u8], check: impl FnMut() -> Result<()>) -> Result<()> {
    receive_until(
        socket,
        bytes,
        Instant::now() + Duration::from_secs(30),
        check,
    )
}

fn receive_until(
    mut socket: &Stream,
    mut bytes: &mut [u8],
    deadline: Instant,
    mut check: impl FnMut() -> Result<()>,
) -> Result<()> {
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
    produced: bool,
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
        input: &[u8],
        check: &dyn Fn() -> Result<()>,
        resize: Option<(u64, u64)>,
    ) -> Result<Self> {
        static NEXT: AtomicU32 = AtomicU32::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let _processing = processing();
        let mut socket = lease.worker().stream();
        if let Err(error) = check() {
            if let Some((old, new)) = resize
                && old < new
            {
                // No bytes have reached the worker. Use the admission lock's
                // own timeout so this cancellation cannot abort its rollback.
                budget::shrink(lease.worker().reservation(), old)?;
            }
            lease.release_unused();
            return Err(error);
        }
        let message = header(id, input.len().try_into()?);
        // A stalled decoder may not have read a long recording. Retire
        // the lease on a partial write, before the stream can be reused.
        let until = Instant::now() + Duration::from_secs(30);
        for mut input in [message.as_slice(), input] {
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
        }
        Ok(Self {
            lease: Some(lease),
            id,
            resize,
            produced: false,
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

    /// The consumer stopped at a frame boundary. Use the same bounded
    /// cancellation and reset path as an interruption during a read.
    pub(crate) fn cancel(&mut self, frame: &mut [u8]) {
        let _ = self.next(frame, false, &|| Err(crate::Cancelled.into()));
    }

    /// A cancelled decode may have changed recurrent state. Reuse requires
    /// a matching terminal status and reset receipt within the grace period.
    pub(crate) fn next(
        &mut self,
        frame: &mut [u8],
        can_end: bool,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Option<usize>> {
        // A worker can exit or send an invalid reset while unwinding. Its
        // response decides reuse, but the caller's stop reason takes priority.
        let mut cancelled = None;
        let result = self.read_frame(frame, can_end, check, &mut cancelled);
        cancelled.map_or(result, |(error, _)| Err(error))
    }

    fn read_frame(
        &mut self,
        frame: &mut [u8],
        can_end: bool,
        check: &dyn Fn() -> Result<()>,
        cancelled: &mut Option<(anyhow::Error, Instant)>,
    ) -> Result<Option<usize>> {
        let Some(lease) = self.lease.take() else {
            return Ok(None);
        };
        // Retiring a worker is teardown, so this ends before the lease drops.
        let _processing = processing();
        let socket = lease.worker().stream();
        let mut message = [0; 8];
        loop {
            let mut active = || {
                if let Some((_, until)) = cancelled {
                    if Instant::now() >= *until {
                        return Err(cancelled.take().unwrap().0);
                    }
                } else if let Err(e) = check() {
                    // Reference workers retire immediately without a reset.
                    if !lease.reusable() {
                        return Err(e);
                    }
                    let mut control = socket;
                    if control.write_all(&header(self.id, CANCEL)).is_err() {
                        return Err(e);
                    }
                    *cancelled = Some((e, Instant::now() + Duration::from_millis(500)));
                }
                Ok(())
            };
            active()?;
            receive(socket, &mut message, &mut active)?;
            let (id, size) = parse(message);
            ensure!(id == self.id, "Unexpected inference job");
            match size {
                END | INVALID_INPUT => {
                    receive(socket, &mut message, &mut active)?;
                    ensure!(parse(message) == (id, IDLE), "Missing worker reset");
                    if size == INVALID_INPUT {
                        ensure!(
                            !self.produced && self.resize.is_none(),
                            InferenceError::Failed
                        );
                        lease.release_unused();
                        return Err(InferenceError::InvalidInput.into());
                    }
                    ensure!(can_end || cancelled.is_some(), InferenceError::Failed);
                    // A cancelled count may have discarded the only evidence
                    // of which size the decoder kept. Leave the larger one
                    // charged until a later job settles it.
                    if let Some((old, new)) = self.resize
                        && new < old
                        && cancelled.is_none()
                    {
                        budget::shrink(lease.worker().reservation(), new)?;
                    }
                    lease.release();
                    return Ok(None);
                }
                FAILED => return Err(InferenceError::Failed.into()),
                PROGRESS => continue,
                size => {
                    let n = size as usize;
                    ensure!(n <= frame.len(), "Oversized inference frame");
                    receive(socket, &mut frame[..n], &mut active)?;
                    self.produced = true;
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
pub(crate) fn test_worker(command: Command) -> Result<Server> {
    #[cfg(unix)]
    let record = File::open("/dev/null")?;
    #[cfg(windows)]
    let record = {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_DELETE_ON_CLOSE;
        let name = format!("boubou-{}.test", crate::platform::random_hex::<16>()?);
        File::options()
            .create_new(true)
            .write(true)
            .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
            .open(std::env::temp_dir().join(name))?
    };
    Launch {
        command,
        #[cfg(windows)]
        files: Vec::new(),
        #[cfg(target_os = "macos")]
        scratch: None,
        #[cfg(windows)]
        guard: None,
    }
    .start(record)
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
    /// Games check before prompting. Opening the session checks again at use.
    pub fn check_session_capacity(
        &self,
        choices: Selection,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        self.ops.check_session_capacity(choices, check)
    }

    pub(crate) fn check_runner(&self, model: Model, check: &dyn Fn() -> Result<()>) -> Result<()> {
        if matches!(model, Model::Detector(d) if d.embedded()) {
            return check();
        }
        let _launch = self.ops.executable(model, check)?;
        #[cfg(windows)]
        if let Some(guard) = &_launch.guard {
            guard.loaded();
        }
        Ok(())
    }

    /// Fetch and verify the selected binding. Offline inspection is read-only.
    pub fn prepare(&self, model: Model, check: &dyn Fn() -> Result<()>) -> Result<()> {
        let _preparing = Preparing;
        self.check_runner(model, check)?;
        self.ops.files.native_files(
            model,
            (!self.ops.files.offline).then_some(false),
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
        let (socket, mut peer) = Stream::pair()?;
        #[cfg(unix)]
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

    #[cfg(unix)]
    #[test]
    fn a_cancelled_resize_keeps_the_worker_charged_for_the_larger_cache() -> Result<()> {
        use crate::test_support;
        if test_support::responding_to_speech()? || test_support::passed_alone() {
            return Ok(());
        }
        let model = Model::Speech(&crate::models::catalog::POCKET);
        let mut command = Server::command(std::env::current_exe()?);
        command
            .args(["--exact", std::thread::current().name().unwrap()])
            .env("BOUBOU_TEST_READER", "1");
        let record = budget::reserve_all(&mut [(&mut command, Peak::new(model, 40))], &|| Ok(()))?
            .pop()
            .unwrap();
        let reader = record.try_clone()?;
        let pool = Pool::new(1);
        pool.acquire(model, 1, || {
            let worker = Server::native(command, record)?;
            ready_reader(&worker, &|| Ok(()))?;
            Ok(worker)
        })?
        .release();
        let lease = pool.acquire(model, 1, || panic!("lost the warm worker"))?;
        let old = budget::grow(lease.worker().reservation(), model, 80, &|| Ok(()))?;
        let start = Job::start(
            lease,
            b"clean",
            &|| Err(crate::Cancelled.into()),
            Some((old, 80)),
        );
        assert!(start.is_err());
        assert_eq!(budget::read_peak(&reader)?, 40);
        for (size, cancelled, charged) in [
            (80, true, 80),
            (40, false, 40),
            (80, false, 80),
            (40, true, 80),
            (40, false, 40),
        ] {
            let lease = pool.acquire(model, 1, || panic!("lost the warm worker"))?;
            let old = budget::grow(lease.worker().reservation(), model, size, &|| Ok(()))?;
            let input: &[u8] = if cancelled { b"cooperate" } else { b"clean" };
            let mut job = Job::start(lease, input, &|| Ok(()), Some((old, size)))?;
            let mut frame = [0; 2];
            if cancelled {
                job.cancel(&mut frame);
            } else {
                assert_eq!(job.next(&mut frame, false, &|| Ok(()))?, Some(2));
                assert_eq!(job.next(&mut frame, true, &|| Ok(()))?, None);
            }
            assert!(pool.loaded(model), "{size} {cancelled}");
            assert_eq!(budget::read_peak(&reader)?, charged);
        }
        Ok(())
    }
}
