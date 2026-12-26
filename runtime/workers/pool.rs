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

type ExitCheck = Box<dyn FnMut() -> bool + Send>;

#[derive(Default)]
struct Entry {
    bytes: u64,
    idle: Option<(Server, Instant)>,
    loaded: bool,
    pending: Option<ExitCheck>,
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
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    pub(super) fresh: bool,
}

/// Free RAM already excludes the working sets. Reserve only the growth still possible.
#[cfg(any(windows, test))]
fn additional(
    bytes: u64,
    reused: u64,
    active: impl Iterator<Item = (u64, u64)>,
    game: Option<u64>,
) -> u64 {
    let game = game.map(|resident| (crate::models::windows::Component::game_memory(), resident));
    active
        .chain(game)
        .fold(bytes.saturating_sub(reused), |need, (budget, resident)| {
            need.saturating_add(budget.saturating_sub(resident))
        })
}

#[cfg(windows)]
fn fits_windows(entries: &HashMap<Model, Entry>, requested: Option<Model>, bytes: u64) -> bool {
    let game = super::windows::foreground();
    let reused = requested
        .and_then(|id| entries.get(&id))
        .map_or(0, |e| e.footprint.resident());
    let active = entries
        .values()
        .filter(|e| e.idle.is_none())
        .map(|e| (e.bytes, e.footprint.resident()));
    let needed = additional(bytes, reused, active, game);
    let other = entries.values().any(|e| e.idle.is_none()) || requested.is_some() && game.is_some();
    let available = super::windows::capacity(other, game.is_some());
    available > 0 && needed <= available
}

fn take_oldest(
    entries: &mut HashMap<Model, Entry>,
    except: Option<Model>,
) -> Option<(Model, Server)> {
    let id = entries
        .iter()
        .filter(|&(&id, _)| Some(id) != except)
        .filter_map(|(&id, e)| Some((id, e.idle.as_ref()?.1)))
        .min_by_key(|(_, at)| *at)?
        .0;
    Some((id, entries.get_mut(&id)?.idle.take()?.0))
}

