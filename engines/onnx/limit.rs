//! Bound the memory of a worker that runs a graph no release has reviewed.
use anyhow::Result;

/// Let this process map at most `budget` more bytes. Every allocator, thread
/// and library is included, and the limit cannot be raised again.
#[cfg(target_os = "macos")]
pub fn memory(budget: u64) -> Result<()> {
    use anyhow::ensure;
    // SAFETY: both structures are plain integers and outlive their calls.
    #[allow(deprecated)]
    unsafe {
        let mut info: libc::mach_task_basic_info = std::mem::zeroed();
        let mut count = libc::MACH_TASK_BASIC_INFO_COUNT;
        let status = libc::task_info(
            libc::mach_task_self(),
            libc::MACH_TASK_BASIC_INFO,
            (&raw mut info).cast(),
            &mut count,
        );
        ensure!(status == libc::KERN_SUCCESS, "Cannot measure the worker");
        // macOS also counts hundreds of gigabytes that it maps before main.
        let size = info.virtual_size.saturating_add(budget);
        let limit = libc::rlimit {
            rlim_cur: size,
            rlim_max: size,
        };
        ensure!(
            libc::setrlimit(libc::RLIMIT_AS, &limit) == 0,
            "Cannot limit the worker's memory"
        );
    }
    Ok(())
}

// On Linux charge the entire address space, including static mappings.
#[cfg(target_os = "linux")]
pub fn memory(budget: u64) -> Result<()> {
    let limit = libc::rlimit {
        rlim_cur: budget,
        rlim_max: budget,
    };
    // SAFETY: the limit outlives the call. This worker never raises it.
    anyhow::ensure!(
        unsafe { libc::setrlimit(libc::RLIMIT_AS, &limit) } == 0,
        "Cannot limit the worker's memory"
    );
    Ok(())
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn memory(_: u64) -> Result<()> {
    anyhow::bail!("Worker memory limits are unavailable on this platform")
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use super::*;
    use std::{env, process::Command};

    #[test]
    fn allocations_beyond_the_budget_fail() {
        const CHILD: &str = "BOUBOU_TEST_LIMITED";
        let fits = |bytes| Vec::<u8>::new().try_reserve_exact(bytes).is_ok();
        if env::var_os(CHILD).is_some() {
            memory(1 << 30).unwrap();
            assert!(fits(512 << 20) && !fits(2 << 30));
            assert!(memory(4 << 30).is_err());
            return;
        }
        // The limit is permanent, so set it in a separate process. A block freed
        // there first could be reused without mapping more memory.
        assert!(fits(2 << 30));
        let output = Command::new(env::current_exe().unwrap())
            .args(["--exact", std::thread::current().name().unwrap()])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let log = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && log.contains("1 passed"), "{log}");
    }
}
