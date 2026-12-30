//! One inference process, one private channel. Files are inherited read-only.
#[path = "isolate.rs"]
mod isolate;

use crate::frames::{CANCEL, END, FAILED, IDLE, INVALID_INPUT, PROGRESS, header, parse};
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{Read, Seek, Write},
    path::PathBuf,
    process::ExitCode,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};

// Hash exactly the bytes passed to the library. The mapped reader reopens
// the inherited descriptor, so replacing a path cannot swap the weights.
pub fn asset(args: &mut impl Iterator<Item = String>, retain: bool) -> Result<(PathBuf, Vec<u8>)> {
    let fd: usize = args.next().context("Missing file")?.parse()?;
    let size: u64 = args.next().context("Missing size")?.parse()?;
    let digest = args.next().context("Missing digest")?;
    #[cfg(target_os = "macos")]
    let path = PathBuf::from(format!("/dev/fd/{fd}"));
    #[cfg(target_os = "linux")]
    let path = PathBuf::from(format!("/proc/self/fd/{fd}"));
    #[cfg(windows)]
    let path = {
        use std::os::windows::ffi::OsStringExt;
        use windows_sys::Win32::Storage::FileSystem::GetFinalPathNameByHandleW;
        // The inherited handle denies writes, renames and deletion for the
        // lifetime of the mapping. Never accept a path on the command line.
        let mut name = vec![0u16; 32768];
        // SAFETY: the API validates the handle and bounds the UTF-16 output.
        let n =
            unsafe { GetFinalPathNameByHandleW(fd as _, name.as_mut_ptr(), name.len() as u32, 0) }
                as usize;
        ensure!(n > 0 && n < name.len(), "Missing model handle");
        PathBuf::from(std::ffi::OsString::from_wide(&name[..n]))
    };
    let mut file = File::open(&path)?;
    let mut bytes = Vec::with_capacity(if retain { size as usize } else { 0 });
    let mut hash = Sha256::new();
    let mut total = 0;
    let mut chunk = [0u8; 128 * 1024];
    while total <= size {
        let n = file.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        total += n as u64;
        ensure!(total <= size, "Oversized asset");
        hash.update(&chunk[..n]);
        if retain {
            bytes.extend_from_slice(&chunk[..n]);
        }
    }
    ensure!(
        total == size && data_encoding::HEXLOWER.encode(&hash.finalize()) == digest,
        "Invalid asset"
    );
    file.rewind()?;
    Ok((path, bytes))
}

/// The model rejected the input before producing output. No text is returned.
#[derive(Debug)]
pub struct InvalidInput;

impl std::fmt::Display for InvalidInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Unsupported model input")
    }
}

impl std::error::Error for InvalidInput {}

pub struct Job {
    channel: File,
    id: u32,
    start: Instant,
    progress: AtomicU64,
}

impl Job {
    pub fn send(&self, data: &[u8]) -> Result<()> {
        let mut socket = &self.channel;
        socket.write_all(&header(self.id, data.len().try_into()?))?;
        socket.write_all(data)?;
        Ok(())
    }

    /// Only cancellation or EOF can arrive before IDLE. Leave the
    /// cancellation header for the read loop even if completion wins.
    pub fn cancelled(&self) -> bool {
        // A long file or an unfinished structured call may have no visible
        // output yet. Only decoder checkpoints can extend the read wait.
        let checkpoint = self.start.elapsed().as_secs() / 5;
        let mut socket = &self.channel;
        if checkpoint > 0
            && self.progress.fetch_max(checkpoint, Ordering::Relaxed) < checkpoint
            && socket.write_all(&header(self.id, PROGRESS)).is_err()
        {
            return true;
        }
        self.abort_requested()
    }

    /// A poller waiting for a graph must not report progress for that graph.
    pub fn abort_requested(&self) -> bool {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            let mut fd = libc::pollfd {
                fd: self.channel.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: fd is initialized and the borrowed file stays open.
            unsafe { libc::poll(&mut fd, 1, 0) > 0 }
        }
        #[cfg(windows)]
        {
            use std::{os::windows::io::AsRawHandle, ptr::null_mut};
            use windows_sys::Win32::System::Pipes::PeekNamedPipe;
            let mut pending = 0;
            // SAFETY: only the byte count is requested on our private pipe.
            let open = unsafe {
                PeekNamedPipe(
                    self.channel.as_raw_handle(),
                    null_mut(),
                    0,
                    null_mut(),
                    &mut pending,
                    null_mut(),
                )
            };
            open == 0 || pending != 0
        }
    }
}

