//! The voices a person cloned: `<name>.wav`, the recording, and `<name>.json`, its words and
//! language, in one folder outside the cache. The folder is the archive: a WAV put there becomes
//! a voice once the clone page writes down what it says, and renaming the file renames the voice.

use super::{
    check_recording,
    inspect::{self, read_file},
    reference_text,
};
use crate::{models::catalog, profiles, profiles::LANGUAGES};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::OnceLock,
};

/// Keep the voice editor's 21 GiB threshold for the larger reader.
fn model() -> &'static str {
    static MODEL: OnceLock<&'static str> = OnceLock::new();
    MODEL.get_or_init(|| model_for(profiles::memory()))
}

fn model_for(memory: Option<u64>) -> &'static str {
    if memory.is_some_and(|bytes| bytes >= 21 << 30) {
        "qwen3-tts:1.7b-base"
    } else {
        crate::models::CLONER
    }
}

/// Saved voices keep their original reader. Check that exact binding before
/// offering a language or loading a pair from disk.
pub fn binding(code: &str) -> Result<&'static catalog::Reference> {
    let model = match LANGUAGES.iter().position(|&(id, _)| id == code) {
        Some(0..10) => model(),
        Some(10..30) => profiles::VOXCPM,
        _ => profiles::OMNIVOICE,
    };
    catalog::reference(model, None)
        .ok()
        .filter(|binding| binding.languages().any(|id| id == code))
        .context("No voice model here supports this language.")
}

/// The file in Boubou's data folder that keeps the folder a person chose.
pub(super) const SETTING: &str = "voices-folder";
pub(super) const LARGEST: u64 = crate::audio::MAX_INPUT_BYTES as u64;
/// Audio a person may drop into the folder that only the clone page can turn into a voice.
const OTHER_AUDIO: [&str; 9] = [
    "mp3", "m4a", "aac", "aif", "aiff", "flac", "ogg", "opus", "caf",
];

/// Boubou's own data folder, which no cleaner or sync service treats as disposable:
/// `~/Library/Application Support/boubou` on macOS, `~/.local/share/boubou` on Linux.
pub(super) fn data() -> Result<PathBuf> {
    dirs::data_dir()
        .map(|data| data.join("boubou"))
        .context("Cannot find a folder for your voices. Set BOUBOU_VOICES_DIR or --voices-dir.")
}

const SETTING_ERROR: &str = "Cannot confirm the saved voice folder. Restore voices-folder before changing it or use --voices-dir temporarily.";

/// Use the selected library without importing recordings from the cache.
pub fn open(chosen: Option<PathBuf>) -> Result<PathBuf> {
    match chosen {
        Some(chosen) => Ok(std::path::absolute(chosen)?),
        None => Ok(inspect::saved_folder(&data()?).context(SETTING_ERROR)?.0),
    }
}

/// Makes `folder` ready to keep voices in. A chosen folder whose drive is not connected is not
/// made again in its place.
pub fn ready(folder: &Path) -> Result<()> {
    ready_in(&data()?, folder)
}

fn ready_in(data: &Path, folder: &Path) -> Result<()> {
    let own = folder == data.join("voices");
    ensure!(
        own || folder.parent().is_some_and(Path::is_dir),
        "The folder that keeps your voices, {}, is missing. Connect its drive, or choose another with `boubou voices --folder <path>`.",
        folder.display()
    );
    create_folder(folder)
}

pub(super) fn owned_folder(folder: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let metadata = folder.symlink_metadata()?;
    ensure!(
        metadata.is_dir() && metadata.uid() == unsafe { libc::geteuid() },
        "Choose a folder you own without symbolic links."
    );
    Ok(())
}

fn create_folder(folder: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(folder)
        .with_context(|| format!("Cannot make the folder {}", folder.display()))?;
    owned_folder(folder)
}

/// What `gather` did with each voice, by name.
#[derive(Debug, Default, PartialEq)]
pub struct Moved {
    pub moved: Vec<String>,
    /// Left where they were, as `to` has a file of the same name.
    pub kept: Vec<String>,
}

fn absent(path: &Path) -> bool {
    path.symlink_metadata()
        .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
}

/// Copy only complete voices and recordings awaiting transcription. Record
/// every publication so earlier copies can be undone if a later one fails.
fn gather(
    from: &Path,
    to: &Path,
    copies: &mut Vec<(String, String, String)>,
    pending: &mut Vec<PathBuf>,
) -> Result<Moved> {
    let mut found = Moved::default();
    if absent(from) {
        return Ok(found);
    }
    owned_folder(from)?;
    if same(from, to) {
        return Ok(found);
    }
    let library = scan(from);
    let mut renamed = renamed_words(from)?;
    let pairs = library
        .voices
        .into_iter()
        .map(|v| (v.name, Some(v.revision)));
    let recordings = library.unheard.into_iter().map(|name| (name, None));
    for (name, revision) in pairs.chain(recordings).collect::<BTreeMap<_, _>>() {
        let audio = format!("{name}.wav");
        let metadata = format!("{name}.json");
        // A link or directory in place of the words is not a dropped WAV.
        if revision.is_none() && !absent(&from.join(&metadata)) {
            continue;
        }
        if !absent(&to.join(&audio)) || !absent(&to.join(&metadata)) {
            found.kept.push(name);
            continue;
        }
        let mut original = metadata.clone();
        let (wav, words) = if let Some(revision) = revision {
            let (wav, raw) = confirmed_pair(from, &name, &revision)?;
            (wav, Some(raw))
        } else if let Some((source, revision)) = renamed.remove(&name) {
            let wav = inspect::recording(from, &name)?;
            let raw = check_revision(&name, &wav, &from.join(&source), &revision)?;
            pending.push(from.join(&metadata));
            pending.push(from.join(&source).with_extension("wav"));
            original = source;
            (wav, Some(raw))
        } else {
            let wav = read_file(&from.join(&audio))?;
            check_recording(&wav)?;
            (wav, None)
        };
        let mut files = vec![(audio.as_str(), Some(wav.as_slice()))];
        if let Some(raw) = &words {
            files.push((metadata.as_str(), Some(raw)));
        }
        edit_files(to, &files, false, None, |_| Ok(()))?;
        copies.push((audio.clone(), audio, digest(&wav)));
        if let Some(raw) = words {
            copies.push((original, metadata, digest(&raw)));
        } else {
            pending.push(from.join(&metadata));
            pending.push(to.join(&metadata));
        }
        found.moved.push(name);
    }
    Ok(found)
}

fn private_file(path: &Path) -> io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(path)
}

fn temporary_name() -> Result<String> {
    let mut random = [0; 16];
    fs::File::open("/dev/urandom")?.read_exact(&mut random)?;
    Ok(format!(".{}.part", crate::assets::hex(&random)))
}

/// Never overwrite an existing voice, including a dangling symlink.
fn new_file(path: &Path, fill: impl FnOnce(&mut fs::File) -> Result<()>) -> Result<()> {
    let mut out = private_file(path)?;
    let result = fill(&mut out).and_then(|()| Ok(out.sync_all()?));
    if result.is_err() {
        let _ = fs::remove_file(path);
    }
    result
}

/// Create privately on the same volume. Never follow a pre-existing temporary path.
fn atomic(path: &Path, write: impl FnOnce(&mut fs::File) -> Result<()>) -> Result<()> {
    if path.symlink_metadata().is_ok() {
        inspect::open_file(path)?;
    }
    let partial = path.with_file_name(temporary_name()?);
    new_file(&partial, write)?;
    let result = fs::rename(&partial, path);
    if result.is_err() {
        let _ = fs::remove_file(partial);
    }
    Ok(result?)
}

/// Write one local voice file without exposing partial or world-readable data.
pub fn write(path: &Path, content: &[u8]) -> Result<()> {
    owned_folder(path.parent().context("A voice needs a folder.")?)?;
    atomic(path, |out| Ok(out.write_all(content)?))
}

