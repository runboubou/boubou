//! The BouBou desktop app. The command-line entry stays available separately.

#![cfg_attr(windows, windows_subsystem = "windows")]

/// The tray app.
#[cfg(windows)]
#[path = "windows/mod.rs"]
mod app;

/// The part of the tray app that needs no Windows, for its tests on other platforms.
#[cfg(all(test, not(windows)))]
#[path = "windows/attempts.rs"]
mod attempts;

/// The Windows host that `boubou run` drives. The tray app answers games with the same
/// conversation and game link (#466), and uses only part of it.
#[cfg(windows)]
#[allow(dead_code)]
#[path = "../src/modular/windows/mod.rs"]
mod windows;

/// Library modules the Windows host depends on, included as in the `boubou` bin.
#[cfg(windows)]
#[allow(dead_code)]
#[path = "../src"]
mod shared {
    pub(crate) mod gaps;
    pub(crate) mod link;
    pub(crate) mod owner;
    pub(crate) mod trace;
    pub(crate) mod voice;
}
#[cfg(windows)]
use shared::{
    gaps,
    trace::{self, trace},
    voice,
};

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    app::main()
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
