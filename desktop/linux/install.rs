//! Trial the entire release before stopping the old owner. A relative symlink
//! is the commit point. The command, shortcut and service never name a version.
use super::{control, integration, inventory::Inventory};
use crate::{unix, unix_data, unix_path};
use anyhow::{Context, Result, ensure};
use boubou_desktop::install::VERSION;
use boubou_runtime::models::cache::account_root;
use std::{
    env,
    fs::{self, File},
    io::ErrorKind,
    os::unix::fs::{DirBuilderExt, MetadataExt, symlink},
    path::{Path, PathBuf},
};

const LAUNCHER: &str = "current/BouBou";

fn writer(home: &Path, create: bool) -> Result<(PathBuf, File)> {
    let mut base = home.to_owned();
    for part in [".local", "opt", "boubou", "releases"] {
        base.push(part);
        if create
            && let Err(e) = fs::DirBuilder::new().mode(0o700).create(&base)
            && e.kind() != ErrorKind::AlreadyExists
        {
            return Err(e.into());
        }
        let meta = base.symlink_metadata()?;
        ensure!(
            meta.is_dir() && meta.uid() == home.metadata()?.uid() && meta.mode() & 0o002 == 0,
            "Cannot use {} for BouBou.",
            base.display()
        );
    }
    base.pop();
    let guard = File::open(&base)?;
    // A returning host holds a shared gate only until its control
    // socket is ready. Allow that short handoff, but never queue writers.
    for _ in 0..10 {
        match guard.try_lock() {
            Ok(()) => return Ok((base, guard)),
            Err(fs::TryLockError::Error(error)) => return Err(error.into()),
            Err(fs::TryLockError::WouldBlock) => {
                guard.try_lock_shared().map_err(|_| unix::Busy)?;
                guard.unlock()?;
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
        }
    }
    Err(unix::Busy.into())
}

/// Only a name created by `activate` can identify a release. In particular,
/// neither repair nor uninstall follows a redirected current or previous.
fn selected(
    base: &Path,
    name: &str,
    repair: Option<&Inventory>,
) -> Result<Option<(PathBuf, Option<Inventory>)>> {
    let link = base.join(name);
    let target = match fs::read_link(&link) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        other => other.with_context(|| format!("Cannot replace {}", link.display()))?,
    };
    ensure!(
        target.parent() == Some(Path::new("releases")) && target.file_name().is_some(),
        "Unrecognized release path"
    );
    release(base.join(target), repair)
}

fn release(
    folder: PathBuf,
    repair: Option<&Inventory>,
) -> Result<Option<(PathBuf, Option<Inventory>)>> {
    let expected = folder.file_name().unwrap().as_encoded_bytes();
    ensure!(
        expected.len() == 70
            && expected[..64].iter().all(u8::is_ascii_hexdigit)
            && expected[64..].iter().all(u8::is_ascii_alphanumeric),
        "Unrecognized release name"
    );
    match folder.symlink_metadata() {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        meta => ensure!(meta?.is_dir(), "The release folder is a link."),
    }
    // Keep a damaged tree pinned, but never run or prune it without its inventory.
    let matches = |active: &Inventory| expected.starts_with(active.digest.as_bytes());
    let inventory = Inventory::read(&folder)
        .ok()
        .filter(matches)
        .or_else(|| repair.filter(|candidate| matches(candidate)).cloned());
    Ok(Some((folder, inventory)))
}

fn select(base: &Path, name: &str, folder: &Path) -> Result<()> {
    let scratch = tempfile::tempdir_in(base)?;
    let next = scratch.path().join("next");
    symlink(folder.strip_prefix(base)?, &next)?;
    fs::rename(next, base.join(name))?;
    File::open(base)?.sync_all()?;
    Ok(())
}

fn register(home: &Path, base: &Path, graphical: bool) -> Result<()> {
    let launcher = base.join("boubou");
    if let Err(e) = symlink(LAUNCHER, &launcher) {
        ensure!(
            fs::read_link(&launcher).is_ok_and(|link| link == Path::new(LAUNCHER)),
            "Cannot replace {}: {e}",
            launcher.display()
        );
    }
    integration::register(graphical)?;
    if let Err(error) = unix_path::register(home, &launcher, true) {
        eprintln!("{error}\nCommand: {}", launcher.display());
    }
    Ok(())
}

