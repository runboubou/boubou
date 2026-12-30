//! Linux RAM is independent of audio hardware and accelerator drivers.
#[cfg(feature = "cuda")]
mod cuda;
#[cfg(feature = "cuda")]
pub(crate) use cuda::device;
mod reader;
pub(crate) use reader::{Process, process};

use std::{
    collections::BTreeSet,
    fs, io,
    os::{fd::RawFd, unix::process::CommandExt},
    path::{Component, Path, PathBuf},
    process::Command,
};

const CGROUPS: &str = "/sys/fs/cgroup";

// Mounts unrelated to BouBou can contain non-UTF-8 file names.
fn mounts() -> Option<String> {
    let bytes = fs::read("/proc/self/mountinfo").ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

fn memory_controller(dir: &Path) -> Option<bool> {
    let controllers = fs::read_to_string(dir.join("cgroup.controllers")).ok()?;
    Some(controllers.split_whitespace().any(|c| c == "memory"))
}

/// One finite cgroup v2 memory limit, shared by the group's whole subtree.
pub(crate) struct Limit {
    /// Relative to /sys/fs/cgroup.
    pub group: PathBuf,
    pub total: u64,
    pub available: u64,
}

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

fn mount_point(mount: &str) -> &Path {
    Path::new(mount.split(' ').nth(4).unwrap_or_default())
}

fn mount_root<'a>(mount: &'a str, kind: &str) -> Option<&'a Path> {
    let (left, right) = mount.split_once(" - ")?;
    if right.split(' ').next()? != kind {
        return None;
    }
    left.split(' ').nth(3).map(Path::new)
}

fn mounted(mounts: &str) -> Option<&Path> {
    let mount = mounts
        .lines()
        .rfind(|line| mount_point(line) == Path::new(CGROUPS))?;
    mount_root(mount, "cgroup2")
}

/// Both paths start at this process's cgroup namespace. Never follow "../"
/// out of the mount.
fn relative<'a>(membership: &'a str, mounted: &Path) -> Option<&'a Path> {
    let path = membership
        .lines()
        .find_map(|line| line.strip_prefix("0::"))?;
    let group = Path::new(path).strip_prefix(mounted).ok()?;
    group
        .components()
        .all(|part| matches!(part, Component::Normal(_)))
        .then_some(group)
}

fn membership(process: &str, mounted: &Path) -> Option<PathBuf> {
    let text = fs::read_to_string(format!("/proc/{process}/cgroup")).ok()?;
    Some(relative(&text, mounted)?.to_owned())
}

/// A container may mount only a subtree. Use the same origin as its limits.
pub(crate) fn group(pid: u32) -> Option<PathBuf> {
    let group = membership(&pid.to_string(), mounted(&mounts()?)?)?;
    Path::new(CGROUPS).join(&group).is_dir().then_some(group)
}

// A service or container can be limited either at its own cgroup or at
// any parent. Only the true root and groups without the memory controller
// lack memory.max.
fn measure<'a>(
    root: &Path,
    groups: impl Iterator<Item = &'a Path>,
    headroom: bool,
) -> Option<Vec<Limit>> {
    let groups: BTreeSet<_> = groups.flat_map(Path::ancestors).collect();
    let mut limits = Vec::new();
    for group in groups {
        let dir = root.join(group);
        let total = match fs::read_to_string(dir.join("memory.max")) {
            Ok(text) if text.trim() == "max" => continue,
            Ok(text) => text.trim().parse::<u64>().ok()?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if (dir == root && !dir.join("cgroup.events").try_exists().ok()?)
                    || !memory_controller(&dir)?
                {
                    continue;
                }
                return None;
            }
            Err(_) => return None,
        };
        let used = if headroom {
            let current = fs::read_to_string(dir.join("memory.current"))
                .ok()?
                .trim()
                .parse::<u64>()
                .ok()?;
            current.saturating_sub(reclaimable(&dir).unwrap_or_default())
        } else {
            0
        };
        limits.push(Limit {
            group: group.to_owned(),
            total,
            available: total.saturating_sub(used),
        });
    }
    Some(limits)
}

