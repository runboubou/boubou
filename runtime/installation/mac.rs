//! The bundle can also be moved or replaced in Finder, outside Setup.
use super::same_file;
use crate::sha256;
use anyhow::{Context, Result, ensure};
use std::{
    env,
    ffi::OsStr,
    fs::{self, File},
    io,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

/// A delayed launch can open the new program at the old launch path. Ask
/// the kernel for the path of the running image *after* locking the file.
pub(super) fn running(file: &File) -> io::Result<()> {
    let mut path = [0; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: only this process is queried, and path is writable for the stated length.
    let count =
        unsafe { libc::proc_pidpath(libc::getpid(), path.as_mut_ptr().cast(), path.len() as u32) };
    if count <= 0 {
        return Err(io::Error::last_os_error());
    }
    same_file(Path::new(OsStr::from_bytes(&path[..count as usize])), file)
}

/// The approved pairs of Desktop and command hashes, with the current one first.
pub fn receipt(data: &Path) -> Option<String> {
    let path = data.join("installed-mac");
    if !path.symlink_metadata().ok()?.is_file() {
        return None;
    }
    fs::read_to_string(path).ok()
}

/// The desktop can identify a previously approved bundle even if its CLI
/// is missing. The command must match both halves of the same receipt.
pub fn accepted_cli(data: &Path, desktop: &str) -> Option<String> {
    receipt(data)?.lines().find_map(|line| {
        let (host, command) = line.split_once(' ')?;
        (host == desktop).then(|| command.to_owned())
    })
}

/// The app this account uses. Its own copy comes before the shared one.
pub fn selected_app(home: &Path, shared: &Path) -> io::Result<PathBuf> {
    let local = home.join("Applications/BouBou.app");
    Ok(if local.try_exists()? {
        local
    } else {
        shared.join("BouBou.app")
    })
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

/// Checks that a complete bundle has the publisher of this program, and returns its version.
pub fn verified(bundle: &Path) -> Result<String> {
    for name in ["", "Contents", "Contents/MacOS"] {
        ensure!(
            bundle.join(name).symlink_metadata()?.is_dir(),
            "Invalid application folder."
        );
    }
    for name in ["Info.plist", "MacOS/BouBou", "MacOS/boubou-cli"] {
        ensure!(
            bundle
                .join("Contents")
                .join(name)
                .symlink_metadata()?
                .is_file(),
            "Invalid file in BouBou.app."
        );
    }
    let signer = team(&env::current_exe()?.canonicalize()?)?;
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
    Ok(std::str::from_utf8(&output.stdout)?.trim().to_owned())
}

/// Lets the Desktop of this same signed release check the offer and save the receipt.
pub(super) fn approve(bundle: &Path) -> Result<()> {
    ensure!(
        verified(bundle)? == env!("CARGO_PKG_VERSION"),
        "Mixed BouBou versions."
    );
    let output = Command::new(bundle.join("Contents/MacOS/BouBou"))
        .arg("--approve")
        .stdin(Stdio::null())
        .output()?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

pub(super) fn verify_cli(
    program: &Path,
    file: &File,
    data: &Path,
    shared: &Path,
    version: bool,
    approve: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    const OPEN: &str = "Open BouBou in Applications to finish installation.";
    let bundle = selected_app(data.parent().context(OPEN)?, shared)?;
    if !bundle
        .canonicalize()
        .is_ok_and(|app| app.join("Contents/MacOS/boubou-cli") == program)
    {
        // An installer may inspect a signed copy on a mounted image.
        ensure!(version, OPEN);
        return Ok(());
    }
    let host = program.with_file_name("BouBou");
    ensure!(
        bundle.symlink_metadata()?.is_dir() && host.symlink_metadata()?.is_file(),
        OPEN
    );
    let desktop = File::open(&host)?;
    let digest = sha256(&desktop)?;
    let command = sha256(file)?;
    // A rollback can select the older pair. Approving it again offline puts it
    // first, so that the next upgrade keeps it.
    if receipt(data).is_none_or(|r| r.lines().next() != Some(&format!("{digest} {command}"))) {
        approve(&bundle)?;
        same_file(&host, &desktop)?;
        same_file(program, file)?;
    }
    ensure!(accepted_cli(data, &digest) == Some(command), OPEN);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pin_must_belong_to_the_running_program() -> Result<()> {
        running(&File::open(std::env::current_exe()?)?)?;
        assert!(running(&tempfile::tempfile()?).is_err());
        Ok(())
    }

    #[test]
    fn finder_replacement_needs_the_approved_host_and_command_together() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = temp.path().canonicalize()?.join("玩家 home");
        let data = home.join(".boubou");
        let shared = temp.path().canonicalize()?.join("Shared");
        let path = "BouBou.app/Contents/MacOS/boubou-cli";
        fs::create_dir_all(&data)?;
        let local = home.join("Applications").join(path);
        let system = shared.join(path);
        let check = |file: &Path, version, approve: &dyn Fn(&Path) -> Result<()>| {
            verify_cli(file, &File::open(file)?, &data, &shared, version, approve)
        };
        let refused = |_: &Path| anyhow::bail!("refused");
        let verify = |file: &Path, version| check(file, version, &refused);
        let write = |file: &Path| -> Result<()> {
            fs::create_dir_all(file.parent().unwrap())?;
            fs::write(file, b"command")?;
            fs::write(file.with_file_name("BouBou"), b"host")?;
            Ok(())
        };
        write(&system)?;
        for version in [false, true] {
            let error = verify(&system, version).unwrap_err();
            assert_eq!(error.to_string(), "refused");
        }
        // Approval counts only once this exact pair is on record.
        assert!(check(&system, false, &|_| Ok(())).is_err());
        let pair = format!("{} {}\n", sha256(&b"host"[..])?, sha256(&b"command"[..])?);
        let record = |text: &str| Ok(fs::write(data.join("installed-mac"), text)?);
        for before in ["", "newer pair\n"] {
            record(&format!("{before}{before}"))?;
            check(&system, false, &|app| {
                assert_eq!(app, shared.join("BouBou.app"));
                record(&pair)
            })?;
            verify(&system, false)?;
        }
        // The pair restored by a rollback moves back to the front.
        record(&format!("newer pair\n{pair}"))?;
        assert!(verify(&system, false).is_err());
        check(&system, false, &|_| record(&format!("{pair}newer pair\n")))?;
        verify(&system, false)?;
        write(&local)?;
        assert!(verify(&system, false).is_err());
        verify(&system, true)?;
        verify(&local, false)?;
        fs::write(&local, b"other")?;
        assert!(verify(&local, false).is_err());
        write(&local)?;
        fs::write(local.with_file_name("BouBou"), b"other")?;
        assert!(verify(&local, false).is_err());
        Ok(())
    }
}