pub(super) fn activate(home: &Path, source: &Path, graphical: bool) -> Result<bool> {
    let (base, _writer) = writer(home, true)?;
    let candidate = Inventory::read(source)?;
    let installed = selected(&base, "current", Some(&candidate))?;
    ensure!(
        candidate.version.to_string() == VERSION,
        "The installer does not match its files."
    );
    if let Some((folder, Some(active))) = &installed {
        if active.version >= candidate.version && active.verify(folder).is_ok() {
            register(home, &base, graphical)?;
            prune(&base);
            return Ok(false);
        }
        ensure!(
            active.version <= candidate.version,
            "Repair needs a newer installer."
        );
    }
    let releases = base.join("releases");
    let stage = tempfile::Builder::new()
        .prefix(&candidate.digest)
        .rand_bytes(6)
        .tempdir_in(&releases)?;
    candidate.copy(source, stage.path())?;
    // The host and commands keep these directory locks even if one of
    // their executables disappears. A trial takes the same host lock.
    unix::reserve(stage.path())?;
    let inventory = stage.path().join("inventory.json");
    unix::authorize(&inventory)?;
    unix::run(&stage.path().join("BouBou"), "--setup-check")?;
    // Do not overwrite a foreign previous entry or drop a working backup.
    selected(&base, "previous", None)?;
    let mut pins = vec![unix::reserve(&releases)?];
    // All fallible staging is complete before the old API is asked to stop.
    unix::authorize(&inventory)?;
    let mut restart = false;
    let mut backup = false;
    if let Some((folder, active)) = &installed {
        let exe = folder.join("BouBou");
        match unix::reserve(folder) {
            Ok(idle) => pins.push(idle),
            Err(e) if e.is::<unix::Busy>() => {
                active
                    .as_ref()
                    .context(unix::Busy)?
                    .check_host(folder)
                    .map_err(|_| unix::Busy)?;
                unix::run(&exe, "--stop")?;
                restart = true;
                match unix::wait(folder) {
                    Ok(pin) => pins.push(pin),
                    Err(error) => {
                        drop((pins, _writer));
                        let _ = super::start_host(&base);
                        return Err(error);
                    }
                }
            }
            Err(e) => return Err(e),
        }
        backup = active
            .as_ref()
            .is_some_and(|files| files.verify(folder).is_ok());
    }
    // A busy refusal leaves the active program and login settings alone.
    // Until the atomic rename, even a crash can only select the old tree.
    let switch = || -> Result<()> {
        if backup && let Some((folder, _)) = &installed {
            select(&base, "previous", folder)?;
        }
        // Only expose shortcuts and the stable launcher after their target
        // is durable. Repeating setup repairs an interrupted registration.
        let folder = stage.keep();
        select(&base, "current", &folder)?;
        if let Err(e) = register(home, &base, graphical) {
            if let Some((old, _)) = &installed {
                select(&base, "current", old)?;
                retire(&folder, &candidate);
            }
            return Err(e);
        }
        Ok(())
    };
    if let Err(error) = switch() {
        drop((pins, _writer));
        if restart {
            let _ = super::start_host(&base);
        }
        return Err(error);
    }
    if !backup && let Some((old, Some(files))) = installed {
        // A repaired release can have missing or modified files. Only remove
        // those that still match their inventory. Never undo a committed switch.
        let _ = files.remove(&old);
    }
    drop(pins);
    prune(&base);
    Ok(restart)
}

// A crash between staging and activation can leave complete releases that
// neither link selects. Never follow a link or infer ownership from a name.
fn prune(base: &Path) {
    let Ok(_commands) = unix::reserve(&base.join("releases")) else {
        return;
    };
    let read = |name| selected(base, name, None).map(|release| release.map(|(path, _)| path));
    let (Ok(current), Ok(previous), Ok(entries)) = (
        read("current"),
        read("previous"),
        fs::read_dir(base.join("releases")),
    ) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if Some(&path) != current.as_ref()
            && Some(&path) != previous.as_ref()
            && let Ok(Some((folder, Some(files)))) = release(path, None)
        {
            retire(&folder, &files);
        }
    }
}

fn retire(folder: &Path, files: &Inventory) {
    if let Ok(_desktop) = unix::reserve(folder) {
        let _ = files.remove(folder);
    }
}

