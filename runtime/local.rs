//! The request-driven model runtime. Service startup and discovery never load weights.
use crate::{
    models::{
        catalog::Model,
        install::{self, Voices},
    },
    profiles,
    voices::{Share, registry::Registry},
    workers::{
        pool::{Lease, Pool, Unavailable},
        unix::{Server, Session},
    },
};
use anyhow::{Context, Result};
use std::{
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
    time::{Duration, Instant},
};

pub struct Runtime {
    pub voices: Registry,
    cache: PathBuf,
    offline: bool,
    pool: Pool,
    files: install::Inventory,
}

impl Runtime {
    pub fn new(cache: &Path, offline: bool) -> Self {
        Self {
            cache: cache.into(),
            offline,
            voices: Registry::default(),
            pool: Pool::new(profiles::memory().unwrap_or(u64::MAX)),
            files: install::Inventory::new(cache),
        }
    }

    #[cfg(feature = "test-support")]
    pub fn with_workers(cache: &Path, workers: Vec<(Model, Server)>) -> Self {
        // The test workers load no weights, regardless of the host's RAM.
        let runtime = Self {
            pool: Pool::new(u64::MAX),
            ..Self::new(cache, true)
        };
        for (model, worker) in workers {
            runtime
                .pool
                .acquire(model, 0, || Ok(worker))
                .unwrap()
                .release();
        }
        runtime
    }

    pub fn expire(&self, now: Instant) {
        self.pool.expire(now);
    }

    pub fn state(&self, model: Model) -> (bool, bool) {
        (self.files.state(model).0, self.pool.loaded(model))
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    pub fn speak(
        &self,
        binding: &'static crate::models::catalog::Speech,
        input: &str,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<crate::tts::Reading<'_>> {
        use crate::{tts::native, workers::budget};
        anyhow::ensure!(
            !input.trim().is_empty() && input.chars().count() <= crate::models::MAX_INPUT_CHARS,
            native::SpeechError::InvalidInput
        );
        check()?;
        let deadline = Instant::now() + Duration::from_secs(300);
        let preparing = || {
            check()?;
            anyhow::ensure!(Instant::now() < deadline, native::SpeechError::Timeout);
            Ok(())
        };
        let lease = self.pool.acquire_ready(
            Model::Speech(binding),
            native::PEAK,
            || {
                let exe = install::speech_worker()?;
                if !self.offline {
                    self.with_capacity(|| budget::check(native::PEAK))?;
                }
                let files = self.files.speech_files(binding, self.offline, &preparing)?;
                self.with_capacity(|| {
                    preparing()?;
                    native::start(&exe, binding, &files)
                })
            },
            |server| native::ready(server, &preparing),
        )?;
        // Headroom may have changed during load or while this worker was
        // idle. Retire the lease if either check fails before dispatch.
        self.with_capacity(|| budget::check(0))?;
        preparing()?;
        native::Reading::begin(lease, input)
    }

    pub fn run<'a>(
        &'a self,
        model: Model,
        voice: Option<&Share>,
        stop: &AtomicBool,
    ) -> Result<Lease<'a>> {
        crate::check_cancel(stop)?;
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        anyhow::ensure!(
            !matches!(model, Model::Speech(_)),
            "Use Runtime::speak for native speech"
        );
        let cache = &self.cache;
        let offline = self.offline;
        let (_, bytes) = self.files.state(model);
        self.pool.acquire(model, bytes, || {
            self.with_capacity(|| {
                crate::check_cancel(stop)?;
                match model {
                    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
                    Model::Speech(_) => crate::tts::start_speech(model, cache, offline, stop),
                    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
                    Model::Speech(_) => unreachable!(),
                    Model::Transcription => {
                        Ok(crate::stt::start_transcription(cache, offline, stop)?.0)
                    }
                    Model::PrivateVoice => crate::tts::start_clone(
                        cache,
                        offline,
                        voice.context("Missing voice grant")?,
                        stop,
                    ),
                    Model::Realtime(id) => {
                        let voices = Voices::serve(profiles::Model(id), None, None, &[], cache);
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
                        Ok(Server::start(command, Duration::from_secs(300), false, stop)?.0)
                    }
                }
            })
        })
    }

    /// Open an exclusive connection. The caller prepares its private settings. Only
    /// idle public workers may be displaced, never another caller's live session.
    pub fn open_session(
        &self,
        command: impl FnMut() -> Result<std::process::Command>,
        stop: &AtomicBool,
    ) -> Result<(Server, Session)> {
        crate::check_cancel(stop)?;
        let command = self.with_capacity(command)?;
        Server::start(command, Duration::from_secs(300), true, stop)
    }

    /// Another process may hold memory outside this pool. Release idle workers once,
    /// and retry only capacity errors, which always occur before a worker starts.
    fn with_capacity<T>(&self, mut start: impl FnMut() -> Result<T>) -> Result<T> {
        match start() {
            Err(error)
                if matches!(error.downcast_ref(), Some(Unavailable::Capacity))
                    && self.pool.evict_idle() =>
            {
                start()
            }
            result => result,
        }
    }
}
