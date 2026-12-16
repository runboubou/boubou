//! Conversation with the private T1 runner from a console (`boubou run`).

use super::turn::{Conversation, Output, Runner, Sink};
use anyhow::{Result, bail};
use std::io::{self, Write};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::Instant;

/// Sends each typed line once the conversation is idle, so lines typed during
/// a reply wait in order, and prints reply text as it arrives. What the runner
/// heard from a held recording prints on its own line. Ends once the input has
/// closed and the conversation is idle.
pub(in crate::windows) fn converse(
    talk: &mut Conversation,
    runner: &mut impl Runner,
    sink: &mut impl Sink,
    input: &Receiver<io::Result<String>>,
    out: &mut impl Write,
    mut now: impl FnMut() -> Instant,
) -> Result<()> {
    // Reply text has been printed without its closing newline.
    let mut open = false;
    loop {
        if talk.idle(sink)? {
            if open {
                writeln!(out)?;
                out.flush()?;
                open = false;
            }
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
        let event = runner.read()?;
        match talk.step(event.as_ref(), sink, now())? {
            Some(Output::Text(text)) => {
                write!(out, "{text}")?;
                out.flush()?;
                open = true;
            }
            Some(Output::Heard(text)) => {
                if open {
                    writeln!(out)?;
                }
                writeln!(out, "You: {text}")?;
                out.flush()?;
                open = false;
            }
            Some(Output::Interrupted) => {
                writeln!(out, "{}[interrupted]", if open { " " } else { "" })?;
                out.flush()?;
                open = false;
            }
            None => {}
        }
    }
}

/// Verifies and starts the installed runner, then talks with it until the
/// typed input ends. The job ends the runner tree if this process is killed.
#[cfg(windows)]
pub(crate) fn run(root: &std::path::Path, index: &std::path::Path, pin: &str) -> Result<()> {
    use super::{playback::Speaker, runner::Owner, turn::playback};
    use std::{sync::mpsc, thread, time::Duration};

    let mut status = io::stderr();
    let _ = writeln!(status, "Starting the T1 runner.");
    let mut owner = Owner::default();
    owner.start(root, index, pin, false, Default::default())?;
    // Find a missing output device before the long model load.
    let mut speaker = Speaker::open().map_err(playback)?;
    owner.connect(Duration::from_secs(300))?;
    let _ = writeln!(
        status,
        "Ready. Type a message and press Enter. Press Ctrl+Z, then Enter, to quit."
    );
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
        &input,
        &mut io::stdout().lock(),
        Instant::now,
    );
    result.and(owner.stop())
}

#[cfg(test)]
mod tests;