pub(super) fn uninstall(keep: bool, panel: &mut Option<File>) -> Result<()> {
    let home = unix::home()?;
    let (base, _writer) = writer(&home, false)?;
    let (folder, inventory) =
        selected(&base, "current", None)?.context("BouBou is not installed.")?;
    let app = folder.join("BouBou");
    ensure!(
        app.canonicalize()? == env::current_exe()?,
        "Open the installed BouBou to uninstall."
    );
    let commands = unix::reserve(&base.join("releases"))?;
    let previous = selected(&base, "previous", None).ok().flatten();
    let data = account_root()?;
    let removal = unix_data::reserve(&data, keep)?;
    control::stop()?;
    // No more panel exchanges after the host exits. A subsequent failure
    // must reach the user directly, even if a manual service is still busy.
    drop(panel.take());
    let _app = unix::wait(&folder)?;
    unix_data::after_claim(&data, removal, || Ok(true))?;
    integration::unregister()?;
    let command = base.join("boubou");
    let path_result = unix_path::unregister(&home, &command);
    if fs::read_link(&command).is_ok_and(|link| link == Path::new(LAUNCHER)) {
        fs::remove_file(command)?;
    }
    if previous.is_some() {
        fs::remove_file(base.join("previous"))?;
    }
    fs::remove_file(base.join("current"))?;
    File::open(&base)?.sync_all()?;
    if let Some(files) = inventory {
        files.remove(&folder)?;
    }
    drop(commands);
    prune(&base);
    let _ = fs::remove_dir(base.join("releases"));
    let _ = fs::remove_dir(base);
    Ok(path_result?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupted_staging_is_reclaimed_only_after_the_last_reader() -> Result<()> {
        use boubou_runtime::sha256;
        let home = tempfile::tempdir()?;
        let (base, _writer) = writer(home.path(), true)?;
        let digest = sha256(&b"x"[..])?;
        let bytes = serde_json::to_vec(&serde_json::json!({
            "version":"1.0.0", "files":{"BouBou":digest, "boubou-cli":digest}
        }))?;
        let folder = base
            .join("releases")
            .join(format!("{}ABC123", sha256(&bytes[..])?));
        fs::create_dir(&folder)?;
        fs::write(folder.join("inventory.json"), bytes)?;
        for name in ["BouBou", "boubou-cli", "mine"] {
            fs::write(folder.join(name), b"x")?;
        }
        let app = folder.join("BouBou");
        select(&base, "previous", &folder)?;
        prune(&base);
        assert!(app.exists());
        fs::remove_file(base.join("previous"))?;
        let pin = File::open(&folder)?;
        pin.try_lock_shared()?;
        prune(&base);
        assert!(app.exists());
        pin.unlock()?;
        prune(&base);
        assert!(!app.exists());
        assert_eq!(fs::read(folder.join("mine"))?, b"x");
        Ok(())
    }

    #[test]
    fn a_missing_or_truncated_inventory_still_identifies_the_tree_to_exclude() -> Result<()> {
        let home = tempfile::tempdir()?;
        let (base, _writer) = writer(home.path(), true)?;
        let folder = base
            .join("releases")
            .join(format!("{}ABC123", "a".repeat(64)));
        fs::create_dir(&folder)?;
        select(&base, "current", &folder)?;
        let program = folder.join("BouBou");
        fs::write(&program, b"old")?;
        let reader = File::open(&folder)?;
        reader.try_lock_shared()?;
        for contents in [None, Some(b"{".as_slice())] {
            if let Some(bytes) = contents {
                fs::write(folder.join("inventory.json"), bytes)?;
            }
            let (path, inventory) = selected(&base, "current", None)?.unwrap();
            assert_eq!(path, folder);
            assert!(inventory.is_none());
            assert!(unix::reserve(&path).unwrap_err().is::<unix::Busy>());
        }
        select(&base, "current", &base.join("releases/unknown"))?;
        assert!(selected(&base, "current", None).is_err());
        Ok(())
    }

    #[test]
    fn only_the_account_writer_can_switch_and_a_foreign_target_is_never_a_release() -> Result<()> {
        let home = tempfile::tempdir()?;
        let (base, owner) = writer(home.path(), true)?;
        assert!(writer(home.path(), false).unwrap_err().is::<unix::Busy>());
        let root = base.join("releases");
        let missing = root.join(format!("{}abcdef", "0".repeat(64)));
        select(&base, "current", &missing)?;
        assert!(selected(&base, "current", None)?.is_none());
        let foreign = home.path().join("mine");
        fs::create_dir(&foreign)?;
        fs::write(foreign.join("proof"), "keep")?;
        symlink(&foreign, &missing)?;
        assert!(selected(&base, "current", None).is_err());
        symlink("../mine", base.join("previous"))?;
        assert!(selected(&base, "previous", None).is_err());
        // A parallel test's child can retain either descriptor until exec.
        owner.unlock()?;
        let launching = File::open(&base)?;
        launching.try_lock_shared()?;
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(40));
            launching.unlock()
        });
        let _next = writer(home.path(), false)?;
        release.join().unwrap()?;
        assert_eq!(fs::read(foreign.join("proof"))?, b"keep");
        Ok(())
    }
}
