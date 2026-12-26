//! Apple silicon bindings, in hardware preference order.
use super::{Asset, Model, Speech, Unsupported, resolve, speech};
use serde_json::{Value, json};

#[cfg(test)]
mod assets;

#[derive(Debug, PartialEq, Eq, Hash)]
pub struct Recognizer {
    pub model: &'static str,
    pub backend: &'static str,
    weights: Asset,
    peak: u64,
    pub(crate) languages: usize,
}

#[derive(Debug, PartialEq, Eq, Hash)]
pub struct LanguageModel {
    pub model: &'static str,
    pub backend: &'static str,
    weights: Asset,
    peak: u64,
}

const RECOGNIZERS: &[Recognizer] = &[
    Recognizer {
        model: "whisper-large-v3-turbo",
        backend: "whisper.cpp",
        weights: Asset {
            path: "hub/models--ggerganov--whisper.cpp/snapshots/5359861c739e955e79d9a303bcbc70fb988958b1/ggml-large-v3-turbo.bin",
            size: 1624555275,
            sha256: "1fc70f774d38eb169993ac391eea357ef47c88757ef72ee5943879b7e8e2bc69",
        },
        peak: 4 << 30,
        languages: 100,
    },
    Recognizer {
        model: "whisper-base",
        backend: "whisper.cpp",
        weights: Asset {
            path: "hub/models--ggerganov--whisper.cpp/snapshots/5359861c739e955e79d9a303bcbc70fb988958b1/ggml-base.bin",
            size: 147951465,
            sha256: "60ed5bc3dd14eea856493d334349b405782ddcaf0028d4b5df4088345fba2efe",
        },
        peak: 1 << 30,
        languages: 99,
    },
];

const GENERATORS: &[LanguageModel] = &[LanguageModel {
    model: "Qwen3.5-4B-Q4_K_M",
    backend: "llama.cpp",
    weights: Asset {
        path: "hub/models--unsloth--Qwen3.5-4B-GGUF/snapshots/e87f176479d0855a907a41277aca2f8ee7a09523/Qwen3.5-4B-Q4_K_M.gguf",
        size: 2740937888,
        sha256: "00fe7986ff5f6b463e62455821146049db6f9313603938a70800d1fb69ef11a4",
    },
    peak: 4 << 30,
}];

impl Recognizer {
    pub fn accepts_language(&self, language: &str) -> bool {
        crate::profiles::LANGUAGES[..self.languages]
            .iter()
            .any(|(code, _)| *code == language)
    }
}

pub fn recognition(model: &str, backend: Option<&str>) -> Result<&'static Recognizer, Unsupported> {
    resolve(RECOGNIZERS, model, backend, |b| (b.model, b.backend))
}

pub fn generation(
    model: &str,
    backend: Option<&str>,
) -> Result<&'static LanguageModel, Unsupported> {
    resolve(GENERATORS, model, backend, |b| (b.model, b.backend))
}

pub(super) fn supported() -> impl Iterator<Item = Model> {
    RECOGNIZERS
        .iter()
        .map(Model::Recognition)
        .chain(GENERATORS.iter().map(Model::Generation))
        .chain([Model::PrivateVoice])
}

impl Model {
    pub(crate) fn assets(self) -> Vec<&'static Asset> {
        match self {
            Self::Speech(b) => b.files().into(),
            Self::Recognition(b) => vec![&b.weights],
            Self::Generation(b) => vec![&b.weights],
            Self::PrivateVoice => Vec::new(),
        }
    }

    pub(crate) fn worker(self) -> &'static str {
        match self {
            Self::Speech(_) => "pocket",
            Self::Recognition(_) => "whisper",
            Self::Generation(_) => "llama",
            Self::PrivateVoice => unreachable!("not a native job"),
        }
    }

    pub(crate) fn peak(self) -> u64 {
        match self {
            Self::Speech(_) => crate::tts::native::PEAK,
            Self::Recognition(b) => b.peak,
            Self::Generation(b) => b.peak,
            Self::PrivateVoice => unreachable!("not a native job"),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct SelectionError {
    pub code: &'static str,
    pub field: &'static str,
}

impl std::fmt::Display for SelectionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.code, self.field)
    }
}

impl std::error::Error for SelectionError {}

/// Only resolved stages cross into operations. Omitted stages stay off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selection {
    pub stt: Option<&'static Recognizer>,
    pub llm: Option<&'static LanguageModel>,
    pub tts: Option<&'static Speech>,
}

impl Selection {
    pub fn resolve<S: AsRef<str>>(
        fields: impl IntoIterator<Item = (S, S)>,
    ) -> Result<Self, SelectionError> {
        const NAMES: [&str; 6] = [
            "stt",
            "llm",
            "tts",
            "stt_backend",
            "llm_backend",
            "tts_backend",
        ];
        let invalid = |field| SelectionError {
            code: "invalid_request",
            field,
        };
        let mut asked: [Option<S>; 6] = [const { None }; 6];
        for (key, value) in fields {
            let i = NAMES
                .iter()
                .position(|&k| k == key.as_ref())
                .ok_or_else(|| invalid("selection"))?;
            if value.as_ref().trim().is_empty() || asked[i].replace(value).is_some() {
                return Err(invalid(NAMES[i]));
            }
        }
        let fields = |i: usize| {
            let model = asked[i].as_ref().map(AsRef::as_ref);
            let backend = asked[i + 3].as_ref().map(AsRef::as_ref);
            if backend.is_some() && model.is_none() {
                return Err(invalid(NAMES[i + 3]));
            }
            Ok(model.map(|id| (id, backend)))
        };
        let unsupported = |i: usize| {
            move |e| match e {
                Unsupported::Model => SelectionError {
                    code: "unsupported_model",
                    field: NAMES[i],
                },
                Unsupported::Backend => SelectionError {
                    code: "unsupported_backend",
                    field: NAMES[i + 3],
                },
                Unsupported::Voice => invalid("voice"),
            }
        };
        let stt = fields(0)?
            .map(|(m, b)| recognition(m, b))
            .transpose()
            .map_err(unsupported(0))?;
        let llm = fields(1)?
            .map(|(m, b)| generation(m, b))
            .transpose()
            .map_err(unsupported(1))?;
        let tts = fields(2)?
            .map(|(m, b)| speech(m, b))
            .transpose()
            .map_err(unsupported(2))?;
        if stt.is_none() && llm.is_none() && tts.is_none() {
            return Err(invalid("selection"));
        }
        Ok(Self { stt, llm, tts })
    }

    pub fn required_memory(self) -> u64 {
        self.models().map(Model::peak).sum()
    }

    /// A selection that exceeds physical RAM cannot recover by waiting
    /// for other sessions. Transient headroom is checked at admission.
    pub fn fits(self) -> bool {
        crate::platform::memory().is_some_and(|total| self.required_memory() <= total)
    }

    pub fn fields(self) -> Value {
        let mut value = json!({});
        for (name, choice) in [
            ("stt", self.stt.map(|b| (b.model, b.backend))),
            ("llm", self.llm.map(|b| (b.model, b.backend))),
            ("tts", self.tts.map(|b| (b.model, b.backend))),
        ] {
            if let Some((model, backend)) = choice {
                value[name] = model.into();
                value[format!("{name}_backend")] = backend.into();
            }
        }
        value
    }

    pub(crate) fn models(self) -> impl Iterator<Item = Model> {
        [
            self.stt.map(Model::Recognition),
            self.llm.map(Model::Generation),
            self.tts.map(Model::Speech),
        ]
        .into_iter()
        .flatten()
    }
}