pub fn serve(
    ready: &[u8],
    limit: usize,
    mut run: impl FnMut(&[u8], &Arc<Job>) -> Result<()>,
) -> Result<()> {
    #[cfg(unix)]
    let mut channel = {
        use std::os::fd::FromRawFd;
        // Linux cannot reopen a connected socket through /dev/fd.
        let fd = unsafe { libc::dup(4) };
        ensure!(fd >= 0, "Missing worker channel");
        // SAFETY: dup returned a new descriptor that belongs to this file.
        unsafe { File::from_raw_fd(fd) }
    };
    #[cfg(windows)]
    let mut channel = {
        use std::os::windows::io::AsHandle;
        File::from(std::io::stdin().as_handle().try_clone_to_owned()?)
    };
    if pinned() {
        channel.write_all(b"bb1\n")?;
    }
    channel.write_all(ready)?;
    loop {
        let mut request = [0; 8];
        channel.read_exact(&mut request)?;
        let (id, size) = parse(request);
        if size == CANCEL {
            continue;
        }
        ensure!(
            (1..=limit).contains(&(size as usize)),
            "Invalid request size"
        );
        let mut input = vec![0; size as usize];
        channel.read_exact(&mut input)?;
        let job = Arc::new(Job {
            channel,
            id,
            start: Instant::now(),
            progress: AtomicU64::new(0),
        });
        let result = run(&input, &job);
        // Model-specific cancellation callbacks must be detached before reset.
        channel = Arc::into_inner(job)
            .context("Outstanding worker callback")?
            .channel;
        let status = match result {
            Ok(()) => END,
            Err(error) if error.is::<InvalidInput>() => INVALID_INPUT,
            Err(error) => {
                channel.write_all(&header(id, FAILED))?;
                return Err(error);
            }
        };
        channel.write_all(&header(id, status))?;
        drop(input);
        channel.write_all(&header(id, IDLE))?;
    }
}

// The prefix precedes all legacy arguments, so older readers refuse it
// before opening any supplied model.
pub fn pinned() -> bool {
    std::env::args().nth(1).as_deref() == Some("--bb1")
}

pub fn arguments() -> impl ExactSizeIterator<Item = String> {
    std::env::args().skip(if pinned() { 2 } else { 1 })
}

/// A startup check loads the executable and its libraries, never a model.
pub fn probing() -> bool {
    std::env::args().nth(1).as_deref() == Some("--probe")
}

pub fn available_threads() -> usize {
    static THREADS: LazyLock<usize> =
        LazyLock::new(|| std::thread::available_parallelism().map_or(1, usize::from));
    *THREADS
}

pub fn main(run: fn() -> Result<()>) -> ExitCode {
    #[cfg(unix)]
    if pinned() && isolate::check_handles().is_err() {
        return ExitCode::FAILURE;
    }
    if pinned() {
        // Read CPU quotas while Linux still exposes the worker's cgroup files.
        available_threads();
        if isolate::restrict().is_err() {
            return ExitCode::FAILURE;
        }
    }
    let result = if probing() {
        let identity = concat!(env!("CARGO_BIN_NAME"), " ", env!("CARGO_PKG_VERSION"), "\n");
        serve(identity.as_bytes(), 0, |_, _| {
            anyhow::bail!("Startup check only")
        })
    } else {
        run()
    };
    if result.is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn polling_a_stalled_graph_cannot_extend_the_host_deadline() -> Result<()> {
        use std::{io::ErrorKind, os::unix::net::UnixStream, time::Duration};
        let (channel, mut host) = UnixStream::pair()?;
        host.set_nonblocking(true)?;
        let job = Job {
            channel: File::from(std::os::fd::OwnedFd::from(channel)),
            id: 1,
            start: Instant::now() - Duration::from_secs(31),
            progress: AtomicU64::new(0),
        };
        for _ in 0..3 {
            assert!(!job.abort_requested());
        }
        let mut frame = [0; 8];
        assert_eq!(
            host.read(&mut frame).unwrap_err().kind(),
            ErrorKind::WouldBlock
        );
        assert!(!job.cancelled());
        host.read_exact(&mut frame)?;
        assert_eq!(parse(frame), (1, PROGRESS));
        host.write_all(&header(1, CANCEL))?;
        assert!(job.abort_requested());
        Ok(())
    }
}
