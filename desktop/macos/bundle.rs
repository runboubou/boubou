//! Validate and exchange complete application bundles. A receipt is never
//! sufficient to overwrite a different product in Applications.
use anyhow::{Result, ensure};
use boubou_runtime::installation;
use semver::Version;
use std::{
    ffi::CString,
    fs, io,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::Command,
};

pub(super) fn programs(bundle: &Path) -> PathBuf {
    bundle.join("Contents/MacOS")
}

pub(super) fn executable(bundle: &Path) -> PathBuf {
    programs(bundle).join("BouBou")
}

pub(super) fn cli(bundle: &Path) -> PathBuf {
    programs(bundle).join("boubou-cli")
}

pub(super) fn verified(bundle: &Path) -> Result<Version> {
    Ok(Version::parse(&installation::verified(bundle)?)?)
}

pub(super) fn stage(source: &Path, destination: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir(destination)?;
    // ditto keeps an existing folder's mode. The terminal installer uses
    // umask 077 for its scratch directory, not for a shared application.
    fs::set_permissions(destination, fs::Permissions::from_mode(0o755))?;
    ensure!(
        Command::new("/usr/bin/ditto")
            .arg(source)
            .arg(destination)
            .status()?
            .success(),
        "Cannot copy BouBou.app."
    );
    ensure!(
        verified(destination)?.to_string() == env!("CARGO_PKG_VERSION"),
        "The staged app has a different version."
    );
    Ok(())
}

/// Both names live on the installation volume. An interruption leaves one
/// complete app under the canonical name. Never overwrite a late first install.
pub(super) fn place(staged: &Path, active: &Path, replacing: bool) -> io::Result<()> {
    let from = CString::new(staged.as_os_str().as_bytes())?;
    let to = CString::new(active.as_os_str().as_bytes())?;
    let mode = if replacing {
        libc::RENAME_SWAP
    } else {
        libc::RENAME_EXCL
    };
    // SAFETY: both NUL-terminated paths outlive this call.
    if unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), mode) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_late_first_copy_stays_and_an_exchange_is_reversible() -> Result<()> {
        let root = tempfile::tempdir()?;
        let app = root.path().join("BouBou.app");
        let staged = root.path().join("旧 安装/BouBou.app");
        fs::create_dir_all(&staged)?;
        fs::create_dir(&app)?;
        fs::write(app.join("old"), b"old")?;
        fs::write(staged.join("new"), b"new")?;
        assert!(place(&staged, &app, false).is_err());
        assert!(app.join("old").exists());
        let previous = root.path().join(".BouBou-previous.app");
        place(&staged, &previous, false)?;
        place(&previous, &app, true)?;
        assert!(app.join("new").exists() && previous.join("old").exists());
        place(&previous, &app, true)?;
        assert_eq!(fs::read(app.join("old"))?, b"old");
        Ok(())
    }
}
