use anyhow::Result;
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

#[derive(Debug)]
pub enum Unavailable {
    Busy,
    Capacity,
    Limit(String),
    Measurement(&'static str),
}
impl std::fmt::Display for Unavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Busy => "Another operation is in progress.",
            Self::Capacity => "The selected models exceed available memory.",
            Self::Limit(reason) => reason,
            Self::Measurement(reason) => reason,
        })
    }
}
impl std::error::Error for Unavailable {}

/// A session admission failure after checking the startup files can repeat expensive work.
#[derive(Debug)]
pub struct AfterVerification;

impl std::fmt::Display for AfterVerification {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Session admission failed after file verification")
    }
}

#[derive(Debug)]
pub enum InferenceError {
    InvalidInput,
    MissingFiles,
    Timeout,
    Failed,
}

impl std::fmt::Display for InferenceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::InvalidInput => "Provide 1 to 4096 characters the selected model can read.",
            Self::MissingFiles => "Model files are missing or corrupt.",
            Self::Timeout => "The inference worker stopped making progress.",
            Self::Failed => "The selected model could not complete the request.",
        })
    }
}
impl std::error::Error for InferenceError {}
