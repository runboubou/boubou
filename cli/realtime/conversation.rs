use super::{
    microphone::Microphone,
    models::Options,
    terminal::{self, plain, write},
};
use crate::speaker::{RATE, Speaker};
use anyhow::{Result, bail, ensure};
use boubou_runtime::realtime::{Command, Heard, Interrupt, Output, Response, Session, Status};
use crossterm::event::KeyCode;
use std::time::Duration;

const CLEAR: &str = "\r\x1b[2K";

/// Generation may finish before the sound reaches the listener.
#[derive(Default)]
struct Reply {
    spoken: Option<String>,
    answering: bool,
    item: Option<String>,
    samples: usize,
}

impl Reply {
    fn busy(&self) -> bool {
        self.spoken.is_some() || self.answering || self.item.is_some()
    }

    fn audio(&mut self, item: String, len: usize) -> Result<Option<Command>> {
        if let Some(current) = &self.item {
            ensure!(*current == item, "Overlapping replies");
            self.samples += len;
            return Ok(None);
        }
        self.samples = len;
        self.item = Some(item.clone());
        Ok(Some(Command::Playback {
            item_id: item,
            heard: Heard::Queued,
            stopped: None,
        }))
    }

    fn finish(&mut self, pending: usize, stopped: bool) -> Option<Command> {
        let item_id = self.item.take()?;
        let played = std::mem::take(&mut self.samples).saturating_sub(pending);
        Some(Command::Playback {
            item_id,
            heard: Heard::Samples(played as u64),
            stopped: Some(stopped),
        })
    }

    // A spoken turn owns the reply slot while recognition and prompt preparation
    // are in flight, even before Runtime emits Created or the first sample.
    fn observe(&mut self, event: &Output) {
        match event {
            Output::Committed { item_id, .. } => self.spoken = Some(item_id.clone()),
            Output::TranscriptionFailed { item_id, .. } => {
                self.spoken.take_if(|id| id == item_id);
            }
            Output::Created(_) => self.answering = true,
            // Clear follows cancellation, even if a commit was already queued.
            Output::Cleared
            | Output::Started { .. }
            | Output::Done { .. }
            | Output::Refused { .. } => {
                self.spoken = None;
                self.answering = false;
            }
            _ => {}
        }
    }

    fn handle(&mut self, session: &Session, speaker: &Speaker, event: Output) -> Result<()> {
        self.observe(&event);
        match event {
            Output::Started { .. } => {
                // Runtime already interrupted generation when it detected speech.
                if let Some(report) = self.finish(speaker.clear(), false) {
                    session.send(None, report)?;
                }
            }
            Output::Transcript { item_id, text, .. } if self.spoken.as_ref() == Some(&item_id) => {
                write(&format!("{CLEAR}>>> {}\r\n", plain(&text)))?;
            }
            Output::Committed { .. } => write("\r\x1b[2KThinking...")?,
            Output::Created(_) => write(CLEAR)?,
            Output::Delta { text, .. } => write(&plain(&text))?,
            Output::Audio {
                item_id, rate, pcm, ..
            } => {
                ensure!(rate == RATE, "Unexpected speech sample rate");
                if let Some(queued) = self.audio(item_id, pcm.len())? {
                    session.send(None, queued)?;
                }
                speaker.push(pcm);
            }
            Output::Done { status, .. } => {
                write("\r\n")?;
                match status {
                    Status::Completed | Status::Cancelled => (),
                    Status::Incomplete => write("Incomplete answer.\r\n")?,
                    Status::Failed(code) | Status::SpeechFailed(code) => {
                        write(&format!("Reply failed ({code}).\r\n"))?
                    }
                }
            }
            Output::TranscriptionFailed { code, .. } => refused(code, "transcription")?,
            Output::Refused { code, field, .. } => refused(code, &field)?,
            _ => {}
        }
        Ok(())
    }
}

fn refused(code: &str, field: &str) -> Result<()> {
    let message = match code {
        "no_speech" | "response_cancelled" => return Ok(()),
        "audio_too_long" | "input_too_long" => "Try a shorter question.",
        "invalid_value" if field == "llm" => crate::run::UNREADABLE_INPUT,
        _ => bail!("Conversation refused {field} ({code})"),
    };
    write(&format!("{CLEAR}{message}\r\n"))
}

