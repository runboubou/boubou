//! Each preparation owns its grant and retries against the shared cache.
//! A paused transfer drops its file locks before waiting here.
use crate::{
    Runtime,
    activity::{Operation, Preparing, Transition},
    models::{
        cache::{Access, Missing, Recheck},
        catalog::{Model, Selection},
        pin::Record,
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
    pub fn can_reuse(&self, model: &Model) -> bool {
        self.executor.files.can_reuse(model, true)
    }

    /// A local session can skip file preparation only after any required
    /// native check has succeeded. Opening still verifies the files.
    pub fn can_open_locally(&self, models: &Selection) -> bool {
        models
            .models()
            .all(|m| self.can_reuse(&m) && self.executor.files.check_probe(&m).is_ok())
    }

    /// Verify a binding. Online may download, offline only inspects this cache.
    /// Desktop can import local files and returns Busy immediately on writer contention.
    pub fn prepare(&self, model: &Model, check: &dyn Fn() -> Result<()>) -> Result<()> {
        self.prepare_model(model, false, check)
    }

    /// Author a pin only after every declared speaker has passed verification.
    pub fn prepare_bundle(&self, model: &Model, check: &dyn Fn() -> Result<()>) -> Result<()> {
        self.prepare_model(model, true, check)
    }

    fn prepare_model(
        &self,
        model: &Model,
        bundle: bool,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        let _preparing = Preparing;
        self.executor.check_preparation(model, check)?;
        let (access, wait) = match self.executor.mode {
            Mode::Desktop => (Access::Reuse, Duration::ZERO),
            Mode::Offline => (Access::Inspect, Duration::from_secs(300)),
            Mode::Online => (Access::Download, Duration::from_secs(300)),
        };
        self.executor.files.stage(
            model,
            bundle,
            access,
            wait,
            &|m, file| self.executor.probe(m, file, check),
            check,
        )
    }

    pub fn record(&self, id: &str) -> Result<Record> {
        crate::models::cache::records::load(&self.executor.files.root, id)
    }

    /// Stored IDs, independent of model discovery and readiness.
    pub fn record_ids(&self) -> Result<Vec<String>> {
        crate::models::cache::records::ids(&self.executor.files.root)
    }

    /// Remove only the local ID mapping. Resolved selections retain their data.
    pub fn forget(&self, id: &str, check: &dyn Fn() -> Result<()>) -> Result<()> {
        crate::models::cache::records::forget(&self.executor.files.root, id, check)
    }

    /// Inspect this host without authorizing transfers, repairing cache entries
    /// or launching a worker.
    pub fn verify(&self, model: &Model, check: &dyn Fn() -> Result<()>) -> Result<()> {
        Executor::check_runner(model, check)?;
        self.executor.files.check_probe(model)?;
        self.executor
            .files
            .open(model, Access::Inspect, Duration::ZERO, check)?;
        Ok(())
    }

    /// Verify the requested files, retaining no worker or session.
    pub fn prepare_for(
        &self,
        models: &[Model],
        operation: &Operation,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        ensure!(self.is_desktop(), "Local download controls unavailable");
        let result = operation.run(|| {
            for model in models {
                self.executor
                    .check_preparation(model, check)
                    .with_context(|| model.clone())?;
            }
            prepare_files(&self.executor, models, operation, check)
        });
        operation.end_preparation();
        result
    }
}

fn prepare_files(
    executor: &Executor,
    models: &[Model],
    operation: &Operation,
    check: &dyn Fn() -> Result<()>,
) -> Result<()> {
    let files = &executor.files;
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
        match files.prepare_files(
            models,
            &grant,
            retry.as_ref(),
            &|m, file| executor.probe(m, file, &current),
            &current,
        ) {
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
