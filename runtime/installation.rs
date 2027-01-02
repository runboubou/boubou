//! An installer has to exclude independent commands before it asks an idle
//! desktop to leave. The last worker keeps its parent's admission alive.
use std::{env, fs::File, io, path::Path, sync::OnceLock};

#[cfg(target_os = "macos")]
mod mac;
#[cfg(target_os = "macos")]
pub use mac::{accepted_cli, receipt, selected_app, verified};

static PIN: OnceLock<File> = OnceLock::new();

pub(crate) fn pin() -> Option<&'static File> {
    PIN.get()
}

/// Only the installed command lives alongside a replaceable Desktop.
pub fn pin_cli() -> io::Result<()> {
    // CreateProcess can preserve the casing supplied by the caller.
    let path = env::current_exe()?.canonicalize()?;
    #[cfg(windows)]
    const NAME: &str = "boubou-cli.exe";
    #[cfg(unix)]
    const NAME: &str = "boubou-cli";
    if !path.ends_with(NAME) {
        return Ok(());
    }
    #[cfg(unix)]
    return pin_program(&path);
    #[cfg(windows)]
    {
        let local = dirs::data_local_dir().ok_or(io::ErrorKind::NotFound)?;
        let guard = admit(&local.join("BouBou"))?;
        let expected = local.join(r"BouBouApp\current\boubou-cli.exe");
        if expected.canonicalize()? != path {
            return Err(io::Error::other(
                "The installed command changed. Open BouBou again.",
            ));
        }
        let _ = PIN.set(guard);
        Ok(())
    }
}

/// A read-only pin also works for a Mac bundle shared with accounts
/// that cannot modify Applications.
#[cfg(unix)]
pub fn pin_program(program: &Path) -> io::Result<()> {
    let _ = PIN.set(pin_reader(program)?);
    Ok(())
}

/// A temporary pin for a Linux panel or a Mac host during startup.
/// Only a verified host needs to pass the pin to its workers.
#[cfg(unix)]
pub fn pin_reader(program: &Path) -> io::Result<File> {
    #[cfg(target_os = "macos")]
    let path = if program.ends_with("boubou-cli") {
        program.parent().ok_or(io::ErrorKind::InvalidInput)?
    } else {
        program
    };
    // A removed executable must not take its live pin with it. Commands
    // exclude every switch. A Linux host pins just its own release.
    #[cfg(target_os = "linux")]
    let path = if let Some(folder) = program.parent()
        && let Some(releases) = folder.parent()
        && releases.ends_with(".local/opt/boubou/releases")
    {
        if program.ends_with("boubou-cli") {
            releases
        } else {
            folder
        }
    } else {
        program
    };
    let file = File::open(path)?;
    file.try_lock_shared()?;
    same_file(path, &file)?;
    #[cfg(target_os = "macos")]
    {
        if program.ends_with("boubou-cli") {
            let command = File::open(program)?;
            mac::running(&command)?;
            mac::verify_cli(
                program,
                &command,
                &crate::models::cache::account_root().map_err(io::Error::other)?,
                Path::new("/Applications"),
                env::args_os().skip(1).eq(["--version"]),
                mac::approve,
            )
            .map_err(io::Error::other)?;
        } else {
            mac::running(&file)?;
        }
    }
    #[cfg(target_os = "linux")]
    verify_linux(program, true).map_err(io::Error::other)?;
    Ok(file)
}

/// An installed program must still belong to the selected release *after*
/// pinning it. A delayed exec must not join the store from the backup tree.
/// The private trial can verify workers in the staged, unselected tree.
#[cfg(target_os = "linux")]
pub(crate) fn verify_linux(program: &Path, selected: bool) -> anyhow::Result<()> {
    use anyhow::{Context, ensure};
    use std::fs;
    let Some(base) = program
        .ancestors()
        .nth(3)
        .filter(|base| base.ends_with(".local/opt/boubou"))
    else {
        return Ok(());
    };
    let folder = program.parent().unwrap();
    ensure!(
        folder.parent() == Some(base.join("releases").as_path()),
        "Invalid release path."
    );
    if selected {
        ensure!(
            base.join("current").canonicalize()? == folder,
            "BouBou changed during startup. Try again."
        );
    }
    let receipt = folder.join("inventory.json");
    ensure!(
        receipt.symlink_metadata()?.is_file(),
        "Missing BouBou inventory."
    );
    let bytes = fs::read(receipt)?;
    let hash = crate::sha256(&bytes[..])?;
    ensure!(
        folder
            .file_name()
            .unwrap()
            .as_encoded_bytes()
            .starts_with(hash.as_bytes()),
        "The BouBou inventory changed."
    );
    let inventory: serde_json::Value = serde_json::from_slice(&bytes)?;
    ensure!(
        inventory["version"] == env!("CARGO_PKG_VERSION"),
        "Mixed BouBou versions."
    );
    let verify = |name: &str| -> anyhow::Result<()> {
        let path = folder.join(name);
        ensure!(
            path.symlink_metadata()?.is_file()
                && inventory["files"][name] == crate::sha256(File::open(path)?)?,
            "{name} does not match this build."
        );
        Ok(())
    };
    let name = program
        .file_name()
        .and_then(|s| s.to_str())
        .context("Invalid program name.")?;
    verify(name)?;
    if name == "boubou-onnx" {
        ensure!(
            folder.join("lib").symlink_metadata()?.is_dir(),
            "Invalid runtime folder."
        );
        verify("lib/libonnxruntime.so.1")?;
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn same_file(path: &Path, file: &File) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let at_path = path.symlink_metadata()?;
    let held = file.metadata()?;
    let allowed = held.is_file() || held.is_dir();
    if !allowed || held.dev() != at_path.dev() || held.ino() != at_path.ino() {
        return Err(io::Error::other(
            "BouBou changed during startup. Try again.",
        ));
    }
    Ok(())
}

#[cfg(unix)]
pub fn reserve(program: &Path) -> io::Result<File> {
    let file = File::open(program)?;
    file.try_lock()?;
    same_file(program, &file)?;
    Ok(file)
}

/// The command lock lives beside the installation under the Windows
/// known folder, even for a terminal that overrides LOCALAPPDATA for data.
/// A nonempty lock records a switch that has not committed.
#[cfg(windows)]
pub fn admit(data: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ};
    crate::platform::files::local(data).map_err(io::Error::other)?;
    let guard = File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(data.join("command.lock"))?;
    check_lock(&guard)?;
    if guard.metadata()?.len() != 0 {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "Open BouBou to finish the installation.",
        ));
    }
    Ok(guard)
}

