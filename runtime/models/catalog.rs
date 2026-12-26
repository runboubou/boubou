//! Resolve operation and model together.
use super::{PARAKEET, POCKET_SPEECH_PROFILE};
#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
use crate::profiles;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod native;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub use native::*;

pub use super::{CLONER, DETECTOR};
pub const RECOGNIZER: &str = PARAKEET;
pub const DETECTOR_BACKEND: &str = "earshot";

pub fn detection(model: &str, backend: Option<&str>) -> Result<&'static str, Unsupported> {
    resolve(&[DETECTOR_BACKEND], model, backend, |id| (DETECTOR, *id)).copied()
}

/// The hardware order is fixed by this build. Capabilities and cache state
/// never participate in selection. A resolved binding also keys the pool.
#[derive(Debug, PartialEq, Eq, Hash)]
pub struct Speech {
    pub model: &'static str,
    pub backend: &'static str,
    pub voice: &'static str,
    tokenizer: Asset,
    state: Asset,
    weights: Asset,
}

#[derive(Debug, PartialEq, Eq, Hash)]
pub(crate) struct Asset {
    pub path: &'static str,
    pub size: u64,
    pub sha256: &'static str,
}

impl Speech {
    /// Pocket generates at the voice's native speed.
    pub const SPEED: u8 = 1;

    pub fn with_voice(&self, voice: Option<&str>) -> Result<&Self, Unsupported> {
        if voice.is_none_or(|id| id == self.voice) {
            Ok(self)
        } else {
            Err(Unsupported::Voice)
        }
    }

    pub(crate) fn files(&self) -> [&Asset; 3] {
        [&self.tokenizer, &self.state, &self.weights]
    }
}

pub(crate) const POCKET: Speech = Speech {
    model: POCKET_SPEECH_PROFILE,
    backend: if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        "xn"
    } else {
        "torch"
    },
    voice: "alba",
    tokenizer: Asset {
        path: "hub/models--kyutai--pocket-tts-without-voice-cloning/snapshots/00eac05ed3d16bdc3f6b5d598874019c34a89214/languages/english_2026-09/tokenizer.json",
        size: 245020,
        sha256: "f498428e1eafee50492f7be13dc9bfafcfc12e508cd0eb1b01c92ecd5d8c6687",
    },
    state: Asset {
        path: "hub/models--kyutai--pocket-tts-without-voice-cloning/snapshots/a7056f505a4a8ca72d8b5fb1440071d6f1a35739/languages/english_2026-10/embeddings/alba.safetensors",
        size: 6244152,
        sha256: "5850f417028fb2bf6de31e5e395e56ee7a21ac0e52ef31aebd4a6a2847d72e9c",
    },
    weights: Asset {
        path: "hub/models--kyutai--pocket-tts-without-voice-cloning/snapshots/a7056f505a4a8ca72d8b5fb1440071d6f1a35739/languages/english_2026-10/model.safetensors",
        size: 219029196,
        sha256: "4c56cbd171c63e8a26ea61f5d48b8a0cd8f3c51f4652c0ab9a19bfcced8c931d",
    },
};

// Only advertise combinations that have an implementation for this host.
pub(crate) const SPEECH: &[Speech] = if cfg!(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
)) {
    &[POCKET]
} else {
    &[]
};

#[derive(Debug, PartialEq, Eq)]
pub enum Unsupported {
    Model,
    Backend,
    Voice,
}

pub fn speech(model: &str, backend: Option<&str>) -> Result<&'static Speech, Unsupported> {
    resolve(SPEECH, model, backend, |b| (b.model, b.backend))
}

fn resolve<'a, T>(
    bindings: &'a [T],
    model: &str,
    backend: Option<&str>,
    ids: impl Fn(&T) -> (&str, &str),
) -> Result<&'a T, Unsupported> {
    let mut supported = bindings.iter().filter(|b| ids(b).0 == model).peekable();
    supported.peek().ok_or(Unsupported::Model)?;
    supported
        .find(|b| backend.is_none_or(|id| id == ids(b).1))
        .ok_or(Unsupported::Backend)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Model {
    Speech(&'static Speech),
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    Recognition(&'static Recognizer),
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    Generation(&'static LanguageModel),
    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    Transcription,
    PrivateVoice,
    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    Realtime(&'static str),
}

impl std::fmt::Display for Model {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.id(), self.operation())
    }
}

impl Model {
    pub fn id(self) -> &'static str {
        match self {
            Self::Speech(binding) => binding.model,
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            Self::Recognition(b) => b.model,
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            Self::Generation(b) => b.model,
            #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
            Self::Transcription => RECOGNIZER,
            Self::PrivateVoice => CLONER,
            #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
            Self::Realtime(id) => id,
        }
    }
    pub fn operation(self) -> &'static str {
        match self {
            Self::Speech(_) | Self::PrivateVoice => "speech",
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            Self::Recognition(_) => "transcription",
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            Self::Generation(_) => "generation",
            #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
            Self::Transcription => "transcription",
            #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
            Self::Realtime(_) => "realtime",
        }
    }

    pub fn supported() -> impl Iterator<Item = Self> {
        let speech = SPEECH.iter().map(Self::Speech);
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        let others = native::supported();
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        let others =
            std::iter::once(Self::Transcription).chain(profiles::supported().map(Self::Realtime));
        speech.chain(others)
    }

    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    pub fn realtime<S: AsRef<str>>(fields: impl IntoIterator<Item = (S, S)>) -> Option<Self> {
        let keys = ["model", "stt", "llm", "tts"];
        let mut asked = [None, None, None, None];
        for (name, value) in fields {
            let slot = keys.iter().position(|&key| key == name.as_ref())?;
            if asked[slot].replace(value).is_some() {
                return None;
            }
        }
        if asked.iter().all(Option::is_none) {
            return None;
        }
        let mut matches = profiles::supported().filter(|&id| {
            let (stt, llm, tts) = components(id);
            asked
                .iter()
                .zip([id, stt, llm, tts])
                .all(|(name, actual)| name.as_ref().is_none_or(|s| s.as_ref() == actual))
        });
        let selected = matches.next()?;
        matches.next().is_none().then_some(Self::Realtime(selected))
    }

    pub fn select(operation: &str, id: &str) -> Option<Self> {
        Self::supported().find(|m| m.operation() == operation && m.id() == id)
    }
}

