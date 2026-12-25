//! Resolve operation and model together. A named preset is the entire Realtime chain.
use super::{PARAKEET, POCKET_SPEECH_PROFILE};
use crate::profiles;

pub use super::{CLONER, DETECTOR};
pub const RECOGNIZER: &str = match crate::stt::BACKEND {
    crate::stt::TranscriptionBackend::Whisper => "whisper-large-v3-turbo",
    crate::stt::TranscriptionBackend::Parakeet => PARAKEET,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Model {
    Speech,
    Transcription,
    PrivateVoice,
    Realtime(&'static str),
}

impl Model {
    pub fn id(self) -> &'static str {
        match self {
            Self::Speech => POCKET_SPEECH_PROFILE,
            Self::Transcription => RECOGNIZER,
            Self::PrivateVoice => CLONER,
            Self::Realtime(id) => id,
        }
    }
    pub fn operation(self) -> &'static str {
        match self {
            Self::Speech | Self::PrivateVoice => "speech",
            Self::Transcription => "transcription",
            Self::Realtime(_) => "realtime",
        }
    }

    pub fn supported() -> impl Iterator<Item = Self> {
        [Self::Speech, Self::Transcription]
            .into_iter()
            .chain(
                cfg!(all(target_os = "macos", target_arch = "aarch64"))
                    .then_some(Self::PrivateVoice),
            )
            .chain(profiles::supported().map(Self::Realtime))
    }

    /// An explicit ID or a unique combination of components selects a realtime model.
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
    } else if cfg!(target_os = "linux") {
        (PARAKEET, "Qwen3.5-4B-Q4_K_M", id)
    } else if let Some(preset) = profiles::preset(id) {
        (preset.stt, preset.llm, preset.tts)
    } else {
        let stt = if profiles::whisper(id) {
            "whisper-large-v3-turbo"
        } else {
            PARAKEET
        };
        (stt, "Qwen3.5-4B-4bit", id)
    }
}

#[test]
fn realtime_offers_every_profile_available_on_this_platform() {
    for &id in &profiles::catalog().profiles {
        let supported = !cfg!(target_os = "linux") || profiles::on_linux(id);
        assert_eq!(
            Model::select("realtime", id),
            supported.then_some(Model::Realtime(id)),
            "{id}"
        );
    }
}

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
