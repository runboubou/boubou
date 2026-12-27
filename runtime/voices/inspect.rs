//! Read just the selected pair. Neither migration nor the editor's repairs belong here.

use super::{Pinned, Source, check_recording, library::*, reader_name};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{ErrorKind, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::SystemTime,
};

const CHANGED: &str =
    "The voice changed during inspection. Wait for both files to finish syncing and try again.";

#[derive(Clone, PartialEq, Serialize)]
pub(super) struct Version {
    file: (u64, u64, Option<SystemTime>),
    length: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl Version {
    fn of(meta: fs::Metadata) -> Result<Self> {
        ensure!(
            meta.is_file()
                && meta.nlink() == 1
                && meta.mode() & 0o400 != 0
                && meta.uid() == unsafe { libc::geteuid() },
            "Use your own readable regular files without links."
        );
        Ok(Self {
            file: (meta.dev(), meta.ino(), meta.created().ok()),
            length: meta.len(),
            modified: (meta.mtime(), meta.mtime_nsec()),
            changed: (meta.ctime(), meta.ctime_nsec()),
        })
    }

    pub(super) fn at(path: &Path) -> Result<Self> {
        Self::of(path.symlink_metadata()?)
    }

    // A rename can update ctime. The caller also checks the saved path.
    pub(super) fn moved(&self, other: &Self) -> bool {
        self.file == other.file && self.length == other.length && self.modified == other.modified
    }

    fn open(&self, path: &Path) -> Result<fs::File> {
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        ensure!(*self == Self::of(file.metadata()?)?, CHANGED);
        Ok(file)
    }

    fn read(&self, path: &Path) -> Result<Vec<u8>> {
        ensure!(self.length <= LARGEST, "A voice file exceeds 25 MiB.");
        let file = self.open(path)?;
        let mut bytes = Vec::with_capacity(self.length as usize);
        file.take(self.length + 1).read_to_end(&mut bytes)?;
        ensure!(bytes.len() as u64 == self.length, CHANGED);
        Ok(bytes)
    }

    // A write through a memory mapping can leave both timestamps unchanged.
    // Compare against the bytes we inspected without allocating a second copy.
    fn verify(&self, path: &Path, bytes: &[u8]) -> Result<()> {
        let mut file = self.open(path)?;
        let mut buffer = [0; 16 * 1024];
        for expected in bytes.chunks(buffer.len()) {
            let actual = &mut buffer[..expected.len()];
            file.read_exact(actual)?;
            ensure!(actual == expected, CHANGED);
        }
        ensure!(file.read(&mut buffer[..1])? == 0, CHANGED);
        Ok(())
    }
}

pub(super) fn read_file(path: &Path) -> Result<Vec<u8>> {
    let version = Version::at(path)?;
    let bytes = version.read(path)?;
    ensure!(Version::at(path)? == version, CHANGED);
    Ok(bytes)
}

pub(super) fn open_file(path: &Path) -> Result<fs::File> {
    Version::at(path)?.open(path)
}

/// Read one dropped recording for the editor's native recognizer.
pub fn recording(folder: &Path, name: &str) -> Result<Vec<u8>> {
    ensure!(named(name) && !built_in(name), "Choose a local voice name.");
    owned_folder(folder)?;
    read_file(&folder.join(format!("{name}.wav")))
}

// Only an absent setting selects the default. Keep the version too, so changing
// the choice and restoring the same path during inspection is still detected.
pub(super) fn saved_folder(data: &Path) -> Result<(PathBuf, Option<Version>)> {
    let setting = data.join(SETTING);
    let version = match setting.symlink_metadata() {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok((data.join("voices"), None)),
        other => Version::of(other?)?,
    };
    let bytes = version.read(&setting)?;
    ensure!(Version::at(&setting)? == version, CHANGED);
    let text = std::str::from_utf8(&bytes)?;
    let path = PathBuf::from(text.strip_suffix('\n').unwrap_or(text));
    ensure!(
        path.is_absolute() && !text.contains('\0'),
        "Expected an absolute folder"
    );
    Ok((path, Some(version)))
}

fn opaque(fields: impl Serialize) -> Result<String> {
    Ok(URL_SAFE_NO_PAD.encode(Sha256::digest(serde_json::to_vec(&fields)?)))
}

// A direct lookup can ignore case. The library groups extensions without regard
// to case but requires the actual filenames to be lowercase.
pub(super) fn check_names(folder: &Path, name: &str) -> Result<()> {
    const LOWER: &str = "Keep one lowercase .wav file and one lowercase .json file for this voice.";
    let mut found = 0;
    for entry in fs::read_dir(folder).context("Cannot check filenames in the voice folder")? {
        let entry = entry?;
        let path = entry.path();
        if let Some((stem, extension)) = parts(&path)
            && stem == name
            && matches!(extension.as_str(), "wav" | "json")
            && entry.file_type()?.is_file()
        {
            ensure!(path.extension() == Some(extension.as_ref()), LOWER);
            found += 1;
        }
    }
    ensure!(found == 2, LOWER);
    Ok(())
}

#[derive(Clone)]
pub(super) struct Files([(PathBuf, Version, String); 2]);

impl Files {
    pub(super) fn changed(&self) -> bool {
        self.0.iter().any(|(path, version, _)| {
            !path
                .parent()
                .is_some_and(|folder| owned_folder(folder).is_ok())
                || !Version::at(path).is_ok_and(|now| now == *version)
        })
    }

