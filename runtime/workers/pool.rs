//! A worker belongs to one request until it confirms idle. Launching or stopping a
//! worker never holds the pool lock.
use super::{Server, budget};
use crate::{
    Unavailable,
    models::{
        catalog::{Model, Synth},
        pin::whisper_export,
    },
};
use anyhow::{Context, Result, bail};
use std::{
    collections::HashMap,
    fs::File,
    sync::Mutex,
    time::{Duration, Instant},
};

const KEEP_ALIVE: Duration = Duration::from_secs(300);
const WORKER_BUSY: &str = "The selected worker is busy";

#[derive(Default)]
pub struct Pool {
    // A private session has a fixed allocation. Standalone requests use the current host limit.
    capacity: Option<u64>,
    entries: Mutex<HashMap<Model, Entry>>,
    // A temporary probe owns a reservation but no model slot.
    pub(super) retiring_probes: Mutex<Vec<Server>>,
    // A session owns the speech slot even between voice-specific workers.
    pub(super) voice: Option<(Model, File)>,
}

type ExitCheck = Box<dyn FnMut() -> bool + Send>;

#[derive(Default)]
struct Entry {
    bytes: u64,
    record: Option<u64>,
    idle: Option<(Server, Instant)>,
    loaded: bool,
    pending: Option<ExitCheck>,
}

// A refused lease can restore the same worker under another alias.
#[derive(PartialEq, Eq, Clone, Copy)]
pub(super) struct Candidate {
    pub since: Instant,
    pub record: u64,
}

impl Entry {
    fn candidate(&self) -> Option<Candidate> {
        Some(Candidate {
            since: self.idle.as_ref()?.1,
            record: self.record?,
        })
    }
}

pub struct Lease<'a> {
    pool: &'a Pool,
    model: Model,
    worker: Option<Server>,
    pub(super) idle_since: Option<Instant>,
}

// The reader fixes the role of each file in launch order. Only settings
// consumed at startup belong here. Qwen's speaker travels with each job.
fn same_startup(a: &Model, b: &Model) -> bool {
    if a.backend() != b.backend() || a.pin().map(|p| &p.variant) != b.pin().map(|p| &p.variant) {
        return false;
    }
    let same_reader = match (a, b) {
        (Model::Speech(a), Model::Speech(b)) => {
            a.reader == b.reader
                && match a.reader {
                    Synth::Pocket(_) => a.languages().next() == b.languages().next(),
                    Synth::Kitten => a.worker_voice() == b.worker_voice(),
                    // Kokoro uses the voice prefix for its dialect and a separate style file.
                    Synth::Kokoro => {
                        a.worker_voice().as_bytes().first() == b.worker_voice().as_bytes().first()
                    }
                    _ => true,
                }
        }
        // Validate the same format on a cache hit as on a cold launch.
        // In particular, tiny and base have the same language count.
        (Model::Recognition(a), Model::Recognition(b)) => {
            a.decoder == b.decoder
                && a.pin().map(|p| whisper_export(&p.files[0].path))
                    == b.pin().map(|p| whisper_export(&p.files[0].path))
        }
        (Model::Generation(a), Model::Generation(b)) => {
            matches!((a.startup(), b.startup()), (Ok(x), Ok(y)) if x == y)
        }
        (Model::Detector(a), Model::Detector(b)) => a.turn_completion == b.turn_completion,
        (Model::Reference(a), Model::Reference(b)) => a.reader == b.reader,
        _ => false,
    };
    fn files(model: &Model) -> impl Iterator<Item = (&str, u64)> {
        model
            .assets()
            .into_iter()
            .enumerate()
            .filter(|(i, _)| model.startup_asset(*i))
            .map(|(_, file)| (file.sha256, file.size))
    }
    same_reader && files(a).eq(files(b))
}

// A stock voice owns its worker, but discovery and idle retention are per binding.
fn same_binding(a: &Model, b: &Model) -> bool {
    match (a, b) {
        (Model::Speech(a), Model::Speech(b)) => a.id() == b.id() && a.backend == b.backend,
        _ => a == b,
    }
}