// Both operations are atomic on the voice volume. In particular, a dangling
// symlink occupies a new name and a swap never creates a missing destination.
fn publish(from: &Path, to: &Path, replace: bool) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    use libc::{RENAME_EXCHANGE as SWAP, RENAME_NOREPLACE as NEW, renameat2 as rename};
    #[cfg(target_os = "macos")]
    use libc::{RENAME_EXCL as NEW, RENAME_SWAP as SWAP, renameatx_np as rename};
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    let from = CString::new(from.as_os_str().as_bytes())?;
    let to = CString::new(to.as_os_str().as_bytes())?;
    let flags = if replace { SWAP } else { NEW };
    let result = unsafe {
        rename(
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            flags,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

const CHANGED: &str = "The voice changed. Refresh the page and try again.";

fn check_revision(name: &str, audio: &[u8], words: &Path, revision: &str) -> Result<Vec<u8>> {
    check_recording(audio)?;
    let raw = read_file(words)?;
    let previous = Voice::from_words(name.into(), &raw, &digest(audio))?;
    ensure!(previous.revision == revision, CHANGED);
    Ok(raw)
}

fn confirmed_pair(folder: &Path, name: &str, revision: &str) -> Result<(Vec<u8>, Vec<u8>)> {
    let audio = inspect::recording(folder, name)?;
    inspect::check_names(folder, name)?;
    let words = check_revision(name, &audio, &folder.join(format!("{name}.json")), revision)?;
    Ok((audio, words))
}

/// Read the recording only if the pair still matches the displayed revision.
pub fn confirmed_recording(folder: &Path, name: &str, revision: &str) -> Result<Vec<u8>> {
    Ok(confirmed_pair(folder, name, revision)?.0)
}

/// Save both files, or just the words for a recording already here.
pub fn save(
    folder: &Path,
    name: &str,
    wav: Option<&[u8]>,
    words: &Value,
    replace: Option<&str>,
) -> Result<()> {
    edit(folder, name, wav, Some(words), replace)
}

pub fn remove(folder: &Path, name: &str, revision: &str) -> Result<()> {
    edit(folder, name, None, None, Some(revision))
}

// New files move into the library, deleted files move out, and replacements
// exchange places. Every move can be reversed if the next operation fails.
fn edit(
    folder: &Path,
    name: &str,
    wav: Option<&[u8]>,
    words: Option<&Value>,
    replace: Option<&str>,
) -> Result<()> {
    ensure!(named(name) && !built_in(name), "Choose a local voice name.");
    let audio = format!("{name}.wav");
    let metadata = format!("{name}.json");
    let deleting = words.is_none();
    let swap = !deleting && replace.is_some();
    let verify = |at: &Path| -> Result<()> {
        if let Some(words) = words
            && wav.is_none()
        {
            let bytes = read_file(&folder.join(&audio))?;
            ensure!(words["sha256"] == digest(&bytes), CHANGED);
            if let Some(expected) = replace {
                check_revision(name, &bytes, &at.join(&metadata), expected)?;
            }
        } else if let Some(expected) = replace {
            confirmed_recording(at, name, expected)?;
        }
        Ok(())
    };

    let raw = words.map(Value::to_string);
    let mut files = Vec::new();
    if deleting || wav.is_some() {
        files.push((audio.as_str(), wav));
    }
    files.push((metadata.as_str(), raw.as_deref().map(str::as_bytes)));
    edit_files(folder, &files, swap, None, verify)
}

/// Publish the selected files together, or stage their removal for absent content.
/// Verify the originals before the edit and the displaced files before discarding them.
fn edit_files(
    folder: &Path,
    changes: &[(&str, Option<&[u8]>)],
    swap: bool,
    locked: Option<&Path>,
    verify: impl Fn(&Path) -> Result<()>,
) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    owned_folder(folder)?;
    let directory = fs::File::open(folder)?;
    let stage = folder.join(temporary_name()?);
    fs::DirBuilder::new().mode(0o700).create(&stage)?;
    let mut files = Vec::new();
    let mut published = 0;
    let result = (|| {
        for &(file, content) in changes {
            let path = folder.join(file);
            let part = stage.join(file);
            if let Some(content) = content {
                new_file(&part, |out| Ok(out.write_all(content)?))?;
                let inode = part.symlink_metadata()?.ino();
                files.push((part, path, Some((inode, content))));
            } else {
                files.push((path, part, None));
            }
        }
        // Check the actual displaced bytes too. A sync service need not
        // respect the editor's directory lock.
        if !locked.is_some_and(|held| same(held, folder)) {
            directory.lock()?;
        }
        verify(folder)?;
        for (from, to, _) in &files {
            publish(from, to, swap)?;
            published += 1;
        }
        verify(&stage)
    })();
    if result.is_err() {
        let mut restored = true;
        for (from, to, installed) in files[..published].iter().rev() {
            // Restore each unaffected file. Never discard a different writer's
            // bytes if it raced the rollback itself.
            let ours = |path: &Path| {
                installed.is_none_or(|(inode, content)| {
                    path.symlink_metadata()
                        .is_ok_and(|meta| meta.ino() == inode)
                        && read_file(path).is_ok_and(|bytes| bytes == content)
                })
            };
            restored &= ours(to) && publish(to, from, swap).is_ok() && ours(from);
        }
        ensure!(
            restored,
            "The voice changed during recovery. The backup remains in the voice folder."
        );
    }
    fs::remove_dir_all(stage)?;
    result
}

/// Keeps voices in `to` from now on, with the ones in `from`. Returns the folder, as written.
pub fn choose(from: &Path, to: &Path) -> Result<(PathBuf, Moved)> {
    choose_in(&data()?, from, to)
}

fn select_folder(
    data: &Path,
    previous: &(PathBuf, Option<inspect::Version>),
    destination: Option<&str>,
    locked: Option<&Path>,
    verify: impl Fn() -> Result<()>,
) -> Result<()> {
    let selected = |folder: &Path| inspect::saved_folder(folder).context(SETTING_ERROR);
    let after = destination.map_or_else(|| data.join("voices"), PathBuf::from);
    let text = destination.map(|path| format!("{path}\n"));
    let check = || {
        ensure!(selected(data)? == *previous, SETTING_ERROR);
        Ok(())
    };
    if text.is_none() && previous.1.is_none() {
        verify()?;
        return check();
    }
    // The data folder can itself be the source, whose lock we already hold.
    let changes = [(SETTING, text.as_deref().map(str::as_bytes))];
    edit_files(
        data,
        &changes,
        text.is_some() && previous.1.is_some(),
        locked,
        |dir| {
            if dir == data {
                return check();
            }
            let (old, displaced) = selected(dir)?;
            if let Some(expected) = &previous.1 {
                ensure!(
                    old == previous.0 && displaced.is_some_and(|v| expected.moved(&v)),
                    SETTING_ERROR
                );
            } else {
                ensure!(displaced.is_none(), SETTING_ERROR);
            }
            verify()?;
            let (folder, current) = selected(data)?;
            ensure!(
                folder == after && current.is_some() == text.is_some(),
                SETTING_ERROR
            );
            Ok(())
        },
    )
}

// A new recording or corrected sidecar can arrive while the move waits
// for either directory lock. Check names and versions, including orphans.
fn sources(folder: &Path) -> Result<BTreeMap<String, inspect::Version>> {
    let mut files = BTreeMap::new();
    if !absent(folder) {
        owned_folder(folder)?;
        for entry in fs::read_dir(folder)? {
            let entry = entry?;
            let path = entry.path();
            if let Some((name, ext)) = parts(&path)
                && named(&name)
                && matches!(ext.as_str(), "wav" | "json")
                && let Ok(version) = inspect::Version::at(&path)
            {
                files.insert(
                    entry.file_name().into_string().ok().context(CHANGED)?,
                    version,
                );
            }
        }
    }
    Ok(files)
}

fn choose_in(data: &Path, from: &Path, to: &Path) -> Result<(PathBuf, Moved)> {
    let previous = inspect::saved_folder(data).context(SETTING_ERROR)?;
    create_folder(to)?;
    let to = fs::canonicalize(to)?;
    let path = to.to_str().context("Choose a folder with a UTF-8 name.")?;
    create_folder(data)?;
    let default = data.join("voices");
    let own = owned_folder(&default).is_ok() && same(&to, &default);
    let destination = (!own).then_some(path);
    let before = sources(from)?;
    let mut copies = Vec::new();
    let mut pending = Vec::new();
    let copied = gather(from, &to, &mut copies, &mut pending);
    if copies.is_empty() {
        let found = copied?;
        select_folder(data, &previous, destination, None, || {
            ensure!(sources(from)? == before, CHANGED);
            Ok(())
        })?;
        return Ok((to, found));
    }
    let delete: Vec<_> = copies
        .iter()
        .map(|(source, _, _)| (source.as_str(), None))
        .collect();
    let verify = |originals: &Path, published: &Path| -> Result<()> {
        owned_folder(originals)?;
        owned_folder(published)?;
        for (source, target, expected) in &copies {
            ensure!(
                digest(&read_file(&originals.join(source))?) == *expected
                    && digest(&read_file(&published.join(target))?) == *expected,
                CHANGED
            );
        }
        Ok(())
    };
    let moved = copied.and_then(|found| {
        let mut remaining = before.clone();
        for (source, _, _) in &copies {
            ensure!(remaining.remove(source).is_some(), CHANGED);
        }
        let renames: Vec<_> = copies
            .iter()
            .filter_map(|(source, target, _)| {
                (source != target).then_some((source.as_str(), target.as_str()))
            })
            .collect();
        edit_files(from, &delete, false, None, |dir| {
            let check = || {
                verify(dir, &to)?;
                let expected = if dir == from { &before } else { &remaining };
                ensure!(&sources(from)? == expected, CHANGED);
                ensure!(pending.iter().all(|file| absent(file)), CHANGED);
                Ok(())
            };
            if dir == from {
                check_renames(from, &renames)?;
                check()
            } else {
                // Recheck the displaced originals and copies while the selection
                // itself can still be rolled back. Taking its lock may have waited.
                select_folder(data, &previous, destination, Some(from), check)
            }
        })?;
        Ok(found)
    });
    match moved {
        Ok(found) => Ok((to, found)),
        Err(error) => {
            // Never discard a copy if the other side changed during recovery.
            let undo: Vec<_> = copies
                .iter()
                .map(|(_, target, _)| (target.as_str(), None))
                .collect();
            edit_files(&to, &undo, false, None, |dir| verify(from, dir))
                .context("The move could not be undone. Check both voice folders.")?;
            Err(error)
        }
    }
}

/// Whether a sync service may copy `folder` off this computer: iCloud's Desktop, Documents and
/// Drive folders, and the services under `~/Library/CloudStorage`.
pub fn synced(folder: &Path) -> bool {
    dirs::home_dir().is_some_and(|home| synced_in(folder, &home))
}

fn synced_in(folder: &Path, home: &Path) -> bool {
    let folder = fs::canonicalize(folder).unwrap_or_else(|_| folder.to_owned());
    let home = fs::canonicalize(home).unwrap_or_else(|_| home.to_owned());
    [
        "Desktop",
        "Documents",
        "Library/Mobile Documents",
        "Library/CloudStorage",
    ]
    .iter()
    .any(|synced| folder.starts_with(home.join(synced)))
}

/// `folder` as a person reads it, with their home folder as `~`.
fn shown(folder: &Path) -> String {
    dirs::home_dir().map_or_else(
        || folder.display().to_string(),
        |home| shown_in(folder, &home),
    )
}

fn shown_in(folder: &Path, home: &Path) -> String {
    match folder.strip_prefix(home) {
        Ok(inside) if inside.as_os_str().is_empty() => "~".into(),
        Ok(inside) => format!("~/{}", inside.display()),
        Err(_) => folder.display().to_string(),
    }
}

/// A file's name without its extension, and the extension in lowercase.
pub(super) fn parts(path: &Path) -> Option<(String, String)> {
    let name = path.file_name()?.to_str()?;
    if name.starts_with('.') {
        return None;
    }
    let (stem, extension) = name.rsplit_once('.')?;
    Some((stem.to_owned(), extension.to_ascii_lowercase()))
}

/// Whether `name` is one the clone page gives: lowercase letters, digits, - and _, up to 32.
pub fn named(name: &str) -> bool {
    name.len() <= 32
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'))
}

/// Qwen3-TTS's own speakers keep their names.
pub fn built_in(name: &str) -> bool {
    profiles::VOICES
        .iter()
        .any(|(speaker, _)| speaker.eq_ignore_ascii_case(name))
}

/// A name the page gives, as close to `stem` as it can be.
fn suggest(stem: &str) -> String {
    let mut name = String::new();
    for c in stem.to_ascii_lowercase().chars() {
        match c {
            'a'..='z' | '0'..='9' => name.push(c),
            '_' if !name.is_empty() => name.push(c),
            _ if !name.is_empty() && !name.ends_with('-') => name.push('-'),
            _ => {}
        }
    }
    name.truncate(32);
    let name = name.trim_end_matches('-');
    if name.is_empty() {
        "my-voice".into()
    } else {
        name.into()
    }
}

/// What to do about a file named `stem`, when it is not a name a voice can have.
fn misnamed(stem: &str) -> Option<String> {
    if !named(stem) {
        let name = suggest(stem);
        return Some(format!(
            "Rename it {name}.wav: lowercase letters, digits, - and _."
        ));
    }
    built_in(stem).then(|| format!("{stem} is a built-in voice. Rename it, such as {stem}-2.wav."))
}

pub(super) fn digest(content: &[u8]) -> String {
    crate::assets::hex(&Sha256::digest(content))
}

fn saved_reader(words: &Value, sum: &str) -> Result<profiles::Reader> {
    ensure!(
        words.get("sha256").is_none_or(|saved| saved == sum),
        "The recording and reference words do not match. Restore the matching pair."
    );
    Ok(binding(words["language"].as_str().unwrap_or_default())?.reader)
}

/// A voice in the folder, ready to speak.
#[derive(Debug, PartialEq)]
pub struct Voice {
    pub name: String,
    /// Its language's code, such as `zh`.
    pub language: &'static str,
    pub(super) title: &'static str,
    pub(super) reader: profiles::Reader,
    pub text: String,
    revision: String,
}

impl Voice {
    pub(super) fn from_words(name: String, raw: &[u8], sum: &str) -> Result<Self> {
        let words: Value = serde_json::from_slice(raw)
            .context("Invalid voice metadata. Check the reference words and language")?;
        let text = words["text"]
            .as_str()
            .and_then(reference_text)
            .context("Expected 1 to 500 reference characters.")?;
        let &(language, title) = LANGUAGES
            .iter()
            .find(|(code, _)| words["language"] == *code)
            .context("Choose a supported voice language.")?;
        Ok(Self {
            revision: digest(format!("{name}:{sum}:{}", digest(raw)).as_bytes()),
            name,
            language,
            title,
            reader: saved_reader(&words, sum)?,
            text: text.to_owned(),
        })
    }
}

/// What the folder holds.
#[derive(Debug, Default, PartialEq)]
pub struct Scan {
    pub voices: Vec<Voice>,
    /// Recordings whose words nobody wrote down yet, by name: the clone page does.
    pub unheard: Vec<String>,
    /// Files that cannot be voices as they are, each with what to do.
    pub attention: Vec<(String, String)>,
}

/// Reads the folder without changing it.
pub fn scan(folder: &Path) -> Scan {
    let mut found = Scan::default();
    let Ok(entries) = owned_folder(folder).and_then(|()| Ok(fs::read_dir(folder)?)) else {
        return found;
    };
    // Each name's files, by extension.
    let mut stems: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    for entry in entries.flatten() {
        if let Some((stem, extension)) = parts(&entry.path())
            && entry.file_type().is_ok_and(|kind| kind.is_file())
        {
            let file = entry.file_name().to_string_lossy().into_owned();
            stems.entry(stem).or_default().insert(extension, file);
        }
    }
    for (stem, files) in stems {
        let (wav, json) = (files.get("wav"), files.get("json"));
        let other = OTHER_AUDIO.iter().find_map(|kind| files.get(*kind));
        let Some(wav) = wav else {
            if let Some(audio) = other {
                let hint = "Only WAV files become voices. Export it as WAV, or upload it on the clone page.";
                found.attention.push((audio.clone(), hint.into()));
            } else if let Some(json) = json.filter(|_| named(&stem)) {
                let hint = format!(
                    "Its recording, {stem}.wav, is missing. Put it back, or delete this file."
                );
                found.attention.push((json.clone(), hint));
            }
            continue;
        };
        if let Some(hint) = misnamed(&stem) {
            found.attention.push((wav.clone(), hint));
            continue;
        }
        // Boubou finds a voice's files by their names, on file systems that tell case apart too.
        if let Some(file) = [Some(wav), json]
            .into_iter()
            .flatten()
            .find(|file| !(file.ends_with(".wav") || file.ends_with(".json")))
        {
            let lower = format!(
                "{stem}.{}",
                file.rsplit('.')
                    .next()
                    .unwrap_or_default()
                    .to_ascii_lowercase()
            );
            found
                .attention
                .push((file.clone(), format!("Rename it {lower}, in lowercase.")));
            continue;
        }
        let sum = match read_file(&folder.join(wav)).and_then(|bytes| {
            check_recording(&bytes)?;
            Ok(digest(&bytes))
        }) {
            Ok(sum) => sum,
            Err(hint) => {
                found.attention.push((wav.clone(), hint.to_string()));
                continue;
            }
        };
        let Some(json) = json else {
            found.unheard.push(stem);
            continue;
        };
        let voice =
            read_file(&folder.join(json)).and_then(|bytes| Voice::from_words(stem, &bytes, &sum));
        match voice {
            Ok(voice) => found.voices.push(voice),
            Err(hint) => found.attention.push((json.clone(), hint.to_string())),
        }
    }
    found
}

/// A digest must identify one pending recording and one valid set of words.
/// Never resolve an ambiguous rename by directory order.
fn renamed_words(folder: &Path) -> Result<BTreeMap<String, (String, String)>> {
    let mut recordings = BTreeMap::new();
    let mut candidates = Vec::new();
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        let path = entry.path();
        let Some((stem, extension)) = parts(&path) else {
            continue;
        };
        if !named(&stem) || !entry.file_type()?.is_file() {
            continue;
        }
        if extension == "json" && absent(&path.with_extension("wav")) {
            candidates.push(entry.file_name().into_string().ok().context(CHANGED)?);
        } else if extension == "wav"
            && !built_in(&stem)
            && absent(&path.with_extension("json"))
            && let Ok(bytes) = read_file(&path)
        {
            recordings
                .entry(digest(&bytes))
                .and_modify(|name| *name = None)
                .or_insert(Some(stem));
        }
    }
    let mut matches = BTreeMap::new();
    for source in candidates {
        if recordings.is_empty() {
            break;
        }
        if let Ok(bytes) = read_file(&folder.join(&source))
            && let Ok(words) = serde_json::from_slice::<Value>(&bytes)
            && let Some(sum) = words["sha256"].as_str()
            && let Some(name) = recordings.get(sum).and_then(Option::as_ref)
            && let Ok(voice) = Voice::from_words(name.clone(), &bytes, sum)
            && matches
                .insert(voice.name, (source, voice.revision))
                .is_some()
        {
            // A second valid sidecar excludes this digest, including any later candidates.
            matches.remove(name);
            recordings.remove(sum);
        }
    }
    Ok(matches)
}

