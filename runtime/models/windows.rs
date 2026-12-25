//! Check the installed files described by engines/windows/build_archive.py.

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, de::IgnoredAny};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
};

#[derive(Deserialize)]
struct Index {
    version: u8,
    profile: String,
    size: u64,
    sha256: String,
    installed_size: u64,
    entries: Vec<Entry>,
    // Flattening requires an object (Serde also accepts positional arrays for
    // ordinary structs). Both objects must have exactly the known fields.
    #[serde(flatten)]
    extra: HashMap<String, IgnoredAny>,
}

#[derive(Deserialize)]
struct Entry {
    path: String,
    size: u64,
    sha256: String,
    offset: u64,
    compressed_size: u64,
    compressed_sha256: String,
    #[serde(flatten)]
    extra: HashMap<String, IgnoredAny>,
}

/// The installed runner or its index is missing, unreadable or not the expected one. Prints as
/// its text. The desktop app tells this cause by the type.
#[derive(Debug)]
pub struct Unverified(&'static str);

impl std::fmt::Display for Unverified {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.0)
    }
}

/// The drive lacks this many bytes for the files. Prints as what to do about it. The
/// desktop app can tell this cause by the type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NoSpace(pub u64);

impl std::fmt::Display for NoSpace {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "Free up {}, then try again.", size(self.0))
    }
}

/// Rounded up, so that a small file is not "0 MB" and enough space is freed.
pub fn size(bytes: u64) -> String {
    let megabytes = bytes.div_ceil(1_000_000);
    if megabytes < 1000 {
        return format!("{megabytes} MB");
    }
    let tenths = megabytes.div_ceil(100);
    format!("{}.{} GB", tenths / 10, tenths % 10)
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

fn safe_name(name: &str) -> bool {
    if !(1..=255).contains(&name.len())
        || name.ends_with([' ', '.'])
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_+.() -".contains(&b))
    {
        return false;
    }
    let stem = name
        .split('.')
        .next()
        .unwrap()
        .trim_end()
        .to_ascii_uppercase();
    !matches!(
        stem.as_bytes(),
        b"CON"
            | b"PRN"
            | b"AUX"
            | b"NUL"
            | [b'C', b'O', b'M', b'1'..=b'9']
            | [b'L', b'P', b'T', b'1'..=b'9']
    )
}

// None marks a directory, files carry the expected size and digest.
type Tree<'a> = HashMap<&'a str, Option<(u64, &'a str)>>;

fn expected(index: &Index) -> Result<Tree<'_>> {
    expected_for(index, "T1", &["py", "llm", "model", "stt", "tts", "vad"])
}

// Check aliases at every level, including parents
// spelled differently by two otherwise distinct file names.
fn expected_for<'a>(index: &'a Index, profile: &str, required: &[&str]) -> Result<Tree<'a>> {
    ensure!(
        index.extra.is_empty()
            && index.version == 1
            && index.profile == profile
            && digest(&index.sha256)
    );
    let mut tree = HashMap::new();
    let mut components = HashSet::new();
    let (mut offset, mut installed) = (0u64, 0u64);
    let mut previous = "";
    for entry in &index.entries {
        let path = entry.path.as_str();
        // T1 uses at most 14 names per relative path. Bound prefix work
        // independently of the developer's chosen installation directory.
        ensure!(entry.extra.is_empty() && path.split('/').count() <= 32);
        ensure!(path > previous && path.split('/').all(safe_name));
        previous = path;
        let (component, _) = path.split_once('/').context("Missing component")?;
        components.insert(component);
        for (i, _) in path.match_indices('/') {
            ensure!(tree.entry(&path[..i]).or_insert(None).is_none());
        }
        ensure!(
            tree.insert(path, Some((entry.size, entry.sha256.as_str())))
                .is_none()
        );
        ensure!(digest(&entry.sha256) && digest(&entry.compressed_sha256));
        ensure!(entry.offset == offset && entry.compressed_size > 0);
        offset = offset
            .checked_add(entry.compressed_size)
            .context("Archive size overflow")?;
        installed = installed
            .checked_add(entry.size)
            .context("Installed size overflow")?;
    }
    ensure!(components == required.iter().copied().collect());
    ensure!(offset == index.size && installed == index.installed_size);
    let mut unique = HashSet::new();
    ensure!(
        tree.keys()
            .all(|path| unique.insert(path.to_ascii_lowercase()))
    );
    Ok(tree)
}