/// Every visible limit on these readers, or on this process if there are none.
/// Hosts without cgroup v2 have no limits. `None` is a failed measurement.
pub(crate) fn limits(readers: &[u32], headroom: bool) -> Option<Vec<Limit>> {
    let mounts = mounts()?;
    let Some(mounted) = mounted(&mounts) else {
        return Some(Vec::new());
    };
    let root = Path::new(CGROUPS);
    if !memory_controller(root)? {
        return Some(Vec::new());
    }
    if !readers.is_empty() && !local_pids() {
        return None;
    }
    // An unmappable target may have an unseen limit. Never replace it
    // with the root's (usually unlimited) budget.
    let groups = if readers.is_empty() {
        vec![membership("self", mounted)?]
    } else {
        readers
            .iter()
            .map(|pid| membership(&pid.to_string(), mounted))
            .collect::<Option<Vec<_>>>()?
    };
    measure(root, groups.iter().map(PathBuf::as_path), headroom)
}

/// Total and available physical memory, regardless of cgroups.
pub(crate) fn host_memory() -> Option<(u64, u64)> {
    let info = fs::read_to_string("/proc/meminfo").ok()?;
    Some((kib(&info, "MemTotal:")?, kib(&info, "MemAvailable:")?))
}

pub fn memory() -> Option<u64> {
    memory_for(&[])
}

pub(crate) fn memory_for(readers: &[u32]) -> Option<u64> {
    let host = kib(&fs::read_to_string("/proc/meminfo").ok()?, "MemTotal:")?;
    let limits = limits(readers, false)?;
    Some(limits.iter().map(|limit| limit.total).fold(host, u64::min))
}

// Only the true root lacks cgroup.events. Below it, a hidden parent could
// limit two groups that look independent. A mount can also cover a subtree.
fn complete(mounts: &str, root: &Path) -> bool {
    let proc = mounts
        .lines()
        .rfind(|line| mount_point(line) == Path::new("/proc"));
    let covering = mounts
        .lines()
        .filter(|line| mount_point(line).starts_with(CGROUPS));
    proc.is_some_and(|line| {
        mount_root(line, "proc") == Some(Path::new("/")) && !line.contains("hidepid=")
    }) && covering.count() == 1
        && mounted(mounts) == Some(Path::new("/"))
        && root
            .join("cgroup.events")
            .try_exists()
            .is_ok_and(|exists| !exists)
        && memory_controller(root) == Some(true)
}

// Another PID namespace's procfs could point us at unrelated processes.
fn local_pids() -> bool {
    fs::read_link("/proc/self").is_ok_and(|pid| pid == Path::new(&std::process::id().to_string()))
}

