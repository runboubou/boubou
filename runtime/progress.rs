//! Per-file progress. The caller decides how to display it.
use std::{
    path::{Path, PathBuf},
    sync::{
        OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};
#[derive(Clone, Copy, Debug, PartialEq, PartialOrd)]
pub enum Step {
    Check,
    Download,
    Verify,
    Start,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Phase {
    Download,
    Verify,
}

/// A named group of pinned files, shown as one chip under the download bar.
pub struct Part {
    pub name: String,
    pub files: Vec<(PathBuf, u64)>,
}

pub enum Update<'a> {
    Step(Step),
    Verified(u64),
    Status(&'a str),
    File {
        path: &'a Path,
        phase: Phase,
        done: u64,
        size: u64,
    },
}

static REPORT: OnceLock<fn(Update<'_>)> = OnceLock::new();

pub fn listen(report: fn(Update<'_>)) {
    let _ = REPORT.set(report);
}

fn report(update: Update<'_>) {
    if let Some(send) = REPORT.get() {
        send(update);
    }
}

pub fn step(step: Step) {
    report(Update::Step(step));
}

pub struct Progress {
    file: Option<(PathBuf, Phase, u64)>,
    done: AtomicU64,
    batch: bool,
}

impl Progress {
    pub fn new(label: &str, size: Option<u64>) -> Self {
        report(Update::Status(label));
        Self {
            file: None,
            done: AtomicU64::new(0),
            batch: size.is_some(),
        }
    }
    pub fn file(label: &str, path: &Path, size: u64, phase: Phase) -> Self {
        let mut p = Self::new(label, Some(size));
        p.file = Some((path.into(), phase, size));
        p
    }
    pub fn advance(&self, bytes: u64) {
        if let Some((path, phase, size)) = &self.file {
            let done = self.done.fetch_add(bytes, Ordering::Relaxed) + bytes;
            report(Update::File {
                path,
                phase: *phase,
                done,
                size: *size,
            });
        } else if self.batch {
            report(Update::Verified(bytes));
        }
    }
    pub fn status(&self, message: &str) {
        report(Update::Status(message));
    }
}
