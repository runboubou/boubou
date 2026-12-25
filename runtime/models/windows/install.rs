//! Download, repair and switch in the complete T1 runner that a pinned index describes.
//!
//! The app's folder holds one folder for each release, named after its index. While that folder is
//! prepared, its name ends in `.partial`, and the next call continues after a crash. The complete
//! runner gets its final name in one step. While a damaged one is repaired, that name can still
//! hold remains of it, so only [`install`] tells whether a release is complete.
use super::{
    Entry, Listed, MAX_INDEX, NoSpace, Tree, copy_matching, digest,
    download::{Item, STALL, Transfer, explain, lock, pause, retries, work_file},
    expected, hash_each, hex, matches_file, open, ordinary, read_index, runner_until,
};
use anyhow::{Context, Result, ensure};
use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs::{self, File},
    io::{self, ErrorKind, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::Mutex,
};

/// The runner in the folder that [`install`] returns.
pub const RUNNER: &str = "runner";
/// Its index in the same folder.
pub const INDEX: &str = "index.json";

/// The most that one request fetches, unless one file alone is larger. Only this much of the
/// archive lies on the drive at a time.
const BATCH: u64 = 64 << 20;

const FOREIGN: &str = "The runner's folder is not one that BouBou made.";

type Check<'a> = &'a (dyn Fn() -> Result<()> + Sync);

/// The pair that `build_archive.py` writes. Its server must support byte ranges.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Release<'a> {
    pub archive_url: &'a str,
    pub index_url: &'a str,
    pub index_size: u64,
    /// In lower case. Everything else is checked against this index.
    pub index_sha256: &'a str,
}

/// The runner that this build downloads, if all four are set.
pub const RELEASE: Option<Release<'static>> = match Release::read(
    option_env!("BOUBOU_WINDOWS_RUNNER_ARCHIVE_URL"),
    option_env!("BOUBOU_WINDOWS_RUNNER_INDEX_URL"),
    option_env!("BOUBOU_WINDOWS_RUNNER_INDEX_SIZE"),
    option_env!("BOUBOU_WINDOWS_RUNNER_INDEX_SHA256"),
) {
    Ok(release) => release,
    Err(wrong) => panic!("{}", wrong),
};

impl<'a> Release<'a> {
    /// Reads the four values of a build, which may set all or none. An empty one counts as not set.
    /// Constant, so a wrong value ends the build.
    pub const fn read(
        archive_url: Option<&'a str>,
        index_url: Option<&'a str>,
        index_size: Option<&str>,
        index_sha256: Option<&'a str>,
    ) -> Result<Option<Self>, &'static str> {
        const fn value(value: Option<&str>) -> &str {
            match value {
                Some(value) => value,
                None => "",
            }
        }
        let (archive_url, index_url) = (value(archive_url), value(index_url));
        let (index_size, index_sha256) = (value(index_size), value(index_sha256));
        if archive_url.is_empty()
            && index_url.is_empty()
            && index_size.is_empty()
            && index_sha256.is_empty()
        {
            return Ok(None);
        }
        if !web(archive_url) || !web(index_url) {
            return Err("The runner's archive and index need https addresses.");
        }
        let index_size = match u64::from_str_radix(index_size, 10) {
            Ok(size) if size > 0 && size <= MAX_INDEX => size,
            _ => return Err("The size of the runner's index is wrong."),
        };
        if !lower_digest(index_sha256) {
            return Err("The digest of the runner's index must be a SHA-256 in lower case.");
        }
        Ok(Some(Self {
            archive_url,
            index_url,
            index_size,
            index_sha256,
        }))
    }

    /// Local component source. The release pin comes from this build, never from the directory.
    pub fn files(&self, home: &Path) -> (PathBuf, PathBuf, String) {
        let folder = self.folder(home);
        (
            folder.join(RUNNER),
            folder.join(INDEX),
            self.index_sha256.into(),
        )
    }

    pub fn folder(&self, home: &Path) -> PathBuf {
        // Python and its packages need short paths.
        home.join(&self.index_sha256[..16])
    }
}

/// An https address. A debug build also takes http, for a server on this machine.
const fn web(url: &str) -> bool {
    const fn starts(text: &[u8], start: &[u8]) -> bool {
        let mut at = 0;
        while at < start.len() {
            if at >= text.len() || text[at] != start[at] {
                return false;
            }
            at += 1;
        }
        text.len() > start.len()
    }
    let url = url.as_bytes();
    let mut at = 0;
    while at < url.len() {
        if !url[at].is_ascii_graphic() {
            return false;
        }
        at += 1;
    }
    starts(url, b"https://") || cfg!(debug_assertions) && starts(url, b"http://")
}

