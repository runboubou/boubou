//! Model preparation messages for the command line and the current operation.
use crate::activity::{self, Phase};
use std::sync::OnceLock;

static REPORT: OnceLock<fn(&str)> = OnceLock::new();

pub fn listen(report: fn(&str)) {
    let _ = REPORT.set(report);
}

pub(crate) fn status(message: &str) {
    if let Some(send) = REPORT.get() {
        send(message);
    }
}

pub(crate) fn phase(phase: Phase) {
    if let Some(operation) = activity::current() {
        operation.set_phase(phase);
    }
}

/// Clears the reported phase once preparation succeeds or fails.
pub(crate) struct Preparing;

impl Drop for Preparing {
    fn drop(&mut self) {
        phase(Phase::Idle);
    }
}
