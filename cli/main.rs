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
#[cfg(unix)]
mod progress;
#[cfg(unix)]
mod tui;
#[cfg(unix)]
mod unix;
#[cfg(unix)]
use {
    boubou_server::http as serve,
    unix::{Terminal, terminal_input},
};

#[cfg(unix)]
fn main() {
    unix::main();
}
