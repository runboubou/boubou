//! A worker belongs to one request until it confirms idle. Launching or stopping a
//! worker never holds the pool lock.
use super::{
    Server,
    budget::{self, Peak},
};
use crate::models::catalog::Model;
use anyhow::{Result, bail};
use std::{
    collections::HashMap,
    fs::File,
    sync::Mutex,
    time::{Duration, Instant},
};

const KEEP_ALIVE: Duration = Duration::from_secs(300);

pub struct Pool {
    capacity: u64,
    entries: Mutex<HashMap<Model, Entry>>,
    // A session owns the speech slot even between voice-specific workers.
    pub(super) voice: Option<(Model, File)>,
}

type ExitCheck = Box<dyn FnMut() -> bool + Send>;

#[derive(Default)]
struct Entry {
    bytes: u64,
    idle: Option<(Server, Instant)>,
    loaded: bool,
    pending: Option<ExitCheck>,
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
    pub(super) fresh: bool,
}

// A stock voice owns its worker, but discovery and idle retention are per binding.
fn same_binding(a: Model, b: Model) -> bool {
    match (a, b) {
        (Model::Speech(a), Model::Speech(b)) => a.model == b.model && a.backend == b.backend,
        _ => a == b,
    }
}

#[cfg(feature = "test-support")]
impl crate::Runtime {
    /// Supply a worker for its first job without simulating a previous successful request.
    pub fn with_workers(cache: &std::path::Path, workers: Vec<(Model, Server)>) -> Self {
        let mut runtime = Self::new(cache, true);
        let mut pool = Pool::new(u64::MAX);
        for (model, worker) in workers {
            pool.entries.get_mut().unwrap().insert(
                model,
                Entry {
                    idle: Some((worker, Instant::now())),
                    loaded: true,
                    ..Entry::default()
                },
            );
        }
        runtime.ops.pool = pool.into();
        runtime
    }
}

impl Pool {
    pub fn new(capacity: u64) -> Self {
        Self {
            capacity,
            entries: Mutex::default(),
            voice: None,
        }
    }

    pub(super) fn speech_slot(&self, model: Model) -> Option<&File> {
        let (binding, record) = self.voice.as_ref()?;
        same_binding(*binding, model).then_some(record)
    }

    pub fn loaded(&self, model: Model) -> bool {
        self.entries.lock().unwrap().iter_mut().any(|(&id, e)| {
            same_binding(id, model)
                && e.loaded
                && !e.idle.as_mut().is_some_and(|(worker, _)| worker.finished())
        })
    }

    /// Keep the reservation while the process and its descendants are shutting down.
    fn retire(&self, model: Model, worker: Server) {
        if self.stop(model, worker).is_ok() {
            self.forget(model);
        }
    }

