//! Tie a reservation to the process that inherited its lock, directly or via its watcher.
use std::{
    fs::{self, File},
    os::unix::fs::{FileExt, MetadataExt},
    path::PathBuf,
};

#[derive(Clone, Copy)]
pub(crate) struct Process {
    pub pid: u32,
    pub resident: u64,
    start: u64,
    // Device and inode of the record that named this process.
    record: (u64, u64),
}

struct Stat {
    parent: u32,
    group: u32,
    start: u64,
}

fn stat(pid: u32) -> Option<Stat> {
    let text = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The name, in parentheses, can contain spaces and parentheses.
    let mut fields = text.rsplit_once(')')?.1.split_whitespace();
    if matches!(fields.next()?, "Z" | "X") {
        return None;
    }
    Some(Stat {
        parent: fields.next()?.parse().ok()?,
        group: fields.next()?.parse().ok()?,
        start: fields.nth(16)?.parse().ok()?,
    })
}

/// Keep the host RAM and device estimates based on the recorded PID
/// and birth tick. A cgroup credit also needs proof of lock ownership.
pub(crate) fn process(record: &File, offset: u64) -> Option<Process> {
    let mut id = [[0; 8]; 2];
    record.read_exact_at(id.as_flattened_mut(), offset).ok()?;
    let [pid, stamp] = id.map(u64::from_ne_bytes);
    let pid = u32::try_from(pid).ok()?;
    let status = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let reader = stat(pid)?;
    if reader.start > stamp {
        return None;
    }
    let file = record.metadata().ok()?;
    Some(Process {
        pid,
        resident: super::kib(&status, "RssAnon:")?,
        start: reader.start,
        record: (file.dev(), file.ino()),
    })
}

impl Process {
    // A PID from another namespace or a same-tick successor can pass
    // the clock check. Require the host's lock on the same open file.
    fn owns_record(&self, reader: Stat) -> Option<()> {
        let holds = |pid| {
            let file = fs::metadata(format!("/proc/{pid}/fd/5")).ok()?;
            let info = fs::read_to_string(format!("/proc/{pid}/fdinfo/5")).ok()?;
            ((file.dev(), file.ino()) == self.record && lock_owner(&info)? == reader.parent)
                .then_some(())
        };
        if holds(self.pid).is_some() {
            return Some(());
        }
        // A pinned reader closes fd 5. Its watcher keeps the lock but
        // loses its parent when that reader exits.
        let children = format!("/proc/{0}/task/{0}/children", self.pid);
        fs::read_to_string(children)
            .ok()?
            .split_whitespace()
            .find_map(|child| {
                let pid = child.parse().ok()?;
                let watcher = stat(pid)?;
                if watcher.parent != self.pid
                    || watcher.group != self.pid
                    || reader.group != self.pid
                {
                    return None;
                }
                holds(pid)
            })
    }

    pub(crate) fn verified_group(&self) -> Option<PathBuf> {
        for ns in ["cgroup", "pid"] {
            let own = fs::read_link(format!("/proc/self/ns/{ns}")).ok()?;
            if fs::read_link(format!("/proc/{}/ns/{ns}", self.pid)).ok()? != own {
                return None;
            }
        }
        let group = super::group(self.pid)?;
        let reader = stat(self.pid)?;
        if reader.start != self.start {
            return None;
        }
        self.owns_record(reader)?;
        Some(group)
    }
}

/// The host that took an exclusive flock through this open file. The kernel
/// lists no lock for another opener of the same inode, and shows owner 0 when
/// the host is gone or outside this PID namespace.
fn lock_owner(info: &str) -> Option<u32> {
    info.lines().find_map(|line| {
        let fields: Vec<_> = line.strip_prefix("lock:")?.split_whitespace().collect();
        let [_, "FLOCK", "ADVISORY", "WRITE", owner, _, "0", "EOF"] = fields[..] else {
            return None;
        };
        owner.parse().ok().filter(|&pid| pid != 0)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

    fn identified(record: &File, pid: u32, stamp: u64) -> Option<Process> {
        let identity = [u64::from(pid), stamp].map(u64::to_ne_bytes);
        record.write_all_at(identity.as_flattened(), 0).unwrap();
        process(record, 0)
    }

    #[test]
    fn a_recycled_pid_is_another_process() -> io::Result<()> {
        let record = tempfile::tempfile()?;
        assert!(process(&record, 0).is_none());
        let pid = std::process::id();
        let start = stat(pid).unwrap().start;
        // Even an exact birth tick without the inherited lock proves nothing.
        fs2::FileExt::lock_exclusive(&record)?;
        assert!(
            identified(&record, pid, start)
                .unwrap()
                .verified_group()
                .is_none()
        );
        assert!(identified(&record, pid, start - 1).is_none());
        Ok(())
    }

    #[test]
    fn only_an_exclusive_flock_names_its_owner() {
        let info = "pos:\t0\nlock:\t1: FLOCK  ADVISORY  WRITE 1234 08:01:42 0 EOF\n";
        assert_eq!(lock_owner(info), Some(1234));
        for (from, to) in [("FLOCK", "POSIX"), ("WRITE", "READ"), ("1234", "0")] {
            assert_eq!(lock_owner(&info.replace(from, to)), None);
        }
        assert_eq!(lock_owner("pos:\t0\n"), None);
    }
}
