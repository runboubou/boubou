//! The one BouBou desktop per user, and what its Setup shares with it.

use super::startup::wide;
use std::{
    fs::{self, File, OpenOptions},
    io,
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    ptr, thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    FindWindowW, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_APP,
};

/// Tests, Setup and a second launch find the owner by this window class.
pub(super) const CLASS: &str = "BouBou.Desktop";
/// Setup asks the owner to quit. It answers `LEAVING`, or stays because a game holds it.
pub(super) const LEAVE: u32 = WM_APP + 3;
pub(super) const LEAVING: isize = 1;
/// Setup starts a new version with this alone. It shows the icon once and exits.
pub(super) const CHECK: &str = "--setup-check";
/// Finishes a switch that Setup could not, as after a power cut.
pub(super) const RECOVER: &str = "--recover";
/// In the data folder: the version to go back to. It exists only during a switch.
pub(super) const PREVIOUS: &str = "previous";
/// In the data folder: the Setup that can finish the switch.
pub(super) const SETUP: &str = "BouBou-Setup.exe";

/// The keys below `HKEY_CURRENT_USER` where Windows lists the installed app, by the name of its
/// folder, and starts Setup after an unfinished switch.
pub(super) const INSTALLED: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\BouBouApp";
pub(super) const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
pub(super) const RECOVERY: &str = "BouBouRecovery";
/// A desktop that quits gives its runner up to 20 seconds to stop.
pub(super) const CLAIM_WAIT: Duration = Duration::from_secs(30);

/// The desktop's own per-user data, outside the replaceable program folder.
pub(super) fn data_folder() -> io::Result<PathBuf> {
    let local = std::env::var_os("LOCALAPPDATA")
        .filter(|path| Path::new(path).is_absolute())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "LOCALAPPDATA is not set"))?;
    Ok(PathBuf::from(local).join("BouBou"))
}

/// Held for the life of the owner. Windows closes the handle, and so frees the claim, however
/// the process ends.
pub(super) struct Owner {
    _lock: File,
}

/// Why nobody else can own the desktop now.
pub(super) enum Taken {
    /// A game uses BouBou.
    Game,
    Busy,
    Failed,
}

impl Owner {
    /// Opens `desktop.lock` without sharing. `None` when another process holds it open.
    pub(super) fn claim(folder: &Path) -> io::Result<Option<Self>> {
        const ERROR_SHARING_VIOLATION: i32 = 32;
        fs::create_dir_all(folder)?;
        match OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .open(folder.join("desktop.lock"))
        {
            Ok(lock) => Ok(Some(Self { _lock: lock })),
            Err(error) if error.raw_os_error() == Some(ERROR_SHARING_VIOLATION) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Claims it once a running desktop without a game has quit, which this asks it to do.
    pub(super) fn take(folder: &Path) -> Result<Self, Taken> {
        let deadline = Instant::now() + CLAIM_WAIT;
        loop {
            match Self::claim(folder) {
                Ok(Some(owner)) => return Ok(owner),
                Ok(None) if stays() => return Err(Taken::Game),
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(200)),
                Ok(None) => return Err(Taken::Busy),
                Err(_) => return Err(Taken::Failed),
            }
        }
    }
}

/// Asks a running desktop to quit. `true` if a game keeps it.
fn stays() -> bool {
    let class = wide(CLASS);
    let mut answer = 0;
    // SAFETY: the class name is NUL-terminated, and `answer` is writable. Both outlive the calls.
    unsafe {
        let window = FindWindowW(class.as_ptr(), ptr::null());
        !window.is_null()
            && SendMessageTimeoutW(window, LEAVE, 0, 0, SMTO_ABORTIFHUNG, 5000, &mut answer) != 0
            && answer as isize != LEAVING
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
