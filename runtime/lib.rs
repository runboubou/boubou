//! Local inference shared by the desktop app and headless service.
pub mod activity;
pub mod audio;
mod digest;
mod error;
mod host;
mod inference;
pub mod installation;
mod json;
pub mod models;
pub mod platform;
mod protocol;
pub mod realtime;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
pub mod trace;
mod workers;

pub use digest::{hex, sha256};
pub use error::{AfterVerification, Cancelled, InferenceError, Unavailable, check_cancel};
pub use host::{Prepared, Runtime};
pub use inference::{generation, tts, vad};
pub use json::parse_json;
pub use trace::trace;
pub use workers::verify_workers;
