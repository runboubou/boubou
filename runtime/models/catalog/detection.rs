use super::{Asset, Bound, Unsupported, resolve};
pub use crate::models::DETECTOR;
use crate::protocol::onnx;
pub const DETECTOR_BACKEND: &str = "earshot";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Detector {
    pub(super) model: &'static str,
    pub backend: &'static str,
    pub turn_completion: bool,
    /// One activity frame or the final context used to score a turn, at 16 kHz.
    pub(crate) window_samples: usize,
    pub(super) weights: Option<Asset>,
}

impl Bound<Detector> {
    pub fn id(&self) -> &str {
        self.pin().map_or(self.model, |pin| &pin.id)
    }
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

pub(super) const DETECTORS: &[Detector] = &[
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

pub fn detection(model: &str, backend: Option<&str>) -> Result<Bound<Detector>, Unsupported> {
    resolve(DETECTORS, model, backend, |b| (b.model, b.backend)).map(Bound::builtin)
}

impl Detector {
    pub(crate) fn state_bytes(&self) -> usize {
        if self.turn_completion || self.embedded() {
            0
        } else {
            onnx::STATE_BYTES
        }
    }
}
