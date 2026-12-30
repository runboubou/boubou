//! Control decisions belong to a single operation, never to the cache or app name.
use super::{Command, Control, Operation, Phase};
use crate::Cancelled;
use anyhow::{Result, ensure};
use std::{thread, time::Duration};

pub(crate) enum Transition {
    Consent(u64),
    Retry,
    Complete,
}

impl Operation {
    pub(crate) fn consent(&self) -> Option<Control> {
        let work = self.0.lock().unwrap();
        work.entry
            .control
            .filter(|_| matches!(work.entry.phase, Phase::Consent(_)))
    }

    pub(crate) fn ready(
        &self,
        check: &dyn Fn() -> Result<()>,
        has_grant: bool,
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
                        if has_grant {
                            work.offer(Phase::Waiting, Command::Pause);
                        } else {
                            work.entry.phase = Phase::Waiting;
                            work.entry.control = None;
                        }
                        return Ok(None);
                    }
                    Phase::Consent(_) | Phase::Paused => {}
                    _ => return Ok(work.entry.control),
                }
            }
            thread::sleep(Duration::from_millis(80));
        }
    }

    pub(crate) fn check_ticket(&self, ticket: Option<Control>) -> Result<()> {
        let work = self.0.lock().unwrap();
        ensure!(
            !work.retired && !work.cancelled && work.entry.control == ticket,
            Cancelled
        );
        Ok(())
    }

    /// Even a fast pause and resume invalidates the old writer. Never
    /// let its result or a larger estimate overwrite a newer decision.
    pub(crate) fn commit(&self, ticket: Option<Control>, next: Transition) -> Result<bool> {
        let mut work = self.0.lock().unwrap();
        ensure!(!work.cancelled && !work.retired, Cancelled);
        if work.entry.control != ticket {
            return Ok(false);
        }
        match next {
            Transition::Consent(_) if work.detached => {
                work.cancel();
                return Err(Cancelled.into());
            }
            Transition::Consent(bytes) => work.offer(Phase::Consent(bytes), Command::Approve),
            Transition::Retry => (),
            Transition::Complete => work.entry.control = None,
        }
        Ok(true)
    }

    pub(crate) fn end_preparation(&self) {
        let mut work = self.0.lock().unwrap();
        work.entry.control = None;
        work.entry.phase = Phase::Idle;
    }
}
