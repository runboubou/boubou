//! Local inference shared by the desktop app and headless service.
pub mod audio;
#[cfg(unix)]
mod local;
#[cfg(unix)]
pub use local::Runtime;
pub mod models;
pub mod offered;
#[cfg(target_os = "macos")]
#[path = "platform/macos.rs"]
mod platform;
pub mod progress;
#[cfg(unix)]
pub mod stt;
pub mod trace;
#[cfg(unix)]
pub mod tts;
pub mod vad;
pub mod workers;
pub use audio::gaps;
pub use trace::trace;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
#[cfg(unix)]
pub mod voices;
use anyhow::Result;
pub use models::assets;
#[cfg(unix)]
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

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod generation;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod realtime;
