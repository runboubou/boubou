//! One inference host for direct calls, Server and Game Link.
use crate::{
    models::{catalog::Model, install},
    workers::pool::{Pool, Unavailable},
};
use anyhow::Result;
use std::{
    path::Path,
    sync::{Arc, Mutex, Weak},
    time::Instant,
};

pub struct Runtime {
    pub activity: crate::activity::Activity,
    pub(crate) ops: Operations,
    sessions: Mutex<Vec<Weak<Operations>>>,
}

pub(crate) struct Operations {
    pub(crate) pool: Arc<Pool>,
    pub(crate) files: Arc<install::Inventory>,
    pub(crate) standalone: Option<Weak<Pool>>,
}

impl Runtime {
    pub fn new(cache: &Path, offline: bool) -> Self {
        Self::with_files(install::Inventory::new(cache, offline))
    }

    /// The native host provides local download controls. Content requests
    /// always use local files, including after a successful preparation.
    pub fn desktop(cache: &Path) -> Self {
        let mut files = install::Inventory::new(cache, true);
        files.desktop = true;
        Self::with_files(files)
    }

    pub fn is_desktop(&self) -> bool {
        self.ops.files.desktop
    }

    fn with_files(files: install::Inventory) -> Self {
        Self {
            activity: Default::default(),
            sessions: Mutex::default(),
            ops: Operations {
                standalone: None,
                pool: Arc::new(Pool::new(crate::platform::memory().unwrap_or(0))),
                files: Arc::new(files),
            },
        }
    }

    #[cfg(unix)]
    /// Called after Desktop stops accepting requests. Keep the lock file
    /// in place for any other process already waiting on that inode.
    pub fn remove_desktop_files(self: Arc<Self>) -> Result<()> {
        let path = install::desktop_root()?;
        anyhow::ensure!(self.ops.files.root == path, "Not the desktop cache");
        let runtime = Arc::try_unwrap(self).map_err(|_| Unavailable::Busy)?;
        anyhow::ensure!(
            runtime
                .sessions
                .lock()
                .unwrap()
                .iter()
                .all(|s| s.strong_count() == 0),
            Unavailable::Busy
        );
        drop(runtime);
        if path.exists() {
            let _lock = crate::assets::preparation_lock(&path)?;
            for entry in std::fs::read_dir(&path)? {
                let entry = entry?;
                if entry.file_name() == "install.lock" {
                    continue;
                }
                if entry.file_type()?.is_dir() {
                    std::fs::remove_dir_all(entry.path())?;
                } else {
                    std::fs::remove_file(entry.path())?;
                }
            }
        }
        Ok(())
    }

    pub fn expire(&self, now: Instant) {
        self.ops.pool.expire(now);
        {
            // Never wait for process exit with the session list locked.
            let sessions = self.sessions.lock().unwrap().clone();
            for session in sessions.iter().filter_map(Weak::upgrade) {
                session.pool.reap_session();
            }
        }
    }

    /// Check the exact selection, including any voice-specific files.
    pub fn installed(&self, model: Model) -> bool {
        self.ops.files.installed(model, false)
    }

    /// Discovery reports a binding as installed or loaded for any of its voices.
    pub fn state(&self, model: Model) -> (bool, bool) {
        if matches!(model, Model::Detector(d) if d.embedded()) {
            return (true, true);
        }
        let sessions = self.sessions.lock().unwrap().clone();
        let loaded = self.ops.pool.loaded(model)
            || sessions
                .iter()
                .filter_map(Weak::upgrade)
                .any(|ops| ops.pool.loaded(model));
        (self.ops.files.installed(model, true), loaded)
    }

    pub(crate) fn session_workers(
        &self,
        choices: crate::models::catalog::Selection,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Arc<Operations>> {
        let workers = Arc::new(self.ops.session(choices, check)?);
        let mut sessions = self.sessions.lock().unwrap();
        sessions.retain(|s| s.strong_count() != 0);
        sessions.push(Arc::downgrade(&workers));
        Ok(workers)
    }
}

impl Operations {
    /// A recovering session can reclaim idle file workers without keeping
    /// the standalone pool alive or evicting any member of a live session.
    fn evict_idle_files(&self, device_only: bool) -> bool {
        if let Some(pool) = &self.standalone {
            return pool
                .upgrade()
                .is_some_and(|pool| pool.evict_idle(device_only));
        }
        self.pool.evict_idle(device_only)
    }

    pub(crate) fn with_capacity<T>(&self, mut start: impl FnMut() -> Result<T>) -> Result<T> {
        // A device refusal can mask a second, independent host limit.
        // Reclaim at most once per budget, in admission order.
        let mut result = start();
        for device in [true, false] {
            if let Err(error) = &result
                && matches!(error.downcast_ref(), Some(Unavailable::Capacity))
                && error.is::<crate::workers::budget::DeviceMemory>() == device
                && self.evict_idle_files(device)
            {
                result = start();
            }
        }
        result
    }
}
