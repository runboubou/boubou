//! Conversation with the private T1 runner from a console (`boubou run`).

mod clock;
pub(in crate::windows) mod held;
mod interrupt;
pub(in crate::windows) mod key;
pub(in crate::windows) mod live;
pub(in crate::windows) mod mic;
pub(in crate::windows) mod packets;

use super::turn::{Conversation, Holds, Output, Sink};
use anyhow::{Result, bail};
use held::Voice;
use std::io::{self, Write};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::Instant;

/// Sends each typed line once the conversation is idle and no hold is open,
/// unsent or unanswered, so lines typed during a reply or a hold wait in order.
/// Prints reply text as it arrives. What the runner heard from a held recording
/// prints on its own line, as does a notice from the voice. Ends once the input
/// has closed, no hold is pending and the conversation is idle.
pub(in crate::windows) fn converse(
    talk: &mut Conversation,
    runner: &mut impl Holds,
    sink: &mut impl Sink,
    voice: &mut impl Voice,
    input: &Receiver<io::Result<String>>,
    out: &mut impl Write,
    mut now: impl FnMut() -> Instant,
) -> Result<()> {
    let mut console = Console { out, open: false };
    loop {
        // Key edges first, so a press cuts the reply before more of it is read.
        let output = voice.tick(talk, runner, sink, now())?;
        console.show(output)?;
        if let Some(line) = voice.notice() {
            console.line(line)?;
        }
        if !voice.busy() && talk.idle(sink)? {
            console.close()?;
            match input.try_recv() {
                Ok(Ok(line)) => {
                    let text = line.trim();
                    if !text.is_empty() {
                        talk.say(runner, sink, text, now())?;
                    }
                    continue;
                }
                // The error could repeat what was typed.
                Ok(Err(_)) => bail!("Cannot read typed input."),
                Err(TryRecvError::Disconnected) => return Ok(()),
                Err(TryRecvError::Empty) => {}
            }
        }
        // The runner waits briefly for an event, so this loop does not spin.
        let output = talk.poll(runner, sink, now())?;
        console.show(output)?;
    }
}

struct Console<'a, W> {
    out: &'a mut W,
    /// Reply text has been printed without its closing newline.
    open: bool,
}

impl<W: Write> Console<'_, W> {
    fn show(&mut self, output: Option<Output>) -> Result<()> {
        match output {
            Some(Output::Text(text)) => {
                write!(self.out, "{text}")?;
                self.open = true;
            }
            Some(Output::Heard(text)) => {
                return self.line(&format!("You: {text}"));
            }
            Some(Output::Interrupted) => {
                let space = if self.open { " " } else { "" };
                writeln!(self.out, "{space}[interrupted]")?;
                self.open = false;
            }
            None => return Ok(()),
        }
        self.out.flush()?;
        Ok(())
    }

    /// Prints on its own line, even in the middle of reply text.
    fn line(&mut self, text: &str) -> Result<()> {
        self.close()?;
        writeln!(self.out, "{text}")?;
        self.out.flush()?;
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        if self.open {
            writeln!(self.out)?;
            self.out.flush()?;
            self.open = false;
        }
        Ok(())
    }
}

/// Opens the microphone and starts reading the talk key. Capture runs until the
/// stream is dropped. An error is one line for the player. This developer
/// command opens the microphone at once. The player app must wait for deliberate
/// voice use (#181 §3.6).
#[cfg(windows)]
fn talk_key() -> Result<(cpal::Stream, held::Held<live::Live>), &'static str> {
    use super::capture::hold::Hold;
    use mic::{MicError, Microphone, hold_config, message};

    let Microphone {
        stream,
        capture,
        anchor,
        rate,
        source,
    } = Microphone::open().map_err(message)?;
    let hold = Hold::new(source, &hold_config(rate)).map_err(|_| message(MicError::Storage))?;
    let (link, keys) = key::link();
    let live =
        live::Live::new(anchor, capture, keys, rate).map_err(|_| message(MicError::Storage))?;
    key::win::spawn(link).map_err(|_| "Cannot read the talk key. Typing still works.")?;
    Ok((stream, held::Held::new(live, hold, source)))
}

/// Verifies and starts the installed runner, then talks with it until the
/// typed input ends. Without a microphone the conversation is typed only. The
/// job ends the runner tree if this process is killed. Ctrl+C stops the runner
/// and returns `Cancelled`.
#[cfg(windows)]
pub(crate) fn run(root: &std::path::Path, index: &std::path::Path, pin: &str) -> Result<()> {
    use super::{playback::Speaker, runner::Owner, turn::playback};
    use std::{sync::mpsc, thread, time::Duration};

    let stop = interrupt::watch()?;
    let mut status = io::stderr();
    let _ = writeln!(status, "Starting the T1 runner.");
    let mut owner = Owner::default();
    owner.start(root, index, pin, false, stop)?;
    // Find a missing output device before the long model load.
    let mut speaker = Speaker::open().map_err(playback)?;
    owner.connect(Duration::from_secs(300))?;
    // Opened last, so nothing is captured while the models load.
    let (_stream, mut voice) = match talk_key() {
        Ok((stream, voice)) => {
            let _ = writeln!(
                status,
                "Ready. Hold Right Ctrl to talk, or type a message and press Enter. \
                 The microphone stays open until you quit. Press left Ctrl+Z, then Enter, to quit."
            );
            (Some(stream), Some(voice))
        }
        Err(line) => {
            let _ = writeln!(
                status,
                "{line}\nReady. Type a message and press Enter. Press Ctrl+Z, then Enter, to quit."
            );
            (None, None)
        }
    };
    let (lines, input) = mpsc::channel();
    // Never joined: a pending console read ends with the process.
    thread::Builder::new()
        .name("typed input".into())
        .spawn(move || {
            for line in io::stdin().lines() {
                let failed = line.is_err();
                if lines.send(line).is_err() || failed {
                    break;
                }
            }
        })?;
    let result = converse(
        &mut Conversation::new(Instant::now()),
        &mut owner,
        &mut speaker,
        &mut voice,
        &input,
        &mut io::stdout().lock(),
        Instant::now,
    );
    result.and(owner.stop())
}

#[cfg(test)]
mod tests;