// Check the drive before any file access and every parent before descending.
// A local-looking path can otherwise traverse a junction or a mapped share.
#[cfg(windows)]
pub fn local(path: &Path) -> Result<()> {
    use std::path::{Component, PathBuf, Prefix, absolute};
    use windows_sys::Win32::{
        Storage::FileSystem::GetDriveTypeW,
        System::WindowsProgramming::{DRIVE_CDROM, DRIVE_FIXED, DRIVE_RAMDISK, DRIVE_REMOVABLE},
    };

    let path = absolute(path)?;
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        anyhow::bail!("Expected a drive");
    };
    let Prefix::Disk(letter) = prefix.kind() else {
        anyhow::bail!("Expected a local path");
    };
    let drive = [letter as u16, b':' as u16, b'\\' as u16, 0];
    // SAFETY: drive is a NUL-terminated UTF-16 drive root.
    let kind = unsafe { GetDriveTypeW(drive.as_ptr()) };
    ensure!(matches!(
        kind,
        DRIVE_FIXED | DRIVE_REMOVABLE | DRIVE_CDROM | DRIVE_RAMDISK
    ));
    let mut current = PathBuf::new();
    for part in path.components() {
        current.push(part);
        if let Component::Normal(name) = part {
            // FindFirstFileW takes a search pattern. Only query an exact name.
            ensure!(
                !name
                    .as_encoded_bytes()
                    .iter()
                    .any(|b| b":*?<>\"".contains(b))
            );
            check_listing(&current)?;
            ensure!(ordinary(&current.symlink_metadata()?));
        }
    }
    Ok(())
}

#[cfg(windows)]
fn check_listing(path: &Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::{
        Foundation::INVALID_HANDLE_VALUE,
        Storage::FileSystem::{FindClose, FindFirstFileW, WIN32_FIND_DATAW},
    };

    // RECALL_ON_OPEN is only reported during enumeration. Even symlink_metadata
    // opens a handle, so check the listing first, including for the index.
    let wide: Vec<_> = r"\\?\"
        .encode_utf16()
        .chain(path.as_os_str().encode_wide())
        .chain([0])
        .collect();
    let mut data = WIN32_FIND_DATAW::default();
    // SAFETY: wide is a terminated absolute drive path and data is writable.
    let handle = unsafe { FindFirstFileW(wide.as_ptr(), &mut data) };
    ensure!(handle != INVALID_HANDLE_VALUE);
    // SAFETY: the search handle was just returned and is closed exactly once.
    ensure!(unsafe { FindClose(handle) } != 0);
    ensure!(ordinary_attributes(data.dwFileAttributes));
    Ok(())
}

#[cfg(windows)]
fn ordinary_attributes(attributes: u32) -> bool {
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
        FILE_ATTRIBUTE_RECALL_ON_OPEN, FILE_ATTRIBUTE_REPARSE_POINT,
    };
    attributes
        & (FILE_ATTRIBUTE_REPARSE_POINT
            | FILE_ATTRIBUTE_OFFLINE
            | FILE_ATTRIBUTE_RECALL_ON_OPEN
            | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS)
        == 0
}

#[cfg(windows)]
pub fn ordinary(info: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    ordinary_attributes(info.file_attributes())
}

#[cfg(unix)]
pub fn ordinary(info: &fs::Metadata) -> bool {
    !info.is_symlink()
}

fn open(path: &Path) -> Result<File> {
    open_file(path, false)
}

fn open_file(path: &Path, writable: bool) -> Result<File> {
    let info = path.symlink_metadata()?;
    ensure!(ordinary(&info) && info.is_file());
    let mut options = File::options();
    options.read(true).write(writable);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
        };
        options
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .share_mode(FILE_SHARE_READ);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    let info = file.metadata()?;
    ensure!(ordinary(&info) && info.is_file());
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
        };
        let mut data = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: the handle stays open and data is writable for the call.
        ensure!(unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut data) } != 0);
        ensure!(data.nNumberOfLinks == 1);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(info.nlink() == 1);
    }
    Ok(file)
}

fn matches_file(
    file: File,
    size: u64,
    sha256: &str,
    buffer: &mut [u8],
    check: &dyn Fn() -> Result<()>,
) -> Result<bool> {
    Ok(file.metadata()?.len() == size
        && copy_matching(file, &mut io::sink(), size, sha256, buffer, check)?)
}

