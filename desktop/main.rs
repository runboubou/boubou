//! Platform entry points for the BouBou menu and tray.
#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(all(test, not(windows)))]
#[path = "windows/attempts.rs"]
mod attempts;
#[cfg(any(windows, test))]
mod host;
#[cfg(windows)]
mod windows;

#[cfg(any(windows, test, all(target_os = "macos", target_arch = "aarch64")))]
mod link;
#[cfg(any(windows, test, all(target_os = "macos", target_arch = "aarch64")))]
mod owner;
#[cfg(any(windows, test, all(target_os = "macos", target_arch = "aarch64")))]
use boubou_runtime::{gaps, trace::trace, voice};
#[cfg(any(windows, test))]
mod trace;

#[cfg(any(all(target_os = "macos", target_arch = "aarch64"), all(test, unix)))]
mod audio;
#[cfg(any(all(target_os = "macos", target_arch = "aarch64"), all(test, unix)))]
mod live;
#[cfg(any(all(target_os = "macos", target_arch = "aarch64"), all(test, unix)))]
mod macos;
#[cfg(any(all(target_os = "macos", target_arch = "aarch64"), all(test, unix)))]
mod talk;
#[cfg(all(test, unix))]
use boubou_runtime::test_support;
#[cfg(any(all(target_os = "macos", target_arch = "aarch64"), all(test, unix)))]
use boubou_runtime::{assets, check_cancel, models::install as modular, profiles};

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    windows::main()
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn main() -> std::process::ExitCode {
    macos::main()
}

#[cfg(not(any(windows, all(target_os = "macos", target_arch = "aarch64"))))]
fn main() -> std::process::ExitCode {
    eprintln!("The BouBou desktop app runs on Windows and Apple silicon. Use the BouBou CLI here.");
    std::process::ExitCode::from(2)
}