    fn stop(&self, model: Model, mut worker: Server) -> Result<()> {
        // The worker is no longer usable, but its slot stays charged until exit.
        self.entries.lock().unwrap().get_mut(&model).unwrap().loaded = false;
        worker.stop().inspect_err(|_| {
            self.defer(model, Box::new(move || worker.exited()));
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
    fn reap(&self) -> bool {
        let pending: Vec<_> = self
            .entries
            .lock()
            .unwrap()
            .iter_mut()
            .filter_map(|(&model, entry)| Some((model, entry.pending.take()?)))
            .collect();
        let mut freed = false;
        for (model, mut check) in pending {
            if check() {
                freed = true;
                self.entries.lock().unwrap().remove(&model);
            } else {
                self.defer(model, check);
            }
        }
        freed
    }

    fn forget(&self, model: Model) {
        self.entries.lock().unwrap().remove(&model);
    }

    pub fn expire(&self, now: Instant) {
        self.reap();
        self.retire_idle(|_, at| now.saturating_duration_since(at) >= KEEP_ALIVE);
    }

    /// A live session keeps healthy workers between turns. A crashed
    /// worker's watcher still holds its claim until we retire it.
    pub(crate) fn reap_session(&self) {
        self.reap();
        self.retire_idle(|_, _| false);
    }

    pub(crate) fn evict_idle(&self, device_only: bool) -> bool {
        let reaped = self.reap();
        self.retire_idle(|model, _| !device_only || model.uses_vram()) || reaped
    }

    // Estimate only. A launch must reserve the full peak after eviction.
    pub(super) fn reclaimable(&self) -> Result<Peak> {
        self.reap();
        // An idle decoder can retain a larger context than its default.
        // Read the reservation outside the pool lock.
        let records: Vec<_> = self
            .entries
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(&model, e)| Some((model, e.idle.as_ref()?.0.reservation().try_clone())))
            .collect();
        records
            .into_iter()
            .map(|(model, file)| Ok(Peak::new(model, budget::read_peak(&file?)?)))
            .sum()
    }

    fn retire_idle(&self, eligible: impl Fn(Model, Instant) -> bool) -> bool {
        let retired: Vec<_> = self
            .entries
            .lock()
            .unwrap()
            .iter_mut()
            .filter_map(|(&id, entry)| {
                let idle = entry.idle.as_mut()?;
                let retire = eligible(id, idle.1) || idle.0.finished();
                retire.then(|| (id, entry.idle.take().unwrap().0))
            })
            .collect();
        let any = !retired.is_empty();
        for (id, worker) in retired {
            self.retire(id, worker);
        }
        any
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn acquire(
        &self,
        model: Model,
        bytes: u64,
        launch: impl FnOnce() -> Result<Server>,
    ) -> Result<Lease<'_>> {
        self.acquire_ready(model, bytes, || Ok(()), |_| launch(), |_| Ok(()))
    }

    // A session keeps one reservation across a voice switch. The old
    // process can still be idle or exiting while its replacement prepares.
    fn charged<'a>(&self, entries: impl Iterator<Item = (&'a Model, &'a Entry)>) -> u64 {
        let mut stages = 0;
        let mut speech = 0;
        for (&model, entry) in entries {
            if self.speech_slot(model).is_some() {
                speech = speech.max(entry.bytes);
            } else {
                stages += entry.bytes;
            }
        }
        stages + speech
    }

    // Claim before slow preparation. Idle workers remain usable until the
    // replacement is pinned, but new requests must fit alongside this claim.
    fn claim(&self, model: Model, bytes: u64) -> Result<Option<Server>> {
        self.reap();
        let mut entries = self.entries.lock().unwrap();
        let used = self.charged(entries.iter());
        let exclusive = self.speech_slot(model).is_some()
            || !entries.contains_key(&model) && self.capacity.saturating_sub(used) < bytes;
        let busy = entries.iter().filter(|(_, e)| e.idle.is_none());
        if busy
            .clone()
            .any(|(&id, _)| id == model || (exclusive && same_binding(id, model)))
        {
            bail!(Unavailable::Busy)
        }
        if self.capacity.saturating_sub(self.charged(busy)) < bytes {
            bail!(Unavailable::Capacity)
        }
        let entry = entries.entry(model).or_default();
        entry.bytes = bytes;
        Ok(entry.idle.take().map(|(worker, _)| worker))
    }

    fn make_room(&self, model: Model) -> Result<()> {
        loop {
            self.reap();
            let mut entries = self.entries.lock().unwrap();
            let used = self.charged(entries.iter());
            // A voice may still be exiting after a failed stop or a concurrent
            // reap. A session cannot lend that slot to another process.
            if (self.speech_slot(model).is_some() || used > self.capacity)
                && entries
                    .iter()
                    .any(|(&id, e)| id != model && same_binding(id, model) && e.idle.is_none())
            {
                bail!(Unavailable::Busy)
            }
            // Prefer the old voice to the oldest idle worker of another stage.
            let victim = entries
                .iter()
                .filter_map(|(&id, entry)| {
                    let other = !same_binding(id, model);
                    (!other || used > self.capacity).then_some((id, other, entry.idle.as_ref()?.1))
                })
                .min_by_key(|&(_, other, at)| (other, at));
            let Some((id, _, _)) = victim else {
                if used > self.capacity {
                    bail!(Unavailable::Busy)
                }
                return Ok(());
            };
            let old = entries.get_mut(&id).unwrap().idle.take().unwrap().0;
            drop(entries);
            self.retire(id, old);
        }
    }

    pub(crate) fn acquire_ready<T>(
        &self,
        model: Model,
        bytes: u64,
        prepare: impl FnOnce() -> Result<T>,
        launch: impl FnOnce(T) -> Result<Server>,
        ready: impl FnOnce(&Server) -> Result<()>,
    ) -> Result<Lease<'_>> {
        let mut worker = self.claim(model, bytes)?;
        let fresh = worker.as_mut().is_none_or(|w| w.check().is_err());
        if fresh {
            if let Some(stale) = worker.take() {
                self.stop(model, stale)?;
            }
            let _preparing = crate::progress::Preparing;
            let started = prepare()
                .and_then(|prepared| {
                    self.make_room(model)?;
                    launch(prepared)
                })
                .inspect_err(|_| self.forget(model))?;
            if let Err(error) = ready(&started) {
                self.retire(model, started);
                return Err(error);
            }
            self.entries.lock().unwrap().get_mut(&model).unwrap().loaded = true;
            worker = Some(started);
        }
        Ok(Lease {
            pool: self,
            model,
            worker,
            fresh,
        })
    }
}

