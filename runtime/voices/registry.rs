//! Private voice grants live only in the service's memory.
use super::Pinned;
use crate::models::catalog::Reference;
use anyhow::{Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
use subtle::ConstantTimeEq;

const CAPACITY: usize = 8;

/// What an enrollment returns: the voice's opaque id and the only token that opens it.
pub struct Registration {
    pub id: String,
    pub token: String,
}

/// An enrolled voice. It holds no credential, so whoever is handed one cannot open others.
pub struct Registered {
    pub binding: &'static Reference,
    pub(crate) pinned: Pinned,
    on: Mutex<bool>,
}

impl Registered {
    /// Serialize one nonblocking delivery with revocation. Never wait for
    /// inference or a writable socket while holding the grant.
    pub fn deliver<T>(&self, send: impl FnOnce() -> T) -> Option<T> {
        let on = self.on.lock().ok()?;
        (*on).then(send)
    }

    pub(crate) fn on(&self) -> bool {
        self.deliver(|| ()).is_some()
    }

    fn revoke(&self) {
        *self.on.lock().unwrap_or_else(|e| e.into_inner()) = false;
    }
}

struct Entry {
    token_hash: [u8; 32],
    voice: Arc<Registered>,
}

impl Entry {
    fn accepts(&self, token: &str) -> bool {
        self.token_hash
            .ct_eq(&Sha256::digest(token.as_bytes()))
            .into()
    }
}

#[derive(Default)]
pub struct Registry {
    voices: Mutex<HashMap<String, Entry>>,
}

impl Drop for Registry {
    fn drop(&mut self) {
        for entry in self
            .voices
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .values()
        {
            entry.voice.revoke();
        }
    }
}

#[cfg(windows)]
use crate::platform::random_hex as random;

#[cfg(unix)]
fn random<const N: usize>() -> Result<String> {
    use std::{fs::File, io::Read};
    let mut bytes = [0; N];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(crate::assets::hex(&bytes))
}

impl Registry {
    /// Checks the recording, its words and their language code as the library does, and holds
    /// the voice until it is revoked or the registry is dropped.
    pub fn enroll(
        &self,
        binding: &'static Reference,
        wav: &[u8],
        text: &str,
        language: &str,
    ) -> Result<Registration> {
        let pinned = Pinned::sample(binding, wav, text, language)?;
        let (id, token) = (random::<16>()?, random::<32>()?);
        let mut voices = self.voices.lock().unwrap();
        ensure!(
            voices.len() < CAPACITY,
            "Too many voices are enrolled. Revoke one and try again."
        );
        let voice = Arc::new(Registered {
            binding,
            pinned,
            on: Mutex::new(true),
        });
        voices.insert(
            id.clone(),
            Entry {
                token_hash: Sha256::digest(token.as_bytes()).into(),
                voice,
            },
        );
        Ok(Registration { id, token })
    }

    pub fn get(&self, id: &str, token: &str) -> Option<Arc<Registered>> {
        let voices = self.voices.lock().unwrap();
        let entry = voices.get(id)?;
        entry.accepts(token).then(|| entry.voice.clone())
    }

    /// Marks the voice revoked for whoever still holds it and blocks future use.
    pub fn revoke(&self, id: &str, token: &str) -> bool {
        let mut voices = self.voices.lock().unwrap();
        if voices.get(id).is_none_or(|entry| !entry.accepts(token)) {
            return false;
        }
        let entry = voices.remove(id).expect("the entry was just found");
        drop(voices);
        entry.voice.revoke();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn tone(name: &str) -> Vec<u8> {
        let folder =
            std::env::temp_dir().join(format!("boubou-registry-{name}-{}", std::process::id()));
        super::super::keep(&folder, "tone", "en");
        let wav = fs::read(folder.join("tone.wav")).unwrap();
        fs::remove_dir_all(folder).unwrap();
        wav
    }

    #[test]
    fn each_voice_opens_only_with_its_own_token_until_revoked() {
        let registry = Registry::default();
        let wav = tone("tokens");
        let mine = registry
            .enroll(crate::models::catalog::QWEN_BASE, &wav, "Hello.", "en")
            .unwrap();
        let theirs = registry
            .enroll(crate::models::catalog::QWEN_BASE, &wav, "你好。", "zh")
            .unwrap();
        assert_ne!(mine.token, theirs.token);
        let held = registry.get(&mine.id, &mine.token).unwrap();
        assert_eq!(held.pinned.language.0, "en");
        assert_eq!(
            held.pinned.reference().unwrap(),
            (wav.clone(), "Hello.".into())
        );
        assert!(registry.get(&mine.id, &theirs.token).is_none());
        assert!(registry.get(&theirs.id, &mine.token).is_none());

        // Another token cannot revoke it. Its own token revokes it while it is in use.
        assert!(!registry.revoke(&mine.id, &theirs.token));
        assert!(registry.revoke(&mine.id, &mine.token));
        assert!(!held.on());
        assert!(registry.get(&mine.id, &mine.token).is_none());
        assert!(!registry.revoke(&mine.id, &mine.token));
        let other = registry.get(&theirs.id, &theirs.token).unwrap();
        assert!(other.on());

        // At capacity, enrollment fails until a voice is revoked.
        for _ in 1..CAPACITY {
            registry
                .enroll(crate::models::catalog::QWEN_BASE, &wav, "Hello.", "en")
                .unwrap();
        }
        assert!(
            registry
                .enroll(crate::models::catalog::QWEN_BASE, &wav, "Hello.", "en")
                .is_err()
        );
        assert!(registry.revoke(&theirs.id, &theirs.token));
        let grant = registry
            .enroll(crate::models::catalog::QWEN_BASE, &wav, "Hello.", "en")
            .unwrap();
        let active = registry.get(&grant.id, &grant.token).unwrap();
        drop(registry);
        assert!(!active.on());
    }

    #[test]
    fn revocation_waits_only_for_delivery_on_that_grant() {
        use std::{
            thread,
            time::{Duration, Instant},
        };
        let registry = Registry::default();
        let wav = tone("delivery");
        let enroll = || {
            registry
                .enroll(crate::models::catalog::QWEN_BASE, &wav, "Hello.", "en")
                .unwrap()
        };
        let mine = enroll();
        let other = enroll();
        let held = registry.get(&mine.id, &mine.token).unwrap();
        thread::scope(|scope| {
            let revoke = held
                .deliver(|| {
                    let revoke = scope.spawn(|| registry.revoke(&mine.id, &mine.token));
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while registry.get(&mine.id, &mine.token).is_some() {
                        assert!(Instant::now() < deadline);
                        thread::yield_now();
                    }
                    assert!(!revoke.is_finished());
                    assert!(registry.revoke(&other.id, &other.token));
                    revoke
                })
                .unwrap();
            assert!(revoke.join().unwrap());
        });
        assert!(held.deliver(|| panic!("late delivery")).is_none());
    }

    #[test]
    fn a_failed_enrollment_leaves_nothing_behind() {
        let registry = Registry::default();
        let wav = tone("invalid");
        let too_long = "x".repeat(501);
        for (wav, text, language) in [
            (b"not audio".as_slice(), "Hello.", "en"),
            (&wav[..wav.len() / 2], "Hello.", "en"),
            (wav.as_slice(), " ", "en"),
            (wav.as_slice(), too_long.as_str(), "en"),
            (wav.as_slice(), "Hello.", "xx"),
            (wav.as_slice(), "Hello.", "th"),
            (wav.as_slice(), "Hello.", "yue"),
        ] {
            assert!(
                registry
                    .enroll(crate::models::catalog::QWEN_BASE, wav, text, language)
                    .is_err(),
                "{text} {language}"
            );
        }
        assert!(registry.voices.lock().unwrap().is_empty());
    }
}
