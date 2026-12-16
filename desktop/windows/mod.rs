//! The Windows owner. It claims this user's desktop lock before touching anything else, so a
//! second launch only asks the first one to show itself. It turns Start with Windows on at the
//! first launch, then waits in the notification area until Quit.

mod icon;
mod startup;
mod tray;

use std::{
    fs::{self, File, OpenOptions},
    io,
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::ExitCode,
};

pub fn main() -> ExitCode {
    // No console: standard handles may be closed, so failures only set the exit code.
    let _owner = match data_folder().and_then(|folder| Owner::claim(&folder)) {
        Ok(Some(owner)) => owner,
        // Another BouBou already runs for this user: show it instead.
        Ok(None) => {
            tray::reveal();
            return ExitCode::SUCCESS;
        }
        Err(_) => return ExitCode::FAILURE,
    };
    // Best effort: a registry failure must not keep BouBou out of the notification area.
    if let Ok(command) = startup::command() {
        let _ = startup::launch(&startup::Keys::user(), &command);
    }
    match tray::run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

/// The desktop's own per-user data, outside the replaceable program folder.
fn data_folder() -> io::Result<PathBuf> {
    let local = std::env::var_os("LOCALAPPDATA")
        .filter(|path| Path::new(path).is_absolute())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "LOCALAPPDATA is not set"))?;
    Ok(PathBuf::from(local).join("BouBou"))
}

/// Held for the life of the owner. Windows closes the handle, and so frees the claim, however
/// the process ends.
struct Owner {
    _lock: File,
}

impl Owner {
    /// Opens `desktop.lock` without sharing. `None` when another process holds it open.
    fn claim(folder: &Path) -> io::Result<Option<Self>> {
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
