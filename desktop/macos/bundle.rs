//! Validate and exchange complete application bundles. A receipt is never
//! sufficient to overwrite a different product in Applications.
use anyhow::{Context, Result, ensure};
use semver::Version;
use std::{
    env,
    ffi::CString,
    fs, io,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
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

fn team(path: &Path) -> Result<Option<String>> {
    let info = Command::new("/usr/bin/codesign")
        .args(["--display", "--verbose=2"])
        .arg(path)
        .output()?;
    ensure!(
        info.status.success(),
        "Cannot read the application signature."
    );
    let details = String::from_utf8(info.stderr)?;
    if details.lines().any(|line| line == "Signature=adhoc") {
        ensure!(
            cfg!(debug_assertions) || option_env!("BOUBOU_RELEASE_KEY").is_none(),
            "Expected a Developer ID signature."
        );
        return Ok(None);
    }
    let id = details
        .lines()
        .find_map(|s| s.strip_prefix("TeamIdentifier="))
        .filter(|s| s.len() == 10 && s.bytes().all(|c| c.is_ascii_alphanumeric()))
        .context("Missing Developer ID team.")?;
    Ok(Some(id.into()))
}

pub(super) fn verified(bundle: &Path) -> Result<Version> {
    for name in ["", "Contents", "Contents/MacOS"] {
        ensure!(
            bundle.join(name).symlink_metadata()?.is_dir(),
            "Invalid application folder."
        );
    }
    for path in [
        bundle.join("Contents/Info.plist"),
        executable(bundle),
        cli(bundle),
    ] {
        ensure!(
            path.symlink_metadata()?.is_file(),
            "Invalid file in BouBou.app."
        );
    }
    let signer = team(&env::current_exe()?)?;
    ensure!(
        team(bundle)? == signer,
        "The application has a different publisher."
    );
    let mut requirement = String::from(r#"=identifier "ai.entropy.boubou""#);
    if let Some(id) = signer {
        requirement.push_str(&format!(" and anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] exists \
            and certificate leaf[field.1.2.840.113635.100.6.1.13] exists and certificate leaf[subject.OU] = \"{id}\""));
    }
    ensure!(
        Command::new("/usr/bin/codesign")
            .args(["--verify", "--deep", "--strict", "-R", &requirement])
            .arg(bundle)
            .stderr(Stdio::null())
            .status()?
            .success(),
        "BouBou.app failed signature verification."
    );
    let output = Command::new("/usr/bin/plutil")
        .args(["-extract", "BouBouVersion", "raw", "-o", "-"])
        .arg(bundle.join("Contents/Info.plist"))
        .output()?;
    ensure!(output.status.success(), "Missing BouBou version.");
    Ok(Version::parse(std::str::from_utf8(&output.stdout)?.trim())?)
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
