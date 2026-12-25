//! A worker belongs to one request until it confirms idle. Launching or stopping a
//! worker never holds the pool lock.
use anyhow::{Result, bail};
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};
#[cfg(unix)]
use {super::unix::Server, crate::models::catalog::Model};
#[cfg(windows)]
use {super::windows::Owner as Server, crate::models::windows::Component as Model};

const KEEP_ALIVE: Duration = Duration::from_secs(300);

pub struct Pool {
    capacity: u64,
    entries: Mutex<HashMap<Model, Entry>>,
}
struct Entry {
    bytes: u64,
    idle: Option<(Server, Instant)>,
    loaded: bool,
    #[cfg(windows)]
    footprint: super::windows::Footprint,
}

#[derive(Debug)]
pub enum Unavailable {
    Busy,
    Capacity,
}
impl std::fmt::Display for Unavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Busy => "The selected worker is busy.",
            Self::Capacity => "The selected models exceed available memory.",
        })
    }
}
impl std::error::Error for Unavailable {}

pub struct Lease<'a> {
    pool: &'a Pool,
    model: Model,
    worker: Option<Server>,
}

/// Free RAM already excludes the working sets. Reserve only the growth still possible.
#[cfg(any(windows, test))]
fn additional(bytes: u64, reused: u64, active: impl Iterator<Item = (u64, u64)>) -> u64 {
    active.fold(bytes.saturating_sub(reused), |need, (budget, resident)| {
        need.saturating_add(budget.saturating_sub(resident))
    })
}

impl Pool {
    pub fn new(capacity: u64) -> Self {
        Self {
            capacity,
            entries: Mutex::default(),
        }
    }

    pub fn loaded(&self, model: Model) -> bool {
        self.entries
            .lock()
            .unwrap()
            .get(&model)
            .is_some_and(|e| e.loaded)
    }

    /// Keep the reservation while the process and its descendants are shutting down.
    fn retire(&self, model: Model, mut worker: Server) {
        #[cfg(windows)]
        {
            worker.cancel_component();
            let _ = worker.stop();
        }
        #[cfg(unix)]
        if worker.stop().is_err() {
            return;
        }
        self.forget(model);
    }

    fn forget(&self, model: Model) {
        // An exit error can still mean the whole Windows job retired. Conversely a failed
        // start can leave a job behind even though no worker was returned.
        #[cfg(windows)]
        if super::windows::component_occupied(model) {
            self.entries.lock().unwrap().get_mut(&model).unwrap().loaded = false;
            return;
        }
        self.entries.lock().unwrap().remove(&model);
    }

    pub fn expire(&self, now: Instant) {
        let retired: Vec<_> = self
            .entries
            .lock()
            .unwrap()
            .iter_mut()
            .filter_map(|(&id, entry)| {
                let (_, at) = entry.idle.as_ref()?;
                (now.saturating_duration_since(*at) >= KEEP_ALIVE)
                    .then(|| (id, entry.idle.take().unwrap().0))
            })
            .collect();
        for (id, worker) in retired {
            self.retire(id, worker);
        }
    }

