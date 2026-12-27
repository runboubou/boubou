//! The same hardware order and exact backend choice apply to all callers.
use super::POCKET_SPEECH_PROFILE;
mod native;
pub use super::{CLONER, DETECTOR};
pub use native::*;
pub const CLONER_BACKEND: &str = "candle";
pub const DETECTOR_BACKEND: &str = "earshot";

#[derive(Debug, PartialEq, Eq, Hash)]
pub struct Detector {
    pub model: &'static str,
    pub backend: &'static str,
    pub turn_completion: bool,
    /// One activity frame or the final context used to score a turn, at 16 kHz.
    pub(crate) window_samples: usize,
    weights: Option<Asset>,
}

impl Detector {
    pub fn embedded(&self) -> bool {
        self.weights.is_none()
    }
}

pub(crate) const EARSHOT: Detector = Detector {
    model: DETECTOR,
    backend: DETECTOR_BACKEND,
    turn_completion: false,
    window_samples: 256,
    weights: None,
};

const DETECTORS: &[Detector] = &[
    EARSHOT,
    Detector {
        model: "silero-vad:5",
        backend: "onnxruntime",
        turn_completion: false,
        window_samples: onnx::WINDOW,
        weights: Some(Asset {
            path: "hub/models--onnx-community--silero-vad/snapshots/e71cae966052b992a7eca6b17738916ce0eca4ec/onnx/model.onnx",
            size: 2243022,
            sha256: "a4a068cd6cf1ea8355b84327595838ca748ec29a25bc91fc82e6c299ccdc5808",
        }),
    },
    Detector {
        model: "smart-turn:3.2",
        backend: "onnxruntime",
        turn_completion: true,
        window_samples: onnx::TAIL,
        weights: Some(Asset {
            path: "hub/models--pipecat-ai--smart-turn-v3/snapshots/f766f81d3cfdf7737ac64aad813d91bbfd56bf93/smart-turn-v3.2-cpu.onnx",
            size: 8679182,
            sha256: "2bb026316b14a660486a75b1733cd3fbab8c2fd0314dc9af7be49f8cca967e4f",
        }),
    },
];

pub fn detection(model: &str, backend: Option<&str>) -> Result<&'static Detector, Unsupported> {
    resolve(DETECTORS, model, backend, |b| (b.model, b.backend))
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

#[derive(Debug, PartialEq, Eq, Hash)]
pub(crate) struct Asset {
    pub path: &'static str,
    pub size: u64,
    pub sha256: &'static str,
}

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

    fn files(&self) -> impl Iterator<Item = &Asset> {
        self.files.iter().chain(self.state.iter())
    }

    pub(super) fn available(&self, present: impl Fn(&Asset) -> bool) -> bool {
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

mod readers;
#[cfg(any(test, feature = "test-support"))]
pub(crate) use readers::POCKET;
use readers::{SPEECH, VOICES};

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

impl Synth {
    pub(crate) fn family(self) -> &'static str {
        match self {
            Self::Pocket(_) => "pocket",
            Self::Phonon => "phonon",
            Self::Mms => "mms",
            Self::Supertonic => "supertonic",
            Self::Kitten => "kitten",
            Self::Kokoro => "kokoro",
            Self::Chat => "chattts",
            Self::Qwen => "qwen-custom",
            Self::Omni => "omni-stock",
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Unsupported {
    Model,
    Backend,
    Voice,
    Hardware(&'static str),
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
    #[cfg(all(unix, feature = "test-support"))]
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
            resolve(host, super::PARAKEET, None, |b| (b.model, b.backend)),
            Err(Unsupported::Model)
        );
        #[cfg(all(unix, feature = "test-support"))]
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

#[test]
fn qwen_shares_weights_without_sharing_the_requested_speaker() {
    for reader in SPEECH.iter().filter(|b| b.reader == Synth::Qwen) {
        for voice in reader.variants() {
            assert_eq!(voice.worker_binding(), reader);
            assert_eq!(voice.files, reader.files);
            assert!(voice.state.is_none());
        }
    }
}

#[test]
fn selecting_a_stock_voice_changes_only_the_pinned_state() {
    let default = speech(POCKET.model, None).unwrap();
    let other = default.with_voice(Some("marius")).unwrap();
    assert_eq!(other.voice, "marius");
    assert_ne!(other.state, default.state);
    assert_eq!(other.files, default.files);
    assert_eq!(
        speech(POCKET.model, Some(default.backend)).unwrap().voice,
        "alba"
    );
    assert_eq!(default.with_voice(Some("Marius")), Err(Unsupported::Voice));
}
