//! The BouBou desktop app. The command-line entry stays available separately.

#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
mod windows;

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    windows::main()
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod macos;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn main() -> std::process::ExitCode {
    macos::main()
}

#[cfg(not(any(windows, all(target_os = "macos", target_arch = "aarch64"))))]
fn main() -> std::process::ExitCode {
    eprintln!("The BouBou desktop app runs on Windows and Apple silicon. Use `boubou` here.");
    std::process::ExitCode::from(2)
}