impl Lease<'_> {
    pub fn worker(&self) -> &Server {
        self.worker.as_ref().expect("worker started")
    }

    /// A refusal before dispatch must not leave a new reservation behind.
    pub(super) fn release_unused(self) {
        if !self.fresh {
            self.release();
        }
    }

    pub(super) fn reusable(&self) -> bool {
        !matches!(self.model, Model::Reference(_))
    }

    /// Only a worker that has confirmed idle may return to the pool.
    pub fn release(mut self) {
        if !self.reusable() {
            return;
        }
        let mut entries = self.pool.entries.lock().unwrap();
        // Another voice can finish while this one is busy. Let Drop retire
        // this worker after unlocking rather than keeping both warm.
        if entries
            .iter()
            .any(|(&id, e)| e.idle.is_some() && same_binding(id, self.model))
        {
            return;
        }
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

    const SPEECH: Model = Model::Speech(&crate::models::catalog::POCKET);
    const OTHER: Model = Model::Reference(crate::models::catalog::QWEN_BASE);

    #[test]
    fn changing_voice_retires_only_the_previous_idle_binding() -> Result<()> {
        use crate::test_support;
        if test_support::responding_to_speech()? {
            return Ok(());
        }
        let pool = Pool::new(2);
        let recognizer = Model::supported()
            .find(|m| matches!(m, Model::Recognition(_)))
            .unwrap();
        pool.acquire(recognizer, 1, test_support::loaded_reader)?
            .release();
        pool.acquire(SPEECH, 1, test_support::loaded_reader)?
            .release();
        let alternate = Model::Speech(
            crate::models::catalog::POCKET
                .with_voice(Some("eve"))
                .unwrap(),
        );
        let failed = pool.acquire_ready(
            alternate,
            1,
            || {
                let duplicate = pool.acquire(alternate, 1, || panic!("duplicate launch"));
                assert!(matches!(
                    duplicate.err().unwrap().downcast_ref(),
                    Some(Unavailable::Busy)
                ));
                bail!("missing voice")
            },
            |()| panic!("no launch"),
            |_| Ok(()),
        );
        assert_eq!(failed.err().unwrap().to_string(), "missing voice");
        assert!(pool.loaded(SPEECH));
        let voice = pool.acquire(alternate, 1, test_support::loaded_reader)?;
        assert!(voice.fresh);
        assert!(pool.loaded(SPEECH));
        assert!(pool.loaded(recognizer));
        assert!(!pool.entries.lock().unwrap().contains_key(&SPEECH));
        voice.release();
        let reused = pool.acquire(alternate, 1, || panic!("must reuse"))?;
        assert!(!reused.fresh);
        Ok(())
    }

    #[test]
    fn restarting_a_detector_during_a_voice_switch_preserves_the_recognizer() -> Result<()> {
        use crate::{models::catalog, test_support};
        if test_support::responding_to_speech()? {
            return Ok(());
        }
        let recognizer = Model::Recognition(catalog::recognition("whisper-base", None).unwrap());
        let detector = Model::Detector(catalog::detection("silero-vad:5", None).unwrap());
        let next = Model::Speech(catalog::POCKET.with_voice(Some("eve")).unwrap());
        for retiring in [false, true] {
            let mut pool = Pool::new(3);
            pool.voice = Some((SPEECH, File::open(std::env::current_exe()?)?));
            let reader = pool.acquire(recognizer, 1, test_support::loaded_reader)?;
            // Either the oldest idle stage, or a stage still processing input.
            let _busy = if retiring {
                Some(reader)
            } else {
                reader.release();
                None
            };
            pool.acquire(SPEECH, 1, test_support::loaded_reader)?
                .release();
            let replacement = pool.acquire_ready(
                next,
                1,
                || {
                    // The detector needs a fresh process while the next voice
                    // is claimed but cannot yet use the shared reservation.
                    if retiring {
                        let old = pool
                            .entries
                            .lock()
                            .unwrap()
                            .get_mut(&SPEECH)
                            .unwrap()
                            .idle
                            .take();
                        drop(old);
                        pool.defer(SPEECH, Box::new(|| false));
                    }
                    pool.acquire(detector, 1, test_support::loaded_reader)?
                        .release();
                    assert!(pool.loaded(recognizer));
                    Ok(())
                },
                |()| {
                    assert!(!retiring, "previous voice is still exiting");
                    test_support::loaded_reader()
                },
                |_| Ok(()),
            );
            if retiring {
                assert!(matches!(
                    replacement.err().unwrap().downcast_ref(),
                    Some(Unavailable::Busy)
                ));
                pool.defer(SPEECH, Box::new(|| true));
                pool.acquire(next, 1, test_support::loaded_reader)?
                    .release();
            } else {
                replacement?.release();
            }
            assert!(pool.loaded(detector));
            assert!(pool.loaded(next));
        }
        Ok(())
    }

    #[test]
    fn delayed_voice_exit_does_not_displace_a_healthy_stage() -> Result<()> {
        use crate::test_support;
        if test_support::responding_to_speech()? {
            return Ok(());
        }
        // Context headroom cannot fund a second user of the same speech slot.
        let mut pool = Pool::new(10);
        pool.voice = Some((SPEECH, File::open(std::env::current_exe()?)?));
        let other = Model::supported()
            .find(|m| matches!(m, Model::Recognition(_)))
            .unwrap();
        pool.acquire(other, 1, test_support::loaded_reader)?
            .release();
        pool.entries.lock().unwrap().insert(
            SPEECH,
            Entry {
                bytes: 1,
                pending: Some(Box::new(|| false)),
                ..Entry::default()
            },
        );
        let alternate = Model::Speech(
            crate::models::catalog::POCKET
                .with_voice(Some("eve"))
                .unwrap(),
        );
        let error = pool
            .acquire(alternate, 1, || panic!("no slot yet"))
            .err()
            .unwrap();
        assert!(matches!(error.downcast_ref(), Some(Unavailable::Busy)));
        assert!(pool.loaded(other));
        pool.defer(SPEECH, Box::new(|| true));
        pool.acquire(alternate, 1, test_support::loaded_reader)?
            .release();
        assert!(pool.loaded(other));
        Ok(())
    }

    #[test]
    fn reclaim_rechecks_delayed_exits_even_when_no_worker_is_idle() {
        let pool = Pool::new(1);
        pool.entries.lock().unwrap().insert(
            SPEECH,
            Entry {
                bytes: 1,
                pending: Some(Box::new(|| true)),
                ..Entry::default()
            },
        );
        assert!(pool.evict_idle(false));
        assert!(!pool.evict_idle(false));
    }

    #[test]
    fn an_exit_during_preparation_frees_the_slot_before_launch() -> Result<()> {
        use crate::test_support;
        if test_support::responding_to_speech()? {
            return Ok(());
        }
        let pool = Pool::new(1);
        pool.acquire(SPEECH, 1, test_support::loaded_reader)?
            .release();
        let lease = pool.acquire_ready(
            OTHER,
            1,
            || {
                let mut entries = pool.entries.lock().unwrap();
                let (mut worker, _) = entries.get_mut(&SPEECH).unwrap().idle.take().unwrap();
                drop(entries);
                worker.stop()?;
                pool.defer(SPEECH, Box::new(move || worker.exited()));
                Ok(())
            },
            |()| test_support::loaded_reader(),
            |_| Ok(()),
        )?;
        assert!(lease.fresh);
        Ok(())
    }

    #[test]
    fn device_recovery_can_reveal_a_separate_host_limit() -> Result<()> {
        use crate::{Runtime, test_support};
        if test_support::responding_to_speech()? {
            return Ok(());
        }
        let runtime = Runtime::new(&std::env::temp_dir(), true);
        let pool = &runtime.ops.pool;
        pool.acquire(SPEECH, 1, test_support::loaded_reader)?
            .release();
        pool.entries.lock().unwrap().insert(
            OTHER,
            Entry {
                pending: Some(Box::new(|| true)),
                ..Entry::default()
            },
        );
        runtime.ops.with_capacity(|| {
            if pool.entries.lock().unwrap().contains_key(&OTHER) {
                return Err(anyhow::Error::new(Unavailable::Capacity).context(budget::DeviceMemory));
            }
            anyhow::ensure!(!pool.loaded(SPEECH), Unavailable::Capacity);
            Ok(())
        })
    }

    #[test]
    fn overlapping_stock_voices_keep_just_one_warm_worker() -> Result<()> {
        use crate::test_support;
        if test_support::responding_to_speech()? {
            return Ok(());
        }
        let pool = Pool::new(2);
        let alternate = Model::Speech(
            crate::models::catalog::POCKET
                .with_voice(Some("eve"))
                .unwrap(),
        );
        let first = pool.acquire(SPEECH, 1, test_support::loaded_reader)?;
        let other = pool.acquire(alternate, 1, test_support::loaded_reader)?;
        assert_eq!(pool.entries.lock().unwrap().len(), 2);
        other.release();
        pool.acquire(alternate, 1, || panic!("already warm"))?
            .release();
        first.release();
        assert_eq!(pool.entries.lock().unwrap().len(), 1);
        assert!(pool.loaded(SPEECH));
        pool.acquire(SPEECH, 1, test_support::loaded_reader)?
            .release();
        assert_eq!(pool.entries.lock().unwrap().len(), 1);
        Ok(())
    }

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
