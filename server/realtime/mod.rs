//! One WebSocket drives one Rust session. Audio is base64 only on this wire.
mod wire;

use crate::{
    http::{
        ADMITTING, MAX_MESSAGE, Refusal, Request, Stream,
        websocket::{incoming, sent},
    },
    setup,
};
use anyhow::{Context, Result};
use boubou_runtime::{
    activity::Operation,
    models::catalog::Model,
    realtime::{Event, Output},
};
use std::{
    collections::VecDeque,
    io::{Read, Write},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};
use tungstenite::{
    Message, WebSocket,
    protocol::{WebSocketConfig, frame::coding::CloseCode},
};
use wire::{Input, encode, error_event, parse};

/// How long a client may leave an event partly unread before it is disconnected.
const STALLED: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 5 });
/// Keep the smaller header and pre-ready limits independent of the ready socket.
pub(crate) const MAX_READY_MESSAGE: usize = 2 << 20;
/// Limit the socket's write buffer independently of the session's inbound queue.
const MAX_UNSENT: usize = 4 << 20;
/// Before session.created, bound both total payload bytes and empty messages.
const MAX_EARLY: usize = 64;

impl Request<'_, '_> {
    pub(crate) fn realtime(&self, mut client: impl Stream, operation: &Operation) -> Result<()> {
        let runtime = self.runtime();
        let closing = self.closing();
        let fields = self.options().filter(|(key, _)| key != "app_name");
        let selection = match runtime.resolve_ids(fields) {
            Ok(selection) => selection,
            Err(error) => return self.unselected(&mut client, error),
        };
        let Some(_working) = self.begin() else {
            return self.refuse(&mut client, Refusal::ShuttingDown);
        };
        if let Err(error) = selection.check_capacity() {
            return self.stopped(&mut client, error.into());
        }
        let mut page = self.upgrade(client, limits())?;

        // A standard client expects the upgrade before a cold model download
        // can finish. Keep handling control frames while the runtime prepares.
        let mut early = VecDeque::new();
        let cancelled = AtomicBool::new(false);
        let transcription = selection.stt.is_some();
        let opened = thread::scope(|scope| -> Result<_> {
            let load = thread::Builder::new().spawn_scoped(scope, || {
                operation.run(|| {
                    runtime.open(selection, &|| {
                        boubou_runtime::check_cancel(closing)?;
                        boubou_runtime::check_cancel(&cancelled)
                    })
                })
            })?;
            if let Err(code) = preparing(&mut page, &mut early, closing, || load.is_finished()) {
                cancelled.store(true, Ordering::Release);
                // A failed opening stays protected during teardown, without a row.
                operation.retire();
                if let Some(code) = code {
                    let _ = self.leave(&mut page, code);
                }
                return Ok(None);
            }
            load.join()
                .ok()
                .context("Session preparation stopped")?
                .map(Some)
        });
        let session = match opened {
            Ok(Some(session)) => session,
            Ok(None) => return Ok(()),
            Err(error) => {
                operation.retire();
                let stage = error.downcast_ref::<Model>().map(setup::stage);
                let (_, detail) = crate::error::problem(&error, stage);
                sent(page.send(error_event(detail)))?;
                return self.leave(&mut page, CloseCode::Error);
            }
        };
        let created = session.read()?.context("Missing session opening")?;
        sent(page.send(wire::opened(created)?))?;
        let code = exchange(
            &mut page,
            early,
            transcription,
            closing,
            operation,
            |input| session.send_sized(input.request, input.command, input.bytes),
            |ready| session.poll(ready),
        );
        operation.retire();
        drop(session);
        if let Some(code) = code {
            let _ = self.leave(&mut page, code);
        }
        Ok(())
    }
}

/// The limits until the session is ready.
fn limits() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE))
        .max_frame_size(Some(MAX_MESSAGE))
        .max_write_buffer_size(MAX_UNSENT)
}

