//! `BouBou-Setup.exe` for Windows, the only installer that players get.

#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
#[path = "windows/command.rs"]
mod command;
#[cfg(windows)]
#[path = "windows/owner.rs"]
mod owner;
#[cfg(windows)]
#[path = "windows/package.rs"]
mod package;
#[cfg(windows)]
#[path = "windows/setup.rs"]
mod setup;
#[cfg(windows)]
#[allow(dead_code)]
#[path = "windows/startup.rs"]
mod startup;

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    setup::main()
}

#[cfg(not(windows))]
fn main() -> std::process::ExitCode {
    eprintln!("BouBou-Setup.exe runs on Windows.");
    std::process::ExitCode::from(2)
}
