//! Linux RAM is independent of audio hardware and accelerator drivers.
#[cfg(feature = "cuda")]
mod cuda;
#[cfg(feature = "cuda")]
pub(crate) use cuda::device;

use std::{
    fs, io,
    os::{fd::RawFd, unix::process::CommandExt},
    path::{Component, Path},
    process::Command,
};

fn kib(text: &str, field: &str) -> Option<u64> {
    text.lines()
        .find_map(|line| line.strip_prefix(field))?
        .split_whitespace()
        .next()?
        .parse::<u64>()
        .ok()?
        .checked_mul(1024)
}

// Hashing a cold checkpoint can charge its entire size to the service.
// Only count inactive, clean file cache, excluding mappings conservatively.
fn reclaimable(dir: &Path) -> Option<u64> {
    let stats = fs::read_to_string(dir.join("memory.stat")).ok()?;
    let bytes = |key| {
        stats
            .lines()
            .find_map(|line| line.strip_prefix(key))?
            .parse::<u64>()
            .ok()
    };
    Some(
        bytes("inactive_file ")?
            .saturating_sub(bytes("file_dirty ")?)
            .saturating_sub(bytes("file_writeback ")?)
            .saturating_sub(bytes("file_mapped ")?),
    )
}

// A service or container can be limited either at its own cgroup or at
// any parent. Never follow "../" out of the mounted cgroup namespace.
fn limits(root: &Path, membership: &str, mut bytes: u64, available: bool) -> Option<u64> {
    let group = membership
        .lines()
        .find_map(|line| line.strip_prefix("0::/"))
        .map(Path::new)
        .filter(|p| {
            p.components()
                .all(|part| matches!(part, Component::Normal(_)))
        })
        .unwrap_or(Path::new(""));
    let path = root.join(group);
    for dir in path.ancestors().take_while(|p| p.starts_with(root)) {
        let max = match fs::read_to_string(dir.join("memory.max")) {
            Ok(text) if text.trim() == "max" => continue,
            Ok(text) => text.trim().parse::<u64>().ok()?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        let used = if available {
            let current = fs::read_to_string(dir.join("memory.current"))
                .ok()?
                .trim()
                .parse::<u64>()
                .ok()?;
            current.saturating_sub(reclaimable(dir).unwrap_or_default())
        } else {
            0
        };
        bytes = bytes.min(max.saturating_sub(used));
    }
    Some(bytes)
}

fn measured(field: &str, available: bool) -> Option<u64> {
    let host = kib(&fs::read_to_string("/proc/meminfo").ok()?, field)?;
    let membership = fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
    limits(Path::new("/sys/fs/cgroup"), &membership, host, available)
}

pub fn memory() -> Option<u64> {
    measured("MemTotal:", false)
}

pub(crate) fn available() -> Option<u64> {
    measured("MemAvailable:", true)
}

/// /proc/PID/stat reports the start time in ticks since boot.
pub(crate) fn identify(command: &mut Command, fd: RawFd, offset: i64) {
    let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    // SAFETY: fd belongs to the command. Only async-signal-safe calls run after fork.
    unsafe {
        command.pre_exec(move || {
            let mut now = std::mem::zeroed();
            if ticks <= 0 || libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut now) != 0 {
                return Err(io::Error::last_os_error());
            }
            let stamp = now.tv_sec * ticks + now.tv_nsec * ticks / 1_000_000_000;
            let identity = [libc::getpid() as u64, stamp as u64];
            let len = size_of_val(&identity);
            if libc::pwrite(fd, identity.as_ptr().cast(), len, offset) != len as isize {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// Only anonymous pages are absent from MemAvailable. A new process
/// using the same PID must never receive the old worker's credit.
pub(crate) fn process(fd: RawFd, offset: i64) -> Option<(u32, u64)> {
    let mut id = [0_u64; 2];
    let len = size_of_val(&id);
    // SAFETY: id is writable and the file is open throughout the read.
    if unsafe { libc::pread(fd, id.as_mut_ptr().cast(), len, offset) } != len as isize {
        return None;
    }
    let pid = u32::try_from(id[0]).ok()?;
    let root = format!("/proc/{pid}");
    let status = fs::read_to_string(format!("{root}/status")).ok()?;
    let stat = fs::read_to_string(format!("{root}/stat")).ok()?;
    let start: u64 = stat
        .rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(19)?
        .parse()
        .ok()?;
    if start > id[1] {
        return None;
    }
    Some((pid, kib(&status, "RssAnon:")?))
}

#[test]
fn a_parent_can_have_less_headroom_than_its_child() -> io::Result<()> {
    let root = std::env::temp_dir().join(format!("boubou-limit-{}", std::process::id()));
    fs::create_dir(&root)?;
    let child = root.join("slice/app");
    fs::create_dir_all(&child)?;
    for (dir, max, used) in [
        (&root, "max", "0"),
        (&root.join("slice"), "100", "90"),
        (&child, "80", "20"),
    ] {
        fs::write(dir.join("memory.max"), max)?;
        fs::write(dir.join("memory.current"), used)?;
    }
    let group = "0::/slice/app\n";
    assert_eq!(limits(&root, group, 200, false), Some(80));
    assert_eq!(limits(&root, group, 200, true), Some(10));
    let stats = root.join("slice/memory.stat");
    fs::write(
        &stats,
        "inactive_file 30\nfile_dirty 5\nfile_writeback 2\nfile_mapped 3\n",
    )?;
    assert_eq!(limits(&root, group, 200, true), Some(30));
    assert_eq!(limits(&root, group, 15, true), Some(15));
    fs::write(stats, "inactive_file 100\n")?;
    assert_eq!(limits(&root, group, 200, true), Some(10));
    fs::remove_dir_all(root)
}
