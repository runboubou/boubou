//! Apple's CPU and GPU draw from the same physical memory.
use mach2::{mach_init::mach_host_self, mach_time::mach_absolute_time};
use std::{
    io,
    os::{fd::RawFd, unix::process::CommandExt},
    process::Command,
    sync::LazyLock,
};

/// Physical memory, in bytes, for model eligibility.
pub fn memory() -> Option<u64> {
    let mut bytes = 0u64;
    let mut len = size_of_val(&bytes);
    // SAFETY: hw.memsize writes one u64 into a buffer of exactly that size.
    let status = unsafe {
        libc::sysctlbyname(
            c"hw.memsize".as_ptr(),
            (&mut bytes as *mut u64).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (status == 0).then_some(bytes)
}

/// Free and reclaimable file-backed pages. Count speculative pages only once.
pub(crate) fn available() -> Option<u64> {
    // Keep one send right for this process instead of acquiring one per request.
    static HOST: LazyLock<libc::host_t> = LazyLock::new(|| unsafe { mach_host_self() });
    let mut count = libc::HOST_VM_INFO64_COUNT;
    // SAFETY: the flavor and count match the writable statistics buffer.
    unsafe {
        let mut vm: libc::vm_statistics64 = std::mem::zeroed();
        let status = libc::host_statistics64(
            *HOST,
            libc::HOST_VM_INFO64,
            (&raw mut vm).cast(),
            &mut count,
        );
        let free = vm.free_count.saturating_sub(vm.speculative_count);
        (status == libc::KERN_SUCCESS).then(|| {
            (u64::from(free) + u64::from(vm.external_page_count)) * libc::vm_page_size as u64
        })
    }
}

/// Append the worker identity in one write, before it can allocate any weights.
pub(crate) fn identify(command: &mut Command, fd: RawFd, offset: i64) {
    // SAFETY: the command owns fd and keeps it open across exec. Only read the
    // process ID and hardware clock and make a position-independent write after fork.
    unsafe {
        command.pre_exec(move || {
            let identity = [libc::getpid() as u64, mach_absolute_time()];
            let len = size_of_val(&identity);
            if libc::pwrite(fd, identity.as_ptr().cast(), len, offset) != len as isize {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// Charge the entire claim before spawn, after the leader exits, or if its PID was reused.
pub(crate) fn resident(fd: RawFd, offset: i64) -> u64 {
    // A Metal generator appends its mapped weight allocation only after
    // loading. These wired pages leave the file cache but macOS excludes
    // them from ri_phys_footprint. Never credit more than the live RSS.
    let mut identity = [0_u64; 3];
    let len = size_of_val(&identity);
    // SAFETY: both output buffers match the declared sizes and usage flavor.
    unsafe {
        let mut usage: libc::rusage_info_v0 = std::mem::zeroed();
        let read = libc::pread(fd, identity.as_mut_ptr().cast(), len, offset);
        if matches!(read, 16 | 24)
            && libc::proc_pid_rusage(
                identity[0] as libc::pid_t,
                libc::RUSAGE_INFO_V0,
                (&raw mut usage).cast(),
            ) == 0
            && usage.ri_proc_start_abstime <= identity[1]
            && usage.ri_proc_exit_abstime == 0
        {
            usage
                .ri_resident_size
                .min(usage.ri_phys_footprint.max(identity[2]))
        } else {
            0
        }
    }
}
