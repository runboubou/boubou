use super::{
    Asset, Bound, Reader, Reference, SPEECH, Speech, Synth, Unsupported, VOICES, resolve, voices,
};
use crate::protocol::candle;

impl Bound<Speech> {
    pub fn id(&self) -> &str {
        self.pin().map_or(self.model, |pin| &pin.id)
    }

    pub fn voice(&self) -> &str {
        self.pin()
            .map_or(self.voice, |pin| &pin.speakers[self.speaker].label)
    }

    pub(crate) fn worker_voice(&self) -> &str {
        self.pin()
            .map_or(self.voice, |pin| &pin.speakers[self.speaker].worker_voice)
    }

    fn builtins(&self) -> impl Iterator<Item = &'static Speech> + '_ {
        SPEECH
            .iter()
            .chain(VOICES)
            .take_while(|_| self.pin.is_none())
            .filter(|b| b.model == self.model && b.backend == self.backend)
    }

    pub fn voices(&self) -> impl Iterator<Item = &str> {
        self.pin()
            .into_iter()
            .flat_map(|pin| &pin.speakers)
            .map(|s| s.label.as_str())
            .chain(self.builtins().map(|b| b.voice))
    }

    pub fn variants(&self) -> impl Iterator<Item = Self> + '_ {
        let speakers = self.pin().map_or(0, |pin| pin.speakers.len());
        (0..speakers)
            .map(|speaker| Self {
                speaker,
                ..self.clone()
            })
            .chain(self.builtins().map(Self::builtin))
    }

    /// Discovery lists the union. A concrete voice can narrow this set.
    pub fn supported_languages(&self) -> impl Iterator<Item = &'static str> {
        let mut seen = std::collections::HashSet::new();
        self.variants()
            .flat_map(|b| b.profile.languages())
            .filter(move |code| seen.insert(*code))
    }

    /// Qwen selects the speaker per request from the same checkpoint.
    pub(crate) fn worker_binding(&self) -> Self {
        if self.reader == Synth::Qwen {
            self.variants().next().unwrap()
        } else {
            self.clone()
        }
    }

    pub fn with_voice(&self, voice: Option<&str>) -> Result<Self, Unsupported> {
        match voice {
            Some(id) if id != self.voice() => self
                .variants()
                .find(|b| b.voice() == id)
                .ok_or(Unsupported::Voice),
            _ => Ok(self.clone()),
        }
    }

    pub(in crate::models) fn available(&self, present: impl Fn(Asset<&str>) -> bool) -> bool {
        // A voice can require its own language processor as well as a speaker state.
        let installed = |b: Self| {
            let model = super::Model::Speech(b);
            let assets = model.assets();
            !assets.is_empty() && assets.into_iter().rev().all(&present)
        };
        installed(self.clone())
            || self
                .variants()
                .any(|b| b.voice() != self.voice() && installed(b))
    }
}

impl Speech {
    /// Use the voice's native speed.
    pub const SPEED: u8 = 1;

    pub fn languages(&self) -> impl Iterator<Item = &'static str> {
        self.languages.iter().copied()
    }

    pub(crate) fn speaks(&self, language: &str) -> bool {
        self.languages()
            .any(|code| crate::models::languages::LANGUAGES.contains(&(code, language)))
    }

    pub fn incremental(&self) -> bool {
        matches!(self.reader, Synth::Pocket(_) | Synth::Phonon | Synth::Qwen)
    }
}

pub fn speech(model: &str, backend: Option<&str>) -> Result<Bound<Speech>, Unsupported> {
    resolve(SPEECH, model, backend, |b| (b.model, b.backend)).map(Bound::builtin)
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
