//! Operation bindings, in hardware preference order.
use super::{Asset, Model, Speech, Synth, Unsupported, readers, resolve, speech};
use serde_json::{Value, json};

#[cfg(test)]
mod assets;

#[path = "../../../engines/candle/protocol.rs"]
pub(crate) mod candle;
#[path = "../../../engines/onnx/protocol.rs"]
pub(crate) mod onnx;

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
    pub(crate) billions: u32,
    pub(crate) cuda: bool,
    pub defaults: TokenBudget,
    weights: Asset,
    peak: u64,
    kv_bytes: u64,
}

const RECOGNIZERS: &[Recognizer] = &[
    Recognizer {
        model: "whisper-large-v3-turbo",
        backend: "whisper.cpp",
        files: &[Asset {
            path: "hub/models--ggerganov--whisper.cpp/snapshots/5359861c739e955e79d9a303bcbc70fb988958b1/ggml-large-v3-turbo.bin",
            size: 1624555275,
            sha256: "1fc70f774d38eb169993ac391eea357ef47c88757ef72ee5943879b7e8e2bc69",
        }],
        peak: 4 << 30,
        decoder: Decoder::Whisper(100),
    },
    Recognizer {
        model: "whisper-base",
        backend: "whisper.cpp",
        files: &[Asset {
            path: "hub/models--ggerganov--whisper.cpp/snapshots/5359861c739e955e79d9a303bcbc70fb988958b1/ggml-base.bin",
            size: 147951465,
            sha256: "60ed5bc3dd14eea856493d334349b405782ddcaf0028d4b5df4088345fba2efe",
        }],
        peak: 1 << 30,
        decoder: Decoder::Whisper(99),
    },
    Recognizer {
        model: "whisper-tiny",
        backend: "whisper.cpp",
        files: &[Asset {
            path: "hub/models--ggerganov--whisper.cpp/snapshots/5359861c739e955e79d9a303bcbc70fb988958b1/ggml-tiny.bin",
            size: 77691713,
            sha256: "be07e048e1e599ad46341c8d2a135645097a538221678b7acdd1b1919c6e1b21",
        }],
        peak: 1 << 30,
        decoder: Decoder::Whisper(99),
    },
    Recognizer {
        model: crate::models::PARAKEET,
        backend: "onnxruntime",
        files: &[
            Asset {
                path: "hub/models--istupakov--parakeet-tdt-0.6b-v3-onnx/snapshots/14bad591109f9512ad41f964d38c55b3c5d4a67e/nemo128.onnx",
                size: 138778,
                sha256: "52a876971ab68a567d3654ae5790234601146ca2808381204e00fdc5b99a3c07",
            },
            Asset {
                path: "hub/models--istupakov--parakeet-tdt-0.6b-v3-onnx/snapshots/14bad591109f9512ad41f964d38c55b3c5d4a67e/encoder-model.int8.onnx",
                size: 636386400,
                sha256: "9aae7296cc0207f48dab8f983a8a359ec21cf7bdc224d0e70af1a817681cc441",
            },
            Asset {
                path: "hub/models--istupakov--parakeet-tdt-0.6b-v3-onnx/snapshots/14bad591109f9512ad41f964d38c55b3c5d4a67e/decoder_joint-model.int8.onnx",
                size: 23543873,
                sha256: "4a4a463225c6fb65618ce2d26b4a38e825a372a170b7dcbc1cd23a3e6d6dc5b0",
            },
            Asset {
                path: "hub/models--istupakov--parakeet-tdt-0.6b-v3-onnx/snapshots/14bad591109f9512ad41f964d38c55b3c5d4a67e/vocab.txt",
                size: 93939,
                sha256: "d58544679ea4bc6ac563d1f545eb7d474bd6cfa467f0a6e2c1dc1c7d37e3c35d",
            },
        ],
        peak: 3 << 30,
        decoder: Decoder::Parakeet,
    },
];