// An unpaired recording or second set of words can arrive while publication waits for the lock.
fn check_renames(folder: &Path, renames: &[(&str, &str)]) -> Result<()> {
    if !renames.is_empty() {
        let available = renamed_words(folder)?;
        for &(source, target) in renames {
            let name = target.strip_suffix(".json").context(CHANGED)?;
            ensure!(
                available.get(name).is_some_and(|(file, _)| file == source),
                CHANGED
            );
        }
    }
    Ok(())
}

/// Gives each voice the digest of its recording, and the words of a renamed recording back to it
/// by that digest.
pub fn tidy(folder: &Path) -> Result<()> {
    if absent(folder) {
        return Ok(());
    }
    owned_folder(folder)?;
    let found = scan(folder);
    let path = |name: &str, extension| folder.join(format!("{name}.{extension}"));
    let mut renamed = renamed_words(folder)?;
    for name in &found.unheard {
        let Some((source, revision)) = renamed.remove(name) else {
            continue;
        };
        let wav = path(name, "wav");
        let bytes = read_file(&wav)?;
        let words = folder.join(&source);
        let raw = check_revision(name, &bytes, &words, &revision)?;
        let target = format!("{name}.json");
        edit_files(
            folder,
            &[(&source, None), (&target, Some(&raw))],
            false,
            None,
            |dir| {
                ensure!(
                    absent(&words.with_extension("wav"))
                        && read_file(&dir.join(&source))? == raw
                        && read_file(&wav)? == bytes,
                    CHANGED
                );
                if dir == folder {
                    check_renames(folder, &[(&source, &target)])?;
                } else {
                    ensure!(read_file(&folder.join(&target))? == raw, CHANGED);
                }
                Ok(())
            },
        )?;
    }
    for voice in &found.voices {
        let mut words: Value = serde_json::from_slice(&read_file(&path(&voice.name, "json"))?)?;
        if words.get("sha256").is_none() {
            words["sha256"] = digest(&read_file(&path(&voice.name, "wav"))?).into();
            save(folder, &voice.name, None, &words, Some(&voice.revision))?;
        }
    }
    Ok(())
}

