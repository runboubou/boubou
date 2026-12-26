//! The memory that this user's workers hold, whichever BouBou process started them.
use super::{pool::Unavailable, unix::inherit};
use anyhow::{Context, Result, bail};
use fs2::FileExt;
use std::{
    fs::{self, File, OpenOptions},
    os::{
        fd::AsRawFd,
        unix::fs::{FileExt as _, OpenOptionsExt},
    },
    path::Path,
    process::Command,
    time::{Duration, Instant},
};

/// Holds `peak` for the worker that `command` starts. The worker inherits the lock on its
/// record. The OS frees it once the command is dropped and the worker's processes have exited,
/// also when BouBou itself was killed.
pub(crate) fn reserve(command: &mut Command, peak: u64, alone: u64) -> Result<()> {
    admit(&mut [(command, peak)], peak, alone, 0, None).map(drop)
}

/// Check a proposed peak before preparation, or zero to recheck existing reservations.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub(crate) fn check(bytes: u64, active: &dyn Fn() -> Result<()>) -> Result<()> {
    admit(&mut [], bytes, bytes, 0, Some(active)).map(drop)
}

/// Reserve every process of a conversation under the same file lock. No
/// process starts until every descriptor has been attached successfully.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub(crate) fn reserve_all(
    commands: &mut [(&mut Command, u64)],
    active: &dyn Fn() -> Result<()>,
) -> Result<Vec<File>> {
    let peak = commands.iter().map(|(_, bytes)| *bytes).sum();
    Ok(admit(commands, peak, peak, 0, Some(active))?.1)
}

/// A leased worker is the only writer of its reservation. Check and
/// publish growth under the same lock as a competing cold launch.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub(super) fn grow(record: &File, peak: u64, active: &dyn Fn() -> Result<()>) -> Result<u64> {
    let previous = read_peak(record)?;
    // Check the proposed smaller cache under pressure too. Only this
    // worker can use the credit until it acknowledges the resize.
    let extra = peak.saturating_sub(previous);
    let reclaim = previous.saturating_sub(peak);
    let _guard = admit(&mut [], extra, extra, reclaim, Some(active))?;
    if extra != 0 {
        write_peak(record, peak)?;
    }
    Ok(previous)
}

fn read_peak(record: &File) -> Result<u64> {
    let mut text = [0; PEAK_WIDTH];
    record.read_exact_at(&mut text, 0)?;
    std::str::from_utf8(&text)?
        .parse()
        .context("Invalid worker memory record")
}

pub(super) fn write_peak(record: &File, peak: u64) -> Result<()> {
    record.write_all_at(format!("{peak:0PEAK_WIDTH$}").as_bytes(), 0)?;
    Ok(())
}

fn admit(
    commands: &mut [(&mut Command, u64)],
    peak: u64,
    alone: u64,
    reclaim: u64,
    active: Option<&dyn Fn() -> Result<()>>,
) -> Result<(File, Vec<File>)> {
    let folder = dirs::data_local_dir()
        .context("Cannot find a folder for BouBou's data")?
        .join("boubou/workers");
    claim(&folder, commands, peak, alone, active, || {
        #[cfg(target_os = "macos")]
        let memory = (crate::platform::memory()?, crate::platform::available()?);
        #[cfg(not(target_os = "macos"))]
        let memory = (crate::profiles::memory().unwrap_or(u64::MAX), u64::MAX);
        Some((memory.0, memory.1.saturating_add(reclaim)))
    })
}

// Leave the decimal peak readable while the child appends its identity.
const PEAK_WIDTH: usize = 21;