impl Pool {
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn with_workers(workers: Vec<(Model, Server)>) -> Self {
        let mut pool = Pool::new(u64::MAX);
        let now = Instant::now();
        for (i, (model, worker)) in workers.into_iter().rev().enumerate() {
            pool.entries.get_mut().unwrap().insert(
                model,
                Entry {
                    record: budget::record_id(worker.reservation()).ok(),
                    idle: Some((worker, now - Duration::from_millis(i as u64))),
                    loaded: true,
                    ..Entry::default()
                },
            );
        }
        pool
    }

    pub fn new(capacity: u64) -> Self {
        Self {
            capacity: Some(capacity),
            ..Self::default()
        }
    }

    pub(super) fn speech_slot(&self, model: &Model) -> Option<&(Model, File)> {
        self.voice
            .as_ref()
            .filter(|(binding, _)| same_binding(binding, model))
    }

    /// The private pool reserved this voice's slot at session creation.
    /// The live charge can change separately in budget::resize.
    pub(super) fn slot_bytes(&self, model: &Model) -> u64 {
        self.speech_slot(model)
            .map_or(model, |(initial, _)| initial)
            .host_peak(0)
    }

    // A different pin never inherits a private session reservation, even
    // when its exact startup state can be shared by standalone requests.
    fn matches(&self, a: &Model, b: &Model) -> bool {
        self.speech_slot(a).is_some() == self.speech_slot(b).is_some() && same_startup(a, b)
    }

    pub fn loaded(&self, model: &Model) -> bool {
        self.entries.lock().unwrap().iter_mut().any(|(id, e)| {
            (same_binding(id, model) || self.matches(id, model))
                && e.loaded
                && !e.idle.as_mut().is_some_and(|(worker, _)| worker.finished())
        })
    }

    /// Keep the reservation while the process and its descendants are shutting down.
    pub(super) fn retire(&self, model: &Model, worker: Server) {
        if self.stop(model, worker).is_ok() {
            self.forget(model);
        }
    }

    fn stop(&self, model: &Model, mut worker: Server) -> Result<()> {
        // The worker is no longer usable, but its slot stays charged until exit.
        self.entries.lock().unwrap().get_mut(model).unwrap().loaded = false;
        worker.stop().inspect_err(|_| {
            self.defer(model, Box::new(move || worker.exited()));
        })
    }

    fn defer(&self, model: &Model, check: ExitCheck) {
        let mut entries = self.entries.lock().unwrap();
        let entry = entries.get_mut(model).unwrap();
        entry.loaded = false;
        entry.pending = Some(check);
    }

    pub(super) fn reap_probes(&self) {
        self.retiring_probes
            .lock()
            .unwrap()
            .retain_mut(|s| !s.exited());
    }

    // Only the thread that took the check can free the slot. Never repeat the
    // stop signal: the original process group number may have been reused.
    fn reap(&self) {
        self.reap_probes();
        let pending: Vec<_> = self
            .entries
            .lock()
            .unwrap()
            .iter_mut()
            .filter_map(|(model, entry)| entry.pending.take().map(|check| (model.clone(), check)))
            .collect();
        for (model, mut check) in pending {
            if check() {
                drop(check);
                self.forget(&model);
            } else {
                self.defer(&model, check);
            }
        }
    }

    fn forget(&self, model: &Model) {
        let mut entries = self.entries.lock().unwrap();
        if let Some((initial, record)) = self.speech_slot(model)
            && !entries
                .keys()
                .any(|id| id != model && same_binding(id, model))
        {
            // Keep this last entry busy across file I/O. No replacement can
            // take the slot until we release the departed voice's extra charge.
            drop(entries);
            let floor = initial.peak();
            if budget::read_peak(record).is_ok_and(|bytes| bytes > floor) {
                let _ = budget::shrink(record, floor);
            }
            entries = self.entries.lock().unwrap();
        }
        entries.remove(model);
    }

    pub fn expire(&self, now: Instant) {
        self.reap();
        self.retire_idle(|at| now.saturating_duration_since(at) >= KEEP_ALIVE);
    }

    /// A live session keeps healthy workers between turns. A crashed
    /// worker's watcher still holds its claim until we retire it.
    pub(crate) fn reap_finished(&self) {
        self.reap();
        self.retire_idle(|_| false);
    }

