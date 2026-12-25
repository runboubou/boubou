//! Repair the selected, pinned decision package outside the base T1 tree.
use super::{
    NoSpace,
    download::{Item, Transfer, lock, work_file},
    matches_file, open,
};
use crate::windows::decision::Package;
use anyhow::{Result, ensure};
use std::{
    fs::{self, File},
    io::{ErrorKind, Seek},
    path::{Path, PathBuf},
    time::Duration,
};

/// The extension of a staging folder, its lock, and what is added to the name of a replaced file.
pub(in crate::windows) const STAGING: &str = "download";
pub(in crate::windows) const LOCK: &str = "lock";
pub(in crate::windows) const BAD: &str = ".bad";

/// Each revision has its own folder in `home`. An uninstall finds them all by this.
pub(in crate::windows) fn folder(home: &Path, revision: &str) -> PathBuf {
    home.join(revision)
}

/// Keeps partial and quarantined files outside the exact installation in `root`.
pub(in crate::windows) fn staging(root: &Path) -> PathBuf {
    root.with_added_extension(STAGING)
}

fn present(path: &Path) -> Result<bool> {
    match path.symlink_metadata() {
        Ok(info) => {
            ensure!(super::ordinary(&info) && info.is_file());
            Ok(true)
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn install(
    root: &Path,
    package: &Package,
    check: &dyn Fn() -> Result<()>,
    progress: &dyn Fn(u64, u64),
    url: impl Fn(&str, &str) -> String,
    stall: Duration,
) -> Result<()> {
    check()?;
    #[cfg(windows)]
    super::local(root)?;
    let mut buffer = vec![0; 1024 * 1024];
    let mut pending = Vec::new();
    let mut total = 0;
    for item in &package.files {
        check()?;
        let path = root.join(&item.path);
        if present(&path)?
            && matches_file(open(&path)?, item.size, &item.sha256, &mut buffer, check)?
        {
            continue;
        }
        total += item.size;
        pending.push(item);
    }
    if pending.is_empty() {
        return Ok(());
    }
    let staging = staging(root);
    match fs::create_dir(&staging) {
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
        result => result?,
    }
    #[cfg(windows)]
    super::local(&staging)?;
    let _lock = lock(&staging.join(LOCK), "Another transfer is still stopping.")?;

    // What an earlier job left behind counts as received.
    let mut received = 0;
    for item in &pending {
        check()?;
        let length = work_file(&staging.join(&item.path))?.metadata()?.len();
        received += length.min(item.size);
    }
    let lacking = (total - received).saturating_sub(fs2::available_space(root)?);
    ensure!(lacking == 0, NoSpace(lacking));
    progress(received, total);
    // All files share the new tries of one transfer.
    let mut transfer = Transfer::new(&staging, check, stall)?;
    for item in pending {
        check()?;
        let source = staging.join(&item.path);
        let target = root.join(&item.path);
        let mut part = work_file(&source)?;
        // The transfer itself reports the bytes of this file.
        received -= part.metadata()?.len().min(item.size);
        let mut valid = |part: &mut File| {
            part.rewind()?;
            matches_file(
                part.try_clone()?,
                item.size,
                &item.sha256,
                &mut buffer,
                check,
            )
        };
        let wanted = Item {
            url: url(&package.revision, &item.path),
            name: &item.path,
            size: item.size,
            range: 0..item.size,
        };
        let report = |bytes| progress(received + bytes, total);
        ensure!(
            transfer.obtain(&wanted, &mut part, total - received, &mut valid, &report)?,
            "The downloaded decision file failed verification."
        );
        drop(part);
        check()?;
        #[cfg(windows)]
        {
            super::local(root)?;
            super::local(&staging)?;
        }
        if present(&target)? {
            fs::rename(&target, staging.join(format!("{}{BAD}", item.path)))?;
        }
        fs::rename(&source, target)?;
        received += item.size;
    }
    Ok(())
}