/// Whether two paths name one folder.
fn same(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// Writes the voices `names` names, or all of them, to the zip file `zip`.
pub fn export(folder: &Path, names: &[String], zip: &Path) -> Result<Vec<String>> {
    let mut chosen = Vec::new();
    atomic(zip, |out| {
        chosen = archive(folder, names, out)?;
        Ok(())
    })?;
    Ok(chosen)
}

/// Stream the editor download from a file unlinked before any recording is written.
pub fn download(folder: &Path, names: &[String]) -> Result<fs::File> {
    use std::io::Seek;
    let path = std::env::temp_dir().join(temporary_name()?);
    let mut file = private_file(&path)?;
    fs::remove_file(path)?;
    archive(folder, names, &mut file)?;
    file.rewind()?;
    Ok(file)
}

fn archive(folder: &Path, names: &[String], out: &mut fs::File) -> Result<Vec<String>> {
    let voices = scan(folder).voices;
    for name in names {
        ensure!(
            voices.iter().any(|voice| voice.name == *name),
            "No voice is named {name}."
        );
    }
    ensure!(!voices.is_empty(), "There are no voices to export yet.");
    let mut chosen = Vec::new();
    let mut writer = zip::ZipWriter::new(out);
    let options = zip::write::SimpleFileOptions::default().unix_permissions(0o600);
    for voice in voices {
        let name = voice.name;
        if !names.is_empty() && !names.contains(&name) {
            continue;
        }
        let (wav, words) = confirmed_pair(folder, &name, &voice.revision)?;
        for (extension, bytes) in [("wav", wav), ("json", words)] {
            writer.start_file(format!("{name}.{extension}"), options)?;
            writer.write_all(&bytes)?;
        }
        chosen.push(name);
    }
    writer.finish()?;
    Ok(chosen)
}

/// What `import` did with each voice in a zip file.
#[derive(Debug, Default, PartialEq)]
pub struct Imported {
    /// Each voice added, by its name in the zip file and its name here.
    pub added: Vec<(String, String)>,
    /// Each file left out, and why.
    pub skipped: Vec<(String, String)>,
}

/// Adds the voices in the zip file `zip` to `folder`. A voice whose name is taken by another
/// gets the next free name, such as mom-2; one that is already here is left out.
pub fn import(folder: &Path, zip: &Path) -> Result<Imported> {
    import_reader(folder, inspect::open_file(zip)?)
}

pub fn import_reader(folder: &Path, zip: impl Read + io::Seek) -> Result<Imported> {
    let mut archive = zip::ZipArchive::new(zip).context("Not a zip file of voices")?;
    let mut found = Imported::default();
    let mut remaining = 512u64 << 20;
    // The recording and words of each name, by extension.
    let mut voices = BTreeMap::new();
    for index in 0..archive.len() {
        let entry = archive.by_index(index)?;
        let Some(path) = entry.enclosed_name().filter(|_| entry.is_file()) else {
            continue;
        };
        if path.starts_with("__MACOSX") {
            continue;
        }
        let Some((stem, extension)) = parts(&path) else {
            continue;
        };
        if !matches!(extension.as_str(), "wav" | "json") {
            continue;
        }
        let file = format!("{stem}.{extension}");
        if entry.size() > LARGEST {
            found
                .skipped
                .push((file, "It is too large to be a voice.".into()));
            continue;
        }
        let mut content = Vec::new();
        let length = entry.size();
        remaining = remaining
            .checked_sub(length)
            .context("Voice archive exceeds 512 MiB")?;
        entry.take(length + 1).read_to_end(&mut content)?;
        ensure!(content.len() as u64 == length, "Invalid voice entry size");
        let files = voices
            .entry((stem, path.parent().unwrap_or(Path::new("")).to_owned()))
            .or_insert_with(BTreeMap::new);
        ensure!(
            files.insert(extension, content).is_none(),
            "Repeated file in voice archive."
        );
    }
    create_folder(folder)?;
    let path = |name: &str, extension| folder.join(format!("{name}.{extension}"));
    'voices: for ((stem, _), mut files) in voices {
        let json = files.remove("json");
        let Some(wav) = files.remove("wav") else {
            let hint = "Its recording is not in the zip file.";
            found.skipped.push((format!("{stem}.json"), hint.into()));
            continue;
        };
        if let Err(hint) = check_recording(&wav) {
            found
                .skipped
                .push((format!("{stem}.wav"), hint.to_string()));
            continue;
        }
        let words = json
            .as_deref()
            .and_then(|bytes| serde_json::from_slice::<Value>(bytes).ok());
        let sum = digest(&wav);
        if let Some(words) = &words
            && let Err(hint) = saved_reader(words, &sum)
        {
            found
                .skipped
                .push((format!("{stem}.json"), hint.to_string()));
            continue;
        }
        let base = if named(&stem) {
            stem.clone()
        } else {
            suggest(&stem)
        };
        let mut name = base.clone();
        for number in 2.. {
            if !built_in(&name) {
                let here = path(&name, "wav");
                if read_file(&here).is_ok_and(|here| digest(&here) == sum) {
                    found
                        .skipped
                        .push((format!("{stem}.wav"), format!("{name} is already here.")));
                    continue 'voices;
                }
                if here.symlink_metadata().is_err()
                    && path(&name, "json").symlink_metadata().is_err()
                {
                    break;
                }
            }
            let suffix = format!("-{number}");
            let mut start = base.clone();
            start.truncate(32 - suffix.len());
            name = format!("{start}{suffix}");
        }
        if let Some(mut words) = words
            && let Some(text) = words["text"].as_str().and_then(reference_text)
        {
            words["text"] = text.to_owned().into();
            words["sha256"] = sum.into();
            save(folder, &name, Some(&wav), &words, None)?;
        } else {
            // Keep the recording so the editor can transcribe it again.
            new_file(&path(&name, "wav"), |file| Ok(file.write_all(&wav)?))?;
            if json.is_some() {
                found.skipped.push((
                    format!("{stem}.json"),
                    "Expected 1 to 500 reference characters.".into(),
                ));
            }
        }
        found.added.push((stem, name));
    }
    Ok(found)
}

