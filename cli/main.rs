#[cfg(not(any(
    target_os = "macos",
    target_os = "linux",
    all(windows, target_arch = "x86_64", target_env = "msvc")
)))]
compile_error!("Boubou supports macOS, Linux and Windows x64 MSVC.");

#[cfg(windows)]
mod windows;

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    windows::main()
}

#[cfg(unix)]
mod clone;
#[cfg(unix)]
mod listener;
// Apple silicon serves each request's own model. Elsewhere a profile can hold a conversation.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[path = "native.rs"]
mod models;
#[cfg(all(unix, not(all(target_os = "macos", target_arch = "aarch64"))))]
#[path = "profiles.rs"]
mod models;
#[cfg(unix)]
mod progress;
#[cfg(unix)]
mod tui;
#[cfg(unix)]
mod unix;
#[cfg(unix)]
use boubou_server::http as serve;

#[cfg(unix)]
fn main() {
    unix::main();
}
