//! Confine an x86-64 Linux CPU worker. Every other target must refuse the job.
use anyhow::Result;
use std::{
    ffi::c_long,
    fs::{self, File},
    io,
    mem::offset_of,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    path::PathBuf,
};

/// The worker keeps its open descriptors, can reopen the files it holds for
/// reading and can read CPU details. It loses all other file contents, new
/// programs, sockets, device control, signals and changes to file metadata.
/// It can still read file metadata (`stat`).
/// Call this once, before any thread starts: other threads stay unconfined.
pub fn restrict() -> Result<()> {
    // From linux/landlock.h, which libc does not bind.
    #[repr(C, packed)]
    struct PathBeneath {
        allowed_access: u64,
        parent_fd: i32,
    }
    const RULE_PATH_BENEATH: u32 = 1;
    const READ_FILE: u64 = 1 << 2;
    // Deny every right through TRUNCATE. Kernels before 6.2 reject this mask.
    let denied: u64 = (1 << 15) - 1;

    // SAFETY: the ruleset is one u64 here, and success returns a new descriptor.
    let ruleset = unsafe {
        OwnedFd::from_raw_fd(check(libc::syscall(
            libc::SYS_landlock_create_ruleset,
            &raw const denied,
            size_of_val(&denied),
            0u32,
        ))? as i32)
    };
    let mut readable: Vec<PathBuf> = vec!["/proc/cpuinfo".into(), "/sys/devices/system/cpu".into()];
    for entry in fs::read_dir("/proc/self/fd")? {
        let path = entry?.path();
        if path.metadata()?.is_file() {
            readable.push(path);
        }
    }
    for path in readable {
        let file = File::open(path)?;
        let rule = PathBeneath {
            allowed_access: READ_FILE,
            parent_fd: file.as_raw_fd(),
        };
        // SAFETY: both descriptors and the rule outlive the call.
        check(unsafe {
            libc::syscall(
                libc::SYS_landlock_add_rule,
                ruleset.as_raw_fd(),
                RULE_PATH_BENEATH,
                &raw const rule,
                0u32,
            )
        })?;
    }

    let mut filter = filter();
    let program = libc::sock_fprog {
        len: filter.len() as u16,
        filter: filter.as_mut_ptr(),
    };
    // SAFETY: the ruleset, program and filter outlive these calls.
    unsafe {
        check(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1u64, 0u64, 0u64, 0u64).into())?;
        check(libc::syscall(
            libc::SYS_landlock_restrict_self,
            ruleset.as_raw_fd(),
            0u32,
        ))?;
        check(libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_SET_MODE_FILTER,
            0u32,
            &raw const program,
        ))?;
    }
    Ok(())
}

fn check(status: c_long) -> io::Result<c_long> {
    if status < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(status)
}

fn filter() -> Vec<libc::sock_filter> {
    use libc::{
        BPF_ABS, BPF_JEQ, BPF_JGE, BPF_JMP, BPF_JSET, BPF_JUMP, BPF_K, BPF_LD, BPF_RET, BPF_STMT,
        BPF_W,
    };
    // From linux/audit.h: 32-bit calls use other numbers.
    const AUDIT_ARCH_X86_64: u32 = 0xc000_003e;
    const LOAD: u16 = (BPF_LD | BPF_W | BPF_ABS) as u16;
    const EQUAL: u16 = (BPF_JMP | BPF_JEQ | BPF_K) as u16;
    const AT_LEAST: u16 = (BPF_JMP | BPF_JGE | BPF_K) as u16;
    const HAS: u16 = (BPF_JMP | BPF_JSET | BPF_K) as u16;
    const RETURN: u16 = (BPF_RET | BPF_K) as u16;
    // SAFETY: these only build instructions. The kernel validates the program.
    unsafe {
        let refuse = BPF_STMT(RETURN, libc::SECCOMP_RET_ERRNO | libc::EPERM as u32);
        let mut filter = vec![
            BPF_STMT(LOAD, offset_of!(libc::seccomp_data, arch) as u32),
            BPF_JUMP(EQUAL, AUDIT_ARCH_X86_64, 1, 0),
            refuse,
            BPF_STMT(LOAD, offset_of!(libc::seccomp_data, nr) as u32),
            // libc can use clone for threads. clone3 stores flags behind a pointer.
            BPF_JUMP(EQUAL, libc::SYS_clone3 as u32, 1, 0),
            // Newer calls, unknown to this list, and x32 calls look unimplemented.
            BPF_JUMP(AT_LEAST, libc::SYS_fchmodat2 as u32, 0, 1),
            BPF_STMT(RETURN, libc::SECCOMP_RET_ERRNO | libc::ENOSYS as u32),
        ];
        for call in [
            libc::SYS_fork,
            libc::SYS_vfork,
            libc::SYS_setpgid,
            libc::SYS_setsid,
            libc::SYS_socket,
            // An unnamed datagram socket can still send to a named one.
            libc::SYS_socketpair,
            // The ring can create sockets without a filtered call.
            libc::SYS_io_uring_setup,
            // Landlock lets a device open for control without read or write access.
            libc::SYS_ioctl,
            // Landlock does not cover the metadata of the user's files.
            libc::SYS_chmod,
            libc::SYS_fchmod,
            libc::SYS_fchmodat,
            libc::SYS_chown,
            libc::SYS_fchown,
            libc::SYS_lchown,
            libc::SYS_fchownat,
            libc::SYS_utime,
            libc::SYS_utimes,
            libc::SYS_futimesat,
            libc::SYS_utimensat,
            libc::SYS_setxattr,
            libc::SYS_lsetxattr,
            libc::SYS_fsetxattr,
            libc::SYS_removexattr,
            libc::SYS_lremovexattr,
            libc::SYS_fremovexattr,
            // Nor signals before ABI 6. An abort still ends the worker.
            libc::SYS_kill,
            libc::SYS_tkill,
            libc::SYS_tgkill,
            libc::SYS_rt_sigqueueinfo,
            libc::SYS_rt_tgsigqueueinfo,
            libc::SYS_pidfd_send_signal,
        ] {
            filter.extend([BPF_JUMP(EQUAL, call as u32, 0, 1), refuse]);
        }
        // Only threads of this process may share its memory allowance.
        filter.extend([
            BPF_JUMP(EQUAL, libc::SYS_clone as u32, 0, 3),
            BPF_STMT(LOAD, offset_of!(libc::seccomp_data, args) as u32),
            BPF_JUMP(HAS, libc::CLONE_THREAD as u32, 1, 0),
            refuse,
            BPF_STMT(RETURN, libc::SECCOMP_RET_ALLOW),
        ]);
        filter
    }
}