/// The folder and what it holds, as the clone page reads it.
pub fn listing(folder: &Path) -> Value {
    list(folder, true)
}

fn list(folder: &Path, editor: bool) -> Value {
    let scan = scan(folder);
    let voices: Vec<_> = scan
        .voices
        .iter()
        .map(|voice| {
            let mut entry = json!({
                "name": voice.name,
                "language": voice.language,
                "speaks": voice.title,
                "text": voice.text,
                "reader": format!("{:?}", voice.reader),
            });
            if editor {
                entry["revision"] = voice.revision.clone().into();
            }
            entry
        })
        .collect();
    let attention: Vec<_> = scan
        .attention
        .iter()
        .map(|(file, hint)| json!({"file": file, "hint": hint}))
        .collect();
    json!({
        "folder": folder,
        "shown": shown(folder),
        // The folder Boubou keeps voices in unless a person chose another: its data folder.
        "default": data().is_ok_and(|data| same(&data.join("voices"), folder)),
        "synced": synced(folder),
        "voices": voices,
        "unheard": scan.unheard,
        "attention": attention,
        // Every language a voice can be in, for the page to offer when Whisper guessed wrong.
        "languages": LANGUAGES
            .iter()
            .filter_map(|(code, title)| {
                let reader = binding(code).ok()?.reader;
                Some(json!({"code": code, "title": title, "reader": format!("{reader:?}")}))
            })
            .collect::<Vec<_>>(),
    })
}

/// A warning for a folder that a sync service may copy off this computer.
pub const SYNCED: &str = "This folder may sync to iCloud or another cloud service, so your voices may leave this computer.";

/// Prints the folder and what it holds, for `boubou voices`.
pub fn print(folder: &Path) {
    let scan = scan(folder);
    println!("Voices in {}", folder.display());
    if synced(folder) {
        println!("{SYNCED}");
    }
    if scan.voices.is_empty() && scan.unheard.is_empty() {
        println!(
            "\nNo voices yet. Clone one with `boubou clone`, or put a WAV file of one voice here."
        );
    }
    for voice in &scan.voices {
        println!("\n{} · {}", voice.name, voice.title);
    }
    if !scan.unheard.is_empty() {
        println!(
            "\nWaiting for their words: {}. Open `boubou clone` to write down what each says.",
            scan.unheard.join(", ")
        );
    }
    if !scan.attention.is_empty() {
        println!("\nNeeds attention:");
        for (file, hint) in &scan.attention {
            println!("  {file}: {hint}");
        }
    }
}

