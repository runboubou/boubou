use super::{
    Asset, Reader, Reference, SPEECH, Speech, Synth, Unsupported, VOICES, resolve, voices,
};
use crate::protocol::candle;

impl Speech {
    /// Use the voice's native speed.
    pub const SPEED: u8 = 1;

    pub fn variants(&self) -> impl Iterator<Item = &'static Speech> + '_ {
        SPEECH
            .iter()
            .chain(VOICES)
            .filter(|b| b.model == self.model && b.backend == self.backend)
    }

    pub fn voices(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.variants().map(|b| b.voice)
    }

    pub fn languages(&self) -> impl Iterator<Item = &'static str> {
        self.languages.iter().copied()
    }

    pub(crate) fn speaks(&self, language: &str) -> bool {
        self.languages()
            .any(|code| crate::models::languages::LANGUAGES.contains(&(code, language)))
    }

    /// Discovery lists the union. A concrete voice can narrow this set.
    pub fn supported_languages(&self) -> impl Iterator<Item = &'static str> {
        let mut seen = std::collections::HashSet::new();
        self.variants()
            .flat_map(Self::languages)
            .filter(move |code| seen.insert(*code))
    }

    /// Qwen selects the speaker per request from the same checkpoint.
    /// Readers with voice-specific weights keep distinct worker keys.
    pub(crate) fn worker_binding(&'static self) -> &'static Self {
        if self.reader == Synth::Qwen {
            self.variants().next().unwrap()
        } else {
            self
        }
    }

    pub fn incremental(&self) -> bool {
        matches!(self.reader, Synth::Pocket(_) | Synth::Phonon | Synth::Qwen)
    }

    pub fn with_voice(&'static self, voice: Option<&str>) -> Result<&'static Self, Unsupported> {
        match voice {
            Some(id) if id != self.voice => self
                .variants()
                .find(|b| b.voice == id)
                .ok_or(Unsupported::Voice),
            _ => Ok(self),
        }
    }

    pub(super) fn files(&self) -> impl Iterator<Item = &Asset> {
        self.files.iter().chain(self.state.iter())
    }

    pub(in crate::models) fn available(&self, present: impl Fn(&Asset) -> bool) -> bool {
        // A voice can require its own language processor as well as a speaker state.
        let installed = |b: &Speech| {
            b.state.as_ref().is_none_or(&present)
                && !b.files.is_empty()
                && b.files.iter().all(&present)
        };
        installed(self)
            || self
                .variants()
                .any(|b| b.voice != self.voice && installed(b))
    }
}

pub fn speech(model: &str, backend: Option<&str>) -> Result<&'static Speech, Unsupported> {
    resolve(SPEECH, model, backend, |b| (b.model, b.backend))
}

const BASE: Reference = Reference {
    model: "qwen3-tts:0.6b-base",
    backend: "candle",
    reader: Reader::Qwen,
    files: voices::QWEN_BASE_SMALL,
    peak: 9 << 30,
};
pub(super) const REFERENCES: &[Reference] = &[
    BASE,
    Reference {
        model: "qwen3-tts:1.7b-base",
        files: voices::QWEN_BASE_LARGE,
        peak: 16 << 30,
        ..BASE
    },
    Reference {
        model: "voxcpm2:2b",
        reader: Reader::VoxCpm,
        files: voices::VOXCPM,
        peak: 16 << 30,
        ..BASE
    },
    Reference {
        model: "omnivoice:clone",
        reader: Reader::OmniVoice,
        files: voices::OMNI.files,
        peak: voices::OMNI.peak,
        ..BASE
    },
];
#[cfg(test)]
pub(crate) const QWEN_BASE: &Reference = &REFERENCES[0];

impl Reference {
    pub fn languages(&self) -> impl Iterator<Item = &'static str> {
        let last = match self.reader {
            Reader::Qwen => 10,
            Reader::VoxCpm => 30,
            Reader::OmniVoice => crate::models::languages::LANGUAGES.len(),
        };
        crate::models::languages::LANGUAGES[..last]
            .iter()
            .map(|&(code, _)| code)
            .filter(move |code| {
                self.reader != Reader::OmniVoice || candle::omni_language(code).is_some()
            })
    }

    pub fn incremental(&self) -> bool {
        matches!(self.reader, Reader::Qwen | Reader::VoxCpm)
    }
}

pub fn reference(model: &str, backend: Option<&str>) -> Result<&'static Reference, Unsupported> {
    resolve(REFERENCES, model, backend, |b| (b.model, b.backend))
}