/// Copies everything. False means that it was not the expected data.
fn copy_matching(
    mut from: impl Read,
    to: &mut dyn Write,
    size: u64,
    sha256: &str,
    buffer: &mut [u8],
    check: &dyn Fn() -> Result<()>,
) -> Result<bool> {
    let mut hash = Sha256::new();
    let mut remaining = size;
    loop {
        check()?;
        let read = from.read(buffer)?;
        if read == 0 {
            break;
        }
        remaining = remaining.checked_sub(read as u64).context("File grew")?;
        hash.update(&buffer[..read]);
        to.write_all(&buffer[..read])?;
    }
    Ok(remaining == 0 && hex(&hash.finalize()) == sha256)
}

/// Explorer leaves these in folders that people open. They are never read.
const STRAYS: [&str; 2] = ["desktop.ini", "Thumbs.db"];

/// Microsoft Defender scans a file that has left memory before its next open returns. One
/// thread waits about two minutes for the T1 runner's 32,000 files, four about 30 seconds.
/// More threads take CPU time from the foreground application.
const THREADS: usize = 4;

struct Listed<'a> {
    name: &'a str,
    path: PathBuf,
    size: u64,
    sha256: &'a str,
    /// The name, size and times in the folder's listing.
    stamp: String,
}

/// Lists the files in order, if they are exactly those of `tree`. `strays` names extra files that
/// may lie in the root, in any case.
fn list<'a>(
    root: &Path,
    mut tree: Tree<'a>,
    strays: &[&str],
    check: &impl Fn() -> Result<()>,
) -> Result<Vec<Listed<'a>>> {
    let mut pending = vec![(root.to_owned(), String::new())];
    let mut files = Vec::new();
    while let Some((directory, prefix)) = pending.pop() {
        let info = directory.symlink_metadata()?;
        ensure!(ordinary(&info) && info.is_dir());
        for item in fs::read_dir(directory)? {
            check()?;
            let item = item?;
            // On Windows this reads the cached directory listing without opening the item.
            let info = item.metadata()?;
            #[cfg(windows)]
            ensure!(ordinary(&info));
            // Always walk actual names. Windows lookups alone accept case and short-name aliases.
            let name = item.file_name();
            let relative = format!("{prefix}{}", name.to_str().context("Invalid file name")?);
            if strays
                .iter()
                .any(|stray| relative.eq_ignore_ascii_case(stray))
                && item.file_type()?.is_file()
            {
                continue;
            }
            let (name, file) = tree
                .remove_entry(relative.as_str())
                .context("Unexpected entry")?;
            let Some((size, sha256)) = file else {
                pending.push((item.path(), relative + "/"));
                continue;
            };
            files.push(Listed {
                name,
                path: item.path(),
                size,
                sha256,
                // Some Linux file systems have no creation time.
                stamp: format!(
                    "{relative} {} {:?} {:?}\n",
                    info.len(),
                    info.modified()?,
                    info.created().ok()
                ),
            });
        }
    }
    ensure!(tree.is_empty());
    files.sort_unstable_by(|a, b| a.stamp.cmp(&b.stamp));
    Ok(files)
}

fn hash(files: &[Listed], check: &(impl Fn() -> Result<()> + Sync)) -> Result<()> {
    hash_each(files, check, &|_, sound| {
        ensure!(sound?);
        Ok(())
    })
}