/// `boubou voices`: chooses another folder, exports or imports when asked, then lists the
/// folder, for a person or, in JSON, for the clone page.
pub fn command(
    folder: &Path,
    to: Option<PathBuf>,
    zip_to: Option<PathBuf>,
    zip_from: Option<PathBuf>,
    names: &[String],
    json: bool,
) -> Result<()> {
    let skipped = |files: Vec<(String, String)>| {
        Value::Array(
            files
                .into_iter()
                .map(|(file, why)| json!({"file": file, "why": why}))
                .collect(),
        )
    };
    let mut done = serde_json::Map::new();
    let mut said = Vec::new();
    let mut folder = folder.to_owned();
    if let Some(to) = to {
        let (chosen, moved) = choose(&folder, &to)?;
        if !moved.moved.is_empty() {
            said.push(format!(
                "Moved {} to {}.",
                moved.moved.join(", "),
                chosen.display()
            ));
        }
        for name in &moved.kept {
            said.push(format!(
                "Kept {name} in {}: {} already has a voice with that name.",
                folder.display(),
                chosen.display()
            ));
        }
        done.insert("moved".into(), json!(moved.moved));
        done.insert("kept".into(), json!(moved.kept));
        if json {
            let left = if same(&folder, &chosen) {
                Vec::new()
            } else {
                scan(&folder).attention
            };
            done.insert("skipped".into(), skipped(left));
        }
        folder = chosen;
    } else {
        tidy(&folder)?;
    }
    if let Some(zip) = zip_to {
        let exported = export(&folder, names, &zip)?;
        said.push(format!(
            "Wrote {} to {}.",
            exported.join(", "),
            zip.display()
        ));
        done.insert("exported".into(), json!(exported));
    }
    if let Some(zip) = zip_from {
        let imported = import(&folder, &zip)?;
        for (from, to) in &imported.added {
            said.push(match from == to {
                true => format!("Added {to}."),
                false => format!("Added {from} as {to}."),
            });
        }
        for (file, why) in &imported.skipped {
            said.push(format!("Left out {file}: {why}"));
        }
        let added: Vec<_> = imported
            .added
            .iter()
            .map(|(from, to)| json!({"from": from, "to": to}))
            .collect();
        done.insert("added".into(), json!(added));
        done.insert("skipped".into(), skipped(imported.skipped));
    }
    if json {
        let mut listed = list(&folder, false);
        listed
            .as_object_mut()
            .expect("a listing is an object")
            .extend(done);
        println!("{listed}");
    } else {
        for line in &said {
            println!("{line}");
        }
        if !said.is_empty() {
            println!();
        }
        print(&folder);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::voices::{keep, recording};

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("boubou-library-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(fs::canonicalize(dir).unwrap())
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn files(folder: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(folder)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn failed_second_publication_rolls_back_only_the_new_recording() -> Result<()> {
        use std::os::unix::fs::symlink;
        let dir = TestDir::new("new-voice");
        let folder = &dir.0;
        keep(folder, "me", "en");
        let wav = fs::read(folder.join("me.wav"))?;
        let words = json!({"text":"Hello.", "language":"en", "sha256":digest(&wav)});
        let second = folder.join("next.json");
        fs::write(&second, b"unpaired")?;
        let save_new = || save(folder, "next", Some(&wav), &words, None);
        assert!(save_new().is_err());
        assert_eq!(fs::read(&second)?, b"unpaired");
        fs::remove_file(&second)?;
        symlink("missing", &second)?;
        assert!(save_new().is_err());
        assert_eq!(fs::read_link(&second)?, Path::new("missing"));
        assert_eq!(files(folder), ["me.json", "me.wav", "next.json"]);
        Ok(())
    }

    #[test]
    fn moving_a_recording_rechecks_late_corrections_before_switching_folders() -> Result<()> {
        use std::{
            thread,
            time::{Duration, Instant},
        };
        let data = TestDir::new("late-correction");
        let from = data.0.join("voices");
        let to = data.0.join("next");
        keep(&from, "new", "en");
        tidy(&from)?;
        let words = fs::read(from.join("new.json"))?;
        fs::remove_file(from.join("new.json"))?;
        thread::scope(|scope| -> Result<()> {
            let lock = fs::File::open(&data.0)?;
            lock.lock()?;
            let moving = scope.spawn(|| choose_in(&data.0, &from, &to));
            let until = Instant::now() + Duration::from_secs(5);
            while from.join("new.wav").exists() {
                assert!(!moving.is_finished() && Instant::now() < until);
                thread::sleep(Duration::from_millis(1));
            }
            fs::write(from.join("old.json"), &words)?;
            drop(lock);
            assert!(moving.join().unwrap().is_err());
            Ok(())
        })?;
        assert_eq!(files(&from), ["new.wav", "old.json"]);
        assert!(files(&to).is_empty() && absent(&data.0.join(SETTING)));
        choose_in(&data.0, &from, &to)?;
        assert_eq!(fs::read(to.join("new.json"))?, words);
        Ok(())
    }

    #[test]
    fn moving_a_library_takes_only_its_voices_and_untranscribed_recordings() -> Result<()> {
        use std::os::unix::fs::symlink;
        let source = TestDir::new("source");
        let target = TestDir::new("target");
        let (from, to) = (&source.0, &target.0);
        keep(from, "voice", "en");
        let words = br#"{ "language": "en", "text": "Hello.", "extra": true }"#;
        fs::write(from.join("voice.json"), words)?;
        fs::copy(from.join("voice.wav"), from.join("pending.wav"))?;
        fs::write(from.join("notes.json"), b"{}")?;
        fs::write(from.join("other.wav"), b"not a recording")?;
        keep(from, "invalid", "en");
        fs::write(from.join("invalid.json"), b"{}")?;
        keep(from, "taken", "en");
        symlink("missing", to.join("taken.json"))?;
        let data = TestDir::new("move-choice");
        let (_, moved) = choose_in(&data.0, from, to)?;
        assert_eq!(moved.moved, ["pending", "voice"]);
        assert_eq!(moved.kept, ["taken"]);
        assert_eq!(fs::read(to.join("voice.json"))?, words);
        assert_eq!(fs::read_link(to.join("taken.json"))?, Path::new("missing"));
        assert_eq!(
            files(to),
            ["pending.wav", "taken.json", "voice.json", "voice.wav"]
        );
        assert_eq!(
            files(from),
            [
                "invalid.json",
                "invalid.wav",
                "notes.json",
                "other.wav",
                "taken.json",
                "taken.wav"
            ]
        );
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn locked_words_restore_the_original_after_failed_replacement_and_relocation() -> Result<()> {
        use std::os::fd::AsRawFd;
        let dir = TestDir::new("swap");
        let target = TestDir::new("relocate");
        let folder = &dir.0;
        keep(folder, "me", "en");
        tidy(folder)?;
        let original = scan(folder).voices.pop().unwrap();
        let mut replacement = fs::read(folder.join("me.wav"))?;
        replacement[100] ^= 1;
        let words = json!({"text":"New text", "language":"en", "sha256":digest(&replacement)});
        let file = fs::File::open(folder.join("me.json"))?;
        let lock = |flags| unsafe { libc::fchflags(file.as_raw_fd(), flags) };
        assert_eq!(lock(libc::UF_IMMUTABLE), 0);
        let result = save(
            folder,
            "me",
            Some(&replacement),
            &words,
            Some(&original.revision),
        );
        let data = TestDir::new("locked-choice");
        let relocation = choose_in(&data.0, folder, &target.0);
        let wav = folder.join("me.wav");
        let renamed = folder.join("renamed.wav");
        fs::rename(&wav, &renamed)?;
        let repair = tidy(folder);
        assert_eq!(lock(0), 0);
        fs::rename(&renamed, &wav)?;
        assert!(repair.is_err());
        assert!(relocation.is_err());
        assert!(files(&target.0).is_empty());
        assert_eq!(
            result.unwrap_err().downcast::<io::Error>()?.kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(files(folder), ["me.json", "me.wav"]);
        assert_eq!(scan(folder).voices, [original]);
        let (_, moved) = choose_in(&data.0, folder, &target.0)?;
        assert_eq!(moved.moved, ["me"]);
        assert!(files(folder).is_empty());
        assert_eq!(scan(&target.0).voices.len(), 1);
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_locked_folder_choice_keeps_the_original_library_retriable() -> Result<()> {
        use std::os::fd::AsRawFd;
        let data = TestDir::new("locked-setting");
        let source = data.0.join("original");
        let setting = data.0.join(SETTING);
        keep(&source, "me", "en");
        tidy(&source)?;
        let words = fs::read(source.join("me.json"))?;
        fs::rename(source.join("me.wav"), source.join("renamed.wav"))?;
        keep(&source, "pending", "zh");
        fs::remove_file(source.join("pending.json"))?;
        let original = files(&source);
        write(&setting, format!("{}\n", source.display()).as_bytes())?;
        let file = fs::File::open(&setting)?;
        for target in [data.0.join("other"), data.0.join("voices")] {
            assert_eq!(
                unsafe { libc::fchflags(file.as_raw_fd(), libc::UF_IMMUTABLE) },
                0
            );
            let moved = choose_in(&data.0, &source, &target);
            assert_eq!(unsafe { libc::fchflags(file.as_raw_fd(), 0) }, 0);
            assert!(moved.is_err());
            assert_eq!(inspect::saved_folder(&data.0)?.0, source);
            assert_eq!(files(&source), original);
            assert!(files(&target).is_empty());
        }
        let (chosen, _) = choose_in(&data.0, &source, &data.0.join("other"))?;
        assert_eq!(
            files(&chosen),
            ["pending.wav", "renamed.json", "renamed.wav"]
        );
        assert_eq!(fs::read(chosen.join("renamed.json"))?, words);
        assert!(files(&source).is_empty());
        Ok(())
    }

    #[test]
    fn late_words_and_stale_recordings_do_not_replace_a_different_voice() -> Result<()> {
        let dir = TestDir::new("late-words");
        let folder = &dir.0;
        keep(folder, "me", "en");
        let audio = folder.join("me.wav");
        let metadata = folder.join("me.json");
        let original = fs::read(&metadata)?;
        let wav = fs::read(&audio)?;
        let words = json!({"text":"New text", "language":"en", "sha256":digest(&wav)});
        let revision = scan(folder).voices.pop().unwrap().revision;
        assert!(save(folder, "me", None, &words, None).is_err());
        assert_eq!(fs::read(&metadata)?, original);
        let mut changed = wav.clone();
        changed[100] ^= 1;
        fs::write(&audio, &changed)?;
        assert!(save(folder, "me", Some(&wav), &words, Some(&revision)).is_err());
        assert!(remove(folder, "me", &revision).is_err());
        assert_eq!(fs::read(&metadata)?, original);
        assert_eq!(fs::read(&audio)?, changed);
        fs::remove_file(&metadata)?;
        assert!(save(folder, "me", None, &words, None).is_err());
        assert!(save(folder, "me", Some(&wav), &words, None).is_err());
        assert!(!metadata.exists());
        assert_eq!(fs::read(&audio)?, changed);
        Ok(())
    }

    #[test]
    fn the_chosen_folder_is_kept_and_takes_the_voices_along() {
        let dir = TestDir::new("choose");
        let data = dir.0.join("data");
        let selected = || inspect::saved_folder(&data).unwrap().0;
        assert_eq!(selected(), data.join("voices"));
        keep(&data.join("voices"), "me", "en");

        let archive = dir.0.join("Archive/Boubou voices");
        let (folder, moved) = choose_in(&data, &data.join("voices"), &archive).unwrap();
        assert_eq!(folder, archive);
        assert_eq!(moved.moved, ["me"]);
        assert_eq!(selected(), archive);
        assert_eq!(scan(&archive).voices.len(), 1);
        assert!(files(&data.join("voices")).is_empty());

        // Choosing the default folder again forgets the choice.
        let (folder, _) = choose_in(&data, &archive, &data.join("voices")).unwrap();
        assert_eq!(folder, data.join("voices"));
        assert!(!data.join(SETTING).exists());
        assert_eq!(selected(), data.join("voices"));
        assert_eq!(scan(&folder).voices.len(), 1);

        // A chosen folder on a drive that is not connected is not made again.
        let unplugged = dir.0.join("Volumes/Drive/voices");
        assert!(
            ready_in(&data, &unplugged)
                .unwrap_err()
                .to_string()
                .contains("is missing")
        );
        assert!(!dir.0.join("Volumes").exists());
        ready_in(&data, &archive.join("more")).unwrap();
        fs::remove_dir_all(&data).unwrap();
        ready_in(&data, &data.join("voices")).unwrap();
        assert!(data.join("voices").is_dir());

        // A relative path written by hand is not a folder Boubou can find again.
        fs::write(data.join(SETTING), "voices\n").unwrap();
        assert!(inspect::saved_folder(&data).is_err());
        assert!(choose_in(&data, &data.join("voices"), &archive).is_err());
        assert_eq!(fs::read(data.join(SETTING)).unwrap(), b"voices\n");
    }

    #[test]
    fn computers_with_room_clone_with_the_larger_model() {
        let gib = |gib: u64| Some(gib << 30);
        assert_eq!(model_for(gib(128)), "qwen3-tts:1.7b-base");
        assert_eq!(model_for(gib(24)), "qwen3-tts:1.7b-base");
        assert_eq!(model_for(gib(16)), "qwen3-tts:0.6b-base");
        assert_eq!(model_for(gib(8)), "qwen3-tts:0.6b-base");
        assert_eq!(model_for(None), "qwen3-tts:0.6b-base");
    }

    #[test]
    fn folders_are_shown_from_home() {
        let home = Path::new("/Users/ana");
        let support = home.join("Library/Application Support/boubou/voices");
        assert_eq!(
            shown_in(&support, home),
            "~/Library/Application Support/boubou/voices"
        );
        assert_eq!(shown_in(home, home), "~");
        assert_eq!(shown_in(Path::new("/Volumes/x"), home), "/Volumes/x");
        // Another person's home is not this one.
        assert_eq!(shown_in(Path::new("/Users/anabel"), home), "/Users/anabel");
    }

    #[test]
    fn synced_folders_are_named() {
        let home = Path::new("/Users/someone");
        for folder in [
            "Desktop/voices",
            "Documents",
            "Library/Mobile Documents/com~apple~CloudDocs/voices",
            "Library/CloudStorage/Dropbox/voices",
        ] {
            assert!(synced_in(&home.join(folder), home), "{folder}");
        }
        for folder in [
            "Library/Application Support/boubou/voices",
            "Voices",
            "DesktopVoices",
        ] {
            assert!(!synced_in(&home.join(folder), home), "{folder}");
        }
    }

    #[test]
    fn names_are_lowercase_letters_digits_dashes_and_underscores() {
        for name in ["me", "mom-2", "uncle_bo", "7", &"a".repeat(32)] {
            assert!(named(name), "{name}");
        }
        for name in ["", "Mom", "my voice", "-me", "_me", "妈妈", &"a".repeat(33)] {
            assert!(!named(name), "{name}");
        }
        assert_eq!(suggest("My Voice (take 2)"), "my-voice-take-2");
        assert_eq!(suggest("--Grandpa--"), "grandpa");
        assert_eq!(suggest("妈妈"), "my-voice");
        assert_eq!(suggest(&"Ab".repeat(20)).len(), 32);
        assert_eq!(misnamed("me"), None);
        assert!(misnamed("Ryan").unwrap().starts_with("Rename it ryan.wav"));
        assert!(misnamed("ryan").unwrap().contains("built-in"));
    }

    #[test]
    fn dropped_files_are_listed_with_what_to_do() {
        let dir = TestDir::new("scan");
        let folder = &dir.0;
        keep(folder, "me", "en");
        keep(folder, "mom", "zh");
        // A recording dropped in, waiting for its words.
        fs::copy(folder.join("me.wav"), folder.join("dad.wav")).unwrap();
        // A name the page would not give, a built-in voice's, and a clip that is not WAV.
        fs::copy(folder.join("me.wav"), folder.join("My Voice.wav")).unwrap();
        fs::copy(folder.join("me.wav"), folder.join("aiden.wav")).unwrap();
        fs::write(folder.join("kid.m4a"), "m4a").unwrap();
        // Extensions in capitals, which file systems that tell case apart would not find.
        fs::copy(folder.join("me.wav"), folder.join("loud.WAV")).unwrap();
        fs::copy(folder.join("me.wav"), folder.join("cat.wav")).unwrap();
        fs::copy(folder.join("me.json"), folder.join("cat.JSON")).unwrap();
        // Unreadable audio, a recording too short, words without a recording, and words
        // that cannot be read.
        fs::write(folder.join("bad.wav"), "not audio").unwrap();
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: 48000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut short = hound::WavWriter::create(folder.join("short.wav"), spec).unwrap();
        for _ in 0..48000 * 2 {
            short.write_sample(1000i16).unwrap();
        }
        short.finalize().unwrap();
        fs::copy(folder.join("me.json"), folder.join("gone.json")).unwrap();
        fs::copy(folder.join("me.wav"), folder.join("pet.wav")).unwrap();
        fs::write(
            folder.join("pet.json"),
            r#"{"text":"Salve.","language":"la"}"#,
        )
        .unwrap();
        // Hidden and other files are not voices.
        fs::write(folder.join(".kid.wav.part"), "half").unwrap();
        fs::write(folder.join("notes.txt"), "mine").unwrap();

        let found = scan(folder);
        let names: Vec<_> = found
            .voices
            .iter()
            .map(|voice| voice.name.as_str())
            .collect();
        assert_eq!(names, ["me", "mom"]);
        assert_eq!(found.voices[1].title, "Chinese");
        assert!(crate::voices::read(Some(folder.clone()), "pet").is_err());
        // The page offers every language a voice can be in, each with what reads it.
        let languages = listing(folder)["languages"].as_array().unwrap().clone();
        let whisper = catalog::recognition("whisper-large-v3-turbo", None).unwrap();
        let generation = catalog::generation("Qwen3.5-4B-Q4_K_M", None).unwrap();
        assert_eq!(languages.len(), 96);
        for (code, title) in LANGUAGES {
            assert!(whisper.accepts_language(code));
            assert_eq!(generation.reply_language(code), Some((code, title)));
            let offered = languages.iter().any(|language| language["code"] == code);
            assert_eq!(offered, !matches!(code, "fo" | "la" | "mg" | "su"));
        }
        assert_eq!(
            languages[0],
            json!({"code": "en", "title": "English", "reader": "Qwen"})
        );
        for (code, reader) in [("th", "VoxCpm"), ("yue", "OmniVoice")] {
            let language = languages.iter().find(|item| item["code"] == code).unwrap();
            assert_eq!(language["reader"], reader);
        }
        assert_eq!(found.unheard, ["dad"]);
        let attention: Vec<_> = found
            .attention
            .iter()
            .map(|(file, _)| file.as_str())
            .collect();
        assert_eq!(
            attention,
            [
                "My Voice.wav",
                "aiden.wav",
                "bad.wav",
                "cat.JSON",
                "gone.json",
                "kid.m4a",
                "loud.WAV",
                "pet.json",
                "short.wav"
            ]
        );
        let hint = |file| {
            &found
                .attention
                .iter()
                .find(|(name, _)| name == file)
                .unwrap()
                .1
        };
        assert!(hint("My Voice.wav").starts_with("Rename it my-voice.wav"));
        assert!(hint("bad.wav").starts_with("Boubou cannot read"));
        assert!(hint("short.wav").starts_with("It lasts 1 s. Give 3 to 30"));
        assert!(hint("gone.json").contains("gone.wav, is missing"));
        assert!(hint("kid.m4a").starts_with("Only WAV files"));
        assert_eq!(hint("loud.WAV"), "Rename it loud.wav, in lowercase.");
        assert_eq!(hint("cat.JSON"), "Rename it cat.json, in lowercase.");
        // Tidying passes them by, and the voices stay as they are.
        tidy(folder).unwrap();
        assert_eq!(scan(folder).voices.len(), 2);
        assert!(scan(&folder.join("nowhere")).voices.is_empty());
    }

    #[test]
    fn a_rename_requires_one_recording_and_one_valid_set_of_words() -> Result<()> {
        let dir = TestDir::new("ambiguous");
        let folder = &dir.0;
        keep(folder, "old", "zh");
        let wav = folder.join("new.wav");
        fs::rename(folder.join("old.wav"), &wav)?;
        let sum = digest(&fs::read(&wav)?);
        let manifest = json!({"sha256": sum, "track": 3}).to_string();
        fs::write(folder.join("manifest.json"), &manifest)?;
        fs::remove_file(folder.join("old.json"))?;
        tidy(folder)?;
        assert_eq!(scan(folder).unheard, ["new"]);
        assert_eq!(fs::read_to_string(folder.join("manifest.json"))?, manifest);

        let words = json!({"sha256":sum, "language":"zh", "text":"Corrected."}).to_string();
        fs::write(folder.join("old.json"), &words)?;
        fs::write(folder.join("other.json"), &words)?;
        tidy(folder)?;
        assert!(absent(&folder.join("new.json")));
        fs::remove_file(folder.join("other.json"))?;
        fs::copy(&wav, folder.join("other.wav"))?;
        tidy(folder)?;
        assert_eq!(scan(folder).unheard, ["new", "other"]);

        fs::remove_file(folder.join("other.wav"))?;
        let to = folder.join("chosen");
        choose_in(&folder.join("data"), folder, &to)?;
        assert_eq!(fs::read_to_string(to.join("new.json"))?, words);
        assert_eq!(scan(&to).voices[0].language, "zh");
        assert_eq!(fs::read_to_string(folder.join("manifest.json"))?, manifest);
        Ok(())
    }

    #[test]
    fn a_renamed_recording_keeps_its_words() {
        let dir = TestDir::new("rename");
        let folder = &dir.0;
        keep(folder, "me", "zh");
        tidy(folder).unwrap();
        let words: Value =
            serde_json::from_slice(&fs::read(folder.join("me.json")).unwrap()).unwrap();
        assert_eq!(words["text"], "Hello.");
        assert_eq!(
            words["sha256"],
            digest(&fs::read(folder.join("me.wav")).unwrap())
        );

        fs::rename(folder.join("me.wav"), folder.join("alice.wav")).unwrap();
        assert_eq!(scan(folder).unheard, ["alice"]);
        tidy(folder).unwrap();
        let found = scan(folder);
        assert_eq!(found.voices.len(), 1);
        assert_eq!(
            (found.voices[0].name.as_str(), found.voices[0].language),
            ("alice", "zh")
        );
        assert!(found.attention.is_empty());

        // A recording of something else gets no words that are not its own.
        keep(folder, "bob", "en");
        tidy(folder).unwrap();
        fs::rename(folder.join("bob.wav"), folder.join("robert.wav")).unwrap();
        fs::copy(folder.join("alice.wav"), folder.join("carol.wav")).unwrap();
        fs::remove_file(folder.join("alice.json")).unwrap();
        tidy(folder).unwrap();
        let found = scan(folder);
        assert_eq!(found.voices[0].name, "robert");
        assert_eq!(found.unheard, ["alice", "carol"]);
        fs::copy(folder.join("alice.wav"), folder.join("robert.wav")).unwrap();
        tidy(folder).unwrap();
        let found = scan(folder);
        assert!(found.voices.is_empty());
        assert!(found.attention[0].1.contains("do not match"));
    }
    #[test]
    fn files_samples_and_imports_require_supported_reference_words_and_language() -> Result<()> {
        let dir = TestDir::new("words");
        let here = dir.0.join("saved");
        keep(&here, "me", "en");
        let wav = recording(&here, "me")?;
        for (count, language, valid) in [(500, "en", true), (501, "en", false), (10, "la", false)] {
            let text = format!(" {} ", "声".repeat(count));
            let words = json!({"text": text, "language":language}).to_string();
            fs::write(here.join("me.json"), &words)?;
            assert_eq!(crate::voices::read(Some(here.clone()), "me").is_ok(), valid);
            assert_eq!(
                crate::voices::Pinned::sample(catalog::QWEN_BASE, &wav, &text, language).is_ok(),
                valid
            );
            assert_eq!(scan(&here).voices.len(), usize::from(valid));
            let mut zip = zip::ZipWriter::new(io::Cursor::new(Vec::new()));
            let options = zip::write::SimpleFileOptions::default();
            zip.start_file("me.wav", options)?;
            zip.write_all(&wav)?;
            zip.start_file("me.json", options)?;
            zip.write_all(words.as_bytes())?;
            let destination = dir.0.join(count.to_string());
            let imported = import_reader(&destination, zip.finish()?)?;
            assert_eq!(imported.skipped.is_empty(), valid);
            assert_eq!(destination.join("me.json").exists(), valid);
            if valid {
                let read =
                    |folder: &Path| crate::voices::read(Some(folder.into()), "me")?.reference();
                assert_eq!(read(&here)?.1, text.trim());
                assert_eq!(read(&destination)?.1, text.trim());
            }
            if language == "la" {
                // Never turn an explicitly unsupported pair into a different auto-detected voice.
                assert!(imported.added.is_empty());
                assert!(scan(&destination).unheard.is_empty());
            } else {
                assert_eq!(recording(&destination, "me")?, wav);
            }
        }
        Ok(())
    }

    #[test]
    fn recordings_and_archives_do_not_follow_links_or_escape_the_library() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
        let dir = TestDir::new("links");
        let folder = dir.0.join("voices");
        keep(&folder, "me", "en");
        let wav = folder.join("me.wav");
        let zip = dir.0.join("voices.zip");
        let audio = recording(&folder, "me").unwrap();
        assert!(recording(&folder, "../me").is_err());
        let alias = dir.0.join("alias");
        symlink(&folder, &alias).unwrap();
        assert!(recording(&alias, "me").is_err());
        assert!(scan(&alias).voices.is_empty());
        let extra = folder.join("another.wav");
        fs::hard_link(&wav, &extra).unwrap();
        assert!(recording(&folder, "me").is_err());
        assert!(export(&folder, &[], &zip).is_err());
        fs::remove_file(&extra).unwrap();
        symlink(&wav, &extra).unwrap();
        assert!(recording(&folder, "another").is_err());
        assert!(write(&extra, b"").is_err());
        assert_eq!(read_file(&wav).unwrap(), audio);
        let huge = folder.join("large.wav");
        fs::File::create_new(huge)
            .unwrap()
            .set_len(crate::audio::MAX_INPUT_BYTES as u64 + 1)
            .unwrap();
        assert!(recording(&folder, "large").is_err());
        export(&folder, &[], &zip).unwrap();
        assert_eq!(zip.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        let download = download(&folder, &[]).unwrap();
        assert_eq!(download.metadata().unwrap().nlink(), 0);
        let target = dir.0.join("imported");
        fs::create_dir(&target).unwrap();
        let missing = dir.0.join("missing");
        symlink(&missing, target.join("me.json")).unwrap();
        let added = import_reader(&target, download).unwrap();
        assert_eq!(added.added, [("me".into(), "me-2".into())]);
        assert!(!missing.exists());
        for name in ["me-2.wav", "me-2.json"] {
            assert_eq!(target.join(name).metadata().unwrap().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn exported_voices_import_under_free_names() {
        let dir = TestDir::new("zip");
        let (here, there) = (dir.0.join("here"), dir.0.join("there"));
        keep(&here, "me", "en");
        keep(&here, "mom", "zh");
        let zip = dir.0.join("voices.zip");
        assert_eq!(export(&here, &[], &zip).unwrap(), ["me", "mom"]);
        assert!(
            export(&here, &["dad".into()], &zip)
                .unwrap_err()
                .to_string()
                .contains("dad")
        );
        assert!(export(&there, &[], &zip).is_err());

        // Into an empty folder, every voice keeps its name.
        let added = import(&there, &zip).unwrap();
        assert_eq!(
            added.added,
            [("me".into(), "me".into()), ("mom".into(), "mom".into())]
        );
        // Import adds the recording digest, just as the editor does on open.
        tidy(&here).unwrap();
        assert_eq!(scan(&there).voices, scan(&here).voices);

        // A voice already here is left out; another voice with a taken name gets the next free one.
        // Here, mom and mom-2 are recordings of someone else.
        keep(&there, "dad", "en");
        fs::copy(there.join("dad.wav"), there.join("mom.wav")).unwrap();
        fs::rename(there.join("dad.wav"), there.join("mom-2.wav")).unwrap();
        fs::rename(there.join("dad.json"), there.join("mom.json")).unwrap();
        let added = import(&there, &zip).unwrap();
        assert_eq!(added.added, [("mom".into(), "mom-3".into())]);
        assert_eq!(
            added.skipped,
            [("me.wav".into(), "me is already here.".into())]
        );
        let mom = scan(&there)
            .voices
            .into_iter()
            .find(|voice| voice.name == "mom-3")
            .unwrap();
        assert_eq!(mom.language, "zh");

        // A zip file from elsewhere: names to fix, a built-in voice's, folders, recordings
        // without words, words without recordings and files that are not voices.
        let zip = dir.0.join("other.zip");
        let mut writer = zip::ZipWriter::new(fs::File::create(&zip).unwrap());
        let options = zip::write::SimpleFileOptions::default();
        let recording = fs::read(here.join("me.wav")).unwrap();
        let second = fs::read(here.join("mom.wav")).unwrap();
        let words = fs::read(here.join("me.json")).unwrap();
        let mut other = recording.clone();
        *other.last_mut().unwrap() ^= 1;
        for (file, content) in [
            ("Voices/My Voice.wav", other.as_slice()),
            ("_sample.wav", &recording),
            ("_sample.json", &words),
            ("___.wav", &recording),
            ("ryan.wav", &second),
            ("partial.wav", &recording[..recording.len() - 2]),
            ("changed.wav", &recording),
            (
                "changed.json",
                br#"{"language":"en","text":"Hello.","sha256":"wrong"}"#,
            ),
            ("__MACOSX/._ryan.wav", b"resource"),
            ("lone.json", b"{}"),
            ("noise.wav", b"noise"),
            ("readme.txt", b"hi"),
        ] {
            writer.start_file(file, options).unwrap();
            writer.write_all(content).unwrap();
        }
        writer.finish().unwrap();
        let added = import(&there, &zip).unwrap();
        assert_eq!(
            added.added,
            [
                ("My Voice".into(), "my-voice".into()),
                ("___".into(), "my-voice-2".into()),
                ("_sample".into(), "sample".into()),
                ("ryan".into(), "ryan-2".into())
            ]
        );
        let skipped: Vec<_> = added
            .skipped
            .iter()
            .map(|(file, _)| file.as_str())
            .collect();
        assert_eq!(
            skipped,
            ["changed.json", "lone.json", "noise.wav", "partial.wav"]
        );
        let imported = scan(&there);
        assert_eq!(
            imported.unheard,
            ["mom-2", "my-voice", "my-voice-2", "ryan-2"]
        );
        assert!(imported.voices.iter().any(|v| v.name == "sample"));
        assert!(import(&there, &here.join("me.wav")).is_err());
    }
}