/// The file remains outside Velopack's replaceable tree. Windows sharing
/// restrictions survive handle inheritance, unlike a byte-range lock.
#[cfg(windows)]
pub fn reserve(data: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
    std::fs::create_dir_all(data)?;
    crate::platform::files::local(data).map_err(io::Error::other)?;
    use windows_sys::Win32::{
        Foundation::{GENERIC_READ, GENERIC_WRITE},
        Storage::FileSystem::DELETE,
    };
    let file = File::options()
        .read(true)
        .write(true)
        .access_mode(GENERIC_READ | GENERIC_WRITE | DELETE)
        .create(true)
        .truncate(false)
        .share_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(data.join("command.lock"))?;
    check_lock(&file)?;
    Ok(file)
}

/// The handle is passed to Velopack. No launch can recreate the guard
/// before the last process has actually closed it.
#[cfg(windows)]
pub fn remove_on_close(file: &File) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_DISPOSITION_INFO, FileDispositionInfo, SetFileInformationByHandle,
    };
    let info = FILE_DISPOSITION_INFO { DeleteFile: true };
    // SAFETY: the handle was opened for deletion and the buffer stays valid.
    if unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfo,
            (&raw const info).cast(),
            size_of_val(&info) as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(windows)]
fn check_lock(file: &File) -> io::Result<()> {
    let meta = file.metadata()?;
    if !meta.is_file() || !crate::platform::files::ordinary(&meta) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(())
}

/// Keep a host or installer trial's reservation through the last worker.
pub fn pin_desktop(owner: &File) -> io::Result<()> {
    let _ = PIN.set(owner.try_clone()?);
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    #[cfg(target_os = "linux")]
    #[test]
    fn an_old_command_and_a_modified_worker_cannot_join_the_active_release() -> anyhow::Result<()> {
        use std::{fs, os::unix::fs::symlink};
        let temp = tempfile::tempdir()?;
        let base = temp.path().join(".local/opt/boubou");
        let bytes = serde_json::to_vec(&serde_json::json!({
            "version":env!("CARGO_PKG_VERSION"),
            "files":{"boubou-cli":crate::sha256(&b"ok"[..])?,"boubou-llama":crate::sha256(&b"ok"[..])?}
        }))?;
        let folder = base.join("releases").join(crate::sha256(&bytes[..])?);
        fs::create_dir_all(&folder)?;
        fs::write(folder.join("inventory.json"), bytes)?;
        let cli = folder.join("boubou-cli");
        fs::write(&cli, b"ok")?;
        let worker = folder.join("boubou-llama");
        fs::write(&worker, b"ok")?;
        verify_linux(&worker, false)?;
        symlink(&folder, base.join("current"))?;
        verify_linux(&cli, true)?;
        fs::write(&worker, b"changed")?;
        assert!(verify_linux(&worker, false).is_err());
        fs::remove_file(base.join("current"))?;
        symlink(&base, base.join("current"))?;
        assert!(verify_linux(&cli, true).is_err());
        Ok(())
    }

    #[test]
    fn the_last_descendant_excludes_a_switch_and_an_old_pin_cannot_admit_a_new_path()
    -> io::Result<()> {
        if crate::test_support::passed_alone() {
            return Ok(());
        }
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("boubou-cli");
        let reader = File::create(&path)?;
        reader.try_lock_shared()?;
        let worker = reader.try_clone()?;
        drop(reader);
        assert!(reserve(&path).is_err());
        drop(worker);
        let writer = reserve(&path)?;
        assert!(File::open(&path)?.try_lock_shared().is_err());
        let next = temp.path().join("next");
        File::create(&next)?;
        std::fs::rename(next, &path)?;
        assert!(same_file(&path, &writer).is_err());
        Ok(())
    }
}
