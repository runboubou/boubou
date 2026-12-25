//! Read just the selected pair. Neither migration nor the editor's repairs belong here.

use super::{
    LARGEST, NOTICE, SETTING, Voice, built_in, data, digest, named, parts, recording, saved_path,
};
use crate::modular::{Reader, reader};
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
struct Version {
    file: (u64, u64, Option<SystemTime>),
    length: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl Version {
    fn of(meta: fs::Metadata) -> Result<Self> {
        ensure!(
            meta.is_file() && meta.nlink() == 1,
            "Use regular files without links."
        );
        ensure!(meta.len() <= LARGEST, "A voice file exceeds 64 MiB.");
        Ok(Self {
            file: (meta.dev(), meta.ino(), meta.created().ok()),
            length: meta.len(),
            modified: (meta.mtime(), meta.mtime_nsec()),
            changed: (meta.ctime(), meta.ctime_nsec()),
        })
    }

    fn at(path: &Path) -> Result<Self> {
        Self::of(path.symlink_metadata()?)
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

// Only an absent setting selects the default. Keep the version too, so changing
// the choice and restoring the same path during inspection is still detected.
fn saved_folder(data: &Path) -> Result<(PathBuf, Option<Version>)> {
    let setting = data.join(SETTING);
    let version = match setting.symlink_metadata() {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok((data.join("voices"), None)),
        other => Version::of(other?)?,
    };
    let bytes = version.read(&setting)?;
    ensure!(Version::at(&setting)? == version, CHANGED);
    let path = saved_path(std::str::from_utf8(&bytes)?).context("Expected an absolute folder")?;
    Ok((path, Some(version)))
}

fn opaque(fields: impl Serialize) -> Result<String> {
    Ok(URL_SAFE_NO_PAD.encode(Sha256::digest(serde_json::to_vec(&fields)?)))
}

// A direct lookup can ignore case. The library groups extensions without regard
// to case but requires the actual filenames to be lowercase.
fn check_names(folder: &Path, name: &str) -> Result<()> {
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

fn check_recording(bytes: &[u8]) -> Result<()> {
    const INVALID: &str =
        "Incomplete or invalid WAV. Restore the complete recording and try again.";
    let mut samples = recording(bytes).map_err(anyhow::Error::msg)?;
    // Hound stops at the first data chunk. Check the entire container, including
    // trailing metadata, and compare the declared frame size with what it decodes.
    let mut rest = bytes;
    ensure!(
        hound::read_wave_header(&mut rest)? == bytes.len() as u64,
        INVALID
    );
    let mut expected = None;
    let mut audio = false;
    while !rest.is_empty() {
        let (kind, body) = rest.split_first_chunk::<4>().context(INVALID)?;
        let (size, body) = body.split_first_chunk::<4>().context(INVALID)?;
        let size = u32::from_le_bytes(*size);
        let (chunk, tail) = body.split_at_checked(size as usize).context(INVALID)?;
        match kind {
            b"fmt " => {
                ensure!(expected.is_none() && chunk.len() >= 16, INVALID);
                let frame = u16::from_le_bytes([chunk[12], chunk[13]]);
                expected = Some(u64::from(frame) * u64::from(samples.duration()));
            }
            b"data" => {
                ensure!(!audio && expected == Some(u64::from(size)), INVALID);
                audio = true;
            }
            _ => {}
        }
        // A pad byte separates an odd-sized chunk from the next one.
        rest = if size % 2 == 1 && !tail.is_empty() {
            &tail[1..]
        } else {
            tail
        };
    }
    ensure!(
        audio
            && samples.spec().sample_rate > 0
            && match samples.spec().sample_format {
                hound::SampleFormat::Int => samples.samples::<i32>().all(|s| s.is_ok()),
                hound::SampleFormat::Float => samples
                    .samples::<f32>()
                    .all(|s| s.is_ok_and(f32::is_finite)),
            },
        INVALID
    );
    Ok(())
}

/// One voice exactly as both of its files were when they were read. It keeps no audio and no words.
#[derive(Clone)]
pub struct Pinned {
    pub language: (&'static str, &'static str),
    pub reader: Reader,
    entry_id: String,
    revision: String,
    /// The recording, then its words, each with its digest.
    files: [(PathBuf, Version, String); 2],
}

impl Pinned {
    pub fn reader_name(&self) -> &'static str {
        reader_name(self.reader)
    }

    /// Whether a file is no longer the one that was read, or cannot be found.
    pub fn changed(&self) -> bool {
        let same = |(path, version, _): &(PathBuf, Version, String)| {
            Version::at(path).is_ok_and(|now| now == *version)
        };
        !self.files.iter().all(same)
    }

    /// Both files as `Shared` in `packaging/qwen/voice.py` compares them. The device is left out:
    /// Python can report another number for it on macOS, and a new mount changes it.
    pub fn files(&self) -> Result<Value> {
        let file = |(path, version, digest): &(PathBuf, Version, String)| {
            let Version {
                file: (_, inode, _),
                length,
                modified,
                changed,
            } = version;
            let path = std::path::absolute(path)?;
            let path = path
                .to_str()
                .context("Use a voice folder with a UTF-8 name.")?;
            anyhow::Ok(json!({
                "path": path, "sha256": digest,
                "version": [inode, length, modified.0, modified.1, changed.0, changed.1],
            }))
        };
        Ok(json!([file(&self.files[0])?, file(&self.files[1])?]))
    }
}

fn reader_name(reader: Reader) -> &'static str {
    match reader {
        Reader::Qwen => "Qwen3-TTS",
        Reader::VoxCpm => "VoxCPM2",
        Reader::OmniVoice => "OmniVoice",
    }
}

/// Reads and checks the voice `name` without changing the library.
pub fn read(chosen: Option<PathBuf>, name: &str) -> Result<Pinned> {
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
    let info: Value = serde_json::from_slice(&raw)
        .context("Invalid voice metadata. Check the reference words and language")?;
    let voice = Voice::from_words(name.to_owned(), &info)
        .context("The voice needs reference words and a supported language code.")?;
    let sum = digest(&bytes);
    ensure!(
        info.get("sha256").is_none_or(|saved| saved == &sum),
        "The recording and reference words do not match. Restore the matching pair."
    );
    let reader = reader(voice.speaks());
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
        select()? == (folder, setting) && versions()? == pinned,
        CHANGED
    );
    let (audio, words) = pinned;
    Ok(Pinned {
        language: (voice.language, voice.speaks()),
        reader,
        entry_id,
        revision,
        files: [(wav, audio, sum), (metadata, words, digest(&raw))],
    })
}

pub fn inspect(chosen: Option<PathBuf>, name: &str, json: bool) -> Result<()> {
    let voice = read(chosen, name)?;
    let (code, title) = voice.language;
    let (reader, terms) = (
        voice.reader_name(),
        (voice.reader == Reader::OmniVoice).then_some(NOTICE),
    );
    let (entry_id, revision) = (voice.entry_id, voice.revision);
    if json {
        println!(
            "{}",
            json!({
                "entry_id": entry_id, "revision": revision, "language": code,
                "reader": reader, "terms": terms, "grants_access": false,
                "export_includes": ["recording", "reference_words"],
            })
        );
    } else {
        println!("Language  {title} ({code})\nReader    {reader}");
        if let Some(terms) = terms {
            println!("Terms required before use\n{terms}");
        }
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