const fn generator_table(cuda: bool) -> [LanguageModel; 4] {
    let qwen = LanguageModel {
        cuda,
        model: "Qwen3.5-4B-Q4_K_M",
        billions: 4,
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
    };

    [
        LanguageModel { ..qwen },
        LanguageModel {
            model: "Qwen3.5-2B-Q4_K_M",
            billions: 2,
            weights: Asset {
                path: "hub/models--unsloth--Qwen3.5-2B-GGUF/snapshots/f6d5376be1edb4d416d56da11e5397a961aca8ae/Qwen3.5-2B-Q4_K_M.gguf",
                size: 1280835840,
                sha256: "aaf42c8b7c3cab2bf3d69c355048d4a0ee9973d48f16c731c0520ee914699223",
            },
            peak: 3 << 30,
            kv_bytes: 2 * 2 * 6 * 2 * 256,
            ..qwen
        },
        LanguageModel {
            model: "Qwen3.5-9B-Q4_K_M",
            billions: 9,
            weights: Asset {
                path: "hub/models--unsloth--Qwen3.5-9B-GGUF/snapshots/3885219b6810b007914f3a7950a8d1b469d598a5/Qwen3.5-9B-Q4_K_M.gguf",
                size: 5680522464,
                sha256: "03b74727a860a56338e042c4420bb3f04b2fec5734175f4cb9fa853daf52b7e8",
            },
            peak: 8 << 30,
            kv_bytes: 2 * 2 * 8 * 4 * 256,
            ..qwen
        },
        LanguageModel {
            model: "Qwen3.5-27B-Q4_K_M",
            billions: 27,
            weights: Asset {
                path: "hub/models--unsloth--Qwen3.5-27B-GGUF/snapshots/3221f178a6b842d04f1fb42f1c413534adcc0a6a/Qwen3.5-27B-Q4_K_M.gguf",
                size: 16740812704,
                sha256: "84b5f7f112156d63836a01a69dc3f11a6ba63b10a23b8ca7a7efaf52d5a2d806",
            },
            peak: 22 << 30,
            kv_bytes: 2 * 2 * 16 * 4 * 256,
            ..qwen
        },
    ]
}

const GENERATORS: &[LanguageModel] = &generator_table(cfg!(all(windows, feature = "cuda")));

fn generators() -> Result<&'static [LanguageModel], &'static str> {
    #[cfg(all(windows, feature = "cuda"))]
    crate::platform::device().map_err(|e| crate::platform::cuda_error(&e))?;
    #[cfg(all(target_os = "linux", feature = "cuda"))]
    match crate::platform::device() {
        Ok(Some(_)) => {
            const GPU: &[LanguageModel] = &generator_table(true);
            return Ok(GPU);
        }
        Ok(None) => (),
        Err(_) => return Err("Cannot verify the selected CUDA device or driver."),
    }
    Ok(GENERATORS)
}

impl Recognizer {
    // The native Whisper binding runs greedy decoding without retries.
    pub const TEMPERATURE: f64 = 0.;

    /// Automatic language detection is separate from support for a language hint.
    pub fn languages(&self) -> impl Iterator<Item = &'static str> {
        let count = match self.decoder {
            Decoder::Whisper(n) => n,
            Decoder::Parakeet => 0,
        };
        crate::profiles::LANGUAGES[..count]
            .iter()
            .map(|pair| pair.0)
            .chain(crate::profiles::parakeet_languages().filter(move |_| count == 0))
    }

    pub fn accepts_language(&self, language: &str) -> bool {
        matches!(self.decoder, Decoder::Whisper(_)) && self.languages().any(|code| code == language)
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
        self.languages()
            .any(|code| crate::profiles::LANGUAGES.contains(&(code, language)))
    }
}

pub fn recognition(model: &str, backend: Option<&str>) -> Result<&'static Recognizer, Unsupported> {
    resolve(RECOGNIZERS, model, backend, |b| (b.model, b.backend))
}

pub fn generation(
    model: &str,
    backend: Option<&str>,
) -> Result<&'static LanguageModel, Unsupported> {
    let choose =
        |table: &'static [LanguageModel]| resolve(table, model, backend, |b| (b.model, b.backend));
    match generators() {
        Ok(table) => choose(table),
        // Invalid model and backend IDs still fail on an unsupported host.
        Err(reason) => choose(GENERATORS).and(Err(Unsupported::Hardware(reason))),
    }
}

#[derive(Debug, PartialEq, Eq, Hash)]
pub struct Reference {
    pub model: &'static str,
    pub backend: &'static str,
    pub reader: crate::profiles::Reader,
    files: &'static [Asset],
    peak: u64,
}

use crate::profiles::Reader;
const BASE: Reference = Reference {
    model: super::CLONER,
    backend: super::CLONER_BACKEND,
    reader: Reader::Qwen,
    files: readers::QWEN_BASE_SMALL,
    peak: 9 << 30,
};
const REFERENCES: &[Reference] = &[
    BASE,
    Reference {
        model: "qwen3-tts:1.7b-base",
        files: readers::QWEN_BASE_LARGE,
        peak: 16 << 30,
        ..BASE
    },
    Reference {
        model: crate::profiles::VOXCPM,
        reader: Reader::VoxCpm,
        files: readers::VOXCPM,
        peak: 16 << 30,
        ..BASE
    },
    Reference {
        model: crate::profiles::OMNIVOICE,
        reader: Reader::OmniVoice,
        files: readers::OMNI.files,
        peak: readers::OMNI.peak,
        ..BASE
    },
];
pub const QWEN_BASE: &Reference = &REFERENCES[0];

