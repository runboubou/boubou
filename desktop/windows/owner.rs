//! The one BouBou desktop per user, and what its Setup shares with it.

use std::{
    fs::{self, File, OpenOptions},
    io,
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};
use windows_sys::Win32::UI::WindowsAndMessaging::WM_APP;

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