pub(crate) fn complete_view() -> bool {
    local_pids() && mounts().is_some_and(|text| complete(&text, Path::new(CGROUPS)))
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

#[cfg(test)]
mod tests {
    use super::*;

    const HOST: &str = "\
22 28 0:21 / /proc rw,nosuid shared:12 - proc proc rw
30 23 0:26 / /sys/fs/cgroup rw,nosuid shared:9 - cgroup2 cgroup2 rw,nsdelegate
";

    #[test]
    fn a_parent_can_have_less_headroom_than_its_child() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let root = root.path();
        let slice = root.join("slice");
        // The peer has no memory controller. Only its parent limits it.
        fs::create_dir_all(slice.join("peer"))?;
        fs::write(slice.join("peer/cgroup.controllers"), "cpu io")?;
        fs::create_dir(slice.join("app"))?;
        for (dir, max, used) in [
            ("", "max", "0"),
            ("slice", "100", "90"),
            ("slice/app", "80", "20"),
        ] {
            let dir = root.join(dir);
            fs::write(dir.join("memory.max"), max)?;
            fs::write(dir.join("memory.current"), used)?;
        }
        let measured = |groups: &[&str]| {
            let limits = measure(root, groups.iter().map(Path::new), true)?;
            let values = limits.into_iter().map(|l| (l.group, l.total, l.available));
            Some(values.collect::<Vec<_>>())
        };
        let parent = |available| (PathBuf::from("slice"), 100, available);
        let app = (PathBuf::from("slice/app"), 80, 60);
        // A shared parent counts once.
        let both = ["slice/app", "slice/peer"];
        assert_eq!(measured(&both), Some(vec![parent(10), app]));
        assert_eq!(measured(&["slice/peer"]), Some(vec![parent(10)]));
        assert_eq!(measured(&[""]), Some(vec![]));

        let stats = slice.join("memory.stat");
        fs::write(
            &stats,
            "inactive_file 30\nfile_dirty 5\nfile_writeback 2\nfile_mapped 3\n",
        )?;
        assert_eq!(measured(&["slice/peer"]), Some(vec![parent(30)]));
        fs::write(stats, "inactive_file 100\n")?;
        assert_eq!(measured(&["slice/peer"]), Some(vec![parent(10)]));

        // A missing group or reading is a failure, not an absent limit.
        assert_eq!(measured(&["slice/gone"]), None);
        fs::write(slice.join("peer/cgroup.controllers"), "cpu memory")?;
        assert_eq!(measured(&["slice/peer"]), None);
        fs::remove_file(slice.join("memory.current"))?;
        assert_eq!(measured(&["slice/app"]), None);
        assert_eq!(
            measure(root, [Path::new("slice")].into_iter(), false).unwrap()[0].total,
            100
        );
        Ok(())
    }

    #[test]
    fn a_membership_never_leaves_the_mount() {
        for (membership, mounted, group) in [
            ("0::/\n", "/", Some("")),
            ("1:cpu:/x\n0::/slice/app\n", "/", Some("slice/app")),
            ("0::/docker/a/worker\n", "/docker/a", Some("worker")),
            ("0::/docker/ab\n", "/docker/a", None),
            // The mount can start above the cgroup namespace.
            ("0::/../peer\n", "/..", Some("peer")),
            ("0::/\n", "/..", None),
            ("0::/../peer\n", "/", None),
            ("4:memory:/slice\n", "/", None),
        ] {
            let relative = relative(membership, Path::new(mounted));
            assert_eq!(relative, group.map(Path::new), "{membership} {mounted}");
        }
    }

    #[test]
    fn only_the_whole_hierarchy_is_a_complete_view() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let root = root.path();
        fs::write(root.join("cgroup.controllers"), "cpu io memory pids\n")?;
        assert!(complete(HOST, root));
        for mounts in [
            HOST.replace("proc rw\n", "proc rw,hidepid=invisible\n"),
            HOST.replace(" - proc proc", " - tmpfs tmpfs"),
            HOST.replace("0:26 / ", "0:26 /docker/a "),
            HOST.replace("cgroup2 cgroup2", "tmpfs tmpfs"),
            format!("{HOST}31 30 0:27 / /sys/fs/cgroup/slice rw - tmpfs tmpfs rw\n"),
        ] {
            assert!(!complete(&mounts, root), "{mounts}");
        }
        fs::write(root.join("cgroup.events"), "populated 1\n")?;
        assert!(!complete(HOST, root));
        fs::remove_file(root.join("cgroup.events"))?;
        fs::write(root.join("cgroup.controllers"), "cpu pids\n")?;
        assert!(!complete(HOST, root));
        Ok(())
    }

    #[test]
    fn only_cgroup_v2_can_be_the_mounted_hierarchy() {
        assert_eq!(mounted(HOST), Some(Path::new("/")));
        // Hybrid hosts keep memory in v1 and mount v2 below a tmpfs.
        let hybrid = "\
30 23 0:26 / /sys/fs/cgroup ro shared:9 - tmpfs tmpfs ro
31 30 0:27 / /sys/fs/cgroup/unified rw shared:10 - cgroup2 cgroup2 rw
";
        assert_eq!(mounted(hybrid), None);
        assert_eq!(mounted(&format!("{HOST}{hybrid}")), None);
    }
}
