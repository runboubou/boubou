//! The request-driven model runtime. Startup and discovery never load weights.
#[cfg(any(
    feature = "test-support",
    not(all(target_os = "macos", target_arch = "aarch64"))
))]
use crate::workers::unix::Server;
use crate::{
    models::{catalog::Model, install},
    profiles,
    voices::registry::{Registered, Registry},
    workers::pool::{Lease, Pool, Unavailable},
};
use anyhow::{Context, Result};
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
use std::sync::{Mutex, Weak};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, atomic::AtomicBool},
    time::Instant,
};

pub struct Runtime {
    pub voices: Registry,
    cache: PathBuf,
    pub(crate) ops: Operations,
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    sessions: Mutex<Vec<Weak<Operations>>>,
}

pub(crate) struct Operations {
    pub(crate) offline: bool,
    pub(crate) pool: Arc<Pool>,
    pub(crate) files: Arc<install::Inventory>,
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    pub(crate) standalone: Option<Weak<Pool>>,
}

impl Runtime {
    pub fn new(cache: &Path, offline: bool) -> Self {
        Self {
            cache: cache.into(),
            voices: Registry::default(),
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            sessions: Mutex::default(),
            ops: Operations {
                offline,
                #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
                standalone: None,
                pool: Arc::new(Pool::new(profiles::memory().unwrap_or(u64::MAX))),
                files: Arc::new(install::Inventory::new(cache)),
            },
        }
    }

    #[cfg(feature = "test-support")]
    pub fn with_workers(cache: &Path, workers: Vec<(Model, Server)>) -> Self {
        let mut runtime = Self::new(cache, true);
        runtime.ops.pool = Arc::new(Pool::new(u64::MAX));
        for (model, worker) in workers {
            runtime
                .ops
                .pool
                .acquire(model, 0, || Ok(worker))
                .unwrap()
                .release();
        }
        runtime
    }

    /// Downloaded bytes are progress only. Readiness requires verified
    /// files and a successful load of every selected binding.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    pub fn download_progress(&self, selection: crate::models::catalog::Selection) -> (u64, u64) {
        let root = self.cache.join("qwen");
        selection
            .models()
            .flat_map(Model::assets)
            .fold((0, 0), |(done, total), asset| {
                let path = root.join(asset.path);
                let bytes = if path
                    .symlink_metadata()
                    .is_ok_and(|m| m.is_file() && m.len() == asset.size)
                {
                    asset.size
                } else {
                    root.join(format!("{}.part", asset.path))
                        .symlink_metadata()
                        .ok()
                        .filter(|m| m.is_file())
                        .map_or(0, |m| m.len().min(asset.size))
                };
                (done + bytes, total + asset.size)
            })
    }

    /// Called after Desktop stops accepting requests. Keep the lock file
    /// in place for any other process already waiting on that inode.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    pub fn remove_desktop_files(self: Arc<Self>) -> Result<()> {
        let path = install::desktop_root()?;
        anyhow::ensure!(self.cache.join("qwen") == path, "Not the desktop cache");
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
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            // Never wait for process exit with the session list locked.
            let sessions = self.sessions.lock().unwrap().clone();
            for session in sessions.iter().filter_map(Weak::upgrade) {
                session.pool.reap_session();
            }
        }
    }

    pub fn state(&self, model: Model) -> (bool, bool) {
        let loaded = self.ops.pool.loaded(model);
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        let loaded = loaded
            || self
                .sessions
                .lock()
                .unwrap()
                .iter()
                .filter_map(Weak::upgrade)
                .any(|ops| ops.pool.loaded(model));
        (self.ops.files.state(model).0, loaded)
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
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

    pub fn run<'a>(
        &'a self,
        model: Model,
        voice: Option<&Registered>,
        stop: &AtomicBool,
    ) -> Result<Lease<'a>> {
        crate::check_cancel(stop)?;
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        anyhow::ensure!(
            model == Model::PrivateVoice,
            "Use the selected native operation"
        );
        let cache = &self.cache;
        let offline = self.ops.offline;
        let (_, bytes) = self.ops.files.state(model);
        self.ops.pool.acquire(model, bytes, || {
            self.ops.with_capacity(|| {
                crate::check_cancel(stop)?;
                match model {
                    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
                    Model::Speech(_) => crate::tts::start_speech(model, cache, offline, stop),
                    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
                    Model::Transcription => {
                        Ok(crate::stt::start_transcription(cache, offline, stop)?.0)
                    }
                    Model::PrivateVoice => crate::tts::start_clone(
                        cache,
                        offline,
                        voice.context("Missing voice grant")?,
                        stop,
                    ),
                    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
                    Model::Realtime(id) => {
                        let voices =
                            install::Voices::serve(profiles::Model(id), None, None, &[], cache);
                        let installed = install::prepare(id, &voices, cache, offline)?;
                        let dir = profiles::release_dir()?;
                        let command = install::conversation(
                            &installed,
                            &dir,
                            id,
                            cache,
                            &voices,
                            false,
                            &[],
                        )?;
                        Server::launch(command, std::time::Duration::from_secs(300), stop)
                    }
                    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
                    _ => unreachable!(),
                }
            })
        })
    }
}

impl Operations {
    /// A recovering session can reclaim idle file workers without keeping
    /// the standalone pool alive or evicting any member of a live session.
    fn evict_idle_files(&self) -> bool {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        if let Some(pool) = &self.standalone {
            return pool.upgrade().is_some_and(|pool| pool.evict_idle());
        }
        self.pool.evict_idle()
    }

    pub(crate) fn with_capacity<T>(&self, mut start: impl FnMut() -> Result<T>) -> Result<T> {
        match start() {
            Err(error)
                if matches!(error.downcast_ref(), Some(Unavailable::Capacity))
                    && self.evict_idle_files() =>
            {
                start()
            }
            result => result,
        }
    }
}