fn preparing<S: Read + Write>(
    page: &mut WebSocket<S>,
    early: &mut VecDeque<Message>,
    closing: &AtomicBool,
    ready: impl Fn() -> bool,
) -> Result<(), Option<CloseCode>> {
    let mut bytes = 0;
    let mut blocked = None;
    while !ready() {
        if closing.load(Ordering::Acquire) {
            return Err(Some(CloseCode::Away));
        }
        let message = incoming(page)?;
        if sent(page.flush()).map_err(|_| None)? {
            blocked = None;
        } else if blocked.get_or_insert_with(Instant::now).elapsed() > STALLED {
            return Err(None);
        }
        if let Some(message) = message {
            bytes += message.len();
            if bytes > MAX_MESSAGE || early.len() == MAX_EARLY {
                return Err(Some(CloseCode::Size));
            }
            early.push_back(message);
        } else {
            thread::sleep(ADMITTING);
        }
    }
    Ok(())
}

/// Carries events both ways over a nonblocking socket. Returns the code to close with, or none if
/// the client is gone. An event waits in the session until the one before it has left, while the
/// client's own events still get through, so a slow reader can interrupt. The operation is
/// connected once everything written before this call has left, and active while a result leaves.
fn exchange<S: Read + Write>(
    page: &mut WebSocket<S>,
    mut early: VecDeque<Message>,
    accepts_audio: bool,
    closing: &AtomicBool,
    operation: &Operation,
    mut accept: impl FnMut(Input) -> Result<()>,
    mut next: impl FnMut(bool) -> Result<Option<Event>>,
) -> Option<CloseCode> {
    page.set_config(|config| {
        config.max_message_size = Some(MAX_READY_MESSAGE);
        config.max_frame_size = Some(MAX_READY_MESSAGE);
    });
    // A single typed event may expand into several wire messages. Drain
    // them in order while continuing to read controls from the client.
    let mut outgoing = VecDeque::new();
    let mut blocked = None;
    let mut refusal_bytes = 0;
    let mut connected = false;
    let mut delivering = false;
    while !closing.load(Ordering::SeqCst) {
        // Handle interruption before taking another frame from the session.
        let message = early
            .pop_front()
            .map_or_else(|| incoming(page), |msg| Ok(Some(msg)));
        let input = match message {
            Ok(Some(Message::Text(text))) => Some(parse(&text, accepts_audio)),
            Ok(Some(_)) => Some(Err(wire::invalid(None, "type", "Send events as text."))),
            Ok(None) => None,
            Err(code) => return code,
        };
        let mut idle = input.is_none();
        match input {
            Some(Ok(input)) => {
                if accept(input).is_err() {
                    return Some(CloseCode::Error);
                }
            }
            Some(Err(error)) => {
                // Parse errors bypass the session. Keep them behind the
                // current event, with a bounded backlog on a slow socket.
                refusal_bytes += error.len();
                if refusal_bytes > MAX_UNSENT {
                    return None;
                }
                outgoing.push_back(error);
            }
            None => {}
        }
        let ready = sent(page.flush()).ok()?;
        if ready {
            blocked = None;
        } else if blocked.get_or_insert_with(Instant::now).elapsed() > STALLED {
            return None;
        }
        if ready && !connected {
            connected = true;
            operation.set_connected(true);
        }
        let drained = ready && outgoing.is_empty();
        if delivering && drained {
            operation.set_active(false);
            delivering = false;
        }
        match next(drained) {
            Ok(Some(event)) => {
                if !delivering
                    && matches!(
                        event.kind,
                        Output::Transcript { .. }
                            | Output::Delta { .. }
                            | Output::Audio { .. }
                            | Output::Done { .. }
                    )
                {
                    operation.set_active(true);
                    delivering = true;
                }
                encode(event, &mut outgoing);
                idle = false;
            }
            Ok(None) => {}
            Err(_) => return Some(CloseCode::Error),
        }
        if ready && let Some(message) = outgoing.pop_front() {
            sent(page.send(message)).ok()?;
            if outgoing.is_empty() {
                refusal_bytes = 0;
            }
            idle = false;
        }
        if idle {
            thread::sleep(ADMITTING);
        }
    }
    Some(CloseCode::Away)
}

#[cfg(test)]
mod tests;
