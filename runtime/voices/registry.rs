//! Private voice grants for the life of the service. Reference files stay in owner-only
//! temporary folders until revocation or normal shutdown.

use super::{digest, read};
use anyhow::{Result, ensure};
use serde_json::json;
use std::{
    collections::HashMap,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

/// The most voices one service holds at once.
const CAPACITY: usize = 8;
/// The name the enrolled files take inside their own folder.
const NAME: &str = "voice";

/// What an enrollment returns: the voice's opaque id and the only token that opens it.
pub struct Registration {
    pub id: String,
    pub token: String,
}

/// An enrolled voice. It holds no credential, so whoever is handed one cannot open others.
pub struct Registered {
    pub(crate) runner: String,
    on: AtomicBool,
    folder: Folder,
}

impl Registered {
    pub fn on(&self) -> bool {
        self.on.load(Ordering::Acquire)
    }
}

/// A private folder that is removed with everything in it when dropped.
struct Folder(PathBuf);

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Entry {
    /// The SHA-256 of the token, so the token itself is never kept.
    token: String,
    voice: Arc<Registered>,
}

pub struct Registry {
    /// Where each voice's folder is made.
    base: PathBuf,
    voices: Mutex<HashMap<String, Entry>>,
}

impl Default for Registry {
    fn default() -> Self {
        Self {
            base: std::env::temp_dir(),
            voices: Mutex::default(),
        }
    }
}

fn random<const N: usize>() -> Result<String> {
    let mut bytes = [0; N];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(crate::assets::hex(&bytes))
}

impl Registry {
    /// Checks the recording, its words and their language code as the library does, and holds
    /// the voice until it is revoked or the registry is dropped.
    pub fn enroll(&self, wav: &[u8], text: &str, language: &str) -> Result<Registration> {
        ensure!(
            (1..=500).contains(&text.trim().chars().count()),
            "Expected 1 to 500 reference characters."
        );
        let path = self.base.join(format!("boubou-voice-{}", random::<16>()?));
        DirBuilder::new().mode(0o700).create(&path)?;
        let folder = Folder(path);
        let words = json!({"text": text, "language": language}).to_string();
        for (extension, content) in [("wav", wav), ("json", words.as_bytes())] {
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(folder.0.join(format!("{NAME}.{extension}")))?
                .write_all(content)?;
        }
        let voice = read(Some(folder.0.clone()), NAME)?;
        let (id, token) = (random::<16>()?, random::<32>()?);
        let mut voices = self.voices.lock().unwrap();
        ensure!(
            voices.len() < CAPACITY,
            "Too many voices are enrolled. Revoke one and try again."
        );
        ensure!(
            voice.reader == crate::profiles::Reader::Qwen,
            "Unsupported reference language"
        );
        let (code, language) = voice.language;
        let voice = Arc::new(Registered {
            runner: json!({
                "id": id, "code": code, "language": language.to_lowercase(), "files": voice.files()?,
            }).to_string(),
            on: AtomicBool::new(true),
            folder,
        });
        voices.insert(
            id.clone(),
            Entry {
                token: digest(token.as_bytes()),
                voice,
            },
        );
        Ok(Registration { id, token })
    }

    pub fn get(&self, id: &str, token: &str) -> Option<Arc<Registered>> {
        let voices = self.voices.lock().unwrap();
        let entry = voices.get(id)?;
        (entry.token == digest(token.as_bytes())).then(|| entry.voice.clone())
    }

    /// Marks the voice revoked for whoever still holds it and deletes its files now.
    pub fn revoke(&self, id: &str, token: &str) -> bool {
        let mut voices = self.voices.lock().unwrap();
        if voices
            .get(id)
            .is_none_or(|entry| entry.token != digest(token.as_bytes()))
        {
            return false;
        }
        let entry = voices.remove(id).expect("the entry was just found");
        entry.voice.on.store(false, Ordering::Release);
        drop(voices);
        let _ = fs::remove_dir_all(&entry.voice.folder.0);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{os::unix::fs::PermissionsExt, path::Path};

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    fn entries(path: &Path) -> usize {
        fs::read_dir(path).unwrap().count()
    }

    /// A registry whose folders go in a scratch folder of their own, with a tone to enroll.
    fn scratch(name: &str) -> (Registry, PathBuf, Vec<u8>) {
        let base =
            std::env::temp_dir().join(format!("boubou-registry-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let tone = base.join("tone");
        super::super::keep(&tone, "tone", "en");
        let wav = fs::read(tone.join("tone.wav")).unwrap();
        fs::remove_dir_all(tone).unwrap();
        let registry = Registry {
            base: base.clone(),
            voices: Mutex::default(),
        };
        (registry, base, wav)
    }

    #[test]
    fn each_voice_opens_only_with_its_own_token_until_revoked() {
        let (registry, base, wav) = scratch("tokens");
        let mine = registry.enroll(&wav, "Hello.", "en").unwrap();
        let theirs = registry.enroll(&wav, "你好。", "zh").unwrap();
        assert_ne!(mine.token, theirs.token);
        let held = registry.get(&mine.id, &mine.token).unwrap();
        let runner: serde_json::Value = serde_json::from_str(&held.runner).unwrap();
        assert_eq!(runner["code"], "en");
        assert!(registry.get(&mine.id, &theirs.token).is_none());
        assert!(registry.get(&theirs.id, &mine.token).is_none());

        let recording = Path::new(runner["files"][0]["path"].as_str().unwrap());
        assert_eq!(mode(recording.parent().unwrap()), 0o700);
        assert_eq!(mode(recording), 0o600);

        // Another token cannot revoke it. Its own token revokes it while it is in use.
        assert!(!registry.revoke(&mine.id, &theirs.token));
        assert!(registry.revoke(&mine.id, &mine.token));
        assert!(!held.on());
        assert!(!recording.exists());
        assert!(registry.get(&mine.id, &mine.token).is_none());
        assert!(!registry.revoke(&mine.id, &mine.token));
        let other = registry.get(&theirs.id, &theirs.token).unwrap();
        assert!(other.on() && other.folder.0.join("voice.wav").is_file());

        // At capacity, enrollment fails until a voice is revoked.
        for _ in 1..CAPACITY {
            registry.enroll(&wav, "Hello.", "en").unwrap();
        }
        assert!(registry.enroll(&wav, "Hello.", "en").is_err());
        assert_eq!(entries(&base), CAPACITY);
        assert!(registry.revoke(&theirs.id, &theirs.token));
        registry.enroll(&wav, "Hello.", "en").unwrap();

        // The end of the service removes every voice.
        drop((held, other, registry));
        assert_eq!(entries(&base), 0);
        fs::remove_dir(base).unwrap();
    }

    #[test]
    fn a_failed_enrollment_leaves_nothing_behind() {
        let (registry, base, wav) = scratch("invalid");
        for (wav, text, language) in [
            (b"not audio".as_slice(), "Hello.", "en"),
            (&wav[..wav.len() / 2], "Hello.", "en"),
            (wav.as_slice(), " ", "en"),
            (wav.as_slice(), "Hello.", "xx"),
            (wav.as_slice(), "Hello.", "th"),
            (wav.as_slice(), "Hello.", "yue"),
        ] {
            assert!(
                registry.enroll(wav, text, language).is_err(),
                "{text} {language}"
            );
        }
        assert_eq!(entries(&base), 0);
        fs::remove_dir(base).unwrap();
    }
}
