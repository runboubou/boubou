use super::{Asset, Bound, Decoder, Recognizer, Unsupported, resolve};

pub(super) const RECOGNIZERS: &[Recognizer] = &[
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

impl Bound<Recognizer> {
    pub fn id(&self) -> &str {
        self.pin().map_or(self.model, |pin| &pin.id)
    }
}

impl Recognizer {
    // The native Whisper binding runs greedy decoding without retries.
    pub const TEMPERATURE: f64 = 0.;
}

impl Bound<Recognizer> {
    /// Automatic language detection is separate from support for a language hint.
    pub fn languages(&self) -> impl Iterator<Item = &'static str> {
        let count = match self.decoder {
            Decoder::Whisper(n) => n,
            Decoder::Parakeet => 0,
        };
        // A TDT export can have a different training language from the
        // curated Parakeet model. Its decoder accepts no language hints.
        let curated_tdt = count == 0 && self.pin().is_none();
        crate::models::languages::LANGUAGES[..count]
            .iter()
            .map(|pair| pair.0)
            .chain(crate::models::languages::parakeet_languages().filter(move |_| curated_tdt))
    }

    pub fn accepts_language(&self, language: &str) -> bool {
        matches!(self.decoder, Decoder::Whisper(_)) && self.languages().any(|code| code == language)
    }
}

pub fn recognition(model: &str, backend: Option<&str>) -> Result<Bound<Recognizer>, Unsupported> {
    resolve(RECOGNIZERS, model, backend, |b| (b.model, b.backend)).map(Bound::builtin)
}
