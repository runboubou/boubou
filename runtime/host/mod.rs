//! One inference host for direct calls, Server and Game Link.
mod prepare;
use crate::{
    models::{
        cache::Verified,
        catalog::{Model, Selection},
    },
    workers::{Executor, Mode},
};
use anyhow::Result;
pub use prepare::Prepared;
use std::{
    path::Path,
    sync::{Arc, Mutex, Weak},
    time::Instant,
};

pub struct Runtime {
    pub activity: crate::activity::Activity,
    pub(crate) executor: Executor,
    sessions: Mutex<Vec<Weak<Executor>>>,
}

impl Runtime {
    pub fn new(cache: &Path, offline: bool) -> Self {
        Self::with_mode(cache, if offline { Mode::Offline } else { Mode::Online })
    }

    /// The native host provides local download controls. Content requests
    /// always use local files, including after a successful preparation.
    pub fn desktop(cache: &Path) -> Self {
        Self::with_mode(cache, Mode::Desktop)
    }

    pub fn is_desktop(&self) -> bool {
        self.executor.mode == Mode::Desktop
    }

    fn with_mode(cache: &Path, mode: Mode) -> Self {
        Self {
            activity: Default::default(),
            sessions: Mutex::default(),
            executor: Executor::new(cache, mode),
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    /// Supply workers for their first jobs without simulating previous requests.
    pub fn with_workers(cache: &Path, workers: Vec<(Model, crate::test_support::Server)>) -> Self {
        let mut runtime = Self::new(cache, true);
        runtime.executor.pool = crate::workers::Pool::with_workers(workers).into();
        runtime
    }

    /// Check current memory pressure without opening a session or reserving resources.
    /// File-only preparation needs only the static selection check.
    pub fn check_session_capacity(
        &self,
        choices: &Selection,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        self.executor.check_session_capacity(choices, check)
    }

    pub fn expire(&self, now: Instant) {
        self.executor.pool.expire(now);
        // Never wait for process exit with the session list locked.
        let sessions = self.sessions.lock().unwrap().clone();
        for session in sessions.iter().filter_map(Weak::upgrade) {
            session.pool.reap_finished();
        }
    }

    /// Check the exact selection, including any voice-specific files.
    pub fn installed(&self, model: &Model) -> bool {
        self.executor.installed(model, false)
    }

    /// Discovery reports a binding as installed or loaded for any of its voices.
    pub fn state(&self, model: &Model) -> (bool, bool) {
        if matches!(model, Model::Detector(d) if d.embedded()) {
            return (true, true);
        }
        let sessions = self.sessions.lock().unwrap().clone();
        let loaded = self.executor.pool.loaded(model)
            || sessions
                .iter()
                .filter_map(Weak::upgrade)
                .any(|executor| executor.pool.loaded(model));
        (self.executor.installed(model, true), loaded)
    }

    pub(crate) fn session_workers(
        &self,
        choices: &Selection,
        verified: &Verified,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Arc<Executor>> {
        let workers = Arc::new(self.executor.session(choices, verified, check)?);
        let mut sessions = self.sessions.lock().unwrap();
        sessions.retain(|s| s.strong_count() != 0);
        sessions.push(Arc::downgrade(&workers));
        Ok(workers)
    }
}

#[cfg(test)]
mod whisper_acceptance;
