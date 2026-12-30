//! Platform entry points for the BouBou menu and tray.
#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(any(
    windows,
    target_os = "linux",
    all(target_os = "macos", target_arch = "aarch64"),
    test
))]
mod activity;
#[cfg(all(test, not(windows)))]
#[path = "windows/attempts.rs"]
mod attempts;
#[cfg(any(windows, test))]
mod data;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(any(all(target_os = "macos", target_arch = "aarch64"), all(test, unix)))]
mod macos;
#[cfg(unix)]
mod unix;
#[cfg(unix)]
mod unix_data;
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
mod unix_path;
#[cfg(all(test, not(windows)))]
#[path = "windows/view.rs"]
mod view;
#[cfg(windows)]
mod windows;

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    windows::main()
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn main() -> std::process::ExitCode {
    macos::main()
}

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    linux::main()
}

#[cfg(not(any(
    windows,
    target_os = "linux",
    all(target_os = "macos", target_arch = "aarch64")
)))]
fn main() -> std::process::ExitCode {
    eprintln!("The BouBou desktop app runs on Windows and Apple silicon. Use the BouBou CLI here.");
    std::process::ExitCode::from(2)
}
