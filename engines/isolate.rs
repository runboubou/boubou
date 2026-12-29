//! Confine a worker before it reads weights that no release has reviewed.
#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
use anyhow::Result;

/// Check in the child too. Another thread might have opened a file between
/// the host listing its descriptors and spawning the worker.
#[cfg(unix)]
pub fn check_handles() -> anyhow::Result<()> {
    let supplied = std::env::var("BOUBOU_MODEL_FDS")?;
    let dir = if cfg!(target_os = "linux") {
        "/proc/self/fd"
    } else {
        "/dev/fd"
    };
    for entry in std::fs::read_dir(dir)? {
        let name = entry?.file_name();
        let Some(fd) = name.to_str().and_then(|s| s.parse::<i32>().ok()) else {
            continue;
        };
        // SAFETY: read-only query. The directory iterator has close-on-exec.
        if fd > 4 && unsafe { libc::fcntl(fd, libc::F_GETFD) } == 0 {
            anyhow::ensure!(
                supplied.split(',').any(|s| s == name),
                "Unexpected worker handle"
            );
        }
    }
    Ok(())
}

/// The worker keeps its open descriptors, the CPU and Metal. It loses the
/// network, user files, new processes and the shared Metal shader cache.
/// Call this once, before Metal starts: Metal keeps that cache open for writing.
#[cfg(target_os = "macos")]
pub fn restrict() -> Result<()> {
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

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[path = "linux.rs"]
mod linux;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub use linux::restrict;

#[cfg(not(any(target_os = "macos", all(target_os = "linux", target_arch = "x86_64"))))]
pub fn restrict() -> Result<()> {
    anyhow::bail!("Worker isolation is unavailable on this platform")
}

#[cfg(all(
    test,
    any(target_os = "macos", all(target_os = "linux", target_arch = "x86_64"))
))]
mod tests {
    use super::*;
    use anyhow::Result;
    use std::{
        env,
        fs::{self, File, Permissions},
        io::{self, ErrorKind, Read, Write},
        net::{TcpListener, TcpStream, UdpSocket},
        os::unix::{
            fs::PermissionsExt,
            net::{UnixListener, UnixStream},
        },
        path::Path,
        process::Command,
    };

    const PROGRAM: &str = "/usr/bin/true";

    #[test]
    #[ignore = "requires a host outside a sandbox (Linux needs Landlock ABI 3 and seccomp)"]
    fn only_inherited_descriptors_survive() -> Result<()> {
        const CHILD: &str = "BOUBOU_TEST_ISOLATED";
        if let Some(dir) = env::var_os(CHILD) {
            return confined(Path::new(&dir));
        }
        let dir = env::temp_dir().join(format!("boubou-isolate-{}", std::process::id()));
        fs::create_dir(&dir)?;
        fs::write(dir.join("weights"), "weights")?;
        fs::write(dir.join("private"), "private")?;
        let output = Command::new(env::current_exe()?)
            .args([
                "--include-ignored",
                "--exact",
                std::thread::current().name().unwrap(),
            ])
            .env(CHILD, &dir)
            .stdin(File::open(dir.join("weights"))?)
            .output();
        fs::remove_dir_all(&dir)?;
        let output = output?;
        let log = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && log.contains("1 passed"), "{log}");
        // Confirm the same executable is still available outside the worker.
        assert!(Command::new(PROGRAM).status()?.success());
        Ok(())
    }

    fn confined(dir: &Path) -> Result<()> {
        let private = dir.join("private");
        let tcp = TcpListener::bind("127.0.0.1:0")?;
        let _unix = UnixListener::bind(dir.join("socket"))?;
        let (mut worker, mut host) = UnixStream::pair()?;
        let attempts = || -> io::Result<[(&str, io::Result<()>); 10]> {
            Ok([
                ("read", File::open(&private).map(drop)),
                #[cfg(target_os = "macos")]
                ("stat", private.metadata().map(drop)),
                #[cfg(target_os = "linux")]
                (
                    "modify",
                    File::options()
                        .append(true)
                        .open("/proc/self/fd/0")
                        .map(drop),
                ),
                ("list", dir.read_dir().map(drop)),
                ("create", fs::write(dir.join("new"), "")),
                ("overwrite", fs::write(&private, "")),
                (
                    "chmod",
                    fs::set_permissions(&private, Permissions::from_mode(0o600)),
                ),
                // SAFETY: signal 0 only checks whether the parent could be signalled.
                (
                    "signal",
                    match unsafe { libc::kill(libc::getppid(), 0) } {
                        0 => Ok(()),
                        _ => Err(io::Error::last_os_error()),
                    },
                ),
                ("connect", TcpStream::connect(tcp.local_addr()?).map(drop)),
                ("bind", UdpSocket::bind("127.0.0.1:0").map(drop)),
                ("local", UnixStream::connect(dir.join("socket")).map(drop)),
            ])
        };
        for (name, result) in attempts()? {
            assert!(
                result.is_ok(),
                "{name} must work before isolation: {result:?}"
            );
        }
        let launch = || Command::new(PROGRAM).status();
        assert!(launch()?.success());
        restrict()?;
        // macOS 15 can report the same executable as absent after confinement.
        // Even a nonzero exit means a new process ran and must fail the test.
        let error = launch().expect_err("isolated worker started a process");
        assert!(
            error.kind() == ErrorKind::PermissionDenied
                || cfg!(target_os = "macos") && error.kind() == ErrorKind::NotFound,
            "spawn: {error}"
        );
        for (name, result) in attempts()? {
            let kind = result.err().map(|error| error.kind());
            assert_eq!(kind, Some(ErrorKind::PermissionDenied), "{name}");
        }
        let mut weights = String::new();
        let asset = if cfg!(target_os = "macos") {
            "/dev/fd/0"
        } else {
            "/proc/self/fd/0"
        };
        File::open(asset)?.read_to_string(&mut weights)?;
        assert_eq!(weights, "weights");
        worker.write_all(b"ready")?;
        let mut ready = [0; 5];
        host.read_exact(&mut ready)?;
        assert_eq!(&ready, b"ready");
        Ok(())
    }
}
