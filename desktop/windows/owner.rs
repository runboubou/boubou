//! The one BouBou desktop per user, and what its Setup shares with it.

use super::startup::wide;
use boubou_runtime::installation;
use std::{
    fs::{self, File, OpenOptions},
    io,
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    ptr, thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, FindWindowW, GetWindowThreadProcessId, SMTO_ABORTIFHUNG,
    SMTO_ERRORONEXIT, SendMessageTimeoutW, WM_APP,
};

/// Tests, Setup and a second launch find the owner by this window class.
pub(super) const CLASS: &str = "BouBou.Desktop";
/// A second launch asks the owner to show itself.
pub(super) const REVEAL: u32 = WM_APP + 2;
/// Setup asks the owner to quit. It answers `LEAVING`, or stays: `BUSY` for other work, 0 for a
/// game. An older Setup takes every answer but `LEAVING` for a game.
pub(super) const LEAVE: u32 = WM_APP + 3;
pub(super) const LEAVING: isize = 1;
pub(super) const BUSY: isize = 2;
/// Setup starts a new version with this alone. It shows the icon once and exits.
pub(super) const CHECK: &str = "--setup-check";
pub(super) const AUTOMATIC: &str = "--automatic-update";
/// Finishes a switch that Setup could not, as after a power cut.
pub(super) const RECOVER: &str = "--recover";
/// In the data folder: the Setup that can finish the switch.
pub(super) const SETUP: &str = "BouBou-Setup.exe";

/// The keys below `HKEY_CURRENT_USER` where Windows lists the installed app, by the name of its
/// folder, and starts Setup after an unfinished switch.
pub(super) const INSTALLED: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\BouBouApp";
pub(super) const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
pub(super) const RECOVERY: &str = "BouBouRecovery";
/// Give the previous desktop time to release its workers and exit.
pub(super) const CLAIM_WAIT: Duration = Duration::from_secs(30);

/// Velopack rewrites these values on each switch. Restore the gated
/// uninstaller before opening command admission, including on rollback.
pub(super) fn register_uninstall(exe: &Path) -> io::Result<()> {
    for (name, silent) in [
        ("UninstallString", ""),
        ("QuietUninstallString", " --silent"),
    ] {
        let value = format!("\"{}\" --uninstall{silent}", exe.display());
        super::startup::write_text(INSTALLED, name, value)?;
    }
    Ok(())
}

/// The desktop's own per-user data, outside the replaceable program folder.
pub(super) fn data_folder() -> io::Result<PathBuf> {
    boubou_runtime::models::cache::account_root().map_err(io::Error::other)
}

pub(super) fn known_folder() -> io::Result<PathBuf> {
    dirs::data_local_dir()
        .map(|path| path.join("BouBou"))
        .ok_or(std::io::ErrorKind::NotFound.into())
}

/// Held for the life of the owner. Windows closes the handle, and so frees the claim, however
/// the process ends.
pub(super) struct Owner {
    pub(super) _lock: File,
}

/// Why nobody else can own the desktop now.
pub(super) enum Taken {
    /// A game uses BouBou.
    Game,
    /// Other work uses it, or it did not end in time.
    Busy,
    Failed,
}

/// Keeps commands and other changes to the installation out until it is dropped. It comes before
/// `Owner::take`, so that a running command never closes the desktop. An elevated program must not
/// change what belongs to the ordinary user.
pub(super) fn reserve() -> Result<File, Taken> {
    let folder = known_folder().map_err(|_| Taken::Failed)?;
    installation::reserve(&folder).map_err(|error| {
        if error.raw_os_error() == Some(32) {
            Taken::Busy
        } else {
            Taken::Failed
        }
    })
}

pub(super) const IN_USE: &str =
    "BouBou is in use. Finish active tasks or stop boubou serve, then try again.";
pub(super) const REGULAR: &str = "Open BouBou as a regular user and try again.";

impl Owner {
    /// Opens `desktop.lock` without sharing. `None` when another process holds it open.
    pub(super) fn claim(folder: &Path) -> io::Result<Option<Self>> {
        const ERROR_SHARING_VIOLATION: i32 = 32;
        fs::create_dir_all(folder)?;
        boubou_runtime::platform::files::local(folder).map_err(io::Error::other)?;
        match OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT)
            .open(folder.join("desktop.lock"))
        {
            Ok(lock) => {
                let info = lock.metadata()?;
                if !info.is_file() || !boubou_runtime::platform::files::ordinary(&info) {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                Ok(Some(Self { _lock: lock }))
            }
            Err(error) if error.raw_os_error() == Some(ERROR_SHARING_VIOLATION) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Claims it once a running desktop without work has quit, which this asks it to do.
    pub(super) fn take(folder: &Path) -> Result<Self, Taken> {
        let deadline = Instant::now() + CLAIM_WAIT;
        loop {
            match Self::claim(folder) {
                Ok(Some(owner)) => return Ok(owner),
                Ok(None) => {
                    if let Some(taken) = ask(LEAVE).and_then(refusal) {
                        return Err(taken);
                    }
                    if Instant::now() >= deadline {
                        return Err(Taken::Busy);
                    }
                    thread::sleep(Duration::from_millis(200));
                }
                Err(_) => return Err(Taken::Failed),
            }
        }
    }
}

/// Only a live owner's reply counts. A post can succeed during destruction, and without
/// SMTO_ERRORONEXIT a window that vanished can look like a game refusing to leave.
pub(super) fn ask(message: u32) -> Option<isize> {
    let mut answer = 0;
    // SAFETY: the class name is NUL-terminated, and both outputs outlive the calls.
    let answered = unsafe {
        let window = FindWindowW(wide(CLASS).as_ptr(), ptr::null());
        if window.is_null() {
            return None;
        }
        if message == REVEAL {
            // Hand the foreground to the owner so the menu closes on an outside click.
            let mut owner = 0;
            GetWindowThreadProcessId(window, &mut owner);
            AllowSetForegroundWindow(owner);
        }
        SendMessageTimeoutW(
            window,
            message,
            0,
            0,
            SMTO_ABORTIFHUNG | SMTO_ERRORONEXIT,
            5000,
            &mut answer,
        )
    };
    (answered != 0).then_some(answer as isize)
}

/// Why the desktop stays, or `None` if it is leaving.
fn refusal(answer: isize) -> Option<Taken> {
    match answer {
        LEAVING => None,
        BUSY => Some(Taken::Busy),
        _ => Some(Taken::Game),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_distinguishes_a_game_from_other_work() {
        assert!(refusal(LEAVING).is_none());
        assert!(matches!(refusal(BUSY), Some(Taken::Busy)));
        assert!(matches!(refusal(0), Some(Taken::Game)));
    }

    #[test]
    fn one_owner_per_folder_and_the_next_claims_after_it_ends() {
        let folder = std::env::temp_dir().join(format!("boubou-desktop-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        let first = Owner::claim(&folder).unwrap();
        assert!(first.is_some());
        assert!(Owner::claim(&folder).unwrap().is_none());
        drop(first);
        assert!(Owner::claim(&folder).unwrap().is_some());
        fs::remove_dir_all(&folder).unwrap();
    }
}
