//! Model selection and verified local files.
pub const DETECTOR: &str = "earshot:1.2";
pub const CLONER: &str = "qwen3-tts:0.6b-base";
pub const POCKET_SPEECH_PROFILE: &str = "pocket-tts:english_2026-10";
pub const MAX_INPUT_CHARS: usize = 4096;
pub const PARAKEET: &str = "parakeet-tdt-0.6b-v3";

pub mod assets;
pub mod catalog;
pub mod install;
pub mod integrity;
pub mod profiles;
#[cfg(any(windows, test, feature = "test-support"))]
pub mod windows;
