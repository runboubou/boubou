//! The game link in `boubou run`. A linked game takes the runner for typed and tool
//! turns, and its replies play on the console's speaker.

use super::super::runner::{Cancelled, Owner};
use super::super::turn::{Sink, queue::Queue};
use super::{Console, Floor, Guest, Output, plain};
use crate::shared::link::{Game, Host, Ready, Shown};
use anyhow::Result;
use serde_json::Value;
use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// Watches `mailboxes` with the link key of the runner's launch. `None` when it was
/// started without one.
pub(in crate::windows) fn watch(
    runner: &mut Owner,
    mailboxes: Vec<PathBuf>,
) -> Result<Option<Game>> {
    let Some(key) = runner.check()?.link_key.clone() else {
        return Ok(None);
    };
    let mut game = Game::new(mailboxes, Ready::t1())?;
    game.runner_key = key;
    Ok(Some(game))
}

struct Desk<'a, S> {
    runner: &'a mut Owner,
    sink: &'a mut S,
    queue: &'a mut Queue,
    /// Printed after the pass, where a closed console can end the run.
    shown: Vec<Shown>,
}

impl<S: Sink> Host for Desk<'_, S> {
    fn talking(&self) -> bool {
        true
    }

    fn restart(&mut self, _linked: bool) -> Result<()> {
        self.runner.reconnect(Duration::from_secs(15))
    }

    fn send_event(&mut self, event: Value) -> Result<()> {
        self.runner.send_event(event)
    }

    fn read(&mut self) -> Result<Option<Value>> {
        self.runner.read()
    }

    // The console loop checks the speaker after every pass and reports a lost one.
    fn playing(&self) -> bool {
        !self.queue.idle(&*self.sink).unwrap_or(true)
    }

    fn play(&mut self, pcm: Vec<i16>) {
        self.queue.push(pcm);
    }

    fn silence(&mut self) -> Result<()> {
        self.queue.clear(&mut *self.sink)?;
        Ok(())
    }

    fn show(&mut self, shown: Shown) {
        self.shown.push(shown);
    }
}

impl<S: Sink> Guest<Owner, S> for Game {
    fn tick(
        &mut self,
        runner: &mut Owner,
        sink: &mut S,
        queue: &mut Queue,
        console: &mut Console<'_, impl Write>,
    ) -> Result<Floor> {
        let mut desk = Desk {
            runner,
            sink,
            queue,
            shown: Vec::new(),
        };
        // The talk key does not reach a game yet, so no turn is ever held.
        let at = Instant::now();
        let changed = match self.tick_with(&mut desk, false) {
            Ok(changed) => changed,
            Err(error) => {
                // The runner has stopped by now, which can take ten seconds. Judge the
                // game's last status by when the pass began, or its messages are held back.
                if !error.is::<Cancelled>() {
                    self.runner_failed(at);
                }
                return Err(error);
            }
        };
        for shown in desk.shown {
            match shown {
                Shown::Note(text) => console.line(&format!("Game link: {text}"))?,
                Shown::Input(text) => console.line(&format!("You: {text}"))?,
                Shown::Reply(who, text) => {
                    let name = if console.open {
                        String::new()
                    } else {
                        format!("{}: ", plain(&who))
                    };
                    console.show(Some(Output::Text(name + &text)))?;
                }
                Shown::ReplyDone => console.close()?,
            }
        }
        Ok(match (self.linked(), changed) {
            (true, changed) => {
                if changed {
                    console.line("Type in the game. Lines typed here wait until it unlinks. Press Ctrl+C to quit.")?;
                }
                Floor::Game
            }
            (false, true) => Floor::Back,
            (false, false) => Floor::Free,
        })
    }
}
