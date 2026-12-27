//! Model preparation messages for the command line.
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
