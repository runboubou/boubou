//! A grant lives on the stack of the one requesting adapter. The cache, not
//! the grant, is shared. A paused transfer unwinds before waiting here.
use super::{Command, Control, Operation, Phase};
use crate::{
    Cancelled, Runtime,
    models::{
        catalog::Model,
        install::{Inventory, Missing, Recheck},
    },
};
use anyhow::{Context, Result, ensure};
use std::{sync::atomic::Ordering, thread, time::Duration};

impl Runtime {
    /// Verify the requested files, without reserving a worker or a session.
    pub fn prepare_for(
        &self,
        models: &[Model],
        operation: &Operation,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        ensure!(self.is_desktop(), "Local download controls unavailable");
        operation.run(|| {
            for &model in models {
                self.check_runner(model, check).context(model)?;
            }
            let result = operation.prepare(&self.ops.files, models, check);
            let mut work = operation.0.lock().unwrap();
            work.entry.control = None;
            work.entry.phase = Phase::Idle;
            result
        })
    }
}

impl Operation {
    fn ready(
        &self,
        check: &dyn Fn() -> Result<()>,
        mut changed: impl FnMut() -> bool,
    ) -> Result<Option<Control>> {
        loop {
            check()?;
            let recheck = changed();
            {
                let mut work = self.0.lock().unwrap();
                ensure!(!work.retired && !work.cancelled, Cancelled);
                match work.entry.phase {
                    Phase::Consent(_) if recheck => {
                        // A publication invalidates the question, not the earlier approval.
                        work.entry.phase = Phase::Waiting;
                        work.entry.control = None;
                        return Ok(None);
                    }
                    Phase::Consent(_) | Phase::Paused => {}
                    _ => return Ok(work.entry.control),
                }
            }
            thread::sleep(Duration::from_millis(80));
        }
    }

    fn prepare(
        &self,
        files: &Inventory,
        models: &[Model],
        check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        let mut grant = Missing::default();
        let mut retry: Option<Recheck> = None;
        let mut pending = None;
        let published = || files.published.load(Ordering::Relaxed);
        let mut seen = published();
        loop {
            let ticket = self.ready(check, || {
                let now = published();
                std::mem::replace(&mut seen, now) != now
                    && pending.as_ref().is_some_and(|p| files.may_reuse(models, p))
            })?;
            if let Some(estimate) = pending.take() {
                if ticket.is_some() {
                    grant = estimate;
                    retry = None;
                } else if grant.bytes() != 0 {
                    // The remaining files may already be covered. Restore their
                    // controls without approving the larger estimate.
                    self.0.lock().unwrap().offer(Phase::Waiting, Command::Pause);
                    continue;
                }
            }
            seen = published();
            let current = || {
                check()?;
                let work = self.0.lock().unwrap();
                ensure!(
                    !work.retired && !work.cancelled && work.entry.control == ticket,
                    Cancelled
                );
                Ok(())
            };
            let attempted = (|| -> Result<Option<Missing>> {
                let mut needed = files.missing(models, &current)?;
                if let Some(reason) = &retry {
                    needed.expand(reason);
                }
                if !grant.covers(&needed) {
                    return Ok(Some(needed));
                }
                files.prepare_files(models, &grant, &current)?;
                current()?;
                Ok(None)
            })();

            // A fast pause and resume still invalidates the old writer. Never
            // let a result or a larger estimate overwrite a newer decision.
            let mut work = self.0.lock().unwrap();
            ensure!(!work.cancelled && !work.retired, Cancelled);
            if work.entry.control != ticket {
                continue;
            }
            match attempted {
                Ok(Some(needed)) => {
                    work.offer(Phase::Consent(needed.bytes()), Command::Approve);
                    pending = Some(needed);
                }
                Err(error) if error.is::<Recheck>() => {
                    retry = Some(error.downcast::<Recheck>()?);
                }
                result => {
                    work.entry.control = None;
                    return result.map(drop);
                }
            }
        }
    }
}
