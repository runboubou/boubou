//! Local inference shared by the desktop app and headless service.
pub mod audio;
#[path = "../engines/json.rs"]
mod json;
pub use json::parse_json;
mod local;
pub use local::Runtime;
pub mod models;
pub mod platform;
pub mod progress;
pub mod stt;
pub mod trace;
pub mod tts;
pub mod vad;
pub mod workers;
pub use audio::gaps;
pub use trace::trace;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
pub mod voices;
use anyhow::Result;
pub use models::assets;
pub use models::profiles;
use std::sync::atomic::{AtomicBool, Ordering};
#[derive(Debug)]
pub struct Cancelled;

impl std::fmt::Display for Cancelled {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Cancelled")
    }
}

impl std::error::Error for Cancelled {}

pub fn check_cancel(stopped: &AtomicBool) -> Result<()> {
    if stopped.load(Ordering::SeqCst) {
        return Err(Cancelled.into());
    }
    Ok(())
}

pub mod generation;
pub mod realtime;
