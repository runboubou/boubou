//! One inference process, one private channel. Files are inherited read-only.
use crate::frames::{CANCEL, END, FAILED, IDLE, PROGRESS, header, parse};
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    fs::{File, OpenOptions},
    io::{Read, Seek, Write},
    path::PathBuf,
    process::ExitCode,
    sync::atomic::{AtomicU64, Ordering},
    time::Instant,
};

// Hash exactly the bytes passed to the library. The mapped reader reopens
// the inherited descriptor, so replacing a path cannot swap the weights.
pub fn asset(args: &mut impl Iterator<Item = String>, retain: bool) -> Result<(PathBuf, Vec<u8>)> {
    let fd: u32 = args.next().context("Missing file")?.parse()?;
    let size: u64 = args.next().context("Missing size")?.parse()?;
    let digest = args.next().context("Missing digest")?;
    let path = PathBuf::from(format!("/dev/fd/{fd}"));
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

pub struct Job<'a> {
    channel: &'a File,
    id: u32,
    start: Instant,
    progress: AtomicU64,
}

impl Job<'_> {
    pub fn send(&self, data: &[u8]) -> Result<()> {
        let mut socket = self.channel;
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
        let mut socket = self.channel;
        if checkpoint > 0
            && self.progress.fetch_max(checkpoint, Ordering::Relaxed) < checkpoint
            && socket.write_all(&header(self.id, PROGRESS)).is_err()
        {
            return true;
        }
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
        #[cfg(not(unix))]
        false
    }
}

pub fn serve(
    ready: &[u8],
    limit: usize,
    mut run: impl FnMut(&[u8], &Job<'_>) -> Result<()>,
) -> Result<()> {
    let mut channel = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/fd/4")?;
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
        let job = Job {
            channel: &channel,
            id,
            start: Instant::now(),
            progress: AtomicU64::new(0),
        };
        if let Err(error) = run(&input, &job) {
            channel.write_all(&header(id, FAILED))?;
            return Err(error);
        }
        channel.write_all(&header(id, END))?;
        drop(input);
        channel.write_all(&header(id, IDLE))?;
    }
}

pub fn main(serve: fn() -> Result<()>) -> ExitCode {
    if serve().is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
