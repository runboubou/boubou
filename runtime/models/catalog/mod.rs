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
pub(super) use generation::gguf;
use generation::{GENERATORS, generators};
pub use generation::{TokenBudget, generation};
use recognition::RECOGNIZERS;
pub use recognition::recognition;
pub use selection::{Selection, SelectionError};
#[cfg(test)]
pub(crate) use speech::QWEN_BASE;
use speech::REFERENCES;
pub use speech::{reference, speech};
use std::sync::Arc;
#[cfg(any(test, feature = "test-support"))]
pub(crate) const POCKET: Bound<Speech> = Bound::builtin(&voices::POCKET);
pub(super) use voices::PHONON_31M_EN;
use voices::{SPEECH, VOICES};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Asset<T = &'static str> {
    pub path: T,
    pub size: u64,
    pub sha256: T,
}

impl Asset<String> {
    pub(crate) fn borrowed(&self) -> Asset<&str> {
        Asset {
            path: &self.path,
            size: self.size,
            sha256: &self.sha256,
        }
    }
}

#[derive(PartialEq, Eq, Hash)]
pub(crate) struct Speaker {
    pub label: String,
    pub worker_voice: String,
    pub asset: Asset<String>,
}

#[derive(PartialEq, Eq, Hash)]
pub(crate) struct Pin {
    pub id: String,
    pub encoded: String,
    pub variant: String,
    pub files: Vec<Asset<String>>,
    pub speakers: Vec<Speaker>,
}

impl std::fmt::Debug for Pin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.id)
    }
}

/// A reader profile and the exact export selected by the caller. Cloning
/// keeps the files alive without sharing mutable speaker selection.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Bound<T> {
    profile: T,
    pin: Option<Arc<Pin>>,
    speaker: usize,
}

impl<T> std::ops::Deref for Bound<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.profile
    }
}

impl<T> Bound<T> {
    pub(crate) const fn builtin(profile: &T) -> Self
    where
        T: Copy,
    {
        Self {
            profile: *profile,
            pin: None,
            speaker: 0,
        }
    }

    pub(crate) fn pin(&self) -> Option<&Pin> {
        self.pin.as_deref()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Recognizer {
    model: &'static str,
    pub backend: &'static str,
    files: &'static [Asset],
    peak: u64,
    pub(crate) decoder: Decoder,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Decoder {
    Whisper(usize),
    Parakeet,
    Zipformer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Generator {
    Qwen35,
    Gguf,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct LanguageModel {
    pub(crate) reader: Generator,
    model: &'static str,
    pub backend: &'static str,
    pub context_tokens: u32,
    pub(crate) billions: u32,
    pub(crate) cuda: bool,
    pub defaults: TokenBudget,
    weights: Option<Asset>,
    peak: u64,
    kv_bytes: u64,
}

/// The hardware order is fixed by this build. Capabilities and cache state
/// never participate in selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Speech {
    model: &'static str,
    pub backend: &'static str,
    voice: &'static str,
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
    Invalid,
    Missing,
    Model,
    Backend,
    Voice,
    Hardware(&'static str),
}

impl std::fmt::Display for Unsupported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Hardware(reason) => reason,
            Self::Backend => "Unsupported backend for this model",
            _ => "Unsupported model",
        })
    }
}

impl std::error::Error for Unsupported {}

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

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Model {
    Speech(Bound<Speech>),
    Recognition(Bound<Recognizer>),
    Detector(Bound<Detector>),
    Generation(Bound<LanguageModel>),
    Reference(&'static Reference),
}

impl std::fmt::Display for Model {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.id(), self.operation())
    }
}

impl Model {
    pub fn id(&self) -> &str {
        match self {
            Self::Speech(b) => b.id(),
            Self::Recognition(b) => b.id(),
            Self::Detector(b) => b.id(),
            Self::Generation(b) => b.id(),
            Self::Reference(b) => b.model,
        }
    }

