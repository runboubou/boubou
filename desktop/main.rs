//! The BouBou desktop app: one owner per user that waits in the notification area.
//! Only Windows has it so far. The command-line `boubou` stays the entry everywhere else.

#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
mod windows;

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    windows::main()
}

#[cfg(not(windows))]
fn main() -> std::process::ExitCode {
    eprintln!("The BouBou desktop app runs on Windows. Use `boubou` here.");
    std::process::ExitCode::from(2)
}
