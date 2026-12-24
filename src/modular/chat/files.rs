//! The turns of `run --input`: each recording is sent at once, and its end ends the turn.

use super::{ReplyFailed, Server, Session};
use crate::{Conversation, Output, voice::MAX_TURN_SAMPLES};
use anyhow::{Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    sync::atomic::AtomicBool,
    time::{Duration, Instant},
};

enum State {
    /// The runner has not confirmed the turn detection yet.
    SettingUp,
    Ready,
    /// The turn is sent. Nothing has come back yet.
    Sent,
    /// The runner is working on the turn. `audio` once the reply has some.
    Answering {
        audio: bool,
    },
}

pub(in crate::modular) struct FileTurns<'a> {
    server: &'a mut Server,
    session: &'a mut Session,
    stopped: &'a AtomicBool,
    state: State,
    /// When the state began or the runner last sent something.
    since: Instant,
    /// How long setup, and the first sign of speech in a turn, may take. The runner says
    /// nothing at all about a recording in which it finds no speech.
    start: Duration,
    /// How long a turn may go without news. The language model reports no progress before its
    /// first words, so this is the runner's own limit (`INFERENCE_IDLE` in `voice.py`).
    idle: Duration,
}

impl<'a> FileTurns<'a> {
    pub(in crate::modular) fn new(
        server: &'a mut Server,
        session: &'a mut Session,
        stopped: &'a AtomicBool,
    ) -> Result<Self> {
        session.ends_on_failure = true;
        let mut turns = Self {
            server,
            session,
            stopped,
            state: State::SettingUp,
            since: Instant::now(),
            start: Duration::from_secs(30),
            idle: Duration::from_secs(300),
        };
        turns.send(
            json!({"type":"session.update","session":{"type":"realtime","audio":{
                "input":{"turn_detection":detection()}
            }}}),
        )?;
        Ok(turns)
    }

    fn send(&mut self, event: Value) -> Result<()> {
        let sent = self.session.send_event(event);
        self.explain(sent)
    }

    /// Tells a runner that has just exited from a connection that failed for another reason.
    fn explain<T>(&mut self, result: Result<T>) -> Result<T> {
        if result.is_err() {
            self.server.await_exit(self.stopped);
            crate::check_cancel(self.stopped)?;
            self.server.check()?;
        }
        result
    }

    fn enter(&mut self, state: State) {
        self.state = state;
        self.since = Instant::now();
    }

    /// Fails a turn that has no complete spoken reply. Live conversations go on after those.
    fn check(&mut self, event: &Value) -> Result<()> {
        match event["type"].as_str().unwrap_or_default() {
            "session.updated" if matches!(self.state, State::SettingUp) => {
                let accepted = &event["session"]["audio"]["input"]["turn_detection"];
                ensure!(
                    detection().as_object().is_some_and(|asked| asked
                        .iter()
                        .all(|(key, value)| accepted[key] == *value)),
                    "The modular voice runner did not accept turns from files"
                );
                self.enter(State::Ready);
            }
            "conversation.item.input_audio_transcription.completed" => ensure!(
                event["transcript"]
                    .as_str()
                    .is_some_and(|text| !text.trim().is_empty()),
                NO_SPEECH
            ),
            "conversation.item.input_audio_transcription.failed" => bail!(
                "The speech in this recording could not be recognized: {}",
                event["error"]["message"]
            ),
            "response.done" => {
                // The runner forgets an incomplete reply, so a later turn could not build on it.
                let status = event["response"]["status"].as_str().unwrap_or_default();
                ensure!(
                    status == "completed",
                    ReplyFailed(format!("The reply did not finish (status: {status})"))
                );
                ensure!(
                    matches!(self.state, State::Answering { audio: true }),
                    "The reply has no speech"
                );
                self.enter(State::Ready);
            }
            _ => {}
        }
        Ok(())
    }
}

const NO_SPEECH: &str = "No speech was recognized in this recording";

/// A live conversation stops a reply when the user talks over it, and the runner then
/// forgets the part that cannot have played yet. Here replies arrive faster than they would
/// play, so the next turn must not count as talking over the last reply.
fn detection() -> Value {
    json!({
        "type": "server_vad",
        "interrupt_response": false,
        "silence_duration_ms": MAX_TURN_SAMPLES / 16,
    })
}

impl Conversation for FileTurns<'_> {
    fn busy(&self) -> bool {
        matches!(self.state, State::Sent | State::Answering { .. })
    }

    fn ready_for_audio(&mut self) -> Result<bool> {
        Ok(matches!(self.state, State::Ready))
    }

    fn append_audio(&mut self, samples: &[i16]) -> Result<()> {
        let sent = self.session.send(samples);
        self.explain(sent)
    }

    fn finish_audio(&mut self) -> Result<()> {
        let sent = self.session.end_input();
        self.explain(sent)?;
        self.enter(State::Sent);
        Ok(())
    }

    fn interrupt(&mut self) -> Result<bool> {
        self.session.interrupt(false)
    }

    fn poll(&mut self) -> Result<Option<Output>> {
        self.server.check()?;
        let event = self.session.read();
        let Some(event) = self.explain(event)? else {
            let (limit, problem) = match self.state {
                State::Ready => return Ok(None),
                State::SettingUp => (self.start, "The modular voice runner did not get ready"),
                State::Sent => (self.start, NO_SPEECH),
                State::Answering { .. } => (self.idle, "The reply stalled"),
            };
            ensure!(self.since.elapsed() < limit, "{problem}");
            return Ok(None);
        };
        self.since = Instant::now();
        if matches!(self.state, State::Sent) {
            self.state = State::Answering { audio: false };
        }
        self.check(&event)?;
        let output = self.session.process(&event)?;
        if let (Some(Output::Audio(pcm)), State::Answering { audio }) = (&output, &mut self.state) {
            *audio |= !pcm.is_empty();
        }
        Ok(output)
    }

    fn end_input_without_response(&mut self) -> Result<()> {
        self.session.end_input()
    }

    fn end_visit(&mut self) -> Result<()> {
        self.interrupt().map(drop)
    }
}

#[cfg(test)]
mod tests;