    pub(super) fn candidates(&self) -> Vec<Candidate> {
        self.entries
            .lock()
            .unwrap()
            .values()
            .filter_map(Entry::candidate)
            .collect()
    }

    /// If any projected release disappeared, recheck the smaller set first.
    pub(super) fn take_idle(
        &self,
        candidates: &mut Vec<Candidate>,
        index: usize,
    ) -> Option<(Model, Server)> {
        let mut entries = self.entries.lock().unwrap();
        let count = candidates.len();
        candidates.retain(|item| entries.values().any(|e| e.candidate() == Some(*item)));
        if candidates.len() != count {
            return None;
        }
        let victim = candidates.swap_remove(index);
        let (id, entry) = entries
            .iter_mut()
            .find(|(_, e)| e.candidate() == Some(victim))?;
        Some((id.clone(), entry.idle.take()?.0))
    }

    fn retire_idle(&self, eligible: impl Fn(Instant) -> bool) {
        let retired: Vec<_> = self
            .entries
            .lock()
            .unwrap()
            .iter_mut()
            .filter_map(|(id, entry)| {
                let idle = entry.idle.as_mut()?;
                let retire = eligible(idle.1) || idle.0.finished();
                retire.then(|| (id.clone(), entry.idle.take().unwrap().0))
            })
            .collect();
        for (id, worker) in retired {
            self.retire(&id, worker);
        }
    }

    #[cfg(test)]
    pub fn acquire(
        &self,
        model: &Model,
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
        for (model, entry) in entries {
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
    fn claim(&self, model: &Model, bytes: u64) -> Result<Option<(Server, Instant)>> {
        self.reap();
        #[cfg(not(target_os = "linux"))]
        let capacity = self.capacity.or_else(crate::platform::memory);
        let mut entries = self.entries.lock().unwrap();
        let existing = entries
            .get_key_value(model)
            // Per-job voices may run concurrently. Only a free process
            // lets another selection avoid taking its own slot.
            .or_else(|| {
                entries
                    .iter()
                    .find(|(id, e)| e.idle.is_some() && self.matches(id, model))
            });
        let mut busy = entries.iter().filter(|(_, e)| e.idle.is_none());
        // Pending launches already own local capacity but may not yet
        // have ledger entries. Keep their claims even on a warm hit.
        #[cfg(target_os = "linux")]
        let reader = existing
            .and_then(|(_, e)| e.idle.as_ref())
            .filter(|(s, _)| !s.finished())
            .map(|(s, _)| s.pid());
        #[cfg(target_os = "linux")]
        let capacity = self
            .capacity
            .or_else(|| crate::platform::memory_for(reader.as_slice()));
        let full = capacity
            .ok_or(Unavailable::Measurement("Cannot measure total memory."))?
            .saturating_sub(self.charged(busy.clone()))
            < bytes;
        let occupied = existing.is_some_and(|(_, e)| e.idle.is_none())
            || (self.speech_slot(model).is_some() || full)
                && busy.any(|(id, _)| same_binding(id, model));
        if occupied || full {
            drop(entries);
            if self.capacity.is_none() {
                // Classify against the same ceiling, even when a warm
                // reader is in a different group from its launcher.
                budget::Peak::new(model, model.peak()).check_capacity_at(capacity)?;
            }
            if occupied {
                return Err(Unavailable::Busy).context(WORKER_BUSY);
            }
            bail!(Unavailable::Capacity)
        }
        // Move only an admitted idle worker. Retention and slot accounting
        // follow the current binding, even after a change of alias.
        let alias = existing
            .filter(|(id, _)| *id != model)
            .map(|(id, _)| id.clone());
        let prior = alias.and_then(|id| entries.remove(&id));
        let entry = entries
            .entry(model.clone())
            .or_insert_with(|| prior.unwrap_or_default());
        entry.bytes = bytes;
        Ok(entry.idle.take())
    }

    // Replacement is about binding ownership. Only the ledger can choose
    // unrelated workers to retire for memory.
    fn replace_voice(&self, model: &Model) -> Result<()> {
        if !matches!(model, Model::Speech(_)) {
            return Ok(());
        }
        self.reap();
        let other = |id: &Model| id != model && same_binding(id, model);
        let old = self
            .entries
            .lock()
            .unwrap()
            .iter_mut()
            .filter(|(id, _)| other(id))
            .find_map(|(id, entry)| Some((id.clone(), entry.idle.take()?.0)));
        if let Some((id, worker)) = old {
            self.retire(&id, worker);
        }
        // A standalone launch can pay for a second process. A session must
        // see the previous voice leave its one shared slot first.
        if self.speech_slot(model).is_some() && self.entries.lock().unwrap().keys().any(other) {
            return Err(Unavailable::Busy).context(WORKER_BUSY);
        }
        Ok(())
    }

    pub(crate) fn acquire_ready<T>(
        &self,
        model: &Model,
        bytes: u64,
        prepare: impl FnOnce() -> Result<T>,
        launch: impl FnOnce(T) -> Result<Server>,
        ready: impl FnOnce(&Server) -> Result<()>,
    ) -> Result<Lease<'_>> {
        let (mut worker, mut idle_since) = self.claim(model, bytes)?.unzip();
        if worker.as_mut().is_none_or(|w| w.check().is_err()) {
            idle_since = None;
            if let Some(stale) = worker.take() {
                self.stop(model, stale)?;
            }
            let _preparing = crate::activity::Preparing;
            let started = prepare()
                .and_then(|prepared| {
                    self.replace_voice(model)?;
                    launch(prepared)
                })
                .inspect_err(|_| self.forget(model))?;
            if let Err(error) = ready(&started) {
                self.retire(model, started);
                return Err(error);
            }
            // A worker without a matching record can never supply an idle credit.
            let record = budget::record_id(started.reservation()).ok();
            let mut entries = self.entries.lock().unwrap();
            let entry = entries.get_mut(model).unwrap();
            entry.record = record;
            entry.loaded = true;
            worker = Some(started);
        }
        Ok(Lease {
            pool: self,
            model: model.clone(),
            worker,
            idle_since,
        })
    }

    /// Take a healthy idle worker without starting, stopping or waiting for one.
    /// A session has already paid for the slot.
    pub(super) fn acquire_idle(&self, model: &Model) -> Option<Lease<'_>> {
        let mut entries = self.entries.lock().unwrap();
        let idle = &mut entries.get_mut(model)?.idle;
        let (worker, since) = idle.take_if(|(worker, _)| !worker.finished())?;
        Some(Lease {
            pool: self,
            model: model.clone(),
            worker: Some(worker),
            idle_since: Some(since),
        })
    }
}

