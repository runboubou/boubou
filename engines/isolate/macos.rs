//! Limit a macOS worker to inherited files and the system services needed by Metal.

/// The worker keeps its open descriptors, the CPU and Metal. It loses the
/// network, user files, new processes and the shared Metal shader cache.
/// Call this once, before Metal starts: Metal keeps that cache open for writing.
pub fn restrict() -> anyhow::Result<()> {
    use anyhow::ensure;
    use std::{
        ffi::{CStr, c_char, c_int, c_void},
        ptr::null_mut,
    };
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFBundleGetMainBundle() -> *mut c_void;
    }
    unsafe extern "C" {
        fn sandbox_init(profile: *const c_char, flags: u64, error: *mut *mut c_char) -> c_int;
        fn sandbox_free_error(error: *mut c_char);
    }
    // Reopening /dev/fd/N duplicates an inherited descriptor and its access
    // mode. The file behind it stays unreachable by path.
    const PROFILE: &CStr = cr#"
(version 1)
(deny default)
; The default still permits sockets and reading the arguments of other processes.
(deny process-info* system-socket)
(allow file-read-data (regex #"^/dev/fd/[0-9]+$"))
(allow file-read* (subpath "/System/Library"))
(allow sysctl-read (sysctl-name-prefix "hw."))
(allow mach-lookup (xpc-service-name "com.apple.MTLCompilerService"))
(allow iokit-open-user-client
    (iokit-user-client-class "AGXDeviceUserClient" "IOSurfaceRootUserClient"))
"#;
    let mut reason = null_mut();
    // SAFETY: the profile is NUL-terminated and both pointers outlive the call.
    let status = unsafe {
        // Metal needs the main bundle, which is found by path and then cached.
        CFBundleGetMainBundle();
        // With no flags the first argument is the profile itself.
        let status = sandbox_init(PROFILE.as_ptr(), 0, &mut reason);
        if !reason.is_null() {
            sandbox_free_error(reason);
        }
        status
    };
    ensure!(status == 0, "Cannot isolate the worker");
    Ok(())
}