impl Reference {
    pub fn languages(&self) -> impl Iterator<Item = &'static str> {
        let last = match self.reader {
            Reader::Qwen => 10,
            Reader::VoxCpm => 30,
            Reader::OmniVoice => crate::profiles::LANGUAGES.len(),
        };
        crate::profiles::LANGUAGES[..last]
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

impl Model {
    fn bindings(llms: &'static [LanguageModel]) -> impl Iterator<Item = Self> {
        super::SPEECH
            .iter()
            .map(Self::Speech)
            .chain(RECOGNIZERS.iter().map(Self::Recognition))
            .chain(llms.iter().map(Self::Generation))
            .chain(super::DETECTORS.iter().map(Self::Detector))
            .chain(REFERENCES.iter().map(Self::Reference))
    }

    pub fn supported() -> impl Iterator<Item = Self> {
        Self::bindings(generators().unwrap_or_default())
    }

    // Cache ownership survives a missing device or driver.
    #[cfg(any(windows, test, feature = "test-support"))]
    pub(crate) fn catalogued() -> impl Iterator<Item = Self> {
        Self::bindings(GENERATORS).chain(super::VOICES.iter().map(Self::Speech))
    }

    pub(crate) fn uses_vram(self) -> bool {
        matches!(self, Self::Generation(b) if b.cuda)
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn needs_scratch(self) -> bool {
        match self {
            Self::Speech(b) => b.reader == Synth::Omni,
            Self::Reference(b) => b.reader == Reader::OmniVoice,
            _ => false,
        }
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

    pub(crate) fn worker(self) -> &'static str {
        match self {
            Self::Speech(b) => match b.reader {
                Synth::Pocket(_) | Synth::Phonon => "pocket",
                Synth::Qwen | Synth::Omni => "candle",
                Synth::Supertonic | Synth::Mms | Synth::Kitten | Synth::Kokoro | Synth::Chat => {
                    "onnx"
                }
            },
            Self::Recognition(b) => match b.decoder {
                Decoder::Whisper(_) => "whisper",
                Decoder::Parakeet => "onnx",
            },
            Self::Generation(_) => "llama",
            Self::Reference(_) => "candle",
            Self::Detector(_) => "onnx",
        }
    }

    pub(crate) fn ready(self) -> &'static [u8] {
        match self {
            Self::Speech(b) => match b.reader {
                Synth::Pocket(_) => crate::tts::native::protocol::READY,
                Synth::Phonon => crate::tts::native::protocol::PHONON,
                Synth::Supertonic => onnx::SUPERTONIC,
                Synth::Mms => onnx::MMS,
                Synth::Kitten => onnx::KITTEN,
                Synth::Kokoro => onnx::KOKORO,
                Synth::Chat => onnx::CHAT,
                Synth::Qwen => candle::CUSTOM,
                Synth::Omni => candle::STOCK,
            },
            Self::Recognition(b) => match b.decoder {
                Decoder::Whisper(_) => crate::workers::native::whisper::READY,
                Decoder::Parakeet => onnx::PARAKEET,
            },
            Self::Generation(b) => crate::generation::ready(b.cuda),
            Self::Reference(b) => match b.reader {
                Reader::Qwen => candle::BASE,
                Reader::VoxCpm => candle::VOX,
                Reader::OmniVoice => candle::OMNI,
            },
            Self::Detector(b) => {
                if b.turn_completion {
                    onnx::TURN
                } else {
                    onnx::SILERO
                }
            }
        }
    }

    pub(crate) fn peak(self) -> u64 {
        self.peak_for(0)
    }

