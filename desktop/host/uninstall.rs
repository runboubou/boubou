//! Removes the data of the desktop app when it is uninstalled (#181 §3.9). It deletes only what
//! BouBou itself makes, by name, so everything else in the folder stays. Of a link it removes the
//! link, never what that leads to. Nothing here needs Windows, so every platform runs its tests.

use super::verify::{
    CHECKED,
    download::VALIDATOR,
    install::{INDEX, RUNNER, is_folder, is_piece},
    ordinary,
    prepare::{BAD, LOCK, STAGING},
};
use std::{
    fs::{self, File},
    io::{self, ErrorKind},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

const RELEASES: &str = "runner";
/// The home of the action model, with a folder for each revision.
pub(crate) const DECISION: &str = "decision";
/// Every file name that any revision has had. An update leaves older revisions on the disk, so a
/// name stays here when a new revision drops it.
const DECISION_FILES: [&str; 9] = [
    "LICENSE",
    "NOTICE",
    "README.md",
    "boubou.json",
    "config.json",
    "decider_config.json",
    "model.safetensors",
    "tokenizer.json",
    "tokenizer_config.json",
];
/// The programs in an installed release. All else in it is models and what belongs to them.
const PROGRAMS: [&str; 2] = [PYTHON, SERVER];
const PYTHON: &str = "py";
const SERVER: &str = "llm";
/// The license texts of the release, in `PYTHON`. Models that stay keep theirs.
const LICENSES: &str = "licenses";
/// What Setup leaves if it is cut off, and its log.
const SETUP: [&str; 5] = [
    "previous",
    "old",
    "velopack-setup.exe",
    "BouBou-Setup.exe",
    "setup.log",
];
/// The log and its old parts, newest first.
pub(super) const LOGS: [&str; 3] = ["boubou.log", "boubou.1.log", "boubou.2.log"];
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
    let runners = releases(&data.join(RELEASES)).map(|release| release_models(&release));
    size_of_all(decision_files(&data.join(DECISION))) + runners.sum::<u64>()
}

/// While a release is installed again or repaired, its models are in the `.partial` folder.
fn release_models(release: &Path) -> u64 {
    size_of_all(items(&release.join(RUNNER)).filter(|path| {
        let name = path.file_name().unwrap_or_default();
        name != CHECKED && PROGRAMS.iter().all(|program| name != *program)
    }))
}

/// Removes the data in `data`, and returns what could not be deleted, usually because it is in
/// use. Tries again for `wait` in total. Ends `claim`, which holds the app's lock, before it
/// removes the locks.
pub(crate) fn remove(
    data: &Path,
    keep_models: bool,
    wait: Duration,
    claim: impl Sized,
) -> Vec<PathBuf> {
    remove_with(data, keep_models, wait, claim, |path| {
        // On Windows the second one also removes a link to a folder.
        fs::remove_file(path).or_else(|_| fs::remove_dir(path))
    })
}

fn remove_with(
    data: &Path,
    keep_models: bool,
    wait: Duration,
    claim: impl Sized,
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
    let keep_models = keep_models && models(data) > 0;
    for name in SETUP {
        sweep.remove(&data.join(name));
    }
    sweep.clear(data, |name| name == "api-key");
    sweep.clear(&data.join("logs"), |name| LOGS.contains(&name));
    sweep.shared(data);

    let home = data.join(RELEASES);
    if sweep.enters(&home) {
        for release in releases(&home) {
            sweep.release(&release, keep_models && release_models(&release) > 0);
        }
        sweep.clear(&home, |name| ["lock", "tested"].contains(&name));
    }
    let home = data.join(DECISION);
    if sweep.enters(&home) {
        for folder in revisions(&home) {
            if is_staging(&folder) {
                sweep.clear(&folder, |name| {
                    let stem = [VALIDATOR, BAD]
                        .iter()
                        .find_map(|end| name.strip_suffix(end));
                    name == LOCK || DECISION_FILES.contains(&stem.unwrap_or(name))
                });
            } else {
                sweep.clear(&folder, |name| {
                    !keep_models && DECISION_FILES.contains(&name)
                });
            }
        }
        let _ = fs::remove_dir(home);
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

    /// A release with its index, or only its programs. The next installation takes the models from
    /// what stays, after it has checked them against its own index.
    fn release(&mut self, release: &Path, keep_models: bool) {
        if !self.enters(release) {
            return;
        }
        let runner = release.join(RUNNER);
        if !keep_models {
            self.remove(&runner);
            self.clear(release, |name| name == INDEX || is_piece(name));
            return;
        }
        self.clear(release, is_piece);
        // Without the last one, the next installation hashes the models that stay.
        for name in [SERVER, CHECKED] {
            self.remove(&runner.join(name));
        }
        let python = runner.join(PYTHON);
        if self.enters(&python) {
            for item in items(&python).filter(|item| name(item) != LICENSES) {
                self.remove(&item);
            }
            self.enters(&python.join(LICENSES));
            let _ = fs::remove_dir(python);
        }
    }
}

/// The folders in the runner's home that are named like those of `install`.
fn releases(home: &Path) -> impl Iterator<Item = PathBuf> + use<> {
    items(home).filter(|path| {
        let id = name(path);
        let id = id.strip_suffix(".partial").unwrap_or(id);
        is_hex(id, 16)
    })
}

/// The folders in the home of the action model that are named after a revision, which is a Git
/// commit, and those of their downloads.
fn revisions(home: &Path) -> impl Iterator<Item = PathBuf> + use<> {
    items(home).filter(|path| {
        let id = path.file_stem().and_then(|id| id.to_str());
        id.is_some_and(|id| is_hex(id, 40)) && (path.extension().is_none() || is_staging(path))
    })
}

fn is_staging(folder: &Path) -> bool {
    folder.extension().is_some_and(|end| end == STAGING)
}

/// The installed files of every revision.
fn decision_files(home: &Path) -> impl Iterator<Item = PathBuf> + use<> {
    let installed = revisions(home).filter(|folder| !is_staging(folder));
    let all = installed.flat_map(|folder| files(&folder));
    all.filter(|path| DECISION_FILES.contains(&name(path)))
}

fn is_hex(id: &str, length: usize) -> bool {
    id.len() == length && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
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

fn size_of_all(paths: impl Iterator<Item = PathBuf>) -> u64 {
    let size = |path: PathBuf| match path.symlink_metadata() {
        Ok(info) if info.is_file() => info.len(),
        _ => size_of_all(items(&path)),
    };
    paths.map(size).sum()
}

#[cfg(test)]
mod tests;
