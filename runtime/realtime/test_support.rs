//! Drive a real Session without starting native workers.
use super::{Selection, Session, jobs};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};

pub use jobs::{ResultPart, Work};
pub type Decoded = crate::generation::Decoded;

pub struct Controller {
    work: mpsc::Receiver<jobs::Slot>,
    updates: mpsc::Sender<jobs::Update>,
    scores: mpsc::Sender<jobs::Update>,
}

pub fn controlled(models: Selection) -> (Session, Controller) {
    let (scores, detections) = mpsc::channel();
    let (jobs, work, updates) = jobs::controlled(detections);
    (
        Session::new(models, jobs),
        Controller {
            work,
            updates,
            scores,
        },
    )
}

pub struct Job {
    cancelled: Arc<AtomicBool>,
    results: mpsc::Sender<jobs::Update>,
}

impl Controller {
    pub fn next(&self) -> Option<(Job, Work)> {
        let slot = self.work.try_recv().ok()?;
        let (cancelled, work) = slot.lock().unwrap().take().unwrap();
        let results = if matches!(work, Work::Detect(..)) {
            &self.scores
        } else {
            &self.updates
        };
        Some((
            Job {
                cancelled,
                results: results.clone(),
            },
            work,
        ))
    }
}

impl Job {
    pub fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub fn send(&self, part: ResultPart) {
        self.results.send((self.cancelled.clone(), part)).unwrap();
    }
}
