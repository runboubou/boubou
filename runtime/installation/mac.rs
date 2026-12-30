//! The bundle can also be moved or replaced in Finder, outside Setup.
use super::same_file;
use crate::sha256;
use anyhow::{Context, Result, ensure};
use std::{
    ffi::OsStr,
    fs::{self, File},
    io,
    os::unix::ffi::OsStrExt,
    path::Path,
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

/// The desktop can identify a previously approved bundle even if its CLI
/// is missing. The command must match both halves of the same receipt.
pub fn accepted_cli(data: &Path, desktop: &str) -> Option<String> {
    let receipt = data.join("installed-mac");
    if !receipt.symlink_metadata().ok()?.is_file() {
        return None;
    }
    fs::read_to_string(receipt).ok()?.lines().find_map(|line| {
        let (host, command) = line.split_once(' ')?;
        (host == desktop).then(|| command.to_owned())
    })
}

pub(super) fn verify_cli(
    program: &Path,
    file: &File,
    data: &Path,
    shared: &Path,
    version: bool,
) -> Result<()> {
    const OPEN: &str = "Open BouBou in Applications to finish installation.";
    let home = data.parent().context(OPEN)?;
    let local = home.join("Applications/BouBou.app");
    let bundle = if local.try_exists()? {
        local
    } else {
        shared.join("BouBou.app")
    };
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
    let digest = sha256(File::open(host)?)?;
    ensure!(accepted_cli(data, &digest) == Some(sha256(file)?), OPEN);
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
        let verify =
            |file: &Path, version| verify_cli(file, &File::open(file)?, &data, &shared, version);
        let write = |file: &Path| -> Result<()> {
            fs::create_dir_all(file.parent().unwrap())?;
            fs::write(file, b"command")?;
            fs::write(file.with_file_name("BouBou"), b"host")?;
            Ok(())
        };
        write(&system)?;
        assert!(verify(&system, false).is_err());
        let command = sha256(&b"command"[..])?;
        let host = sha256(&b"host"[..])?;
        fs::write(data.join("installed-mac"), format!("{host} {command}"))?;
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