    pub(crate) fn host_peak(self, context: u32) -> u64 {
        crate::workers::budget::host_bytes(self.peak_for(context), self.uses_vram())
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

#[derive(Debug, PartialEq, Eq)]
pub struct SelectionError {
    pub code: &'static str,
    pub field: &'static str,
    pub hardware: Option<&'static str>,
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
    pub vad: Option<&'static super::Detector>,
    pub turn: Option<&'static super::Detector>,
    // Only the opening request. Later edits belong to the session.
    pub(crate) budget: TokenBudget,
}

impl Selection {
    pub fn resolve<S: AsRef<str>>(
        fields: impl IntoIterator<Item = (S, S)>,
    ) -> Result<Self, SelectionError> {
        const STAGES: usize = 5;
        const VOICE: usize = 2 * STAGES;
        const NAMES: [&str; VOICE + 1] = [
            "stt",
            "llm",
            "tts",
            "vad",
            "turn",
            "stt_backend",
            "llm_backend",
            "tts_backend",
            "vad_backend",
            "turn_backend",
            "voice",
        ];
        let invalid = |field| SelectionError {
            code: "invalid_request",
            field,
            hardware: None,
        };
        let mut asked: [Option<S>; NAMES.len()] = [const { None }; NAMES.len()];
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
            let backend = asked[i + STAGES].as_ref().map(AsRef::as_ref);
            if backend.is_some() && model.is_none() {
                return Err(invalid(NAMES[i + STAGES]));
            }
            Ok(model.map(|id| (id, backend)))
        };
        let unsupported = |i: usize| {
            move |e| match e {
                Unsupported::Model => SelectionError {
                    code: "unsupported_model",
                    ..invalid(NAMES[i])
                },
                Unsupported::Backend => SelectionError {
                    code: "unsupported_backend",
                    ..invalid(NAMES[i + STAGES])
                },
                Unsupported::Hardware(reason) => SelectionError {
                    code: "runner_unavailable",
                    field: NAMES[i],
                    hardware: Some(reason),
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
        let voice = asked[VOICE].as_ref().map(AsRef::as_ref);
        let tts = fields(2)?
            .map(|(m, b)| speech(m, b)?.with_voice(voice))
            .transpose()
            .map_err(unsupported(2))?;
        if voice.is_some() && tts.is_none() {
            return Err(invalid("voice"));
        }
        let detector = |i, turn| {
            fields(i)?
                .map(|(model, backend)| {
                    if stt.is_none() {
                        return Err(invalid(NAMES[i]));
                    }
                    let binding = super::detection(model, backend).map_err(unsupported(i))?;
                    if binding.turn_completion != turn {
                        return Err(unsupported(i)(Unsupported::Model));
                    }
                    Ok(binding)
                })
                .transpose()
        };
        let vad = detector(3, false)?;
        let turn = detector(4, true)?;
        if stt.is_none() && llm.is_none() && tts.is_none() {
            return Err(invalid("selection"));
        }
        let budget = llm.map(|b| b.defaults).unwrap_or_default();
        Ok(Self {
            stt,
            llm,
            tts,
            vad,
            turn,
            budget,
        })
    }

    pub fn context_tokens(self) -> u32 {
        self.budget.total
    }

    pub fn required_memory(self) -> u64 {
        self.models()
            .map(|model| model.host_peak(self.context_tokens()))
            .sum()
    }

    /// A selection that exceeds physical RAM cannot recover by waiting
    /// for other sessions. Transient headroom is checked at admission.
    pub fn check_capacity(self) -> Result<(), String> {
        let bytes = self.required_memory();
        if crate::platform::memory().is_none_or(|total| bytes > total) {
            let gib = bytes.div_ceil(1 << 30);
            return Err(format!(
                "The selected models and context need at least {gib} GiB of memory."
            ));
        }
        #[cfg(all(feature = "cuda", any(windows, target_os = "linux")))]
        if let Some(llm) = self.llm.filter(|model| model.cuda) {
            let card = crate::platform::device().ok();
            #[cfg(target_os = "linux")]
            let card = card.flatten();
            let needed = llm.peak_for(self.context_tokens());
            let (total, _) = card
                .and_then(|gpu| gpu.memory().ok())
                .ok_or("Cannot measure video memory.")?;
            if total < needed {
                let gib = needed.div_ceil(1 << 30);
                return Err(format!(
                    "The selected model and context need at least {gib} GiB of video memory."
                ));
            }
        }
        Ok(())
    }

    pub fn fields(self) -> Value {
        let mut value = json!({});
        for (name, choice) in [
            ("stt", self.stt.map(|b| (b.model, b.backend))),
            ("llm", self.llm.map(|b| (b.model, b.backend))),
            ("tts", self.tts.map(|b| (b.model, b.backend))),
            ("vad", self.vad.map(|b| (b.model, b.backend))),
            ("turn", self.turn.map(|b| (b.model, b.backend))),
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
            self.tts.map(|b| Model::Speech(b.worker_binding())),
            self.vad.filter(|b| !b.embedded()).map(Model::Detector),
            self.turn.map(Model::Detector),
        ]
        .into_iter()
        .flatten()
    }
}
