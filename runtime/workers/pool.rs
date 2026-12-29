//! A worker belongs to one request until it confirms idle. Launching or stopping a
//! worker never holds the pool lock.
use super::{
    Server,
    budget::{self, Peak},
};
use crate::{
    Unavailable,
    models::{
        catalog::{Model, Synth},
        pin::{quant, whisper_export},
    },
};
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

pub struct Lease<'a> {
    pool: &'a Pool,
    model: Model,
    worker: Option<Server>,
    pub(super) fresh: bool,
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
            a.pin().map(|p| quant(&p.files[0].path).ok())
                == b.pin().map(|p| quant(&p.files[0].path).ok())
                && a.billions == b.billions
                && a.context_tokens == b.context_tokens
                && a.defaults.total == b.defaults.total
                && a.cuda == b.cuda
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
        pool
    }

    pub fn new(capacity: u64) -> Self {
        Self {
            capacity,
            entries: Mutex::default(),
            voice: None,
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
    fn retire(&self, model: &Model, worker: Server) {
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

    // Only the thread that took the check can free the slot. Never repeat the
    // stop signal: the original process group number may have been reused.
    fn reap(&self) -> bool {
        let pending: Vec<_> = self
            .entries
            .lock()
            .unwrap()
            .iter_mut()
            .filter_map(|(model, entry)| entry.pending.take().map(|check| (model.clone(), check)))
            .collect();
        let mut freed = false;
        for (model, mut check) in pending {
            if check() {
                freed = true;
                self.forget(&model);
            } else {
                self.defer(&model, check);
            }
        }
        freed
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
            .filter_map(|(model, e)| {
                Some((model.clone(), e.idle.as_ref()?.0.reservation().try_clone()))
            })
            .collect();
        records
            .into_iter()
            .map(|(model, file)| Ok(Peak::new(&model, budget::read_peak(&file?)?)))
            .sum()
    }

    fn retire_idle(&self, eligible: impl Fn(&Model, Instant) -> bool) -> bool {
        let retired: Vec<_> = self
            .entries
            .lock()
            .unwrap()
            .iter_mut()
            .filter_map(|(id, entry)| {
                let idle = entry.idle.as_mut()?;
                let retire = eligible(id, idle.1) || idle.0.finished();
                retire.then(|| (id.clone(), entry.idle.take().unwrap().0))
            })
            .collect();
        let any = !retired.is_empty();
        for (id, worker) in retired {
            self.retire(&id, worker);
        }
        any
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
    fn claim(&self, model: &Model, bytes: u64) -> Result<Option<Server>> {
        self.reap();
        let mut entries = self.entries.lock().unwrap();
        let used = self.charged(entries.iter());
        let existing = entries
            .get_key_value(model)
            // Per-job voices may run concurrently. Only a free process
            // lets another selection avoid taking its own slot.
            .or_else(|| {
                entries
                    .iter()
                    .find(|(id, e)| e.idle.is_some() && self.matches(id, model))
            });
        let exclusive = self.speech_slot(model).is_some()
            || existing.is_none() && self.capacity.saturating_sub(used) < bytes;
        let busy = entries.iter().filter(|(_, e)| e.idle.is_none());
        if existing.is_some_and(|(_, e)| e.idle.is_none())
            || exclusive && busy.clone().any(|(id, _)| same_binding(id, model))
        {
            bail!(Unavailable::Busy)
        }
        if self.capacity.saturating_sub(self.charged(busy)) < bytes {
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
        Ok(entry.idle.take().map(|(worker, _)| worker))
    }

    fn make_room(&self, model: &Model) -> Result<()> {
        loop {
            self.reap();
            let mut entries = self.entries.lock().unwrap();
            let used = self.charged(entries.iter());
            // A voice may still be exiting after a failed stop or a concurrent
            // reap. A session cannot lend that slot to another process.
            if (self.speech_slot(model).is_some() || used > self.capacity)
                && entries
                    .iter()
                    .any(|(id, e)| id != model && same_binding(id, model) && e.idle.is_none())
            {
                bail!(Unavailable::Busy)
            }
            // Prefer the old voice to the oldest idle worker of another stage.
            let victim = entries
                .iter()
                .filter_map(|(id, entry)| {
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
            let id = id.clone();
            let old = entries.get_mut(&id).unwrap().idle.take().unwrap().0;
            drop(entries);
            self.retire(&id, old);
        }
    }

    pub(crate) fn acquire_ready<T>(
        &self,
        model: &Model,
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
            let _preparing = crate::activity::Preparing;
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
            self.entries.lock().unwrap().get_mut(model).unwrap().loaded = true;
            worker = Some(started);
        }
        Ok(Lease {
            pool: self,
            model: model.clone(),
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
            .any(|(id, e)| e.idle.is_some() && same_binding(id, &self.model))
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
        let warm = pool.acquire(&alias, 1, || panic!("lost the warm worker"))?;
        assert!(!warm.fresh);
        warm.release();
        assert!(pool.loaded(&first));
        let changed = pool.acquire(&other, 1, test_support::loaded_reader)?;
        assert!(changed.fresh);
        assert!(!pool.loaded(&first));

        // A second standalone request can also pay for its own slot.
        let concurrent = Pool::new(2);
        let one = concurrent.acquire(&first, 1, test_support::loaded_reader)?;
        let two = concurrent.acquire(&alias, 1, test_support::loaded_reader)?;
        assert!(one.fresh && two.fresh);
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
                .fresh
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
        assert!(pool.slot_bytes(&second) > pool.capacity);
        pool.voice = Some((first, File::open(std::env::current_exe()?)?));
        assert_eq!(pool.slot_bytes(&second), pool.capacity);
        assert_eq!(second.host_peak(0), pool.capacity + 2048);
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
        assert!(!pool.reap());
        assert_eq!(budget::read_peak(&record)?, large.peak());
        pool.defer(&large, Box::new(|| true));
        assert!(pool.reap());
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
        assert!(voice.fresh);
        assert!(pool.loaded(&SPEECH));
        assert!(pool.loaded(&recognizer));
        assert!(!pool.entries.lock().unwrap().contains_key(&SPEECH));
        voice.release();
        let reused = pool.acquire(&alternate, 1, || panic!("must reuse"))?;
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
        assert!(pool.loaded(&other));
        pool.defer(&SPEECH, Box::new(|| true));
        pool.acquire(&alternate, 1, test_support::loaded_reader)?
            .release();
        assert!(pool.loaded(&other));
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
        pool.acquire(&SPEECH, 1, test_support::loaded_reader)?
            .release();
        let lease = pool.acquire_ready(
            &OTHER,
            1,
            || {
                let mut entries = pool.entries.lock().unwrap();
                let (mut worker, _) = entries.get_mut(&SPEECH).unwrap().idle.take().unwrap();
                drop(entries);
                worker.stop()?;
                pool.defer(&SPEECH, Box::new(move || worker.exited()));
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
        let pool = &runtime.executor.pool;
        pool.acquire(&SPEECH, 1, test_support::loaded_reader)?
            .release();
        pool.entries.lock().unwrap().insert(
            OTHER,
            Entry {
                pending: Some(Box::new(|| true)),
                ..Entry::default()
            },
        );
        runtime.executor.with_capacity(|| {
            if pool.entries.lock().unwrap().contains_key(&OTHER) {
                return Err(anyhow::Error::new(Unavailable::Capacity).context(budget::DeviceMemory));
            }
            anyhow::ensure!(!pool.loaded(&SPEECH), Unavailable::Capacity);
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
