//! Resolve model and backend choices without consulting the cache or pool.
mod detection;
mod generation;
mod recognition;
mod selection;
mod speech;
mod voices;

use detection::DETECTORS;
pub(crate) use detection::EARSHOT;
pub use detection::{DETECTOR, DETECTOR_BACKEND, Detector, detection};
use generation::{GENERATORS, generators};
pub use generation::{TokenBudget, generation};
use recognition::RECOGNIZERS;
pub use recognition::recognition;
pub use selection::{Selection, SelectionError};
#[cfg(test)]
pub(crate) use speech::QWEN_BASE;
use speech::REFERENCES;
pub use speech::{reference, speech};
#[cfg(any(test, feature = "test-support"))]
pub(crate) use voices::POCKET;
use voices::{SPEECH, VOICES};

#[derive(Debug, PartialEq, Eq, Hash)]
pub(crate) struct Asset {
    pub path: &'static str,
    pub size: u64,
    pub sha256: &'static str,
}

#[derive(Debug, PartialEq, Eq, Hash)]
pub struct Recognizer {
    pub model: &'static str,
    pub backend: &'static str,
    files: &'static [Asset],
    peak: u64,
    pub(crate) decoder: Decoder,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Decoder {
    Whisper(usize),
    Parakeet,
}

#[derive(Debug, PartialEq, Eq, Hash)]
pub struct LanguageModel {
    pub model: &'static str,
    pub backend: &'static str,
    pub context_tokens: u32,
    pub(crate) billions: u32,
    pub(crate) cuda: bool,
    pub defaults: TokenBudget,
    weights: Asset,
    peak: u64,
    kv_bytes: u64,
}

/// The hardware order is fixed by this build. Capabilities and cache state
/// never participate in selection. A resolved binding also keys the pool.
#[derive(Debug, PartialEq, Eq, Hash)]
pub struct Speech {
    pub model: &'static str,
    pub backend: &'static str,
    pub voice: &'static str,
    pub(crate) reader: Synth,
    languages: &'static [&'static str],
    files: &'static [Asset],
    state: Option<Asset>,
    peak: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Synth {
    Pocket(&'static str),
    Phonon,
    Mms,
    Supertonic,
    Kitten,
    Kokoro,
    Chat,
    Qwen,
    Omni,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Reader {
    Qwen,
    VoxCpm,
    OmniVoice,
}
#[derive(Debug, PartialEq, Eq, Hash)]
pub struct Reference {
    pub model: &'static str,
    pub backend: &'static str,
    pub reader: Reader,
    files: &'static [Asset],
    peak: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Unsupported {
    Model,
    Backend,
    Voice,
    Hardware(&'static str),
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
    Recognition(&'static Recognizer),
    Detector(&'static Detector),
    Generation(&'static LanguageModel),
    Reference(&'static Reference),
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
            Self::Recognition(b) => b.model,
            Self::Detector(b) => b.model,
            Self::Generation(b) => b.model,
            Self::Reference(b) => b.model,
        }
    }

    pub fn backend(self) -> &'static str {
        match self {
            Self::Speech(b) => b.backend,
            Self::Recognition(b) => b.backend,
            Self::Detector(b) => b.backend,
            Self::Generation(b) => b.backend,
            Self::Reference(b) => b.backend,
        }
    }

    pub fn operation(self) -> &'static str {
        match self {
            Self::Speech(_) | Self::Reference(_) => "speech",
            Self::Recognition(_) => "transcription",
            Self::Detector(_) => "detection",
            Self::Generation(_) => "generation",
        }
    }

    pub fn select(operation: &str, id: &str) -> Option<Self> {
        Self::supported().find(|m| m.operation() == operation && m.id() == id)
    }
    fn bindings(llms: &'static [LanguageModel]) -> impl Iterator<Item = Self> {
        SPEECH
            .iter()
            .map(Self::Speech)
            .chain(RECOGNIZERS.iter().map(Self::Recognition))
            .chain(llms.iter().map(Self::Generation))
            .chain(DETECTORS.iter().map(Self::Detector))
            .chain(REFERENCES.iter().map(Self::Reference))
    }

    pub fn supported() -> impl Iterator<Item = Self> {
        Self::bindings(generators().unwrap_or_default())
    }

    // Cache ownership survives a missing device or driver.
    pub(crate) fn catalogued() -> impl Iterator<Item = Self> {
        Self::bindings(GENERATORS).chain(VOICES.iter().map(Self::Speech))
    }

    pub(crate) fn uses_vram(self) -> bool {
        matches!(self, Self::Generation(b) if b.cuda)
    }

    pub(crate) fn assets(self) -> Vec<&'static Asset> {
        match self {
            Self::Speech(b) => b.files().collect(),
            Self::Recognition(b) => b.files.iter().collect(),
            Self::Generation(b) => vec![&b.weights],
            Self::Reference(b) => b.files.iter().collect(),
            Self::Detector(b) => b.weights.iter().collect(),
        }
    }

    pub(crate) fn peak(self) -> u64 {
        self.peak_for(0)
    }

    pub(crate) fn peak_for(self, context: u32) -> u64 {
        match self {
            Self::Speech(b) => b.peak,
            Self::Recognition(b) => b.peak,
            Self::Generation(b) => b.peak_for(context),
            Self::Reference(b) => b.peak,
            Self::Detector(b) => {
                if b.embedded() {
                    0
                } else {
                    256 << 20
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