    pub(super) fn reference(&self) -> Result<(Vec<u8>, String)> {
        let load = |(path, version, hash): &(PathBuf, Version, String)| {
            let bytes = version.read(path)?;
            ensure!(digest(&bytes) == *hash, CHANGED);
            Ok::<_, anyhow::Error>(bytes)
        };
        let wav = load(&self.0[0])?;
        let meta: Value = serde_json::from_slice(&load(&self.0[1])?)?;
        ensure!(!self.changed(), CHANGED);
        Ok((
            wav,
            meta["text"]
                .as_str()
                .and_then(super::reference_text)
                .context(CHANGED)?
                .to_owned(),
        ))
    }
}

/// Reads and checks the voice `name` without changing the library.
pub fn read(chosen: Option<PathBuf>, name: &str) -> Result<Pinned> {
    Ok(entry(chosen, name)?.0)
}

fn entry(chosen: Option<PathBuf>, name: &str) -> Result<(Pinned, String, String)> {
    ensure!(
        named(name) && !built_in(name),
        "Choose a cloned voice by its lowercase library name."
    );
    let select = || {
        chosen
            .clone()
            .map_or_else(|| saved_folder(&data()?), |path| Ok((path, None)))
            .context("Cannot read the saved voice folder. Choose one with --voices-dir")
    };
    let (folder, setting) = select()?;
    let wav = folder.join(format!("{name}.wav"));
    let metadata = folder.join(format!("{name}.json"));
    // Check both names before either read and again after consuming both files. A
    // replacement can leave an open handle pointing to the old, unchanged bytes.
    let versions = || -> Result<_> {
        owned_folder(&folder)?;
        Ok((
            Version::at(&wav)
                .context("Cannot find the voice recording. Check the name and folder")?,
            Version::at(&metadata)
                .context("Missing reference words. Wait for the voice to finish syncing")?,
        ))
    };
    let (audio, words) = versions()?;
    check_names(&folder, name)?;
    let bytes = audio
        .read(&wav)
        .context("Cannot read the voice recording")?;
    let raw = words
        .read(&metadata)
        .context("Cannot read the reference words")?;
    check_recording(&bytes)?;
    let sum = digest(&bytes);
    let voice = Voice::from_words(name.to_owned(), &raw, &sum)?;
    let reader = voice.reader;
    let entry_id = opaque(("entry", unsafe { libc::geteuid() }, name, audio.file))?;
    let revision = opaque((
        "revision",
        &entry_id,
        &audio,
        &words,
        &sum,
        &voice.text,
        voice.language,
        reader_name(reader),
    ))?;
    audio
        .verify(&wav, &bytes)
        .context("Cannot confirm the voice recording")?;
    words
        .verify(&metadata, &raw)
        .context("Cannot confirm the reference words")?;
    check_names(&folder, name)?;
    let pinned = (audio, words);
    ensure!(
        versions()? == pinned && select()? == (folder, setting),
        CHANGED
    );
    let (audio, words) = pinned;
    Ok((
        Pinned {
            language: (voice.language, voice.title),
            reader,
            source: Source::Files(Box::new(Files([
                (wav, audio, sum),
                (metadata, words, digest(&raw)),
            ]))),
        },
        entry_id,
        revision,
    ))
}

pub fn inspect(chosen: Option<PathBuf>, name: &str, json: bool) -> Result<()> {
    let (voice, entry_id, revision) = entry(chosen, name)?;
    let (code, title) = voice.language;
    let reader = voice.reader_name();
    if json {
        println!(
            "{}",
            json!({
                "entry_id": entry_id, "revision": revision, "language": code,
                "reader": reader, "grants_access": false,
                "export_includes": ["recording", "reference_words"],
            })
        );
    } else {
        println!("Language  {title} ({code})\nReader    {reader}");
        println!("Local ID  {entry_id}\nRevision  {revision}");
        println!(
            "Inspection grants no access. An export includes the recording and reference words."
        );
    }
    Ok(())
}

#[test]
fn verification_checks_the_last_byte_even_when_file_attributes_match() {
    let path = std::env::temp_dir().join(format!("boubou-verify-{}", std::process::id()));
    let mut snapshot = vec![0; 64 * 1024 + 1];
    fs::File::create_new(&path)
        .unwrap()
        .set_len(snapshot.len() as u64)
        .unwrap();
    let version = Version::at(&path).unwrap();
    version.verify(&path, &snapshot).unwrap();
    *snapshot.last_mut().unwrap() = 1;
    let result = version.verify(&path, &snapshot);
    fs::remove_file(path).unwrap();
    assert_eq!(result.unwrap_err().to_string(), CHANGED);
}

#[test]
fn replacing_the_saved_choice_breaks_an_inspection_even_if_the_path_matches() {
    let data = std::env::temp_dir().join(format!("boubou-saved-choice-{}", std::process::id()));
    fs::create_dir(&data).unwrap();
    let setting = data.join(SETTING);
    let read = || saved_folder(&data).unwrap();
    let absent = read();
    let choice = format!("{}\n", absent.0.display());
    super::write(&setting, choice.as_bytes()).unwrap();
    let selected = read();
    assert!(selected != absent && selected == read());
    super::write(&setting, choice.as_bytes()).unwrap();
    assert!(read() != selected);
    fs::remove_dir_all(data).unwrap();
}