    pub fn backend(&self) -> &'static str {
        match self {
            Self::Speech(b) => b.backend,
            Self::Recognition(b) => b.backend,
            Self::Detector(b) => b.backend,
            Self::Generation(b) => b.backend,
            Self::Reference(b) => b.backend,
        }
    }

    pub fn operation(&self) -> &'static str {
        match self {
            Self::Speech(_) | Self::Reference(_) => "speech",
            Self::Recognition(_) => "transcription",
            Self::Detector(_) => "detection",
            Self::Generation(_) => "generation",
        }
    }

    pub(crate) fn resolve(
        operation: &str,
        id: &str,
        backend: Option<&str>,
    ) -> Result<Self, Unsupported> {
        match operation {
            "transcription" => recognition(id, backend).map(Self::Recognition),
            "generation" => generation(id, backend).map(Self::Generation),
            "speech" => speech(id, backend).map(Self::Speech),
            "reference" => reference(id, backend).map(Self::Reference),
            "detection" => detection(id, backend).map(Self::Detector),
            _ => Err(Unsupported::Model),
        }
    }

    pub fn select(operation: &str, id: &str) -> Option<Self> {
        Self::supported().find(|m| m.operation() == operation && m.id() == id)
    }
    fn bindings(llms: &'static [LanguageModel]) -> impl Iterator<Item = Self> {
        SPEECH
            .iter()
            .map(|b| Self::Speech(Bound::builtin(b)))
            .chain(
                RECOGNIZERS
                    .iter()
                    .map(|b| Self::Recognition(Bound::builtin(b))),
            )
            .chain(llms.iter().map(|b| Self::Generation(Bound::builtin(b))))
            .chain(DETECTORS.iter().map(|b| Self::Detector(Bound::builtin(b))))
            .chain(REFERENCES.iter().map(Self::Reference))
    }

    pub fn supported() -> impl Iterator<Item = Self> {
        Self::bindings(generators().unwrap_or_default())
    }

    // Cache ownership survives a missing device or driver.
    pub(crate) fn catalogued() -> impl Iterator<Item = Self> {
        Self::bindings(GENERATORS).chain(VOICES.iter().map(|b| Self::Speech(Bound::builtin(b))))
    }

    /// A Hub preview has input limits but no verified identity or weights.
    pub(crate) fn preview_only(&self) -> bool {
        matches!(self, Self::Generation(b) if b.reader == Generator::Gguf && b.pin().is_none())
    }

    pub(crate) fn uses_vram(&self) -> bool {
        matches!(self, Self::Generation(b) if b.cuda)
    }

    /// Called after validating a pin against its reader profile.
    pub(crate) fn pinned(mut self, pin: Pin) -> Self {
        let target = match &mut self {
            Self::Speech(b) => &mut b.pin,
            Self::Recognition(b) => &mut b.pin,
            Self::Generation(b) => &mut b.pin,
            Self::Detector(b) => &mut b.pin,
            Self::Reference(_) => unreachable!("Reference readers do not accept pins"),
        };
        *target = Some(Arc::new(pin));
        self
    }

    pub(crate) fn pin(&self) -> Option<&Pin> {
        match self {
            Self::Speech(b) => b.pin(),
            Self::Recognition(b) => b.pin(),
            Self::Generation(b) => b.pin(),
            Self::Detector(b) => b.pin(),
            Self::Reference(_) => None,
        }
    }

    pub(crate) fn assets(&self) -> Vec<Asset<&str>> {
        if let Some(pin) = self.pin() {
            let mut files: Vec<_> = pin.files.iter().map(Asset::borrowed).collect();
            if let Self::Speech(b) = self {
                files.push(pin.speakers[b.speaker].asset.borrowed());
            }
            return files;
        }
        self.catalog_assets()
    }

    /// The fourth file in a Phonon pin is the host's speaker index.
    /// Only the chosen speaker state follows the three base files at launch.
    pub(crate) fn startup_asset(&self, index: usize) -> bool {
        !(index == 3
            && matches!(self, Self::Speech(b) if b.pin().is_some() && b.reader == Synth::Phonon))
    }

    pub(in crate::models) fn catalog_assets(&self) -> Vec<Asset> {
        match self {
            Self::Speech(b) => b.files.iter().chain(&b.state).copied().collect(),
            Self::Recognition(b) => b.files.to_vec(),
            Self::Generation(b) => b.weights.into_iter().collect(),
            Self::Reference(b) => b.files.to_vec(),
            Self::Detector(b) => b.weights.into_iter().collect(),
        }
    }

    pub(crate) fn peak(&self) -> u64 {
        self.peak_for(0)
    }

    pub(crate) fn peak_for(&self, context: u32) -> u64 {
        let peak = match self {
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
        };
        if self.pin().is_none() {
            return peak;
        }
        // A layout-sized model has no catalog assets. Its peak already includes the weights.
        // Compare only the bytes that actually reach the worker. The speaker
        // index stays on the host, and each voice may have a different size.
        let growth = self
            .assets()
            .into_iter()
            .enumerate()
            .filter(|(i, _)| self.startup_asset(*i))
            .zip(self.catalog_assets())
            .map(|((_, file), base)| file.size.saturating_sub(base.size))
            .sum::<u64>();
        // The supplied bytes and a converted or repacked copy may coexist.
        peak.saturating_add(growth.saturating_mul(2))
    }
}

#[cfg(test)]
mod tests;
