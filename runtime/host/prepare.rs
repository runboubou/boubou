//! Each preparation owns its grant and retries against the shared cache.
//! A paused transfer drops its file locks before waiting here.
use crate::{
    Runtime,
    activity::{Operation, Preparing, Transition},
    models::{
        cache::{Access, Inventory, Missing, Recheck},
        catalog::Model,
    },
    workers::{Executor, Mode},
};
use anyhow::{Context, Result, ensure};
use std::{sync::atomic::Ordering, time::Duration};

impl Runtime {
    /// Fetch and verify the selected binding. Offline inspection is read-only.
    pub fn prepare(&self, model: Model, check: &dyn Fn() -> Result<()>) -> Result<()> {
        let _preparing = Preparing;
        Executor::check_runner(model, check)?;
        self.executor.files.open(
            model,
            if self.executor.mode == Mode::Online {
                Access::Download
            } else {
                Access::Inspect
            },
            Duration::from_secs(300),
            check,
        )?;
        Ok(())
    }

    /// Verify the requested files, without reserving a worker or a session.
    pub fn prepare_for(
        &self,
        models: &[Model],
        operation: &Operation,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        ensure!(self.is_desktop(), "Local download controls unavailable");
        let result = operation.run(|| {
            for &model in models {
                Executor::check_runner(model, check).context(model)?;
            }
            prepare_files(&self.executor.files, models, operation, check)
        });
        operation.end_preparation();
        result
    }
}

fn prepare_files(
    files: &Inventory,
    models: &[Model],
    operation: &Operation,
    check: &dyn Fn() -> Result<()>,
) -> Result<()> {
    let mut grant = Missing::default();
    let mut retry: Option<Recheck> = None;
    let mut pending = None;
    let published = || files.published.load(Ordering::Relaxed);
    let mut seen = published();
    loop {
        let ticket = operation.ready(check, grant.bytes() != 0, || {
            let now = published();
            std::mem::replace(&mut seen, now) != now
                && pending.as_ref().is_some_and(|p| files.may_reuse(models, p))
        })?;
        if let Some(estimate) = pending.take() {
            if ticket.is_some() {
                grant = estimate;
                retry = None;
            } else if grant.bytes() != 0 {
                // The original grant is still usable. Get its fresh control
                // without treating the larger estimate as approved.
                continue;
            }
        }
        seen = published();
        let current = || {
            check()?;
            operation.check_ticket(ticket)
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

        match attempted {
            Ok(Some(needed)) => {
                if operation.commit(ticket, Transition::Consent(needed.bytes()))? {
                    pending = Some(needed);
                }
            }
            Err(error) if error.is::<Recheck>() => {
                if operation.commit(ticket, Transition::Retry)? {
                    retry = Some(error.downcast::<Recheck>()?);
                }
            }
            result => {
                if operation.commit(ticket, Transition::Complete)? {
                    return result.map(drop);
                }
            }
        }
    }
}
