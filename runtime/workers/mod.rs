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
    AfterVerification, Unavailable,
    activity::Preparing,
    models::{
        cache::{Inventory, Verified},
        catalog::{Model, Selection},
    },
};
use anyhow::{Context, Result};
use budget::{Peak, Recovery, Resize, Target};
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
            pool: Arc::default(),
            files: Arc::new(Inventory::new(cache)),
            mode,
            standalone: None,
        }
    }

    // A session may reclaim idle file workers, never its own stages.
    fn idle_pool(&self) -> Option<Arc<Pool>> {
        match &self.standalone {
            Some(pool) => pool.upgrade(),
            None => Some(self.pool.clone()),
        }
    }

    pub(crate) fn check_session_capacity(
        &self,
        choices: &Selection,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        check()?;
        choices.models().try_for_each(|m| m.require_binding())?;
        choices.check_capacity()?;
        budget::check(
            choices.peak(),
            Target::default(),
            Some(Recovery::Preview(&self.pool)),
            check,
        )
    }

    /// A live caller has to remain interruptible even when a file request
    /// hangs. Keep a separate, fully charged slot for each selected model.
    pub(crate) fn session(
        &self,
        choices: &Selection,
        verified: &Verified,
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
                let launch = Launch::verify(&m, false, check).with_context(|| m.clone())?;
                Ok((m, launch))
            })
            .collect::<Result<Vec<_>>>()?;
        let download = if self.mode == Mode::Online {
            self.files.check_space(choices)?
        } else {
            0
        };
        // An unstaged pin must fail before a built-in download starts.
        commands.sort_by_key(|(model, _)| model.pin().is_none());
        let needed = choices.peak();
        for (model, launch) in &mut commands {
            self.attach_files(model, launch, needed, verified, download, check)
                .with_context(|| model.clone())?;
        }
        check()?;
        let records = {
            let mut claims: Vec<_> = commands
                .iter_mut()
                .map(|(m, c)| (&mut c.command, cost(m)))
                .collect();
            budget::reserve_all(&mut claims, Some(&self.pool), check).context(AfterVerification)?
        };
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
        let target = Target::session(&workers);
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
        budget::check(
            choices.models().map(|m| Peak::new(&m, 0)).sum(),
            target,
            Some(Recovery::Reclaim(&self.pool)),
            check,
        )
        .context(AfterVerification)?;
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
        model.require_binding()?;
        let slot = self.pool.speech_slot(model);
        let needed = Peak::new(
            model,
            slot.map_or(peak, |(initial, _)| initial.peak().max(peak)),
        );
        self.pool.acquire_ready(
            model,
            // The pool owns one slot per binding. Dynamic context growth
            // is charged to the worker across all sessions and processes.
            self.pool.slot_bytes(model),
            || {
                if self.standalone.is_none() {
                    if self.mode == Mode::Online {
                        budget::check(
                            needed,
                            Target::default(),
                            Some(Recovery::Preview(&self.pool)),
                            check,
                        )?;
                    } else {
                        needed.check_capacity()?;
                    }
                }
                let mut launch = Launch::verify(model, false, check)?;
                self.attach_files(model, &mut launch, needed, &Verified::default(), 0, check)?;
                if matches!(model, Model::Speech(_)) {
                    budget::check(
                        needed,
                        Target::launch(slot.map(|(_, file)| file))?,
                        self.idle_pool().as_deref().map(Recovery::Preview),
                        check,
                    )?;
                }
                check()?;
                Ok(launch)
            },
            |mut launch| {
                let idle = self.idle_pool();
                let record = if let Some((initial, record)) = slot {
                    let change = Resize::AfterVoiceExit {
                        record,
                        slot: initial.peak(),
                        next: peak,
                    };
                    budget::resize(model, change, idle.as_deref(), check)?;
                    #[cfg(unix)]
                    budget::attach(&mut launch.command, record)?;
                    record.try_clone()?
                } else {
                    budget::reserve_all(
                        &mut [(&mut launch.command, needed)],
                        idle.as_deref(),
                        check,
                    )?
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
        let idle = self.idle_pool();
        lease.recheck(idle.as_deref().map(Recovery::Reclaim), check)
    }

    /// Optional session work borrows only a ready, idle worker. It never
    /// loads a model or retires another worker to make room.
    pub(crate) fn preview_lease(
        &self,
        model: &Model,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Lease<'_>> {
        let lease = self.pool.acquire_idle(model).ok_or(Unavailable::Busy)?;
        lease.recheck(None, check)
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
        let previous = match budget::resize(
            model,
            Resize::Live(lease.worker(), peak),
            self.idle_pool().as_deref(),
            check,
        ) {
            // A cold direct request reserved the full proposed size before
            // launch. Its decoder still has only the default if counting fails.
            Ok(_) if lease.idle_since.is_none() => model.peak(),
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

#[cfg(test)]
fn reserved_reader(model: &Model, bytes: u64) -> Result<Server> {
    let mut command = Server::command(std::env::current_exe()?);
    command
        .args(["--exact", std::thread::current().name().unwrap()])
        .env("BOUBOU_TEST_READER", "1");
    let record = budget::reserve_all(
        &mut [(&mut command, Peak::new(model, bytes))],
        None,
        &|| Ok(()),
    )?
    .pop()
    .unwrap();
    let worker = Server::native(
        command,
        record,
        #[cfg(windows)]
        Vec::new(),
        #[cfg(windows)]
        None,
    )?;
    ready_reader(&worker, &|| Ok(()))?;
    Ok(worker)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        models::catalog,
        protocol::frames::header,
        test_support::{passed_alone, responding_to_speech},
    };
    use std::{
        io::Write,
        time::{Duration, Instant},
    };

    #[test]
    fn a_preview_borrows_only_a_ready_worker_and_never_reclaims_another() -> Result<()> {
        if responding_to_speech()? || passed_alone() {
            return Ok(());
        }
        let model = Model::Recognition(catalog::recognition("whisper-base", None).unwrap());
        let files = Executor::new(Path::new("unused"), Mode::Offline);
        let session = Executor {
            pool: Arc::new(Pool::new(model.host_peak(0))),
            files: files.files.clone(),
            mode: files.mode,
            standalone: Some(Arc::downgrade(&files.pool)),
        };
        let active = || Ok(());
        let refused = |check: &dyn Fn() -> Result<()>| {
            let error = session.preview_lease(&model, check).err().unwrap();
            error.downcast::<Unavailable>()
        };
        assert!(matches!(refused(&active)?, Unavailable::Busy));

        for (executor, bytes) in [(&session, 1), (&files, u64::MAX)] {
            let worker = reserved_reader(&model, 1)?;
            budget::shrink(worker.reservation(), bytes)?;
            executor.pool.acquire(&model, 1, || Ok(worker))?.release();
        }
        let [ready, other] = [&session, &files].map(|e| e.pool.candidates());
        assert!(matches!(refused(&active)?, Unavailable::Capacity));
        assert!(refused(&|| Err(crate::Cancelled.into())).is_err());
        assert!(session.pool.candidates() == ready && files.pool.candidates() == other);

        // Required work can reclaim the file worker that blocked the preview.
        session.lease(&model, &active)?.release();
        assert!(!files.pool.loaded(&model));

        let lease = session.preview_lease(&model, &active)?;
        assert!(matches!(refused(&active)?, Unavailable::Busy));
        let mut socket = lease.worker().stream();
        socket.write_all(&header(1, 4))?;
        socket.write_all(b"exit")?;
        lease.release();
        let until = Instant::now() + Duration::from_secs(5);
        while session.pool.loaded(&model) {
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(10));
        }
        // Leave a crashed worker for the reaper instead of stopping it here.
        assert!(matches!(refused(&active)?, Unavailable::Busy));
        assert_eq!(session.pool.candidates().len(), 1);
        Ok(())
    }
}
