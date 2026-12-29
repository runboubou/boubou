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
use std::{
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

impl Runtime {
    /// A metadata hint for local startup, including copies in the other default cache.
    /// No files are fetched or copied. Opening still checks the worker and every digest.
    pub fn can_reuse(&self, model: Model) -> bool {
        self.executor.files.can_reuse(model)
    }

    /// Verify a binding. Online may download, offline only inspects this cache.
    /// Desktop can import local files and returns Busy immediately on writer contention.
    pub fn prepare(&self, model: Model, check: &dyn Fn() -> Result<()>) -> Result<()> {
        let _preparing = Preparing;
        Executor::check_runner(model, check)?;
        let (access, wait) = match self.executor.mode {
            Mode::Desktop => (Access::Reuse, Duration::ZERO),
            Mode::Offline => (Access::Inspect, Duration::from_secs(300)),
            Mode::Online => (Access::Download, Duration::from_secs(300)),
        };
        self.executor.files.open(model, access, wait, check)?;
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
    let mut next = Instant::now() + Duration::from_secs(1);
    loop {
        let ticket = operation.ready(check, grant.bytes() != 0, || {
            let Some(estimate) = &pending else {
                return false;
            };
            let now = Instant::now();
            if published() == seen && now < next {
                return false;
            }
            let Some(consent) = operation.consent() else {
                return false;
            };
            seen = published();
            next = now + Duration::from_secs(1);
            files.published_copy(models, estimate, &|| {
                operation.check_ticket(Some(consent))?;
                check()
            })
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
            let Some(mut needed) = files.missing(models, &current)? else {
                current()?;
                return Ok(None);
            };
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