#[cfg(windows)]
impl Pool {
    /// Close idle readers only when a damaged installation needs exclusive
    /// access. Keep new starts out until the installer owns its file lock.
    pub fn before_repair(&self, check: &dyn Fn() -> Result<()>) -> Result<impl Drop + '_> {
        self.make_room(check, true)
    }

    pub(super) fn admit_game(&self, check: &dyn Fn() -> Result<()>) -> Result<()> {
        drop(self.make_room(check, false)?);
        Ok(())
    }

    fn make_room(
        &self,
        check: &dyn Fn() -> Result<()>,
        exclusive: bool,
    ) -> Result<std::sync::MutexGuard<'_, HashMap<Model, Entry>>> {
        self.reap();
        loop {
            check()?;
            let mut entries = self.entries.lock().unwrap();
            // T1 alone keeps the existing platform checks. Budget its growth
            // whenever it shares the machine with an API worker.
            if entries.is_empty() || (!exclusive && fits_windows(&entries, None, 0)) {
                return Ok(entries);
            }
            let (id, worker) = take_oldest(&mut entries, None).ok_or(if exclusive {
                Unavailable::Busy
            } else {
                Unavailable::Capacity
            })?;
            drop(entries);
            self.retire(id, worker);
        }
    }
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
            .get_mut(&model)
            .is_some_and(|e| {
                #[cfg(unix)]
                if e.idle.as_mut().is_some_and(|(worker, _)| worker.finished()) {
                    return false;
                }
                e.loaded
            })
    }

    /// Keep the reservation while the process and its descendants are shutting down.
    fn retire(&self, model: Model, worker: Server) {
        #[cfg(windows)]
        worker.cancel_component();
        if self.stop(model, worker).is_ok() {
            self.forget(model);
        }
    }

    fn stop(&self, model: Model, mut worker: Server) -> Result<()> {
        worker.stop().inspect_err(|_| {
            #[cfg(unix)]
            self.defer(model, Box::new(move || worker.exited()));
            #[cfg(windows)]
            self.forget(model);
        })
    }

    fn defer(&self, model: Model, check: ExitCheck) {
        let mut entries = self.entries.lock().unwrap();
        let entry = entries.get_mut(&model).unwrap();
        entry.loaded = false;
        entry.pending = Some(check);
    }

    // Only the thread that took the check can free the slot. Never repeat the
    // stop signal: the original process group number may have been reused.
    fn reap(&self) {
        let pending: Vec<_> = self
            .entries
            .lock()
            .unwrap()
            .iter_mut()
            .filter_map(|(&model, entry)| Some((model, entry.pending.take()?)))
            .collect();
        for (model, mut check) in pending {
            if check() {
                self.entries.lock().unwrap().remove(&model);
            } else {
                self.defer(model, check);
            }
        }
    }

    fn forget(&self, model: Model) {
        // An exit error can still mean the whole Windows job retired. Conversely a failed
        // start can leave a job behind even though no worker was returned.
        #[cfg(windows)]
        if super::windows::component_occupied(model) {
            self.defer(
                model,
                Box::new(move || !super::windows::component_occupied(model)),
            );
            return;
        }
        self.entries.lock().unwrap().remove(&model);
    }

    pub fn expire(&self, now: Instant) {
        self.reap();
        self.retire_idle(|at| now.saturating_duration_since(at) >= KEEP_ALIVE);
    }

    /// A live session keeps healthy workers between turns. A crashed
    /// worker's watcher still holds its claim until we retire it.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    pub(crate) fn reap_session(&self) {
        self.reap();
        self.retire_idle(|_| false);
    }

    #[cfg(unix)]
    pub(crate) fn evict_idle(&self) -> bool {
        self.retire_idle(|_| true)
    }

    fn retire_idle(&self, eligible: impl Fn(Instant) -> bool) -> bool {
        let retired: Vec<_> = self
            .entries
            .lock()
            .unwrap()
            .iter_mut()
            .filter_map(|(&id, entry)| {
                let idle = entry.idle.as_mut()?;
                let retire = eligible(idle.1);
                #[cfg(unix)]
                let retire = retire || idle.0.finished();
                retire.then(|| (id, entry.idle.take().unwrap().0))
            })
            .collect();
        let any = !retired.is_empty();
        for (id, worker) in retired {
            self.retire(id, worker);
        }
        any
    }

    pub fn acquire(
        &self,
        model: Model,
        bytes: u64,
        launch: impl FnOnce() -> Result<Server>,
    ) -> Result<Lease<'_>> {
        self.acquire_ready(model, bytes, launch, |_| Ok(()))
    }

    pub(crate) fn acquire_ready(
        &self,
        model: Model,
        bytes: u64,
        launch: impl FnOnce() -> Result<Server>,
        ready: impl FnOnce(&Server) -> Result<()>,
    ) -> Result<Lease<'_>> {
        self.reap();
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
            let fits = fits && fits_windows(&entries, Some(model), bytes);
            if fits {
                if let Some(entry) = entries.get_mut(&model) {
                    entry.bytes = bytes;
                    break Some(entry.idle.take().unwrap().0);
                }
                entries.insert(
                    model,
                    Entry {
                        bytes,
                        ..Entry::default()
                    },
                );
                break None;
            }
            // A verified idle worker may make room for this model. Leave active ones alone.
            let (oldest, retired) =
                take_oldest(&mut entries, Some(model)).ok_or(Unavailable::Capacity)?;
            drop(entries);
            self.retire(oldest, retired);
        };
        let fresh = worker.as_mut().is_none_or(|w| w.check().is_err());
        if fresh {
            if let Some(stale) = worker.take() {
                self.entries.lock().unwrap().get_mut(&model).unwrap().loaded = false;
                self.stop(model, stale)?;
            }
            let started = launch().inspect_err(|_| self.forget(model))?;
            if let Err(error) = ready(&started) {
                self.retire(model, started);
                return Err(error);
            }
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
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            fresh,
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

    /// A refusal before dispatch must not leave a new reservation behind.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    pub(super) fn release_unused(self) {
        if !self.fresh {
            self.release();
        }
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

    #[cfg(windows)]
    #[test]
    fn repair_releases_idle_components_and_cannot_displace_an_active_one() {
        let pool = Pool::new(u64::MAX);
        pool.entries.lock().unwrap().insert(
            Model::Speech,
            Entry {
                idle: Some((Server::default(), Instant::now())),
                ..Entry::default()
            },
        );
        let guard = pool.before_repair(&|| Ok(())).unwrap();
        assert!(pool.entries.try_lock().is_err());
        drop(guard);
        assert!(pool.entries.lock().unwrap().is_empty());

        pool.entries
            .lock()
            .unwrap()
            .insert(Model::Transcription, Entry::default());
        let error = pool.before_repair(&|| Ok(())).err().unwrap();
        assert!(matches!(error.downcast_ref(), Some(Unavailable::Busy)));
        assert!(
            pool.entries
                .lock()
                .unwrap()
                .contains_key(&Model::Transcription)
        );
    }

    #[cfg(unix)]
    const SPEECH: Model = Model::Speech(&crate::models::catalog::POCKET);
    #[cfg(windows)]
    const SPEECH: Model = Model::Speech;
    #[cfg(unix)]
    const OTHER: Model = Model::PrivateVoice;
    #[cfg(windows)]
    const OTHER: Model = Model::Transcription;

    #[test]
    fn delayed_exit_blocks_replacement_and_holds_capacity_only_until_confirmed() {
        for expire in [false, true] {
            let pool = Pool::new(8);
            let model = SPEECH;
            pool.entries.lock().unwrap().insert(
                model,
                Entry {
                    bytes: 5,
                    loaded: true,
                    ..Entry::default()
                },
            );
            let (exited, check) = std::sync::mpsc::channel();
            pool.defer(model, Box::new(move || check.try_recv().is_ok()));
            let request = |id| pool.acquire(id, 4, || bail!("started")).err().unwrap();
            assert!(!pool.loaded(model));
            pool.expire(Instant::now() + KEEP_ALIVE);
            assert!(matches!(
                request(model).downcast_ref(),
                Some(Unavailable::Busy)
            ));
            assert!(matches!(
                request(OTHER).downcast_ref(),
                Some(Unavailable::Capacity)
            ));
            exited.send(()).unwrap();
            if expire {
                pool.expire(Instant::now());
                assert!(pool.entries.lock().unwrap().is_empty());
            }
            assert_eq!(request(model).to_string(), "started");
        }
    }

    #[test]
    fn available_memory_already_excludes_resident_weights() {
        // A resident 8 GiB transcription leaves the whole 8 GiB of free RAM available.
        assert_eq!(additional(2, 0, [(8, 8)].into_iter(), None), 2);
        // During a cold start its pending allocation still counts, even on reuse.
        assert_eq!(additional(4, 3, [(8, 0)].into_iter(), None), 9);
        assert_eq!(additional(2, 3, [(8, 5)].into_iter(), None), 3);
        // Either T1 or an API worker may be starting second.
        let game = crate::models::windows::Component::game_memory();
        assert_eq!(additional(0, 0, [(8, 5)].into_iter(), Some(0)), game + 3);
        assert_eq!(additional(4, 3, [(8, 5)].into_iter(), Some(game - 2)), 6);
    }

    #[test]
    fn a_starting_worker_owns_capacity_until_failure() {
        let pool = Pool::new(8);
        let refused = |model, bytes| {
            pool.acquire(model, bytes, || panic!("must not launch"))
                .err()
                .unwrap()
        };
        let failed = pool.acquire(SPEECH, 5, || {
            assert!(!pool.loaded(SPEECH));
            assert!(matches!(
                refused(SPEECH, 5).downcast_ref(),
                Some(Unavailable::Busy)
            ));
            assert!(matches!(
                refused(OTHER, 4).downcast_ref(),
                Some(Unavailable::Capacity)
            ));
            pool.expire(Instant::now() + KEEP_ALIVE);
            assert_eq!(pool.entries.lock().unwrap().len(), 1);
            bail!("worker failed")
        });
        assert_eq!(failed.err().unwrap().to_string(), "worker failed");
        assert!(pool.entries.lock().unwrap().is_empty());
        let retry = pool.acquire(OTHER, 8, || bail!("second start"));
        assert_eq!(retry.err().unwrap().to_string(), "second start");
    }
}