const fn lower_digest(text: &str) -> bool {
    let text = text.as_bytes();
    let mut at = 0;
    while at < text.len() {
        if !matches!(text[at], b'0'..=b'9' | b'a'..=b'f') {
            return false;
        }
        at += 1;
    }
    text.len() == 64
}

/// A component may share the desktop's installed files, but never race a repair.
/// An explicitly supplied standalone runner outside the release layout has no setup lock.
#[cfg(any(windows, test))]
pub(crate) fn hold(root: &Path, pin: &str) -> Result<Option<File>> {
    let Some(folder) = root.parent() else {
        return Ok(None);
    };
    if root.file_name() != Some(RUNNER.as_ref())
        || folder.file_name().and_then(|s| s.to_str()) != pin.get(..16)
    {
        return Ok(None);
    }
    let home = folder.parent().context("Missing installation directory.")?;
    #[cfg(windows)]
    super::local(home)?;
    let file = open(&home.join("lock"))?;
    file.try_lock_shared()?;
    Ok(Some(file))
}

/// Returns the folder of the complete release in `home`, which only this app may use. Transfers
/// nothing if the release is complete already. Otherwise fetches only the files that no runner in
/// `home` has, complete or not, and reports the received and the total bytes to `progress`. An
/// error from `check` ends the job, and a later call continues it.
///
/// An older release stays until this one is complete and no component holds the files.
/// If a shared reader prevents a repair, hold off new readers until we own the lock.
pub fn install<T>(
    home: &Path,
    release: &Release,
    check: Check,
    progress: &dyn Fn(u64, u64),
    before_repair: impl FnOnce() -> Result<T>,
) -> Result<PathBuf> {
    check()?;
    let pin = release.index_sha256;
    ensure!(digest(pin), "Expected a SHA-256 index digest.");
    fs::create_dir_all(home)?;
    #[cfg(windows)]
    super::local(home).context("Expected a local folder for the runner.")?;
    let id = &pin[..16];
    let installed = release.folder(home);
    let staging = home.join(format!("{id}.partial"));
    let verify =
        |folder: &Path| runner_until(&folder.join(RUNNER), &folder.join(INDEX), pin, check);
    let exclusive = || lock(&home.join("lock"), "Another setup is still stopping.");
    let _lock = match exclusive() {
        Ok(lock) => lock,
        Err(busy) => {
            // A shared reader permits a verified launch, but no repair or cleanup.
            let reader = open(&home.join("lock")).and_then(|file| {
                file.try_lock_shared()?;
                Ok(file)
            });
            let reader = reader.map_err(|_| busy)?;
            if verify(&installed).is_ok() {
                return Ok(installed);
            }
            drop(reader);
            check()?;
            let _guard = before_repair()?;
            exclusive()?
        }
    };
    let complete = verify(&installed).is_ok();
    check()?;
    let (mut useless, older) = tidy(home, id, complete)?;
    if complete {
        return Ok(installed);
    }
    // It may not exist.
    ensure!(is_folder(&installed).unwrap_or(true), FOREIGN);
    ensure_folder(&staging)?;
    useless.push(installed.clone());
    assemble(
        &installed, &staging, &useless, &older, release, check, progress,
    )?;
    verify(&staging)?;
    // From here on, a call finds everything in `staging` and transfers nothing.
    discard(&installed)?;
    if let Ok(rest) = fs::read_dir(&installed) {
        // Explorer's `desktop.ini`, for example. It stays beside the runner.
        for item in rest {
            let item = item?;
            fs::rename(item.path(), staging.join(item.file_name()))?;
        }
        fs::remove_dir(&installed)?;
    }
    // Windows refuses this while a virus scanner still reads one of the new files.
    let mut waits = retries();
    while let Err(error) = fs::rename(&staging, &installed) {
        let refused = error.kind() == ErrorKind::PermissionDenied;
        let Some(seconds) = waits.next().filter(|_| refused) else {
            return Err(error.into());
        };
        pause(seconds, check)?;
    }
    Ok(installed)
}

