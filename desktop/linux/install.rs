//! Trial the entire release before stopping the old owner. A relative symlink
//! is the commit point. The command, shortcut and service never name a version.
use super::{control, integration, inventory::Inventory};
use crate::{unix, unix_data, unix_path};
use anyhow::{Context, Result, ensure};
use boubou_desktop::install::{VERSION, authorize};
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
    let folder = base.join(target);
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
    // Require the same executable locking for a first install as a
    // future repair. Some network mounts support only shared read locks.
    unix::reserve(&stage.path().join("boubou-cli"))?;
    let inventory = stage.path().join("inventory.json");
    authorize(&inventory).context(unix::VERIFY)?;
    unix::run(&stage.path().join("BouBou"), "--setup-check")?;
    let previous = selected(&base, "previous", None).ok().flatten();
    let mut pins = Vec::new();
    if let Some((folder, _)) = &installed {
        let cli = folder.join("boubou-cli");
        if cli.try_exists()? {
            pins.push(unix::reserve(&cli)?);
        }
    }
    // All fallible staging is complete before the old API is asked to stop.
    authorize(&inventory).context(unix::VERIFY)?;
    let mut restart = false;
    let mut backup = false;
    if let Some((folder, active)) = &installed {
        let exe = folder.join("BouBou");
        if exe.try_exists()? {
            match unix::reserve(&exe) {
                Ok(idle) => pins.push(idle),
                Err(e) if e.is::<unix::Busy>() => {
                    active.as_ref().context(unix::Busy)?.check_host(folder)?;
                    unix::run(&exe, "--stop")?;
                    restart = true;
                    match unix::wait(&exe) {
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
        }
        backup = active
            .as_ref()
            .is_some_and(|files| files.verify(folder).is_ok())
            && (previous.is_some() || base.join("previous").symlink_metadata().is_err());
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
    if backup
        && let Some((old, Some(files))) = previous
        && installed.as_ref().is_none_or(|(path, _)| *path != old)
    {
        retire(&old, &files);
    }
    if !backup && let Some((old, Some(files))) = installed {
        // A repaired release can have missing or modified files. Only remove
        // those that still match their inventory. Never undo a committed switch.
        let _ = files.remove(&old);
    }
    Ok(restart)
}

fn retire(folder: &Path, files: &Inventory) {
    if let (Ok(_cli), Ok(_desktop)) = (
        unix::reserve(&folder.join("boubou-cli")),
        unix::reserve(&folder.join("BouBou")),
    ) {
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
    let cli = folder.join("boubou-cli");
    let _cli = cli.try_exists()?.then(|| unix::reserve(&cli)).transpose()?;
    let previous = selected(&base, "previous", None).ok().flatten();
    let data = account_root()?;
    let _manual = boubou_server::reserve_removal(&data).map_err(|_| unix::Busy)?;
    control::stop()?;
    // No more panel exchanges after the host exits. A subsequent failure
    // must reach the user directly, even if a manual service is still busy.
    drop(panel.take());
    let _app = unix::wait(&app)?;
    unix_data::remove(&data, keep)?;
    integration::unregister()?;
    let command = base.join("boubou");
    let path_result = unix_path::unregister(&home, &command);
    if fs::read_link(&command).is_ok_and(|link| link == Path::new(LAUNCHER)) {
        fs::remove_file(command)?;
    }
    if let Some((old, files)) = previous {
        fs::remove_file(base.join("previous"))?;
        if old != folder
            && let Some(files) = files
        {
            retire(&old, &files);
        }
    }
    fs::remove_file(base.join("current"))?;
    File::open(&base)?.sync_all()?;
    if let Some(files) = inventory {
        files.remove(&folder)?;
    }
    let _ = fs::remove_dir(base.join("releases"));
    let _ = fs::remove_dir(base);
    Ok(path_result?)
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let reader = File::open(&program)?;
        reader.try_lock_shared()?;
        for contents in [None, Some(b"{".as_slice())] {
            if let Some(bytes) = contents {
                fs::write(folder.join("inventory.json"), bytes)?;
            }
            let (path, inventory) = selected(&base, "current", None)?.unwrap();
            assert_eq!(path, folder);
            assert!(inventory.is_none());
            assert!(
                unix::reserve(&path.join("BouBou"))
                    .unwrap_err()
                    .is::<unix::Busy>()
            );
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
        drop(owner);
        let launching = File::open(&base)?;
        launching.try_lock_shared()?;
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(40));
            drop(launching);
        });
        let _next = writer(home.path(), false)?;
        release.join().unwrap();
        assert_eq!(fs::read(foreign.join("proof"))?, b"keep");
        Ok(())
    }
}
