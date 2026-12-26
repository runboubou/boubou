use crate::{
    models::catalog::Speech,
    workers::{
        budget,
        pool::Lease,
        unix::{self, Server},
    },
};
use anyhow::{Result, bail, ensure};
use std::{
    fs::File,
    io::{self, Read, Write},
    os::{
        fd::AsRawFd,
        unix::{fs::PermissionsExt, net::UnixStream},
    },
    path::PathBuf,
    sync::atomic::{AtomicU32, Ordering},
    time::{Duration, Instant},
};

#[path = "../../engines/pocket/protocol.rs"]
mod protocol;
use protocol::{END, FAILED, FRAME_BYTES, IDLE, MAX_TEXT_BYTES, READY, header, parse};

const _: () = assert!(crate::models::MAX_INPUT_CHARS * 4 <= MAX_TEXT_BYTES);
pub const MAX_AUDIO_SECONDS: usize = 600;

// BF16 source and f32 weights overlap during loading. This also covers the
// decoder, the 50-token prompt and KV cache, socket and HTTP response buffers.
pub(crate) const PEAK: u64 = 1 << 30;

pub(crate) fn executable() -> Result<PathBuf> {
    // Resolve a CLI link before looking up its sibling worker and build receipt.
    let exe = std::env::current_exe()?
        .canonicalize()?
        .with_file_name("boubou-pocket");
    let meta = exe.symlink_metadata()?;
    ensure!(
        meta.is_file() && meta.permissions().mode() & 0o111 != 0,
        "Missing native speech worker"
    );
    Ok(exe)
}

pub(crate) fn start(exe: &std::path::Path, binding: &Speech, files: &[File]) -> Result<Server> {
    let mut command = Server::command(exe);
    command.env_clear();
    for (asset, file) in binding.files().into_iter().zip(files) {
        let fd = unix::inherit(&mut command, file.as_raw_fd(), None)?;
        command
            .arg(fd.to_string())
            .arg(asset.size.to_string())
            .arg(asset.sha256);
    }
    budget::reserve(&mut command, PEAK, PEAK)?;
    Server::native(command)
}

// Keep partial reads across timeouts. A stalled, truncated or misordered
// frame invalidates the lease, including when a client leaves during load.
fn receive(
    mut socket: &UnixStream,
    mut bytes: &mut [u8],
    check: &dyn Fn() -> Result<()>,
) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !bytes.is_empty() {
        ensure!(Instant::now() < deadline, SpeechError::Timeout);
        match socket.read(bytes) {
            Ok(0) => bail!("Speech worker exited"),
            Ok(n) => bytes = &mut bytes[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                check()?
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

pub(crate) fn ready(server: &Server, check: &dyn Fn() -> Result<()>) -> Result<()> {
    let mut status = [0; READY.len()];
    receive(server.stream()?, &mut status, check)?;
    ensure!(status == READY, "Incompatible native speech worker");
    Ok(())
}

#[derive(Debug)]
pub enum SpeechError {
    InvalidInput,
    MissingFiles,
    Timeout,
    Failed,
}

impl std::fmt::Display for SpeechError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::InvalidInput => "Provide between 1 and 4096 characters.",
            Self::MissingFiles => "Speech files are missing or corrupt.",
            Self::Timeout => "The speech worker stopped making progress.",
            Self::Failed => "The speech worker could not complete the reading.",
        })
    }
}
impl std::error::Error for SpeechError {}

/// One reading owns one worker until reset. Dropping an unfinished reading
/// retires that worker, even if it is blocked in a decoder or socket write.
pub struct Reading<'a> {
    lease: Option<Lease<'a>>,
    job: u32,
    frame: [u8; FRAME_BYTES],
    bytes: usize,
}

impl<'a> Reading<'a> {
    pub(crate) fn begin(lease: Lease<'a>, input: &str) -> Result<Self> {
        static NEXT: AtomicU32 = AtomicU32::new(1);
        let job = NEXT.fetch_add(1, Ordering::Relaxed);
        let mut socket = lease.worker().stream()?;
        socket.write_all(&header(job, input.len() as u32))?;
        socket.write_all(input.as_bytes())?;
        Ok(Self {
            lease: Some(lease),
            job,
            frame: [0; FRAME_BYTES],
            bytes: 0,
        })
    }

    /// A borrowed frame of mono PCM16 LE at 24 kHz, or None after a clean end.
    pub fn next_pcm(&mut self, check: &dyn Fn() -> Result<()>) -> Result<Option<&[u8]>> {
        // On every error, including cancellation or a partial read, discard
        // this process immediately. A caller may keep the reader after Err.
        let Some(lease) = self.lease.take() else {
            return Ok(None);
        };
        check()?;
        let socket = lease.worker().stream()?;
        let mut message = [0; 8];
        receive(socket, &mut message, check)?;
        let (job, size) = parse(message);
        ensure!(job == self.job, "Unexpected speech job");
        match size {
            END if self.bytes > 0 => {
                receive(socket, &mut message, check)?;
                ensure!(parse(message) == (job, IDLE), "Missing speech reset");
                lease.release();
                Ok(None)
            }
            FAILED => bail!(SpeechError::Failed),
            n if n > 0 && n % 2 == 0 && n as usize <= FRAME_BYTES => {
                self.bytes += n as usize;
                ensure!(
                    self.bytes <= MAX_AUDIO_SECONDS * 24000 * 2,
                    SpeechError::Failed
                );
                let frame = &mut self.frame[..n as usize];
                receive(socket, frame, check)?;
                self.lease = Some(lease);
                Ok(Some(frame))
            }
            _ => bail!("Invalid speech frame"),
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) mod fixture;
#[cfg(test)]
mod tests;