/// Gathers the runner's files in `staging`. Empties the `useless` releases, and leaves the `older`
/// ones as they are.
fn assemble(
    installed: &Path,
    staging: &Path,
    useless: &[PathBuf],
    older: &[PathBuf],
    release: &Release,
    check: Check,
    progress: &dyn Fn(u64, u64),
) -> Result<()> {
    let mut transfer = Transfer::new(staging, check, STALL)?;
    let index = obtain_index(&mut transfer, installed, staging, release, check)?;
    // This refuses every path that is not a plain one below `root`.
    let mut missing = expected(&index).context("Invalid T1 index.")?;
    let root = staging.join(RUNNER);
    ensure_folder(&root)?;
    // What an earlier call gathered. Nothing else belongs there.
    for file in sound(&root, &missing, check, &remove)? {
        missing.remove(file.name);
    }
    for folder in useless {
        for file in reusable(folder, &missing, check)? {
            let target = root.join(file.name);
            fs::create_dir_all(target.parent().context("Missing folder")?)?;
            fs::rename(file.path, target)?;
            missing.remove(file.name);
        }
        // This frees space for the download. A file in use can stay for now.
        let _ = discard(folder);
    }
    let mut copies = Vec::new();
    for folder in older {
        for file in reusable(folder, &missing, check)? {
            missing.remove(file.name);
            copies.push(file);
        }
    }
    let wanted = index
        .entries
        .iter()
        .filter(|entry| missing.contains_key(entry.path.as_str()));
    let batches = batches(wanted, BATCH);

    // A batch and its unpacked files are on the drive together for a moment.
    let mut written = copies.iter().map(|file| file.size).sum::<u64>();
    let mut needed = written;
    for batch in &batches {
        written += unpacked(batch);
        needed = needed.max(written + packed(batch));
    }
    let total = batches.iter().map(|batch| packed(batch)).sum();
    let first = batches.first().map(|batch| working_name(batch));
    clear_working(staging, first.as_deref())?;
    // An earlier call may have begun the first batch.
    let mut received = match (batches.first(), first) {
        (Some(batch), Some(name)) => work_file(&staging.join(name))?
            .metadata()?
            .len()
            .min(packed(batch)),
        _ => 0,
    };
    let lacking = needed.saturating_sub(received + fs2::available_space(staging)?);
    ensure!(lacking == 0, NoSpace(lacking));

    let mut buffer = vec![0; 1024 * 1024];
    for file in copies {
        let from = open(&file.path)?;
        let target = root.join(file.name);
        store(from, &target, file.size, file.sha256, &mut buffer, check)
            .map_err(|error| explain(error, staging, needed))?;
        needed -= file.size;
    }
    if total > 0 {
        progress(received, total);
    }
    // The transfer itself reports the bytes of its batch.
    received = 0;
    for batch in &batches {
        let name = working_name(batch);
        let mut part = work_file(&staging.join(&name))?;
        let start = batch[0].offset;
        let item = Item {
            url: release.archive_url.to_owned(),
            name: &name,
            size: index.size,
            range: start..start + packed(batch),
        };
        transfer.renew();
        let mut valid = |part: &mut File| intact(batch, part, &mut buffer, check);
        let report = |bytes| progress(received + bytes, total);
        ensure!(
            transfer.obtain(&item, &mut part, needed, &mut valid, &report)?,
            "The downloaded runner files failed verification."
        );
        unpack(batch, &mut part, &root, &mut buffer, check)
            .map_err(|error| explain(error, staging, needed - packed(batch)))?;
        drop(part);
        clear_working(staging, None)?;
        received += packed(batch);
        needed -= unpacked(batch);
    }
    Ok(())
}

fn obtain_index(
    transfer: &mut Transfer,
    installed: &Path,
    staging: &Path,
    release: &Release,
    check: Check,
) -> Result<super::Index> {
    let (pin, size) = (release.index_sha256, release.index_size);
    let path = staging.join(INDEX);
    if let Ok(index) = read_index(&path, pin) {
        return Ok(index);
    }
    remove(&path)?;
    if read_index(&installed.join(INDEX), pin).is_ok() {
        fs::copy(installed.join(INDEX), &path)?;
        return read_index(&path, pin);
    }
    let item = Item {
        url: release.index_url.to_owned(),
        name: "index",
        size,
        range: 0..size,
    };
    let mut part = work_file(&staging.join(item.name))?;
    let mut buffer = vec![0; 1024 * 1024];
    let mut valid = |part: &mut File| {
        part.rewind()?;
        matches_file(part.try_clone()?, size, pin, &mut buffer, check)
    };
    ensure!(
        transfer.obtain(&item, &mut part, size, &mut valid, &|_| ())?,
        "The downloaded T1 index does not match the trusted digest."
    );
    drop(part);
    fs::rename(staging.join(item.name), &path)?;
    read_index(&path, pin)
}