/// Locks a numbered record of `peak`. A record that nobody locks is free, whatever it says.
/// Inspect all existing records, even when a previously free record has been removed.
fn claim(
    folder: &Path,
    commands: &mut [(&mut Command, u64)],
    peak: u64,
    alone: u64,
    active: Option<&dyn Fn() -> Result<()>>,
    memory: impl FnOnce() -> Option<(u64, u64)>,
) -> Result<(File, Vec<File>)> {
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
    if let Some(check) = active {
        // A suspended peer must not hold a caller past cancellation or shutdown.
        let until = Instant::now() + Duration::from_secs(1);
        while let Err(error) = admission.try_lock_exclusive() {
            if error.kind() != std::io::ErrorKind::WouldBlock {
                return Err(error).context("Cannot lock the worker memory records");
            }
            check()?;
            if Instant::now() >= until {
                bail!(Unavailable::Busy);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    } else {
        admission
            .lock_exclusive()
            .context("Cannot lock the worker memory records")?;
    }
    let mut used = 0_u64;
    let mut growth = 0_u64;
    let mut free = Vec::new();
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
            Ok(()) => {
                if free.len() < commands.len() {
                    free.push(record);
                }
            }
            Err(error) if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() => {
                let held = read_peak(&record)?;
                used = used.saturating_add(held);
                #[cfg(target_os = "macos")]
                let resident = crate::platform::resident(record.as_raw_fd(), PEAK_WIDTH as i64);
                #[cfg(not(target_os = "macos"))]
                let resident = 0;
                growth = growth.saturating_add(held.saturating_sub(resident));
            }
            Err(error) => return Err(error).context("Cannot lock a worker memory record"),
        }
    }
    // Check current headroom even on retry after evicting the last idle worker.
    if cfg!(target_os = "macos") || used > 0 || commands.is_empty() {
        let (total, available) = memory().ok_or(Unavailable::Capacity)?;
        let required = if used == 0 { alone } else { peak };
        if used.saturating_add(required) > total || growth.saturating_add(required) > available {
            bail!(Unavailable::Capacity)
        }
    }
    let mut records = Vec::with_capacity(commands.len());
    for (command, peak) in commands {
        let record = match free.pop() {
            Some(record) => record,
            None => {
                let record = open(&next.to_string())?;
                next += 1;
                record.try_lock_exclusive()?;
                record
            }
        };
        record.set_len(0)?;
        write_peak(&record, *peak)?;
        let fd = inherit(command, record.as_raw_fd(), None)?;
        #[cfg(target_os = "macos")]
        crate::platform::identify(command, fd, PEAK_WIDTH as i64);
        command.env("BOUBOU_MEMORY_FD", fd.to_string());
        records.push(record);
    }
    Ok((admission, records))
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
    };

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let name = format!("boubou-budget-{name}-{}", std::process::id());
            let path = std::env::temp_dir().join(name);
            let _ = fs::remove_dir_all(&path);
            Self(path)
        }

        fn claim(&self, bytes: u64) -> Result<Command> {
            let mut command = Command::new("/bin/sh");
            claim(
                &self.0,
                &mut [(&mut command, bytes)],
                bytes,
                bytes,
                None,
                || Some((10, 10)),
            )?;
            Ok(command)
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
    fn a_suspended_peer_cannot_hold_admission_after_cancellation_or_timeout() -> Result<()> {
        if passed_alone() {
            return Ok(());
        }
        let budget = Scratch::new("blocked");
        fs::create_dir(&budget.0)?;
        let lock = fs::File::create(budget.0.join("lock"))?;
        lock.lock_exclusive()?;
        let wait = |active: &dyn Fn() -> Result<()>| {
            claim(&budget.0, &mut [], 0, 0, Some(active), || {
                unreachable!("still locked")
            })
            .unwrap_err()
        };
        assert!(wait(&|| Err(crate::Cancelled.into())).is::<crate::Cancelled>());
        assert!(matches!(
            wait(&|| Ok(())).downcast_ref(),
            Some(Unavailable::Busy)
        ));
        drop(lock);
        drop(budget.claim(10)?);
        Ok(())
    }

    #[test]
    fn a_failed_group_admission_keeps_existing_work_and_no_partial_claim() -> Result<()> {
        if passed_alone() {
            return Ok(());
        }
        let budget = Scratch::new("group");
        let live = budget.claim(3)?;
        for peak in [2, 4, 2] {
            drop(budget.claim(peak)?);
        }
        let [mut stt, mut llm, mut tts] = std::array::from_fn(|_| Command::new("/bin/sh"));
        let group = &mut [(&mut stt, 2), (&mut llm, 4), (&mut tts, 2)];
        let error = claim(&budget.0, group, 8, 8, None, || Some((10, 10))).unwrap_err();
        assert!(matches!(error.downcast_ref(), Some(Unavailable::Capacity)));
        drop(budget.claim(7)?);
        budget.assert_refused(8);
        drop(live);
        claim(&budget.0, group, 8, 8, None, || Some((10, 10)))?;
        budget.assert_refused(3);
        drop(llm);
        drop(budget.claim(6)?);
        Ok(())
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn an_expansion_is_charged_before_use_and_shrink_waits_for_idle() -> Result<()> {
        if passed_alone() {
            return Ok(());
        }
        let mut worker = Command::new("/bin/sh");
        let record = reserve_all(&mut [(&mut worker, 40)], &|| Ok(()))?
            .pop()
            .unwrap();
        assert_eq!(grow(&record, 80, &|| Ok(()))?, 40);
        assert_eq!(read_peak(&record)?, 80);
        assert!(matches!(
            grow(&record, u64::MAX, &|| Ok(()))
                .unwrap_err()
                .downcast_ref(),
            Some(Unavailable::Capacity)
        ));
        assert_eq!(grow(&record, 40, &|| Ok(()))?, 80);
        assert_eq!(read_peak(&record)?, 80);
        write_peak(&record, 40)?;
        assert_eq!(read_peak(&record)?, 40);
        Ok(())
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

    #[cfg(target_os = "macos")]
    #[test]
    fn a_solo_profile_charges_its_full_peak_to_competing_workers() {
        if passed_alone() {
            return;
        }
        let budget = Scratch::new("profile");
        let mut game = Command::new("/bin/sh");
        let start = |game: &mut Command, free| {
            claim(&budget.0, &mut [(game, 10)], 10, 4, None, || {
                Some((10, free))
            })
        };
        assert!(start(&mut game, 3).is_err());
        let file = budget.claim(1).unwrap();
        assert!(start(&mut game, 10).is_err());
        drop(file);
        start(&mut game, 4).unwrap();
        budget.assert_refused(1);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_warm_recheck_charges_growth_but_not_resident_weights_twice() {
        if passed_alone() {
            return;
        }
        let budget = Scratch::new("warm");
        let check =
            |bytes, free| claim(&budget.0, &mut [], bytes, bytes, None, || Some((10, free)));
        let mut command = budget.claim(8).unwrap();
        // Most of the machine is claimed but no memory is resident yet.
        assert!(check(0, 7).is_err());
        check(2, 10).unwrap();
        let mut child = command
            .args(["-c", "echo ready; read line"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        drop(command);
        let line = BufReader::new(child.stdout.take().unwrap())
            .lines()
            .next()
            .unwrap()
            .unwrap();
        assert_eq!(line, "ready");
        // The shell's footprint covers this tiny claim. Only the incoming job needs RAM.
        check(0, 0).unwrap();
        check(2, 2).unwrap();
        assert!(check(2, 1).is_err());
        assert!(check(3, 10).is_err());
        child.wait().unwrap();
        check(10, 10).unwrap();
    }

    #[test]
    fn memory_stays_held_until_the_last_process_of_a_worker_exits() {
        if passed_alone() {
            return;
        }
        let budget = Scratch::new("last");
        if cfg!(target_os = "macos") {
            budget.assert_refused(12);
            let mut game = Command::new("/bin/sh");
            assert!(
                claim(&budget.0, &mut [(&mut game, 8)], 8, 8, None, || Some((
                    10, 7
                )))
                .is_err()
            );
        } else {
            let alone = budget.claim(12).unwrap();
            budget.assert_refused(1);
            drop(alone);
        }

        // File before game and game before file. The first leader leaves a child behind.
        for (first, second) in [(3, 8), (8, 3)] {
            let mut command = budget.claim(first).unwrap();
            command
                .args(["-c", "sleep 60 & echo $!"])
                .stdout(Stdio::piped());
            budget.assert_refused(second);
            let mut child = command.spawn().unwrap();
            drop(command);
            let mut line = String::new();
            BufReader::new(child.stdout.take().unwrap())
                .read_line(&mut line)
                .unwrap();
            child.wait().unwrap();
            budget.assert_refused(second);
            assert!(claim(&budget.0, &mut [], 0, 0, None, || Some((10, first - 1))).is_err());
            let beside = budget.claim(10 - first).unwrap();
            budget.assert_refused(1);
            drop(beside);

            unsafe { libc::kill(line.trim().parse().unwrap(), libc::SIGKILL) };
            let deadline = Instant::now() + Duration::from_secs(5);
            while budget.claim(second).is_err() {
                assert!(Instant::now() < deadline, "still held");
                thread::sleep(Duration::from_millis(10));
            }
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
        claim(&budget.0, &mut [(&mut command, 6)], 6, 6, None, || {
            Some((10, 10))
        })
        .unwrap();
        let mut server =
            Server::start_speech(command, Duration::from_secs(5), &AtomicBool::new(false)).unwrap();
        budget.assert_refused(5);
        server.stop().unwrap();
        budget.claim(5).unwrap();
    }
}