/// The components the engine starts for a named conversation.
pub fn components(id: &str) -> (&str, &str, &str) {
    if id == "custom" {
        ("custom", "custom", "custom")
    } else {
        (PARAKEET, "Qwen3.5-4B-Q4_K_M", id)
    }
}

#[test]
fn host_order_is_stable_across_overrides_and_voice_refusals() {
    const A: Speech = Speech {
        backend: "a",
        ..POCKET
    };
    const B: Speech = Speech {
        backend: "b",
        voice: "other",
        ..POCKET
    };
    #[cfg(all(target_os = "macos", target_arch = "aarch64", feature = "test-support"))]
    if crate::test_support::responding_to_speech().unwrap() || crate::test_support::passed_alone() {
        return;
    }
    for host in [&[A, B], &[B, A]] {
        let [first, second] = host;
        let choose =
            |backend| resolve(host, POCKET.model, backend, |b| (b.model, b.backend)).unwrap();
        assert_eq!(choose(None), first);
        assert_eq!(
            choose(None).with_voice(Some(second.voice)),
            Err(Unsupported::Voice)
        );
        assert_eq!(
            choose(Some(second.backend)).with_voice(Some(second.voice)),
            Ok(second)
        );
        assert_eq!(choose(None), first);
        assert_eq!(
            resolve(host, POCKET.model, Some("other"), |b| (b.model, b.backend)),
            Err(Unsupported::Backend)
        );
        assert_eq!(
            resolve(host, RECOGNIZER, None, |b| (b.model, b.backend)),
            Err(Unsupported::Model)
        );
        #[cfg(all(target_os = "macos", target_arch = "aarch64", feature = "test-support"))]
        {
            use crate::{Runtime, test_support::loaded_reader, workers::pool::Unavailable};
            let runtime = Runtime::with_workers(
                std::path::Path::new("/unused"),
                vec![
                    (Model::Speech(first), loaded_reader().unwrap()),
                    (Model::Speech(second), loaded_reader().unwrap()),
                ],
            );
            let read = |backend| runtime.speak(choose(backend), "clean", &|| Ok(()));
            let mut default = read(None).unwrap();
            let mut forced = read(Some(second.backend)).unwrap();
            assert!(matches!(
                read(None).err().unwrap().downcast_ref(),
                Some(Unavailable::Busy)
            ));
            while default.next_pcm(&|| Ok(())).unwrap().is_some() {}
            // The second backend is still busy. Omission must reuse the first.
            let mut again = read(None).unwrap();
            for reading in [&mut forced, &mut again] {
                assert!(reading.next_pcm(&|| Ok(())).unwrap().is_some());
                assert!(reading.next_pcm(&|| Ok(())).unwrap().is_none());
            }
        }
    }
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
#[test]
fn realtime_offers_every_profile_available_on_this_platform() {
    for &id in &profiles::catalog().profiles {
        assert_eq!(
            Model::select("realtime", id),
            Some(Model::Realtime(id)),
            "{id}"
        );
    }
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
#[test]
fn realtime_requires_one_unambiguous_match() {
    let profile = POCKET_SPEECH_PROFILE;
    assert_eq!(
        Model::realtime([("model", profile)]),
        Some(Model::Realtime(profile))
    );
    assert_eq!(
        Model::realtime([("tts", profile)]),
        Some(Model::Realtime(profile))
    );
    assert_eq!(Model::realtime([("stt", PARAKEET)]), None);
    assert_eq!(
        Model::realtime([("model", profile), ("tts", "unknown")]),
        None
    );
    assert_eq!(
        Model::realtime([("model", profile), ("model", profile)]),
        None
    );
    assert_eq!(Model::realtime([("voice", "alba")]), None);
    assert_eq!(Model::realtime::<&str>([]), None);
}
