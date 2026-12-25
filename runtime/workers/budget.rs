//! The memory that this user's workers hold, whichever BouBou process started them.
use super::{pool::Unavailable, unix::inherit};
use anyhow::{Context, Result, bail};
use fs2::FileExt;
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
    path::Path,
    process::Command,
};

/// Holds `bytes` for the worker that `command` starts. The worker inherits the lock on its
/// record. The OS frees it once the command is dropped and the worker's processes have exited,
/// also when BouBou itself was killed.
pub(crate) fn reserve(command: &mut Command, bytes: u64) -> Result<()> {
    let folder = dirs::data_local_dir()
        .context("Cannot find a folder for BouBou's data")?
        .join("boubou/workers");
    let capacity = crate::profiles::memory().unwrap_or(u64::MAX);
    let record = claim(&folder, capacity, bytes)?;
    let fd = inherit(command, record.as_raw_fd(), None)?;
    command.env("BOUBOU_MEMORY_FD", fd.to_string());
    Ok(())
}

/// Locks a numbered record of `bytes`. A record that nobody locks is free, whatever it says.
/// Inspect all existing records, even when a previously free record has been removed.
fn claim(folder: &Path, capacity: u64, bytes: u64) -> Result<File> {
    fs::create_dir_all(folder).with_context(|| format!("Cannot create {}", folder.display()))?;
    let open = |name: &str| {
        OpenOptions::new()
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(folder.join(name))
            .context("Cannot open the worker memory records")
    };
    // One process at a time counts and claims.
    let admission = open("lock")?;
    admission
        .lock_exclusive()
        .context("Cannot lock the worker memory records")?;
    let mut used = 0_u64;
    let mut free = None;
    let mut next = 0_u64;
    for entry in fs::read_dir(folder)? {
        let name = entry?.file_name();
        let Some(number) = name.to_str().and_then(|s| s.parse::<u64>().ok()) else {
            continue;
        };
        if name != number.to_string().as_str() {
            continue;
        }
        next = next.max(number.checked_add(1).context("Invalid worker number")?);
        let record = open(&number.to_string())?;
        match record.try_lock_exclusive() {
            Ok(()) => free = free.or(Some(record)),
            Err(error) if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() => {
                let mut text = String::new();
                record.take(21).read_to_string(&mut text)?;
                let held: u64 = text.parse().context("Invalid worker memory record")?;
                used = used.saturating_add(held);
            }
            Err(error) => return Err(error).context("Cannot lock a worker memory record"),
        }
    }
    // The caller decides whether a model fits this computer. This only keeps workers from
    // exceeding it together.
    if used > 0 && used.saturating_add(bytes) > capacity {
        bail!(Unavailable::Capacity)
    }
    let mut record = match free {
        Some(record) => record,
        None => {
            let record = open(&next.to_string())?;
            record.try_lock_exclusive()?;
            record
        }
    };
    record.set_len(0)?;
    record.write_all(bytes.to_string().as_bytes())?;
    Ok(record)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{test_support::passed_alone, workers::unix::Server};
    use std::{
        io::{BufRead, BufReader},
        path::PathBuf,
        process::Stdio,
        sync::atomic::AtomicBool,
        thread,
        time::{Duration, Instant},
    };

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let name = format!("boubou-budget-{name}-{}", std::process::id());
            let path = std::env::temp_dir().join(name);
            let _ = fs::remove_dir_all(&path);
            Self(path)
        }

        fn claim(&self, bytes: u64) -> Result<File> {
            claim(&self.0, 10, bytes)
        }

        fn assert_refused(&self, bytes: u64) {
            let error = self.claim(bytes).expect_err("over capacity");
            assert!(
                matches!(error.downcast_ref(), Some(Unavailable::Capacity)),
                "{error:#}"
            );
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn removing_an_unused_record_does_not_hide_a_live_worker() {
        if passed_alone() {
            return;
        }
        let budget = Scratch::new("hole");
        let first = budget.claim(1).unwrap();
        let second = budget.claim(1).unwrap();
        let _live = budget.claim(8).unwrap();
        drop((first, second));
        fs::remove_file(budget.0.join("1")).unwrap();
        budget.assert_refused(3);
    }

    #[test]
    fn memory_stays_held_until_the_last_process_of_a_worker_exits() {
        if passed_alone() {
            return;
        }
        let budget = Scratch::new("last");
        // Alone, a worker may need more than the estimate allows.
        let alone = budget.claim(12).unwrap();
        budget.assert_refused(1);
        drop(alone);

        // The first process exits at once and leaves another one running.
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "sleep 60 & echo $!"])
            .stdout(Stdio::piped());
        let record = budget.claim(6).unwrap();
        inherit(&mut command, record.as_raw_fd(), None).unwrap();
        drop(record);
        budget.assert_refused(5);
        let mut child = command.spawn().unwrap();
        drop(command);
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        child.wait().unwrap();
        budget.assert_refused(5);
        let beside = budget.claim(4).unwrap();
        budget.assert_refused(1);
        drop(beside);

        unsafe { libc::kill(line.trim().parse().unwrap(), libc::SIGKILL) };
        let deadline = Instant::now() + Duration::from_secs(5);
        while budget.claim(5).is_err() {
            assert!(Instant::now() < deadline, "still held");
            thread::sleep(Duration::from_millis(10));
        }
        // Two records and the admission lock. A refused claim creates no record.
        assert_eq!(fs::read_dir(&budget.0).unwrap().count(), 3);
    }

    #[test]
    fn a_stopped_worker_frees_its_memory() {
        if passed_alone() {
            return;
        }
        let budget = Scratch::new("stopped");
        let mut command = Server::command("python3");
        command.args([
            "-I",
            "-B",
            "-c",
            r#"
import os, socket
os.close(int(os.environ.pop("BOUBOU_RUNNER_FD")))
listener = socket.socket(fileno=int(os.environ.pop("BOUBOU_RUNNER_SOCKET")))
listener.listen()
while True:
    with listener.accept()[0] as peer:
        peer.recv(1024)
        peer.sendall(b"HTTP/1.1 415 Unsupported Media Type\r\n\r\n")
"#,
        ]);
        let record = budget.claim(6).unwrap();
        inherit(&mut command, record.as_raw_fd(), None).unwrap();
        drop(record);
        let mut server =
            Server::start_speech(command, Duration::from_secs(5), &AtomicBool::new(false)).unwrap();
        budget.assert_refused(5);
        server.stop().unwrap();
        budget.claim(5).unwrap();
    }
}
