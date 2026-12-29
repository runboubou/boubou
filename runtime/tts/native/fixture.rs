//! Run this test executable as the peer on a real private worker channel.
use super::*;
use crate::workers::native::frames::{CANCEL, INVALID_INPUT};
#[cfg(unix)]
use std::os::{fd::FromRawFd, unix::net::UnixStream};
use std::{env, thread};

const CHILD: &str = "BOUBOU_TEST_READER";

pub(super) fn start() -> Result<Server> {
    let mut command = Server::command(env::current_exe()?);
    command
        .args(["--exact", thread::current().name().unwrap()])
        .env(CHILD, "1");
    crate::workers::native::test_worker(command)
}

pub fn loaded() -> Result<Server> {
    let server = start()?;
    ready(&server, &|| Ok(()))?;
    Ok(server)
}

pub fn responding() -> Result<bool> {
    if env::var_os(CHILD).is_none() {
        return Ok(false);
    }
    #[cfg(unix)]
    // SAFETY: the parent passes one connected socket on descriptor four.
    let mut pipe = unsafe { UnixStream::from_raw_fd(4) };
    #[cfg(windows)]
    let mut pipe = {
        use std::os::windows::io::AsHandle;
        std::fs::File::from(std::io::stdin().as_handle().try_clone_to_owned()?)
    };
    pipe.write_all(READY)?;
    loop {
        let mut request = [0; 8];
        pipe.read_exact(&mut request)?;
        let (job, size) = parse(request);
        if size == CANCEL {
            continue;
        }
        let mut input = vec![0; size as usize];
        pipe.read_exact(&mut input)?;
        if input.starts_with(b"[") {
            let (head, wav) = input.split_at(input.iter().position(|&b| b == 0).unwrap());
            let (text, language, words): (String, String, String) = serde_json::from_slice(head)?;
            ensure!(language == "en" && words == "Hello." && wav.starts_with(b"\0RIFF"));
            input = text.into_bytes();
        }
        if input == b"no audio" {
            pipe.write_all(&header(job, END))?;
            pipe.write_all(&header(job, IDLE))?;
            continue;
        }
        if input == b"split" {
            // 1,921 samples. Literal sizes catch an accidental limit change.
            let bytes: Vec<_> = (0..1921i16).flat_map(i16::to_le_bytes).collect();
            for frame in bytes.chunks(3840) {
                pipe.write_all(&header(job, frame.len() as u32))?;
                pipe.write_all(frame)?;
            }
            pipe.write_all(&header(job, END))?;
            pipe.write_all(&header(job, IDLE))?;
            continue;
        }
        if input == b"failed cancelled" || input == b"exit cancelled" {
            pipe.read_exact(&mut request)?;
            ensure!(parse(request) == (job, CANCEL), "Missing cancellation");
            if input == b"exit cancelled" {
                return Ok(true);
            }
            pipe.write_all(&header(job, FAILED))?;
            continue;
        }
        if input.starts_with(b"reject") {
            pipe.write_all(&header(job, INVALID_INPUT))?;
            if input == b"reject cancelled" {
                pipe.read_exact(&mut request)?;
                ensure!(parse(request) == (job, CANCEL), "Missing cancellation");
            }
            let reset = if input == b"reject dirty" { END } else { IDLE };
            pipe.write_all(&header(job, reset))?;
            continue;
        }
        pipe.write_all(&header(job, 2))?;
        pipe.write_all(&[1, 2])?;
        match input.as_slice() {
            b"exit" => return Ok(true),
            b"cooperate" | b"cooperate full" => {
                pipe.read_exact(&mut request)?;
                ensure!(parse(request) == (job, CANCEL), "Missing cancellation");
                let size = if input == b"cooperate" { 2 } else { 3840 };
                pipe.write_all(&header(job, size))?;
                pipe.write_all(&vec![3; size as usize])?;
                pipe.write_all(&header(job, END))?;
                pipe.write_all(&header(job, IDLE))?;
            }
            b"blocked" => thread::park(),
            b"wrong job" => pipe.write_all(&header(job + 1, END))?,
            b"failed" => pipe.write_all(&header(job, FAILED))?,
            b"late rejection" => {
                pipe.write_all(&header(job, INVALID_INPUT))?;
                pipe.write_all(&header(job, IDLE))?;
            }
            b"oversize" => {
                pipe.write_all(&header(job, 3842))?;
                pipe.write_all(&[3; 3842])?;
            }
            b"odd" => {
                pipe.write_all(&header(job, 1))?;
                pipe.write_all(&[3])?;
                pipe.write_all(&header(job, END))?;
                pipe.write_all(&header(job, IDLE))?;
            }
            _ => {
                pipe.write_all(&header(job, END))?;
                let reset = if input == b"clean" { IDLE } else { END };
                pipe.write_all(&header(job, reset))?;
            }
        }
    }
}