/// The files below `root` that hold what `tree` says. Everything there that `tree` does not
/// name, or that is not an ordinary file or folder, goes to `other`.
fn sound<'a>(
    root: &Path,
    tree: &Tree<'a>,
    check: Check,
    other: &dyn Fn(&Path) -> Result<()>,
) -> Result<Vec<Listed<'a>>> {
    ensure!(is_folder(root)?);
    let mut pending = vec![(root.to_owned(), String::new())];
    let mut files = Vec::new();
    while let Some((folder, prefix)) = pending.pop() {
        for item in fs::read_dir(folder)? {
            check()?;
            let item = item?;
            let info = item.metadata()?;
            let relative = item
                .file_name()
                .to_str()
                .map(|name| format!("{prefix}{name}"))
                .filter(|_| ordinary(&info));
            let known = relative
                .as_deref()
                .and_then(|name| tree.get_key_value(name));
            match known {
                Some((name, None)) if info.is_dir() => {
                    pending.push((item.path(), format!("{name}/")));
                }
                Some((&name, &Some((size, sha256)))) if info.is_file() => files.push(Listed {
                    name,
                    path: item.path(),
                    size,
                    sha256,
                    stamp: String::new(),
                }),
                _ => other(&item.path())?,
            }
        }
    }
    let good = Mutex::new(HashSet::new());
    hash_each(&files, &check, &|file, sound| {
        // Only the caller ends the job here. A file that cannot be read is damaged.
        check()?;
        if sound.unwrap_or(false) {
            good.lock().unwrap().insert(file.name);
        }
        Ok(())
    })?;
    let good = good.into_inner().unwrap();
    files.retain(|file| good.contains(file.name));
    Ok(files)
}

/// The sound files of the runner in `folder`, if there is one.
fn reusable<'a>(folder: &Path, tree: &Tree<'a>, check: Check) -> Result<Vec<Listed<'a>>> {
    if !is_folder(folder).unwrap_or(false) {
        return Ok(Vec::new());
    }
    let files = sound(&folder.join(RUNNER), tree, check, &|_| Ok(()));
    check()?;
    Ok(files.unwrap_or_default())
}

/// Groups files that follow each other in the archive.
fn batches<'a>(entries: impl Iterator<Item = &'a Entry>, limit: u64) -> Vec<Vec<&'a Entry>> {
    let mut batches: Vec<Vec<&Entry>> = Vec::new();
    for entry in entries {
        match batches.last_mut() {
            Some(batch)
                if batch[0].offset + packed(batch) == entry.offset
                    && packed(batch) + entry.compressed_size <= limit =>
            {
                batch.push(entry);
            }
            _ => batches.push(vec![entry]),
        }
    }
    batches
}

fn packed(batch: &[&Entry]) -> u64 {
    batch.iter().map(|entry| entry.compressed_size).sum()
}

fn unpacked(batch: &[&Entry]) -> u64 {
    batch.iter().map(|entry| entry.size).sum()
}

/// Names the start alone: with another end, the bytes that are there still belong to it.
fn working_name(batch: &[&Entry]) -> String {
    format!("runner.tar.gz.{}", batch[0].offset)
}

