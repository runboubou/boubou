//! Each executor controls one pool. A session can reclaim idle standalone workers.
mod budget;
mod job;
mod launch;
#[cfg(any(test, feature = "test-support"))]
pub(crate) use launch::{ready_reader, test_worker};
mod pool;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

use crate::{
    Unavailable,
    activity::Preparing,
    models::{
        cache::Inventory,
        catalog::{Model, Selection},
    },
};
use anyhow::{Context, Result, ensure};
#[cfg(all(test, unix))]
pub(crate) use budget::DeviceMemory;
use budget::{Peak, Resize};
pub(crate) use job::Job;
use launch::{Launch, ready};
pub(crate) use pool::{Lease, Pool};
use std::{
    path::Path,
    sync::{Arc, Weak},
};
#[cfg(unix)]
pub use unix::Server;
#[cfg(windows)]
pub use windows::Server;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Online,
    Offline,
    Desktop,
}

pub(crate) struct Executor {
    pub(crate) pool: Arc<Pool>,
    pub(crate) files: Arc<Inventory>,
    pub(crate) mode: Mode,
    standalone: Option<Weak<Pool>>,
}

impl Executor {
    pub(crate) fn new(cache: &Path, mode: Mode) -> Self {
        Self {
            pool: Arc::new(Pool::new(crate::platform::memory().unwrap_or(0))),
            files: Arc::new(Inventory::new(cache)),
            mode,
            standalone: None,
        }
    }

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
                && error.is::<budget::DeviceMemory>() == device
                && self.evict_idle_files(device)
            {
                result = start();
            }
        }
        result
    }

    pub(crate) fn check_session_capacity(
        &self,
        choices: &Selection,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        check()?;
        ensure!(choices.check_capacity().is_ok(), Unavailable::Capacity);
        budget::check(choices.peak(), self.pool.reclaimable()?, check)
    }

    /// A live caller has to remain interruptible even when a file request
    /// hangs. Keep a separate, fully charged slot for each selected model.
    pub(crate) fn session(
        &self,
        choices: &Selection,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Self> {
        let peak = choices.required_memory();
        self.check_session_capacity(choices, check)?;
        let cost = |model: &Model| Peak::new(model, model.peak_for(choices.context_tokens()));
        let _preparing = Preparing;
        // Pin every executable and its libraries before preparing any assets.
        let mut commands = choices
            .models()
            .map(|m| {
                let launch = Launch::verify(&m, check).with_context(|| m.clone())?;
                Ok((m, launch))
            })
            .collect::<Result<Vec<_>>>()?;
        if self.mode == Mode::Online {
            self.files.check_space(choices)?;
        }
        // An unstaged pin must fail before a built-in download starts.
        commands.sort_by_key(|(model, _)| model.pin().is_none());
        for (model, launch) in &mut commands {
            self.attach_files(model, launch, check)
                .with_context(|| model.clone())?;
        }
        check()?;
        let records = self.with_capacity(|| {
            let mut claims: Vec<_> = commands
                .iter_mut()
                .map(|(m, c)| (&mut c.command, cost(m)))
                .collect();
            budget::reserve_all(&mut claims, check)
        })?;
        let mut pool = Pool::new(peak);
        // Start the independent model loads together. Failure drops the
        // entire private pool and every unconsumed reservation.
        let mut workers = Vec::new();
        for ((model, command), record) in commands.into_iter().zip(records) {
            check()?;
            if matches!(model, Model::Speech(_)) {
                pool.voice = Some((model.clone(), record.try_clone()?));
            }
            let worker = command.start(record).with_context(|| model.clone())?;
            workers.push((model, worker));
        }
        for (model, worker) in workers {
            pool.acquire_ready(
                &model,
                model.host_peak(0),
                || Ok(()),
                |_| Ok(worker),
                |s| ready(s, &model, check),
            )
            .context(model)?
            .release();
        }
        self.with_capacity(|| {
            budget::check(
                choices.models().map(|m| Peak::new(&m, 0)).sum(),
                Peak::default(),
                check,
            )
        })?;
        check()?;
        // An earlier worker can exit while a later stage is still loading.
        for model in choices.models() {
            pool.loaded(&model).then_some(()).context(model)?;
        }
        Ok(Self {
            pool: Arc::new(pool),
            standalone: Some(Arc::downgrade(&self.pool)),
            files: self.files.clone(),
            mode: self.mode,
        })
    }

    fn acquire(
        &self,
        model: &Model,
        peak: u64,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Lease<'_>> {
        check()?;
        let slot = self.pool.speech_slot(model);
        let needed = Peak::new(model, if slot.is_some() { 0 } else { peak });
        self.pool.acquire_ready(
            model,
            // The pool owns one slot per binding. Dynamic context growth
            // is charged to the worker across all sessions and processes.
            self.pool.slot_bytes(model),
            || {
                let mut launch = Launch::verify(model, check)?;
                if self.mode == Mode::Online && self.standalone.is_none() {
                    budget::check(needed, self.pool.reclaimable()?, check)?;
                }
                self.attach_files(model, &mut launch, check)?;
                check()?;
                Ok(launch)
            },
            |mut launch| {
                let record = if let Some((initial, record)) = slot {
                    self.with_capacity(|| {
                        let change = Resize::AfterVoiceExit {
                            slot: initial.peak(),
                            next: peak,
                        };
                        budget::resize(record, model, change, check)
                    })?;
                    #[cfg(unix)]
                    budget::attach(&mut launch.command, record)?;
                    record.try_clone()?
                } else {
                    self.with_capacity(|| {
                        budget::reserve_all(&mut [(&mut launch.command, needed)], check)
                    })?
                    .pop()
                    .unwrap()
                };
                check()?;
                launch.start(record)
            },
            |s| ready(s, model, check),
        )
    }

    pub(crate) fn lease(&self, model: &Model, check: &dyn Fn() -> Result<()>) -> Result<Lease<'_>> {
        let lease = self.acquire(model, model.peak(), check)?;
        if let Err(error) = self
            .with_capacity(|| budget::check(Peak::new(model, 0), Peak::default(), check))
            .and_then(|_| check())
        {
            lease.release_unused();
            return Err(error);
        }
        Ok(lease)
    }

    pub(crate) fn language_request(
        &self,
        model: &Model,
        context: u32,
        request: &[u8],
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Job<'_>> {
        let peak = model.peak_for(context);
        let lease = self.acquire(model, peak, check)?;
        let record = lease.worker().reservation();
        let resize = || budget::resize(record, model, Resize::Live(peak), check);
        let previous = match self.with_capacity(resize) {
            // A cold direct request reserved the full proposed size before
            // launch. Its decoder still has only the default if counting fails.
            Ok(_) if lease.fresh => model.peak(),
            Ok(bytes) => bytes,
            Err(error) => {
                lease.release_unused();
                return Err(error);
            }
        };
        Job::start(
            lease,
            request,
            check,
            (previous != peak).then_some((previous, peak)),
        )
    }
}
