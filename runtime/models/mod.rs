//! Model selection and verified local files.
pub const DETECTOR: &str = "earshot:1.2";
pub const POCKET_SPEECH_PROFILE: &str = "pocket-tts:english_2026-10";
pub const MAX_INPUT_CHARS: usize = 4096;
pub const PARAKEET: &str = "parakeet-tdt-0.6b-v3";
pub const ZIPFORMER: &str = "zipformer2:en";

pub mod cache;
pub mod catalog;
pub mod languages;
pub mod pin;