pub(super) fn run(
    session: &Session,
    options: &Options,
    muted: &mut bool,
    check: &dyn Fn() -> Result<()>,
) -> Result<Option<Options>> {
    let speaker = Speaker::open()?;
    let mut mic = (!*muted).then(|| Microphone::open(check)).transpose()?;
    let _raw = terminal::Raw::enter()?;
    write("Space to mute or interrupt · Enter to type · Tab for models · Esc to exit\r\n")?;
    let mut reply = Reply::default();
    let mut listening = false;
    let mut displayed = false;
    let mut typing: Option<String> = None;

    loop {
        check()?;
        if let Some(input) = &mut mic
            && let Some(frame) = input.next()?
        {
            session.send(None, Command::Append(frame))?;
            listening = true;
        }
        let pending = speaker.pending()?;
        if !reply.answering
            && pending == 0
            && let Some(report) = reply.finish(0, false)
        {
            session.send(None, report)?;
        }
        // Keep processing microphone input and cancellation while the player is full.
        let event = if pending >= RATE as usize / 2 {
            session.poll_queued()?
        } else {
            session.read()?
        };
        let wait = if let Some(event) = event {
            reply.handle(session, &speaker, event.kind)?;
            if reply.busy() {
                displayed = false;
            }
            Duration::ZERO
        } else {
            Duration::from_millis(5)
        };
        if !displayed && !reply.busy() && typing.is_none() && (listening || *muted) {
            write(if *muted {
                "\r\x1b[2KMuted"
            } else {
                "\r\x1b[2KListening..."
            })?;
            displayed = true;
        }
        let Some(key) = terminal::input(wait, typing.as_mut())? else {
            continue;
        };
        if key == KeyCode::Esc {
            write("\r\n")?;
            return Ok(None);
        }
        if let Some(text) = &mut typing {
            match key {
                KeyCode::Char(c) if !c.is_control() => text.push(c),
                KeyCode::Backspace => {
                    text.pop();
                }
                KeyCode::Enter => {
                    write("\r\n")?;
                    if !text.trim().is_empty() {
                        let response = Response::try_from(serde_json::json!({"user_text":text}))
                            .map_err(|_| anyhow::anyhow!("Invalid question"))?;
                        session.send(None, Command::Reply(response))?;
                        reply.answering = true;
                    }
                    typing = None;
                    if !*muted {
                        mic = Some(Microphone::open(check)?);
                    }
                    continue;
                }
                _ => continue,
            }
            terminal::draft(text)?;
        } else if key == KeyCode::Char(' ') && reply.busy() {
            let report = reply.finish(speaker.clear(), true);
            session.interrupt(Interrupt::Stop)?;
            reply = Reply::default();
            if let Some(report) = report {
                session.send(None, report)?;
            }
        } else if !reply.busy() && matches!(key, KeyCode::Char(' ') | KeyCode::Enter | KeyCode::Tab)
        {
            mic = None;
            displayed = false;
            listening = false;
            // A final microphone frame can have committed a turn just before this key.
            session.interrupt(Interrupt::Cancel)?;
            session.send(None, Command::Clear)?;
            write(CLEAR)?;
            match key {
                KeyCode::Enter => {
                    typing = Some(String::new());
                    write(">>> ")?;
                    continue;
                }
                KeyCode::Tab => {
                    if let Some(updated) = terminal::choose(options, check)? {
                        return Ok(Some(updated));
                    }
                }
                _ => *muted = !*muted,
            }
            if !*muted {
                mic = Some(Microphone::open(check)?);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interruption_reports_only_the_consumed_prefix_once() -> Result<()> {
        let mut reply = Reply::default();
        assert!(matches!(
            reply.audio("first".into(), 4_800)?,
            Some(Command::Playback {
                heard: Heard::Queued,
                ..
            })
        ));
        assert!(reply.audio("first".into(), 2_400)?.is_none());
        assert!(reply.busy(), "audio remains after generation finishes");
        assert!(matches!(
            reply.finish(1_200, false),
            Some(Command::Playback {
                item_id, heard: Heard::Samples(6_000), stopped: Some(false)
            }) if item_id == "first"
        ));
        assert!(reply.finish(0, false).is_none());
        assert!(!reply.busy());

        reply.audio("next".into(), 960)?;
        assert!(matches!(
            reply.finish(960, true),
            Some(Command::Playback {
                item_id, heard: Heard::Samples(0), stopped: Some(true)
            }) if item_id == "next"
        ));
        reply.audio("last".into(), 1920)?;
        assert!(matches!(
            reply.finish(0, false),
            Some(Command::Playback {
                heard: Heard::Samples(1920),
                ..
            })
        ));
        Ok(())
    }

    #[test]
    fn recognition_owns_the_turn_until_silence_or_an_interruption() {
        let mut reply = Reply::default();
        for end in [
            Output::Cleared,
            Output::TranscriptionFailed {
                item_id: "one".into(),
                code: "no_speech",
            },
            Output::Started {
                item_id: "two".into(),
                at_ms: 1,
            },
            Output::Refused {
                code: "audio_too_long",
                field: "audio".into(),
                range: None,
            },
        ] {
            reply.observe(&Output::Committed {
                item_id: "one".into(),
                retained: true,
            });
            assert!(reply.busy());
            reply.observe(&end);
            assert!(!reply.busy());
        }
    }

    #[test]
    fn late_silence_cannot_release_a_newer_question() {
        let mut reply = Reply::default();
        for id in ["old", "new"] {
            reply.observe(&Output::Committed {
                item_id: id.into(),
                retained: true,
            });
        }
        reply.observe(&Output::TranscriptionFailed {
            item_id: "old".into(),
            code: "no_speech",
        });
        assert!(reply.busy());
    }

    #[test]
    fn rejected_questions_are_recoverable_but_worker_failures_are_not() -> Result<()> {
        refused("input_too_long", "response")?;
        refused("invalid_value", "llm")?;
        assert!(refused("invalid_value", "voice").is_err());
        assert!(refused("inference_failed", "llm").is_err());
        Ok(())
    }

    #[test]
    fn spoken_and_generated_text_cannot_control_the_terminal() {
        assert_eq!(plain("\x1b[2Jone\r\ntwo\x07"), " [2Jone  two ");
    }
}
