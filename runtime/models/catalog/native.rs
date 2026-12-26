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

/// The prompt and reply share one budget. An uncapped reply may use
/// what remains after counting the actual input.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct TokenBudget {
    pub total: u32,
    pub output: Option<u32>,
}

impl TokenBudget {
    pub(crate) fn reserve(self) -> u32 {
        self.output.unwrap_or(1)
    }
}

#[derive(Debug, PartialEq, Eq, Hash)]
pub struct LanguageModel {
    pub model: &'static str,
    pub backend: &'static str,
    pub context_tokens: u32,
    pub defaults: TokenBudget,
    weights: Asset,
    peak: u64,
    kv_bytes: u64,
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
    context_tokens: 262_144,
    defaults: TokenBudget {
        total: 8192,
        output: Some(1024),
    },
    // FP16 keys and values for 8 attention layers, 4 heads, width 256.
    kv_bytes: 2 * 2 * 8 * 4 * 256,
    weights: Asset {
        path: "hub/models--unsloth--Qwen3.5-4B-GGUF/snapshots/e87f176479d0855a907a41277aca2f8ee7a09523/Qwen3.5-4B-Q4_K_M.gguf",
        size: 2740937888,
        sha256: "00fe7986ff5f6b463e62455821146049db6f9313603938a70800d1fb69ef11a4",
    },
    peak: 4 << 30,
}];

impl Recognizer {
    // The native Whisper binding runs greedy decoding without retries.
    pub const TEMPERATURE: f64 = 0.;

    pub fn accepts_language(&self, language: &str) -> bool {
        crate::profiles::LANGUAGES[..self.languages]
            .iter()
            .any(|(code, _)| *code == language)
    }
}

impl LanguageModel {
    pub fn default_sampling(&self) -> (f64, f64) {
        (0., 1.)
    }

    /// Qwen can take a language instruction independently of speech.
    /// Only use names known to the runtime in a rendered system message.
    pub(crate) fn reply_language(&self, code: &str) -> Option<(&'static str, &'static str)> {
        crate::profiles::LANGUAGES
            .iter()
            .copied()
            .find(|(id, _)| id.eq_ignore_ascii_case(code.trim()))
    }

    // The default cache is included in the launch peak. llama.cpp rounds
    // physical capacity to 256 slots, never the caller's logical budget.
    pub(crate) fn peak_for(&self, tokens: u32) -> u64 {
        let blocks = tokens
            .div_ceil(256)
            .saturating_sub(self.defaults.total.div_ceil(256));
        self.peak + u64::from(blocks) * 256 * self.kv_bytes
    }

    pub(crate) fn sampling(&self, temperature: f64, top_p: f64) -> Result<(), &'static str> {
        // Reject out-of-range values before converting to the sampler's
        // precision. Underflow to zero would silently switch to greedy.
        let underflows = |n: f64| n != 0. && n as f32 == 0.;
        if !(0.0..=f64::from(f32::MAX)).contains(&temperature) || underflows(temperature) {
            return Err("temperature");
        }
        if !(0.0..=1.0).contains(&top_p) || underflows(top_p) {
            return Err("top_p");
        }
        Ok(())
    }
}

impl Speech {
    pub(crate) fn speaks(&self, language: &str) -> bool {
        crate::profiles::pocket(self.model).is_some_and(|(title, _)| title == language)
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
        self.peak_for(0)
    }

    pub(crate) fn peak_for(self, context: u32) -> u64 {
        match self {
            Self::Speech(_) => crate::tts::native::PEAK,
            Self::Recognition(b) => b.peak,
            Self::Generation(b) => b.peak_for(context),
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
    // Only the opening request. Later edits belong to the session.
    pub(crate) budget: TokenBudget,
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
        let budget = llm.map(|b| b.defaults).unwrap_or_default();
        Ok(Self {
            stt,
            llm,
            tts,
            budget,
        })
    }

    pub fn context_tokens(self) -> u32 {
        self.budget.total
    }

    pub fn required_memory(self) -> u64 {
        self.models()
            .map(|model| model.peak_for(self.context_tokens()))
            .sum()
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