fn intact(batch: &[&Entry], part: &mut File, buffer: &mut [u8], check: Check) -> Result<bool> {
    if part.metadata()?.len() != packed(batch) {
        return Ok(false);
    }
    part.rewind()?;
    for entry in batch {
        let (size, sha256) = (entry.compressed_size, &entry.compressed_sha256);
        let member = Read::by_ref(part).take(size);
        if !copy_matching(member, &mut io::sink(), size, sha256, buffer, check)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Every member of the archive is a gzip file that holds a tar file with one regular file.
fn unpack(
    batch: &[&Entry],
    part: &mut File,
    root: &Path,
    buffer: &mut [u8],
    check: Check,
) -> Result<()> {
    for entry in batch {
        part.seek(SeekFrom::Start(entry.offset - batch[0].offset))?;
        let member = Read::by_ref(part).take(entry.compressed_size);
        let mut archive = tar::Archive::new(GzDecoder::new(member));
        let mut files = archive.entries()?;
        let file = files.next().context("Missing file in the T1 archive")??;
        ensure!(
            file.path_bytes() == entry.path.as_bytes()
                && file.header().entry_type().is_file()
                && file.size() == entry.size,
            "Unexpected file in the T1 archive"
        );
        let target = root.join(&entry.path);
        store(file, &target, entry.size, &entry.sha256, buffer, check)?;
        ensure!(files.next().is_none(), "Unexpected file in the T1 archive");
    }
    Ok(())
}

/// Writes a new file through to the drive.
fn store(
    from: impl Read,
    path: &Path,
    size: u64,
    sha256: &str,
    buffer: &mut [u8],
    check: Check,
) -> Result<()> {
    fs::create_dir_all(path.parent().context("Missing folder")?)?;
    remove(path)?;
    let mut file = File::create_new(path)?;
    ensure!(
        copy_matching(from, &mut file, size, sha256, buffer, check)?,
        "A runner file failed verification."
    );
    Ok(file.sync_all()?)
}

fn ensure_folder(path: &Path) -> Result<()> {
    match fs::create_dir(path) {
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
        result => result?,
    }
    ensure!(is_folder(path)?, FOREIGN);
    Ok(())
}

/// Whether it is a folder itself, not a link to one.
pub fn is_folder(path: &Path) -> io::Result<bool> {
    let info = path.symlink_metadata()?;
    Ok(ordinary(&info) && info.is_dir())
}

/// Returns what ended jobs of other releases left, and the complete other releases. Removes them
/// all instead once this one is `complete`. Leaves alone what this module did not make.
fn tidy(home: &Path, id: &str, complete: bool) -> Result<(Vec<PathBuf>, Vec<PathBuf>)> {
    let (mut ended, mut older) = (Vec::new(), Vec::new());
    for item in fs::read_dir(home)? {
        let path = item?.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let (release, partial) = match name.strip_suffix(".partial") {
            Some(release) => (release, true),
            None => (name, false),
        };
        if (release == id && !(partial && complete)) || !named_after_index(&path, release) {
            continue;
        }
        if complete {
            // A file in use can stay until the next call.
            let _ = discard(&path);
        } else if partial {
            ended.push(path);
        } else {
            older.push(path);
        }
    }
    Ok((ended, older))
}

fn named_after_index(folder: &Path, release: &str) -> bool {
    let digest = || -> Result<String> {
        ensure!(is_folder(folder)?);
        let mut bytes = Vec::new();
        open(&folder.join(INDEX))?
            .take(MAX_INDEX)
            .read_to_end(&mut bytes)?;
        Ok(hex(&Sha256::digest(bytes)))
    };
    release.len() == 16 && digest().is_ok_and(|digest| digest.starts_with(release))
}

/// Removes a release's folder. If it holds anything that this module did not put there, that stays.
fn discard(folder: &Path) -> Result<()> {
    if folder.symlink_metadata().is_err() {
        return Ok(());
    }
    ensure!(is_folder(folder)?, FOREIGN);
    remove(&folder.join(RUNNER))?;
    clear_working(folder, None)?;
    // This marks the folder as ours, so it goes last.
    remove(&folder.join(INDEX))?;
    let _ = fs::remove_dir(folder);
    Ok(())
}

/// Whether a file with this name is a piece of a download, or tells which one.
pub fn is_piece(name: &str) -> bool {
    let piece = name.strip_suffix(".etag").unwrap_or(name);
    piece == "index" || piece.starts_with("runner.tar.gz.")
}

/// Removes the pieces of downloads, except for the one that starts with `keep`.
fn clear_working(folder: &Path, keep: Option<&str>) -> Result<()> {
    for item in fs::read_dir(folder)? {
        let item = item?;
        let name = item.file_name();
        let name = name.to_str().unwrap_or_default();
        let piece = name.strip_suffix(".etag").unwrap_or(name);
        if is_piece(name) && Some(piece) != keep {
            remove(&item.path())?;
        }
    }
    Ok(())
}

/// Removes a file, a link or a folder with its contents, never what a link leads to.
fn remove(path: &Path) -> Result<()> {
    if path.symlink_metadata().is_err() {
        return Ok(());
    }
    // On Windows the second one removes a link to a folder.
    fs::remove_file(path)
        .or_else(|_| fs::remove_dir(path))
        .or_else(|_| fs::remove_dir_all(path))?;
    Ok(())
}

#[cfg(any(test, feature = "test-support"))]
pub mod tests;
