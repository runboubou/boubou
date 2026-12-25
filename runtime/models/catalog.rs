//! Resolve operation and model together. A named preset is the entire Realtime chain.
use super::install::POCKET_SPEECH_PROFILE;
use crate::profiles;

pub const DETECTOR: &str = "earshot:1.2";
pub const CLONER: &str = "qwen3-tts:0.6b-base";
pub const RECOGNIZER: &str = match crate::stt::BACKEND {
    crate::stt::TranscriptionBackend::Whisper => "whisper-large-v3-turbo",
    crate::stt::TranscriptionBackend::Parakeet => "parakeet-tdt-0.6b-v3",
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
        let presets = profiles::catalog()
            .profiles
            .iter()
            .copied()
            .chain(
                profiles::presets()
                    .iter()
                    .map(|p| p.id)
                    .filter(|id| !profiles::catalog().profiles.contains(id)),
            )
            .filter(|id| {
                !cfg!(target_os = "linux")
                    || (profiles::catalog().profiles.contains(id) && profiles::on_linux(id))
            })
            .filter(|id| profiles::noncommercial(id).is_none());
        [Self::Speech, Self::Transcription]
            .into_iter()
            .chain(
                cfg!(all(target_os = "macos", target_arch = "aarch64"))
                    .then_some(Self::PrivateVoice),
            )
            .chain(presets.map(Self::Realtime))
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
        ("parakeet-tdt-0.6b-v3", "Qwen3.5-4B-Q4_K_M", id)
    } else if let Some(preset) = profiles::presets().iter().find(|p| p.id == id) {
        (preset.stt, preset.llm, preset.tts)
    } else {
        let stt = if profiles::whisper(id) {
            "whisper-large-v3-turbo"
        } else {
            "parakeet-tdt-0.6b-v3"
        };
        (stt, "Qwen3.5-4B-4bit", id)
    }
}