    pub fn acquire(
        &self,
        model: Model,
        bytes: u64,
        launch: impl FnOnce() -> Result<Server>,
    ) -> Result<Lease<'_>> {
        let mut worker = loop {
            let mut entries = self.entries.lock().unwrap();
            if entries.get(&model).is_some_and(|e| e.idle.is_none()) {
                bail!(Unavailable::Busy)
            }
            let (used, busy) = entries.values().fold((0, 0), |(used, busy), entry| {
                (
                    used + entry.bytes,
                    busy + if entry.idle.is_none() { entry.bytes } else { 0 },
                )
            });
            if self.capacity.saturating_sub(busy) < bytes {
                bail!(Unavailable::Capacity)
            }
            let fits = entries.contains_key(&model) || self.capacity.saturating_sub(used) >= bytes;
            #[cfg(windows)]
            let fits = fits && {
                let available = super::windows::capacity(busy > 0);
                let reused = entries.get(&model).map_or(0, |e| e.footprint.resident());
                let active = entries
                    .values()
                    .filter(|e| e.idle.is_none())
                    .map(|e| (e.bytes, e.footprint.resident()));
                available > 0 && additional(bytes, reused, active) <= available
            };
            if fits {
                if let Some(entry) = entries.get_mut(&model) {
                    entry.bytes = bytes;
                    break Some(entry.idle.take().unwrap().0);
                }
                entries.insert(
                    model,
                    Entry {
                        bytes,
                        idle: None,
                        loaded: false,
                        #[cfg(windows)]
                        footprint: Default::default(),
                    },
                );
                break None;
            }
            // A verified idle worker may make room for this model. Leave active ones alone.
            let oldest = entries
                .iter()
                .filter(|&(&id, _)| id != model)
                .filter_map(|(&id, e)| Some((id, e.idle.as_ref()?.1)))
                .min_by_key(|(_, at)| *at)
                .ok_or(Unavailable::Capacity)?
                .0;
            let retired = entries.get_mut(&oldest).unwrap().idle.take().unwrap().0;
            drop(entries);
            self.retire(oldest, retired);
        };
        if worker.as_mut().is_none_or(|w| w.check().is_err()) {
            if let Some(mut stale) = worker.take() {
                self.entries.lock().unwrap().get_mut(&model).unwrap().loaded = false;
                stale.stop()?;
            }
            let started = launch().inspect_err(|_| self.forget(model))?;
            let mut entries = self.entries.lock().unwrap();
            let entry = entries.get_mut(&model).unwrap();
            entry.loaded = true;
            #[cfg(windows)]
            {
                entry.footprint = started.footprint();
            }
            worker = Some(started);
        }
        Ok(Lease {
            pool: self,
            model,
            worker,
        })
    }
}

impl Lease<'_> {
    #[cfg(windows)]
    pub fn endpoint(&mut self) -> Result<&super::windows::Endpoint> {
        self.worker.as_mut().expect("worker started").check()
    }

    #[cfg(unix)]
    pub fn worker(&self) -> &Server {
        self.worker.as_ref().expect("worker started")
    }

    /// Only a worker that has confirmed idle may return to the pool.
    pub fn release(mut self) {
        #[cfg(unix)]
        if self.model == Model::PrivateVoice {
            return;
        }
        let mut entries = self.pool.entries.lock().unwrap();
        entries.get_mut(&self.model).unwrap().idle =
            self.worker.take().map(|w| (w, Instant::now()));
    }
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            self.pool.retire(self.model, worker);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn available_memory_already_excludes_resident_weights() {
        // A resident 8 GiB transcription leaves the whole 8 GiB of free RAM available.
        assert_eq!(additional(2, 0, [(8, 8)].into_iter()), 2);
        // During a cold start its pending allocation still counts, even on reuse.
        assert_eq!(additional(4, 3, [(8, 0)].into_iter()), 9);
        assert_eq!(additional(2, 3, [(8, 5)].into_iter()), 3);
    }

    #[test]
    fn a_starting_worker_owns_capacity_until_failure() {
        let pool = Pool::new(8);
        let refused = |model, bytes| {
            pool.acquire(model, bytes, || panic!("must not launch"))
                .err()
                .unwrap()
        };
        let failed = pool.acquire(Model::Speech, 5, || {
            assert!(!pool.loaded(Model::Speech));
            assert!(matches!(
                refused(Model::Speech, 5).downcast_ref(),
                Some(Unavailable::Busy)
            ));
            assert!(matches!(
                refused(Model::Transcription, 4).downcast_ref(),
                Some(Unavailable::Capacity)
            ));
            pool.expire(Instant::now() + KEEP_ALIVE);
            assert_eq!(pool.entries.lock().unwrap().len(), 1);
            bail!("worker failed")
        });
        assert_eq!(failed.err().unwrap().to_string(), "worker failed");
        assert!(pool.entries.lock().unwrap().is_empty());
        let retry = pool.acquire(Model::Transcription, 8, || bail!("second start"));
        assert_eq!(retry.err().unwrap().to_string(), "second start");
    }
}
