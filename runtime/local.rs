//! The request-driven model runtime. Service startup and discovery never load weights.
use crate::{
    models::{
        catalog::Model,
        install::{self, Voices},
    },
    profiles,
    voices::{Share, registry::Registry},
    workers::{
        pool::{Lease, Pool},
        unix::Server,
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

    pub fn run<'a>(
        &'a self,
        model: Model,
        voice: Option<&Share>,
        stop: &AtomicBool,
    ) -> Result<Lease<'a>> {
        crate::check_cancel(stop)?;
        let cache = &self.cache;
        let offline = self.offline;
        let (_, files) = self.files.state(model);
        let bytes = match model {
            Model::Realtime(id) => {
                files.max(profiles::Model(id).memory_gib().unwrap_or_default() << 30)
            }
            _ => files,
        };
        self.pool.acquire(model, bytes, || {
            crate::check_cancel(stop)?;
            match model {
                Model::Speech => crate::tts::start_speech(cache, offline, stop),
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
                    let command =
                        install::conversation(&installed, &dir, id, cache, &voices, false, &[])?;
                    Ok(Server::start(command, Duration::from_secs(300), false, stop)?.0)
                }
            }
        })
    }
}