impl Lease<'_> {
    pub fn worker(&self) -> &Server {
        self.worker.as_ref().expect("worker started")
    }

    /// Free memory can change while a worker is idle.
    pub(super) fn recheck(
        self,
        recovery: Option<budget::Recovery<'_>>,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Self> {
        let peak = budget::Peak::new(&self.model, 0);
        let target = budget::Target::worker(self.worker());
        if let Err(error) = budget::check(peak, target, recovery, check).and_then(|_| check()) {
            self.release_unused();
            return Err(error);
        }
        Ok(self)
    }

    /// A refusal before dispatch must not leave a new reservation behind.
    pub(super) fn release_unused(self) {
        if let Some(since) = self.idle_since {
            self.release_at(since);
        }
    }

    pub(super) fn release_rejected(self) {
        // After dispatch, renew a warm lease. A decoder also stays warm
        // after a first template refusal, just like a context refusal.
        if self.idle_since.is_some() || matches!(self.model, Model::Generation(_)) {
            self.release();
        }
    }

    pub(super) fn reusable(&self) -> bool {
        !matches!(self.model, Model::Reference(_))
    }

    /// Only a worker that has confirmed idle may return to the pool.
    pub fn release(self) {
        self.release_at(Instant::now());
    }

    fn release_at(mut self, since: Instant) {
        if !self.reusable() {
            return;
        }
        let mut entries = self.pool.entries.lock().unwrap();
        // Another voice can finish while this one is busy. Let Drop retire
        // this worker after unlocking rather than keeping both warm.
        if entries
            .iter()
            .any(|(id, e)| e.idle.is_some() && same_binding(id, &self.model))
        {
            return;
        }
        entries.get_mut(&self.model).unwrap().idle = self.worker.take().map(|w| (w, since));
    }
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            self.pool.retire(&self.model, worker);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::catalog::{Asset, Pin, Speaker, speech};

    const SPEECH: Model = Model::Speech(crate::models::catalog::POCKET);
    const OTHER: Model = Model::Reference(crate::models::catalog::QWEN_BASE);

    fn pin(template: &Model, label: &str, worker_voice: &str) -> Pin {
        let mut files: Vec<_> = template
            .assets()
            .into_iter()
            .map(|file| Asset {
                path: format!("{label}/{}", file.path),
                size: file.size,
                sha256: file.sha256.to_owned(),
            })
            .collect();
        let asset = files.pop().unwrap();
        if matches!(template, Model::Speech(b) if b.reader == Synth::Phonon) {
            files.push(Asset {
                path: "voices.jsonl".into(),
                size: label.len() as u64,
                sha256: crate::digest::sha256(label.as_bytes()).unwrap(),
            });
        }
        Pin {
            id: format!("bd1.{label}"),
            variant: "fixture".into(),
            encoded: format!("bb1.{label}"),
            files,
            speakers: vec![Speaker {
                label: label.into(),
                worker_voice: worker_voice.into(),
                asset,
            }],
        }
    }

    #[test]
    fn equivalent_exports_reuse_only_an_idle_admitted_worker() -> Result<()> {
        use crate::test_support;
        if test_support::responding_to_speech()? {
            return Ok(());
        }
        let template = Model::Speech(speech("phonon:31m-en", None).unwrap());
        let first = template.clone().pinned(pin(&template, "First", ""));
        let mut copy = pin(&template, "Alias", "");
        let mut extra = pin(&template, "Other", "").speakers.pop().unwrap();
        extra.asset.sha256 = "f".repeat(64);
        copy.speakers.push(extra);
        let alias = template.clone().pinned(copy);
        let Model::Speech(voice) = &alias else {
            unreachable!()
        };
        let other = Model::Speech(voice.with_voice(Some("Other")).unwrap());

        let pool = Pool::new(1);
        let live = pool.acquire(&first, 1, test_support::loaded_reader)?;
        let refused = |cost| {
            pool.acquire(&alias, cost, || panic!("duplicate launch"))
                .err()
                .unwrap()
        };
        assert!(matches!(
            refused(1).downcast_ref(),
            Some(Unavailable::Capacity)
        ));
        live.release();
        assert!(matches!(
            refused(2).downcast_ref(),
            Some(Unavailable::Capacity)
        ));
        // This fixture does not use a real reservation.
        pool.entries.lock().unwrap().get_mut(&first).unwrap().record = Some(7);
        let candidates = pool.candidates();
        let expiry = Instant::now() + KEEP_ALIVE;
        pool.acquire(&alias, 1, || panic!("lost the warm worker"))?
            .release_unused();
        assert!(pool.candidates() == candidates && candidates.len() == 1);
        pool.expire(expiry);
        assert!(!pool.loaded(&first));
        pool.acquire(&first, 1, test_support::loaded_reader)?
            .release();
        let mut warm = pool.acquire(&alias, 1, || panic!("lost the warm worker"))?;
        assert!(warm.idle_since.is_some());
        let previous = Instant::now() - Duration::from_secs(1);
        warm.idle_since = Some(previous);
        warm.release_rejected();
        pool.expire(previous + KEEP_ALIVE);
        assert!(pool.loaded(&first));
        let changed = pool.acquire(&other, 1, test_support::loaded_reader)?;
        assert!(changed.idle_since.is_none());
        assert!(!pool.loaded(&first));

        // A second standalone request can also pay for its own slot.
        let concurrent = Pool::new(2);
        let one = concurrent.acquire(&first, 1, test_support::loaded_reader)?;
        let two = concurrent.acquire(&alias, 1, test_support::loaded_reader)?;
        assert!(one.idle_since.is_none() && two.idle_since.is_none());
        drop((one, two));

        let mut session = Pool::new(2);
        session.voice = Some((first.clone(), File::open(std::env::current_exe()?)?));
        session
            .acquire(&first, 1, test_support::loaded_reader)?
            .release();
        assert!(session.speech_slot(&alias).is_none());
        assert!(
            session
                .acquire(&alias, 1, test_support::loaded_reader)?
                .idle_since
                .is_none()
        );
        Ok(())
    }

    fn speaker_sizes() -> (Model, Model) {
        let template = Model::Speech(speech("phonon:31m-en", None).unwrap());
        let mut export = pin(&template, "short", "");
        let mut longer = pin(&template, "long", "").speakers.pop().unwrap();
        longer.asset.size += 1024;
        export.speakers.push(longer);
        let first = template.pinned(export);
        let Model::Speech(ref reader) = first else {
            unreachable!()
        };
        let second = Model::Speech(reader.with_voice(Some("long")).unwrap());
        (first, second)
    }

    #[test]
    fn a_larger_speaker_keeps_the_session_slot_but_has_a_larger_live_charge() -> Result<()> {
        let (first, second) = speaker_sizes();
        let mut pool = Pool::new(first.host_peak(0));
        assert!(pool.slot_bytes(&second) > pool.capacity.unwrap());
        pool.voice = Some((first, File::open(std::env::current_exe()?)?));
        assert_eq!(pool.slot_bytes(&second), pool.capacity.unwrap());
        assert_eq!(second.host_peak(0), pool.capacity.unwrap() + 2048);
        Ok(())
    }

    #[test]
    fn a_cold_voice_slot_keeps_only_its_initial_charge_after_exit() -> Result<()> {
        use crate::test_support;
        if test_support::responding_to_speech()? || test_support::passed_alone() {
            return Ok(());
        }
        let (initial, large) = speaker_sizes();
        let record = tempfile::tempfile()?;
        let mut pool = Pool::new(1);
        pool.voice = Some((initial.clone(), record.try_clone()?));

        // A refusal during preparation must leave the current worker fully charged.
        pool.acquire(&large, 1, test_support::loaded_reader)?
            .release();
        budget::shrink(&record, large.peak())?;
        let result = pool.acquire_ready(
            &initial,
            1,
            || bail!("missing voice"),
            |()| panic!("not prepared"),
            |_| Ok(()),
        );
        assert_eq!(result.err().unwrap().to_string(), "missing voice");
        assert!(pool.loaded(&large));
        assert_eq!(budget::read_peak(&record)?, large.peak());

        // A later refusal after the old worker exits leaves an empty slot.
        let failed = pool.acquire(&initial, 1, || bail!(Unavailable::Capacity));
        assert!(failed.err().unwrap().is::<Unavailable>());
        assert_eq!(budget::read_peak(&record)?, initial.peak());

        let aborted = pool.acquire(&large, 1, || {
            budget::shrink(&record, large.peak())?;
            bail!(crate::Cancelled)
        });
        assert!(aborted.err().unwrap().is::<crate::Cancelled>());
        assert_eq!(budget::read_peak(&record)?, initial.peak());

        // A failed stop is still charged until the deferred check confirms exit.
        pool.claim(&large, 1)?;
        budget::shrink(&record, large.peak())?;
        pool.defer(&large, Box::new(|| false));
        pool.reap();
        assert_eq!(budget::read_peak(&record)?, large.peak());
        pool.defer(&large, Box::new(|| true));
        pool.reap();
        assert_eq!(budget::read_peak(&record)?, initial.peak());
        Ok(())
    }

    #[test]
    fn a_matching_digest_cannot_bypass_a_reader_or_precision_check() {
        let named = |template: &Model, variant: &str, path: &str| {
            let mut p = pin(template, path, "");
            let mut weights = p.speakers.pop().unwrap().asset;
            weights.path = path.into();
            p.files.push(weights);
            p.variant = variant.into();
            template.clone().pinned(p)
        };
        let stt = Model::select("transcription", "whisper-tiny").unwrap();
        let tiny = named(&stt, "tiny", "ggml-tiny-q8_0.bin");
        assert!(!same_startup(
            &tiny,
            &named(&stt, "base", "ggml-base-q8_0.bin")
        ));
        assert!(!same_startup(&tiny, &named(&stt, "tiny", "ggml-tiny.bin")));
        if let Some(text) = Model::select("generation", "Qwen3.5-2B-Q4_K_M") {
            let q4 = named(&text, "2b", "a-Q4_K_M.gguf");
            assert!(same_startup(&q4, &named(&text, "2b", "b.Q4_K_M.gguf")));
            assert!(!same_startup(&q4, &named(&text, "2b", "a-Q8_0.gguf")));
        }
    }

    #[test]
    fn matching_text_weights_can_share_an_alias_but_never_tool_decoding() -> Result<()> {
        let mut m = crate::test_support::gguf();
        m.variant = "qwen35:262144:2048:24:8:2:256:256:248320:15:1:1:280576".into();
        let plain = m.record()?.model(None, None)?;
        m.files[0].path = "alias.gguf".into();
        assert!(same_startup(&plain, &m.record()?.model(None, None)?));
        m.reader = "qwen35".into();
        m.variant = "2b".into();
        m.files[0].path = "model-Q4_K_M.gguf".into();
        let typed = m.record()?.model(None, None)?;
        assert!(!same_startup(&plain, &typed));
        assert!(!same_startup(&typed, &plain));
        Ok(())
    }

    #[test]
    fn startup_compares_ordered_bytes_sandbox_and_reader_settings() {
        let template = Model::Speech(speech("kokoro:82m", None).unwrap());
        let pinned = |voice| template.clone().pinned(pin(&template, "Alias", voice));
        let original = pinned("af_heart");
        assert!(!same_startup(&template, &original));
        assert!(same_startup(&original, &pinned("am_alias")));
        assert!(!same_startup(&original, &pinned("bf_alias")));
        let mut swapped = pin(&template, "Alias", "af_heart");
        swapped.files.swap(0, 1);
        assert!(!same_startup(&original, &template.clone().pinned(swapped)));
        let mut resized = pin(&template, "Alias", "af_heart");
        resized.files[0].size += 1;
        assert!(!same_startup(&original, &template.pinned(resized)));

        for (id, shared) in [
            ("kitten-tts:mini-0.8", false),
            ("qwen3-tts:0.6b-customvoice", true),
        ] {
            let base = speech(id, None).unwrap();
            let second = base.variants().nth(1).unwrap();
            assert_eq!(
                same_startup(&Model::Speech(base), &Model::Speech(second)),
                shared
            );
        }
    }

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
        pool.acquire(&recognizer, 1, test_support::loaded_reader)?
            .release();
        pool.acquire(&SPEECH, 1, test_support::loaded_reader)?
            .release();
        let alternate = Model::Speech(
            crate::models::catalog::POCKET
                .with_voice(Some("eve"))
                .unwrap(),
        );
        let failed = pool.acquire_ready(
            &alternate,
            1,
            || {
                let duplicate = pool.acquire(&alternate, 1, || panic!("duplicate launch"));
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
        assert!(pool.loaded(&SPEECH));
        let voice = pool.acquire(&alternate, 1, test_support::loaded_reader)?;
        assert!(voice.idle_since.is_none());
        assert!(pool.loaded(&SPEECH));
        assert!(pool.loaded(&recognizer));
        assert!(!pool.entries.lock().unwrap().contains_key(&SPEECH));
        voice.release();
        let reused = pool.acquire(&alternate, 1, || panic!("must reuse"))?;
        assert!(reused.idle_since.is_some());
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
            let reader = pool.acquire(&recognizer, 1, test_support::loaded_reader)?;
            // Either the oldest idle stage, or a stage still processing input.
            let _busy = if retiring {
                Some(reader)
            } else {
                reader.release();
                None
            };
            pool.acquire(&SPEECH, 1, test_support::loaded_reader)?
                .release();
            let replacement = pool.acquire_ready(
                &next,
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
                        pool.defer(&SPEECH, Box::new(|| false));
                    }
                    pool.acquire(&detector, 1, test_support::loaded_reader)?
                        .release();
                    assert!(pool.loaded(&recognizer));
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
                pool.defer(&SPEECH, Box::new(|| true));
                pool.acquire(&next, 1, test_support::loaded_reader)?
                    .release();
            } else {
                replacement?.release();
            }
            assert!(pool.loaded(&detector));
            assert!(pool.loaded(&next));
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
        pool.acquire(&other, 1, test_support::loaded_reader)?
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
            .acquire(&alternate, 1, || panic!("no slot yet"))
            .err()
            .unwrap();
        assert!(matches!(error.downcast_ref(), Some(Unavailable::Busy)));
        assert!(error.to_string().contains("worker"));
        assert!(pool.loaded(&other));
        pool.defer(&SPEECH, Box::new(|| true));
        pool.acquire(&alternate, 1, test_support::loaded_reader)?
            .release();
        assert!(pool.loaded(&other));
        Ok(())
    }

    #[test]
    fn recheck_a_delayed_exit_before_reporting_pressure() -> Result<()> {
        use std::process::Command;
        if crate::test_support::passed_alone() {
            return Ok(());
        }
        let pool = Pool::default();
        let mut command = Command::new("pending");
        let claim = budget::Peak::new(&SPEECH, 1);
        let record = budget::reserve_all(&mut [(&mut command, claim)], None, &|| Ok(()))?
            .pop()
            .unwrap();
        drop(command);
        budget::shrink(&record, u64::MAX)?;
        pool.claim(&SPEECH, 1)?;
        let mut held = Some(record);
        pool.defer(&SPEECH, Box::new(move || held.take().is_some()));
        budget::check(
            claim,
            budget::Target::default(),
            Some(budget::Recovery::Preview(&pool)),
            &|| Ok(()),
        )?;
        assert!(pool.entries.lock().unwrap().is_empty());
        Ok(())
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
        let first = pool.acquire(&SPEECH, 1, test_support::loaded_reader)?;
        let other = pool.acquire(&alternate, 1, test_support::loaded_reader)?;
        assert_eq!(pool.entries.lock().unwrap().len(), 2);
        other.release();
        pool.acquire(&alternate, 1, || panic!("already warm"))?
            .release();
        first.release();
        assert_eq!(pool.entries.lock().unwrap().len(), 1);
        assert!(pool.loaded(&SPEECH));
        pool.acquire(&SPEECH, 1, test_support::loaded_reader)?
            .release();
        assert_eq!(pool.entries.lock().unwrap().len(), 1);
        Ok(())
    }

    #[test]
    fn delayed_exit_blocks_replacement_and_holds_capacity_only_until_confirmed() {
        for expire in [false, true] {
            let pool = Pool::new(8);
            let model = &SPEECH;
            pool.entries.lock().unwrap().insert(
                model.clone(),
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
                request(&OTHER).downcast_ref(),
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

    #[cfg(target_os = "linux")]
    #[test]
    fn a_warm_call_respects_a_pending_standalone_launch() -> Result<()> {
        use crate::test_support;
        if test_support::responding_to_speech()? {
            return Ok(());
        }
        let pool = Pool::default();
        pool.acquire(&SPEECH, 1, test_support::loaded_reader)?
            .release();
        let capacity = crate::platform::memory().unwrap();
        pool.claim(&OTHER, capacity)?;
        assert!(matches!(
            pool.claim(&SPEECH, 1).err().unwrap().downcast_ref(),
            Some(Unavailable::Capacity)
        ));
        pool.forget(&OTHER);
        pool.acquire(&SPEECH, 1, || panic!("already warm"))?
            .release();
        Ok(())
    }

    #[test]
    fn a_starting_worker_owns_capacity_until_failure() {
        let pool = Pool::new(8);
        let refused = |model: &Model, bytes| {
            pool.acquire(model, bytes, || panic!("must not launch"))
                .err()
                .unwrap()
        };
        let failed = pool.acquire(&SPEECH, 5, || {
            assert!(!pool.loaded(&SPEECH));
            assert!(matches!(
                refused(&SPEECH, 5).downcast_ref(),
                Some(Unavailable::Busy)
            ));
            assert!(matches!(
                refused(&OTHER, 4).downcast_ref(),
                Some(Unavailable::Capacity)
            ));
            pool.expire(Instant::now() + KEEP_ALIVE);
            assert_eq!(pool.entries.lock().unwrap().len(), 1);
            bail!("worker failed")
        });
        assert_eq!(failed.err().unwrap().to_string(), "worker failed");
        assert!(pool.entries.lock().unwrap().is_empty());
        let retry = pool.acquire(&OTHER, 8, || bail!("second start"));
        assert_eq!(retry.err().unwrap().to_string(), "second start");
    }
}