/// Tells `judge` about every file whether it holds the expected data.
fn hash_each<'a>(
    files: &[Listed<'a>],
    check: &(impl Fn() -> Result<()> + Sync),
    judge: &(dyn Fn(&Listed<'a>, Result<bool>) -> Result<()> + Sync),
) -> Result<()> {
    let next = AtomicUsize::new(0);
    let work = || -> Result<()> {
        let mut buffer = vec![0; 1024 * 1024];
        while let Some(item) = files.get(next.fetch_add(1, Ordering::Relaxed)) {
            let sound = open(&item.path)
                .and_then(|file| matches_file(file, item.size, item.sha256, &mut buffer, check));
            judge(item, sound)?;
        }
        Ok(())
    };
    // The first failure leaves the other threads nothing more to check.
    let work = || work().inspect_err(|_| next.store(files.len(), Ordering::Relaxed));
    thread::scope(|scope| {
        let workers = [(); THREADS].map(|()| scope.spawn(work));
        workers
            .into_iter()
            .try_for_each(|worker| worker.join().unwrap())
    })
}

pub fn decision(root: &Path) -> Result<usize> {
    decision_until(root, &super::decision::package(), || Ok(()))
}

pub mod download;
pub mod install;
pub mod prepare;

/// A session may name its own empty local folder before the download.
/// Only a completed check of that folder permits one enable on this launch.
pub struct DecisionTarget {
    root: PathBuf,
    ready: Option<Arc<AtomicBool>>,
}

impl DecisionTarget {
    /// Every job checks the folder itself, so it does not have to be usable yet.
    pub fn new(root: PathBuf) -> Self {
        Self { root, ready: None }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn prepare(
        &mut self,
        offline: bool,
    ) -> impl FnOnce(&super::decision::Package, &dyn Fn(u64, u64)) -> Result<()> + use<> {
        let root = self.root.clone();
        // Replacement, opt-out and dropping the runner all revoke the worker.
        let ready = Arc::downgrade(self.ready.insert(Arc::default()));
        move |package, progress| {
            let active = || ready.upgrade().context("Decision check cancelled.");
            let check = || active().map(drop);
            if !offline {
                check()?;
                // It may be new, or someone may have deleted it since the runner started.
                std::fs::create_dir_all(&root)?;
            }
            let verified = decision_until(&root, package, check);
            if offline || verified.is_ok() {
                verified?;
            } else {
                let url = super::decision::url;
                prepare::install(&root, package, &check, progress, url, download::STALL)?;
                decision_until(&root, package, check)?;
            }
            active()?.store(true, Ordering::Release);
            Ok(())
        }
    }

    pub fn cancel(&mut self) {
        self.ready = None;
    }

    pub fn take_ready(&mut self) -> bool {
        self.ready
            .as_ref()
            .is_some_and(|flag| flag.swap(false, Ordering::AcqRel))
    }
}

pub fn decision_until(
    root: &Path,
    package: &super::decision::Package,
    check: impl Fn() -> Result<()> + Sync,
) -> Result<usize> {
    check()?;
    #[cfg(windows)]
    local(root).context("Expected a local decision package.")?;
    // The host pins the entire flat package, including its notices, outside T1.
    let tree = package
        .files
        .iter()
        .map(|file| (file.path.as_str(), Some((file.size, file.sha256.as_str()))))
        .collect();
    let result = list(root, tree, &STRAYS, &check).and_then(|files| hash(&files, &check));
    check()?;
    result.with_context(|| {
        format!(
            "The decision package does not match revision {}.",
            package.revision
        )
    })?;
    Ok(package.files.len())
}

/// Pocket can have any number of voices. The pinned index says which.
fn is_voice(path: &str) -> bool {
    path.strip_prefix("tts/")
        .and_then(|name| name.strip_suffix(".safetensors"))
        .is_some_and(|name| !name.contains('/'))
}

/// The files that a launch of each component needs, in any layout.
const SPEECH: [&str; 4] = [
    "py/pythonw.exe",
    "tts/model.safetensors",
    "tts/alba.safetensors",
    "tts/tokenizer.json",
];
const TRANSCRIPTION: [&str; 4] = [
    "py/pythonw.exe",
    "stt/manifest.json",
    "stt/model.safetensors",
    "stt/tokenizer.model",
];

fn complete(tree: &Tree, files: &[&str]) -> bool {
    files
        .iter()
        .all(|path| matches!(tree.get(path), Some(Some(_))))
}

fn speech_expected(index: &Index) -> Result<Tree<'_>> {
    let tree = expected_for(index, "speech", &["py", "tts"])?;
    ensure!(complete(&tree, &SPEECH));
    ensure!(
        index
            .entries
            .iter()
            .filter(|entry| entry.path.starts_with("tts/"))
            .all(|entry| SPEECH.contains(&entry.path.as_str()) || is_voice(&entry.path))
    );
    Ok(tree)
}

fn transcription_expected(index: &Index) -> Result<Tree<'_>> {
    let tree = expected_for(index, "transcription", &["py", "stt"])?;
    ensure!(complete(&tree, &TRANSCRIPTION));
    ensure!(
        index
            .entries
            .iter()
            .filter(|entry| entry.path.starts_with("stt/"))
            .count()
            == 3
    );
    Ok(tree)
}

fn speech_transcription_expected(index: &Index) -> Result<Tree<'_>> {
    let tree = expected_for(index, "speech-transcription", &["py", "stt", "tts"])?;
    ensure!(complete(&tree, &SPEECH) && complete(&tree, &TRANSCRIPTION));
    ensure!(
        index
            .entries
            .iter()
            .filter(|entry| !entry.path.starts_with("py/"))
            .all(|entry| {
                let path = entry.path.as_str();
                SPEECH.contains(&path) || TRANSCRIPTION.contains(&path) || is_voice(path)
            })
    );
    Ok(tree)
}

