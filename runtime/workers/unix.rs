//! Process groups for isolated inference workers.
use anyhow::{Context, Result, ensure};
#[cfg(target_os = "linux")]
use std::{collections::BTreeMap, path::PathBuf, sync::Mutex};
use std::{
    fs::File,
    io,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::{net::UnixStream, process::CommandExt},
    },
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

/// Only read-only model files reach an isolated reader.
pub(super) const FILES: &str = "BOUBOU_MODEL_FDS";

/// The shell uses 3 for the watcher, 4 for the channel 5 for the charge and 6 for the release.
/// Keep private duplicates above these fixed descriptors.
pub(super) fn inherit(
    command: &mut Command,
    source: RawFd,
    target: Option<RawFd>,
) -> io::Result<RawFd> {
    let fd = unsafe { libc::fcntl(source, libc::F_DUPFD_CLOEXEC, 7) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the command owns this new descriptor. Only async-signal-safe operations
    // run after fork, so unrelated children cannot inherit it.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    unsafe {
        command.pre_exec(move || {
            let fd = owned.as_raw_fd();
            let result = match target {
                Some(to) => libc::dup2(fd, to),
                None => libc::fcntl(fd, libc::F_SETFD, 0),
            };
            if result < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    if target.is_none()
        && let Some((_, Some(list))) = command.get_envs().find(|(k, _)| *k == FILES)
    {
        let mut all = list.to_owned();
        if !all.is_empty() {
            all.push(",");
        }
        all.push(fd.to_string());
        command.env(FILES, all);
    }
    Ok(target.unwrap_or(fd))
}

/// Keep files and sockets that reached the host without close-on-exec, from its
/// launcher or a library, out of the worker. Handles for the worker are private
/// in the host, and the launch script replaces descriptors 0 to 5.
fn withhold_leaks(command: &mut Command) -> io::Result<()> {
    let mut leaks: Vec<RawFd> = Vec::new();
    let dir = if cfg!(target_os = "linux") {
        "/proc/self/fd"
    } else {
        "/dev/fd"
    };
    for entry in std::fs::read_dir(dir)? {
        let name = entry?.file_name();
        let Some(fd) = name.to_str().and_then(|name| name.parse().ok()) else {
            continue;
        };
        // SAFETY: this only reads the flags of a descriptor, open or not.
        if fd > 5 && unsafe { libc::fcntl(fd, libc::F_GETFD) } == 0 {
            leaks.push(fd);
        }
    }
    // SAFETY: fcntl is async-signal-safe and changes only the child's table.
    unsafe {
        command.pre_exec(move || {
            for &fd in &leaks {
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            }
            Ok(())
        });
    }
    Ok(())
}

// Only an own reader observed in a group at launch can earn resident
// credit there when excluding a peer. A PID stays ours until we reap it.
#[cfg(target_os = "linux")]
static LAUNCHED: Mutex<BTreeMap<u32, PathBuf>> = Mutex::new(BTreeMap::new());

#[cfg(target_os = "linux")]
pub(super) fn launched(pid: u32) -> Option<PathBuf> {
    LAUNCHED.lock().ok()?.get(&pid).cloned()
}

pub struct Server {
    stream: UnixStream,
    reservation: File,
    // Host ownership also cleans up when a reader crashes or is killed.
    #[cfg(target_os = "macos")]
    pub(super) scratch: Option<tempfile::TempDir>,
    child: Child,
    // A retired group number can later belong to another process.
    stopped: bool,
}

impl Server {
    pub fn command(executable: impl AsRef<std::ffi::OsStr>) -> Command {
        // The watcher holds the reservation and kills the group on host death,
        // even during loading, blocked inference or a graceful shutdown.
        let mut command = Command::new("/bin/sh");
        command
            .args([
                "-c",
                r#"
exec 3<&0
trap '' TERM
(
    while IFS= read -r line; do :; done
    kill -KILL "$$" "-$$"
) <&3 4<&- >/dev/null 2>&1 &
trap - TERM
exec 3<&- 6<&-
# The host and watcher retain the charge. The reader never needs to write it.
if [ "$2" = "--bb1" ]; then exec 5>&-; fi
exec "$@" </dev/null
"#,
                "boubou-worker",
            ])
            .arg(executable);
        command
    }

    pub(crate) fn native(mut command: Command, reservation: File) -> Result<Self> {
        let (host, child) = UnixStream::pair()?;
        inherit(&mut command, child.as_raw_fd(), Some(4))?;
        host.set_read_timeout(Some(Duration::from_millis(40)))?;
        host.set_write_timeout(Some(Duration::from_millis(40)))?;
        if command.get_envs().any(|(key, _)| key == FILES) {
            withhold_leaks(&mut command)?;
        }
        if let Some(release) = crate::installation::pin() {
            // The watcher retains the release. Never expose the program to a model reader.
            inherit(&mut command, release.as_raw_fd(), Some(6))?;
        }
        #[cfg(target_os = "linux")]
        let before = crate::platform::group(std::process::id());
        let child = command
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("Cannot start the inference worker")?;
        let server = Self {
            stream: host,
            reservation,
            #[cfg(target_os = "macos")]
            scratch: None,
            child,
            stopped: false,
        };
        #[cfg(target_os = "linux")]
        if let Some(group) = before
            && crate::platform::group(server.pid()).as_ref() == Some(&group)
            && let Ok(mut readers) = LAUNCHED.lock()
        {
            readers.insert(server.pid(), group);
        }
        Ok(server)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn pid(&self) -> u32 {
        self.child.id()
    }

    pub(super) fn stream(&self) -> &UnixStream {
        &self.stream
    }

    pub(super) fn reservation(&self) -> &File {
        &self.reservation
    }

    pub(super) fn finished(&self) -> bool {
        self.check().is_err()
    }

    pub(super) fn check(&self) -> Result<()> {
        // Keep the leader waitable until the final group signal. Reaping
        // it in discovery could let a later stop target a recycled PGID.
        loop {
            // SAFETY: waitid fills a zero-initialized child status. WNOHANG
            // leaves si_pid zero when there is no exit to report.
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            let flags = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
            if unsafe { libc::waitid(libc::P_PID, self.child.id(), &mut info, flags) } == 0 {
                if unsafe { info.si_pid() } == 0 {
                    return Ok(());
                }
                anyhow::bail!("The worker stopped (exit status: {}).", unsafe {
                    info.si_status()
                });
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error.into());
            }
        }
    }

    /// Signal the whole group once, including descendants of a dead leader.
    pub(super) fn stop(&mut self) -> Result<()> {
        if !self.stopped {
            #[cfg(target_os = "linux")]
            if let Ok(mut readers) = LAUNCHED.lock() {
                readers.remove(&self.pid());
            }
            let group = self.child.id() as libc::pid_t;
            unsafe { libc::kill(-group, libc::SIGTERM) };
            let deadline = Instant::now() + Duration::from_millis(100);
            // A descendant can still be inside spawn when its leader exits.
            // Give the group a grace period even for an already dead leader.
            loop {
                thread::sleep(Duration::from_millis(10));
                if self.finished() || Instant::now() >= deadline {
                    break;
                }
            }
            // Confinement does not stop a worker from joining another group.
            unsafe {
                libc::kill(-group, libc::SIGKILL);
                libc::kill(group, libc::SIGKILL);
            }
            self.stopped = true;
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while !self.exited() {
            ensure!(
                Instant::now() < deadline,
                "Some worker processes did not exit."
            );
            thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    }

    pub(super) fn exited(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(Some(_))) && group_gone(self.child.id() as libc::pid_t)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if !self.stopped {
            let _ = self.stop();
        }
    }
}
/// Whether no process of this group still runs. Only a clear answer counts: macOS can refuse to
/// signal a group whose last members are about to disappear.
fn group_gone(group: libc::pid_t) -> bool {
    let missing = || {
        let answer = unsafe { libc::kill(-group, 0) };
        answer != 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    };
    #[cfg(target_os = "linux")]
    // The last exited process can be collected before the scan, which then finds none.
    return missing() || only_zombies(group) || missing();
    #[cfg(not(target_os = "linux"))]
    missing()
}

/// In a container, PID 1 may never collect the processes that the runner left behind. They have
/// exited once no thread is left: the main thread can be a zombie while others still run.
#[cfg(target_os = "linux")]
fn only_zombies(group: libc::pid_t) -> bool {
    let Ok(processes) = std::fs::read_dir("/proc") else {
        return false;
    };
    let mut found = false;
    for process in processes.flatten() {
        let Ok(stat) = std::fs::read_to_string(process.path().join("stat")) else {
            continue;
        };
        // The name, in parentheses, can contain spaces and parentheses.
        let Some((_, fields)) = stat.rsplit_once(')') else {
            continue;
        };
        let fields: Vec<_> = fields.split_whitespace().collect();
        if fields.get(2).and_then(|field| field.parse().ok()) != Some(group) {
            continue;
        }
        let threads = fields.get(17).and_then(|field| field.parse::<u32>().ok());
        if !matches!(fields[0], "Z" | "X") || threads.is_none_or(|threads| threads > 1) {
            return false;
        }
        found = true;
    }
    found
}

#[cfg(test)]
mod tests;
