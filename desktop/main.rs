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
#[cfg(any(target_os = "linux", all(test, unix)))]
mod unix_data;
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
mod unix_path;
#[cfg(any(
    windows,
    target_os = "linux",
    all(target_os = "macos", target_arch = "aarch64")
))]
mod updates;
#[cfg(all(test, not(windows)))]
#[path = "windows/view.rs"]
mod view;
#[cfg(windows)]
mod windows;

/// Independent servers and downloads can use the same store without
/// running an installed command. Claim both before asking Desktop to exit.
#[cfg(any(windows, target_os = "linux", test))]
struct Removal {
    manual: Option<std::fs::File>,
    models: Option<boubou_runtime::models::cache::ModelRemoval>,
}

#[cfg(any(windows, target_os = "linux", test))]
impl Removal {
    fn busy(error: &anyhow::Error) -> bool {
        matches!(
            error.downcast_ref(),
            Some(boubou_runtime::Unavailable::Busy)
        ) || matches!(
            error.downcast_ref(),
            Some(std::fs::TryLockError::WouldBlock)
        )
    }

    fn reserve(data: &std::path::Path, keep_models: bool) -> anyhow::Result<Self> {
        let models =
            if !keep_models && boubou_runtime::platform::files::is_folder(data).unwrap_or(false) {
                boubou_runtime::models::cache::ModelRemoval::reserve(data)?
            } else {
                None
            };
        let manual = boubou_server::reserve_removal(data)?;
        Ok(Self { manual, models })
    }
}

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