/// One part of a runner that a request can use on its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Component {
    Speech,
    Transcription,
}

impl Component {
    /// Parakeet processes the entire recording in one call. A 60 s WAV peaked at
    /// 3.2 GiB and a 540 s WAV at 12.8 GiB. Budget the full limit for compressed audio.
    pub fn memory(self, file: &[u8]) -> u64 {
        if self == Self::Speech {
            return 2 << 30;
        }
        let seconds = hound::WavReader::new(file)
            .ok()
            .and_then(|wav| {
                let rate = wav.spec().sample_rate;
                (rate > 0).then(|| u64::from(wav.duration().div_ceil(rate)))
            })
            .unwrap_or(crate::vad::MAX_SECONDS);
        Self::transcription_memory(seconds)
    }

    fn transcription_memory(seconds: u64) -> u64 {
        (4 << 30) + seconds.min(crate::vad::MAX_SECONDS) * (22 << 20)
    }

    /// T1 runs the same speech models on CPU, with at most one held recording.
    #[cfg(any(windows, test))]
    pub(crate) fn game_memory() -> u64 {
        Self::Speech.memory(&[])
            + Self::transcription_memory((crate::voice::MAX_TURN_SAMPLES / 16_000) as u64)
    }

    fn files(self) -> [&'static str; 4] {
        match self {
            Component::Speech => SPEECH,
            Component::Transcription => TRANSCRIPTION,
        }
    }
}

/// The pinned index alone names its layout. That layout stays exact, whichever component is used.
fn component_expected(index: &Index, component: Component) -> Result<Tree<'_>> {
    let tree = match (index.profile.as_str(), component) {
        ("T1", _) => expected(index)?,
        ("speech", Component::Speech) => speech_expected(index)?,
        ("transcription", Component::Transcription) => transcription_expected(index)?,
        ("speech-transcription", _) => speech_transcription_expected(index)?,
        _ => anyhow::bail!("The index has no such component."),
    };
    ensure!(complete(&tree, &component.files()));
    Ok(tree)
}

#[derive(Clone, Copy)]
enum IndexProfile {
    T1,
    Speech,
    Transcription,
    SpeechTranscription,
    Component(Component),
}

/// Hashes every file. If one does not match, the next launch hashes them all too.
pub fn runner(root: &Path, index: &Path, pin: &str) -> Result<usize> {
    verify_until(root, index, pin, || Ok(()), IndexProfile::T1, false)
}

/// A launch leaves this in the runner after it hashed every file. It holds a digest of the index
/// and of the files' names, sizes and times. Later launches hash nothing while that digest is the
/// same.
pub const CHECKED: &str = "checked";

/// Makes the next launch hash every file again.
pub fn recheck(root: &Path) {
    // It may be gone already.
    let _ = fs::remove_file(root.join(CHECKED));
}

pub fn runner_until(
    root: &Path,
    index: &Path,
    pin: &str,
    check: impl Fn() -> Result<()> + Sync,
) -> Result<usize> {
    verify_until(root, index, pin, check, IndexProfile::T1, true)
}

pub fn speech_until(
    root: &Path,
    index: &Path,
    pin: &str,
    check: impl Fn() -> Result<()> + Sync,
) -> Result<usize> {
    verify_until(root, index, pin, check, IndexProfile::Speech, true)
}

pub fn transcription_until(
    root: &Path,
    index: &Path,
    pin: &str,
    check: impl Fn() -> Result<()> + Sync,
) -> Result<usize> {
    verify_until(root, index, pin, check, IndexProfile::Transcription, true)
}

pub fn speech_transcription_until(
    root: &Path,
    index: &Path,
    pin: &str,
    check: impl Fn() -> Result<()> + Sync,
) -> Result<usize> {
    verify_until(
        root,
        index,
        pin,
        check,
        IndexProfile::SpeechTranscription,
        true,
    )
}

/// Checks a speech, transcription, combined or T1 layout that holds `component`, whole, before
/// that component launches from it.
pub fn component_until(
    root: &Path,
    index: &Path,
    pin: &str,
    check: impl Fn() -> Result<()> + Sync,
    component: Component,
) -> Result<usize> {
    verify_until(
        root,
        index,
        pin,
        check,
        IndexProfile::Component(component),
        true,
    )
}

