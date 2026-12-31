//! Removes the data of the desktop app when it is uninstalled (#181 §3.9). It deletes only what
//! BouBou itself makes, by name, so everything else in the folder stays. Of a link it removes the
//! link, never what that leads to. Nothing here needs Windows, so every platform runs its tests.

use boubou_runtime::{
    models::cache::{ModelRemoval, installed_bytes},
    platform::files::{is_folder, ordinary},
};
use std::{
    fs::{self, File},
    io::{self, ErrorKind},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

/// Files that Setup leaves: its copies if it is cut off, its log and the last release offer.
const SETUP: &[&str] = &[
    "velopack-setup.exe",
    "BouBou-Setup.exe",
    "setup.log",
    "release.json",
    "release.lock",
    "update.exe",
    "update.target",
    "update.failed",
    "update.part",
    "updates.off",
    "update.lock",
];
/// The log and its old parts, newest first.
use boubou_game_link::LOG_FILES as LOGS;
/// A second process may still hold these files and `LINK_LOCK`.
const REPORTS: &str = "reports";
const GPU_CACHE: &str = "cuda-cache";
const LINK_LOCK: &str = "link.lock";
/// The locks of the desktop app itself.
const LOCKS: [&str; 2] = ["startup.lock", "desktop.lock"];

/// The size of the downloaded models that `remove` can keep.
pub(crate) fn models(data: &Path) -> u64 {
    if !is_folder(data).unwrap_or(false) {
        return 0;
    }
    installed_bytes(data)
}

/// Windows listeners share this handle only for reading, including on custom ports.
/// Hold the write handle through data cleanup. Clear the credentials and their lock last.
pub(crate) fn claim_service(data: &Path) -> io::Result<Option<File>> {
    let claim = || {
        let service = data.join("serve");
        if !is_folder(data)? || !is_folder(&service)? {
            return Ok(None);
        }
        let path = service.join("lock");
        let info = path.symlink_metadata()?;
        if !info.is_file() || !ordinary(&info) {
            return Ok(None);
        }
        File::options().write(true).open(path).map(Some)
    };
    match claim() {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        result => result,
    }
}

/// Removes the data in `data`, and returns what could not be deleted, usually because it is in
/// use. Tries again for `wait` in total. Ends `claim`, which holds the app's lock, before it
/// removes the locks.
pub(crate) fn remove(
    data: &Path,
    models: Option<ModelRemoval>,
    wait: Duration,
    claim: impl Sized,
    service_lock: Option<File>,
) -> Vec<PathBuf> {
    remove_with(data, models, wait, claim, service_lock, |path| {
        // On Windows the second one also removes a link to a folder.
        fs::remove_file(path).or_else(|_| fs::remove_dir(path))
    })
}

fn remove_with(
    data: &Path,
    models: Option<ModelRemoval>,
    wait: Duration,
    claim: impl Sized,
    service_lock: Option<File>,
    delete: impl Fn(&Path) -> io::Result<()>,
) -> Vec<PathBuf> {
    let mut sweep = Sweep {
        until: Instant::now() + wait,
        delete,
        left: Vec::new(),
    };
    if !is_folder(data).unwrap_or(false) {
        // Someone moved the folder and left a link. What it leads to is not ours to judge.
        sweep.left.extend(data.exists().then(|| data.to_owned()));
        return sweep.left;
    }
    sweep.clear(data, |name| SETUP.contains(&name));
    sweep.clear(&data.join("logs"), |name| LOGS.contains(&name));
    sweep.shared(data);

    if let Some(models) = models {
        loop {
            match models.remove() {
                Ok(()) => break,
                Err(_) if Instant::now() < sweep.until => thread::sleep(Duration::from_millis(100)),
                Err(_) => {
                    sweep.left.push(data.join("models"));
                    break;
                }
            }
        }
    }

    let service = data.join("serve");
    // A service that first appeared after the claim owns its own files.
    if sweep.enters(&service)
        && let Some(lock) = service_lock
    {
        let staged =
            |name: &str, files: &[&str]| files.contains(&name.strip_suffix(".new").unwrap_or(name));
        sweep.clear(&service.join("127.0.0.1"), |name| {
            name == "lock" || staged(name, &["key.der", "certificate.pem"])
        });
        sweep.clear(&service, |name| staged(name, &["key", "connection.json"]));
        drop(lock);
        sweep.clear(&service, |name| matches!(name, "lock" | "manual.lock"));
    }
    drop(claim);
    for name in LOCKS {
        sweep.remove(&data.join(name));
    }
    // It stays while anything is in it.
    let _ = fs::remove_dir(data);
    sweep.left
}

struct Sweep<D> {
    until: Instant,
    delete: D,
    left: Vec<PathBuf>,
}

impl<D: Fn(&Path) -> io::Result<()>> Sweep<D> {
    /// Removes a file, a link or a folder with its contents. One that is in use costs the others
    /// nothing.
    fn remove(&mut self, path: &Path) {
        if is_folder(path).unwrap_or(false) {
            let before = self.left.len();
            for item in items(path) {
                self.remove(&item);
            }
            if self.left.len() > before {
                return;
            }
        }
        loop {
            match (self.delete)(path) {
                Ok(()) => return,
                Err(error) if error.kind() == ErrorKind::NotFound => return,
                Err(_) if Instant::now() < self.until => thread::sleep(Duration::from_millis(100)),
                Err(_) => return self.left.push(path.to_owned()),
            }
        }
    }

    /// Whether this is a folder to look into. A link in its place goes.
    fn enters(&mut self, folder: &Path) -> bool {
        match folder.symlink_metadata() {
            Ok(info) if !ordinary(&info) => {
                self.remove(folder);
                false
            }
            Ok(info) => info.is_dir(),
            Err(_) => false,
        }
    }

    /// Removes the files that `ours` names in this folder, and the folder unless anything else is
    /// in it.
    fn clear(&mut self, folder: &Path, ours: impl Fn(&str) -> bool) {
        if !self.enters(folder) {
            return;
        }
        for item in files(folder).filter(|item| ours(name(item))) {
            self.remove(&item);
        }
        let _ = fs::remove_dir(folder);
    }

    /// Reports and the cache of the graphics driver. Keep them while another process holds the mailbox.
    fn shared(&mut self, data: &Path) {
        let lock = data.join(LINK_LOCK);
        let held = File::options().write(true).open(&lock);
        let free = match &held {
            Ok(lock) => lock.try_lock().is_ok(),
            Err(error) => error.kind() == ErrorKind::NotFound,
        };
        if !free {
            let shared = [REPORTS, GPU_CACHE].map(|name| data.join(name));
            (self.left).extend(shared.into_iter().filter(|path| path.exists()));
            return;
        }
        self.clear(&data.join(REPORTS), |name| {
            let time = name.strip_prefix("game-link-");
            time.and_then(|time| time.strip_suffix(".txt"))
                .is_some_and(|time| time.bytes().all(|byte| byte.is_ascii_digit()))
        });
        self.remove(&data.join(GPU_CACHE));
        drop(held);
        self.remove(&lock);
    }
}

/// The items of this folder that are no folders themselves.
fn files(folder: &Path) -> impl Iterator<Item = PathBuf> + use<> {
    items(folder).filter(|path| !is_folder(path).unwrap_or(false))
}

/// What is in this folder. Nothing if it is a link.
fn items(folder: &Path) -> impl Iterator<Item = PathBuf> + use<> {
    let list = is_folder(folder)
        .unwrap_or(false)
        .then(|| fs::read_dir(folder));
    let list = list.and_then(Result::ok).into_iter().flatten().flatten();
    list.map(|item| item.path())
}

/// Empty for a name that BouBou never gives.
fn name(path: &Path) -> &str {
    let name = path.file_name().and_then(|name| name.to_str());
    name.unwrap_or_default()
}

#[cfg(test)]
mod tests;
