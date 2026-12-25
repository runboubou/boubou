//! The desktop's side of the T1 runner: what its menu shows, its log, and which held-key
//! recording may reach the current session. The runtime owns the process and the session.

use super::{
    capture::hold::{Delivery, Hold, Press, PressPermit, Recording},
    connection::Connection,
    console::desktop_state::Showing,
    log::{self, Event},
};
use anyhow::{Context, Result};
pub(crate) use boubou_runtime::workers::windows::random_hex;
use boubou_runtime::workers::windows::{self as worker, Endpoint};
pub(in crate::host) use boubou_runtime::workers::windows::{
    Cancelled, check_startup, pinned, windows_folder,
};
use cpal::StreamInstant;
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    sync::{Arc, atomic::AtomicBool},
    time::{Duration, Instant},
};

fn ended(status: Option<u32>) {
    log::note(Event::Ended(status));
}

pub(crate) struct Owner {
    inner: worker::Owner<Showing>,
    /// The accepted press whose recording the session that issued it may still receive.
    expected: Option<PressPermit>,
}

impl Default for Owner {
    fn default() -> Self {
        Self {
            inner: worker::Owner::new(None, ended),
            expected: None,
        }
    }
}

impl Owner {
    pub(crate) fn with_decision_model(directory: PathBuf) -> Self {
        Self {
            inner: worker::Owner::new(Some(directory), ended),
            expected: None,
        }
    }

    /// What the desktop app's menu says, until this runner is told to stop.
    pub(in crate::host) fn showing(&mut self) -> &mut Option<Showing> {
        &mut self.inner.stop_guard
    }

    pub(crate) fn start(
        &mut self,
        root: &Path,
        index: &Path,
        pin: &str,
        link: bool,
        pool: &boubou_runtime::workers::pool::Pool,
        cancelled: Arc<AtomicBool>,
    ) -> Result<()> {
        log::note(Event::Loading(log::version(pin)));
        self.inner.start(root, index, pin, link, pool, cancelled)
    }

    pub(crate) fn connect(&mut self, patience: Duration) -> Result<()> {
        self.inner.connect(patience)
    }

    pub(in crate::host) fn session(&self) -> Option<u64> {
        self.inner.session()
    }

    pub(crate) fn disconnect_game_session(&mut self) {
        self.inner.disconnect_session();
        self.forget_ended();
    }

    /// Replace the session without reloading the models. Recordings that began in the old
    /// session are refused.
    pub(crate) fn reconnect(&mut self, patience: Duration) -> Result<()> {
        let result = self.inner.reconnect(patience);
        self.forget_ended();
        result
    }

    pub(crate) fn check(&mut self) -> Result<&Endpoint> {
        self.inner.check()
    }

    pub(crate) fn read(&mut self) -> Result<Option<Value>> {
        self.inner.read()
    }

    pub(crate) fn prepare_decision<P: Fn(u64, u64) + Send>(
        &mut self,
        offline: bool,
        progress: P,
    ) -> Result<impl FnOnce() -> Result<()> + use<P>> {
        self.inner.prepare_decision(offline, progress)
    }

    pub(crate) fn cancel_decision_check(&mut self) {
        self.inner.cancel_decision_check();
    }

    pub(crate) fn send_event(&mut self, event: Value) -> Result<()> {
        self.inner.send_event(event)
    }

    /// Issue authority only for a genuine press accepted by the hold on the
    /// configured session. The input owner applies invalidations before polling.
    pub(in crate::host) fn begin_hold(
        &mut self,
        hold: &mut Hold,
        source: u64,
        started_at: Instant,
        start: StreamInstant,
        ceiling: StreamInstant,
    ) -> Result<Option<PressPermit>> {
        self.forget_ended();
        self.inner.check()?;
        let identity = self.inner.session().context("No configured T1 session.")?;
        begin_hold(
            &mut self.expected,
            identity,
            hold,
            source,
            started_at,
            start,
            ceiling,
        )
    }

    /// The input owner tracks the current press through release and capture
    /// drain. This check must be nonblocking. The live loop consumes replies.
    pub(in crate::host) fn send_recording(
        &mut self,
        recording: Recording<'_>,
        current: impl Fn() -> Option<Press>,
    ) -> Result<Delivery> {
        self.forget_ended();
        let expected = &mut self.expected;
        self.inner.exchange(|connection, check| {
            send_recording(expected, connection, recording, current, check)
        })
    }

    /// A permit is revoked once the session that issued it has ended.
    fn forget_ended(&mut self) {
        let session = self.inner.session();
        if let Some(permit) = self
            .expected
            .take_if(|permit| Some(permit.press().owner) != session)
        {
            permit.revoke();
        }
    }

    pub(crate) fn stop(&mut self) -> Result<()> {
        let stopped = self.inner.stop();
        self.forget_ended();
        stopped
    }
}

fn begin_hold(
    expected: &mut Option<PressPermit>,
    identity: u64,
    hold: &mut Hold,
    source: u64,
    started_at: Instant,
    start: StreamInstant,
    ceiling: StreamInstant,
) -> Result<Option<PressPermit>> {
    let press = Press::issue(identity, source)?;
    let accepted = hold.begin(press, started_at, start, ceiling);
    if matches!(accepted, Ok(false)) {
        return Ok(None);
    }
    if let Some(previous) = expected.take() {
        previous.revoke();
    }
    accepted.map_err(|error| anyhow::anyhow!("Cannot begin the T1 audio hold ({error:?})."))?;
    let permit = PressPermit::new(press);
    *expected = Some(permit.clone());
    Ok(Some(permit))
}

fn send_recording(
    expected: &mut Option<PressPermit>,
    connection: &mut Connection,
    recording: Recording<'_>,
    current: impl Fn() -> Option<Press>,
    check: &dyn Fn() -> Result<()>,
) -> Result<Delivery> {
    let (press, samples) = recording.into_audio();
    let Some(permit) = expected.take_if(|expected| expected.press() == press) else {
        return Ok(Delivery::Discarded);
    };
    let written = connection.send_recorded_audio(samples, || {
        check()?;
        Ok(current() == Some(press) && !permit.revoked())
    })?;
    Ok(if written {
        Delivery::Written
    } else {
        Delivery::Discarded
    })
}

#[cfg(test)]
mod tests;