/// Whether the files of `component` seem to be in place. Reads and hashes nothing, so only
/// `component_until` makes them trusted.
pub fn installed(root: &Path, index: &Path, pin: &str, component: Component) -> bool {
    sha256_hex(pin)
        && index.is_file()
        && component
            .files()
            .iter()
            .all(|path| root.join(path).is_file())
}

fn sha256_hex(pin: &str) -> bool {
    pin.len() == 64 && pin.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Bounds the untrusted read before parsing. The T1 index is about 11 MiB.
const MAX_INDEX: u64 = 32 * 1024 * 1024;

fn read_index(index: &Path, pin: &str) -> Result<Index> {
    #[cfg(windows)]
    local(index).context(Unverified("Expected a local T1 index."))?;
    let mut bytes = Vec::new();
    open(index)
        .context(Unverified("Cannot open the T1 index."))?
        .take(MAX_INDEX + 1)
        .read_to_end(&mut bytes)
        .context(Unverified("Cannot read the T1 index."))?;
    ensure!(
        bytes.len() as u64 <= MAX_INDEX,
        Unverified("The T1 index exceeds 32 MiB.")
    );
    ensure!(
        hex(&Sha256::digest(&bytes)).eq_ignore_ascii_case(pin),
        Unverified("The T1 index does not match the trusted digest.")
    );
    serde_json::from_slice(&bytes).context(Unverified("Cannot parse the T1 index."))
}

fn verify_until(
    root: &Path,
    index: &Path,
    pin: &str,
    check: impl Fn() -> Result<()> + Sync,
    profile: IndexProfile,
    launch: bool,
) -> Result<usize> {
    check()?;
    // The different entry points of one installation share its verification stamp.
    static VERIFY: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = loop {
        match VERIFY.try_lock() {
            Ok(guard) => break guard,
            Err(std::sync::TryLockError::WouldBlock) => {
                check()?;
                thread::sleep(std::time::Duration::from_millis(25));
            }
            Err(_) => anyhow::bail!("A previous file check failed."),
        }
    };
    ensure!(sha256_hex(pin), "Expected a SHA-256 index digest.");
    let index = read_index(index, pin)?;
    check()?;
    let tree = match profile {
        IndexProfile::T1 => expected(&index).context(Unverified("Invalid T1 index."))?,
        IndexProfile::Speech => {
            speech_expected(&index).context(Unverified("Invalid speech index."))?
        }
        IndexProfile::Transcription => {
            transcription_expected(&index).context(Unverified("Invalid transcription index."))?
        }
        IndexProfile::SpeechTranscription => speech_transcription_expected(&index)
            .context(Unverified("Invalid speech-transcription index."))?,
        IndexProfile::Component(component) => component_expected(&index, component).context(
            Unverified("The index does not hold the requested component."),
        )?,
    };
    #[cfg(windows)]
    local(root).context(Unverified("Expected a local T1 runner."))?;
    let result = list(root, tree, &[CHECKED], &check).and_then(|files| {
        let mut listing = Sha256::new_with_prefix(pin);
        for file in &files {
            listing.update(&file.stamp);
        }
        let listing = hex(&listing.finalize());
        let checked = root.join(CHECKED);
        if launch && fs::read_to_string(&checked).is_ok_and(|digest| digest == listing) {
            return Ok(());
        }
        hash(&files, &check)?;
        if launch {
            // The times are from before the hashing, so a later change shows at the next launch.
            // Without this file, that launch only takes longer.
            let _ = fs::write(checked, listing);
        }
        Ok(())
    });
    check()?;
    if result.is_err() {
        recheck(root);
    }
    result.context(Unverified(match profile {
        IndexProfile::T1 => "The installed T1 runner does not match the index.",
        IndexProfile::Speech | IndexProfile::Component(Component::Speech) => {
            "The installed speech runner does not match the index."
        }
        IndexProfile::Transcription | IndexProfile::Component(Component::Transcription) => {
            "The installed transcription runner does not match the index."
        }
        IndexProfile::SpeechTranscription => {
            "The installed speech-transcription runner does not match the index."
        }
    }))?;
    Ok(index.entries.len())
}

/// The desktop's tests reuse its fixtures and scenarios.
#[cfg(any(test, feature = "test-support"))]
pub mod tests;
