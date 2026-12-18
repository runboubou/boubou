//! The game link in `boubou run`. A linked game takes the runner for typed, spoken and
//! tool turns, and its replies play on the console's speaker.

use super::super::runner::{Cancelled, Owner};
use super::super::turn::{Runner, Sink, Talk, queue::Queue};
use super::{Console, Floor, Guest, Output, Voice, plain};
use crate::shared::link::{Game, Host, Ready, Shown, desktop::DesktopGroup};
use anyhow::{Context, Result};
use serde_json::Value;
use std::io::Write;
use std::time::{Duration, Instant};

pub(in crate::windows) enum Games {
    None,
    Single(Box<Game>),
    Desktop { group: DesktopGroup, voice: bool },
}

impl Games {
    pub(in crate::windows) fn wait(&mut self, out: &mut impl Write) -> Result<()> {
        match self {
            Self::None => Ok(()),
            Self::Single(game) => wait(game.as_mut(), out),
            Self::Desktop { group, .. } => {
                group.poll(|game, _| {
                    wait(game, out)?;
                    Ok(None::<()>)
                })?;
                Ok(())
            }
        }
    }

    pub(in crate::windows) fn hand_over(&mut self, runner: &mut Owner, voice: bool) -> Result<()> {
        match self {
            Self::None => Ok(()),
            Self::Single(game) => hand_over(game.as_mut(), runner, voice),
            Self::Desktop { voice: enabled, .. } => {
                *enabled = voice;
                Ok(())
            }
        }
    }

    pub(in crate::windows) fn runner_failed(&mut self, now: Instant) {
        match self {
            Self::None => {}
            Self::Single(game) => game.as_mut().runner_failed(now),
            Self::Desktop { group, .. } => group.runner_failed(now),
        }
    }
}

impl<S: Sink> Guest<Owner, S> for Games {
    fn tick(
        &mut self,
        runner: &mut Owner,
        sink: &mut S,
        queue: &mut Queue,
        voice: &mut impl Voice,
        console: &mut Console<'_, impl Write>,
    ) -> Result<Floor> {
        match self {
            Self::None => Ok(Floor::Free),
            Self::Single(game) => {
                <Game as Guest<Owner, S>>::tick(game.as_mut(), runner, sink, queue, voice, console)
            }
            Self::Desktop {
                group,
                voice: enabled,
            } => {
                runner.check()?;
                let result = group.poll(|game, selected| {
                    let Some(epoch) = selected else {
                        wait(game, &mut *console.out)?;
                        return Ok(None);
                    };
                    if !game.linked() {
                        wait(game, &mut *console.out)?;
                        let key = runner
                            .check()?
                            .link_key
                            .as_deref()
                            .context("The T1 runner was started without a game link.")?;
                        game.activate_desktop(epoch, key, *enabled);
                    }
                    Ok(Some(<Game as Guest<Owner, S>>::tick(
                        game, runner, sink, queue, voice, console,
                    )?))
                })?;
                Ok(result.unwrap_or(Floor::Free))
            }
        }
    }
}

/// One pass while the runner loads. A game that says hello is told to wait.
pub(in crate::windows) fn wait(game: &mut Game, out: &mut impl Write) -> Result<()> {
    let mut loading = Loading::default();
    game.tick_with(&mut loading, false)?;
    let mut console = Console { out, open: false };
    for note in loading.0 {
        console.line(&format!("Game link: {note}"))?;
    }
    Ok(())
}

/// The runner has loaded. The next pass links a game that has been waiting, with the link
/// key of this launch. `voice` is whether the talk key and a microphone work.
pub(in crate::windows) fn hand_over(
    game: &mut Game,
    runner: &mut Owner,
    voice: bool,
) -> Result<()> {
    game.runner_key = runner
        .check()?
        .link_key
        .clone()
        .context("The T1 runner was started without a game link.")?;
    game.activate(Ready::t1(voice));
    Ok(())
}

/// There is no conversation to hand over yet. Keeps the notes to print.
#[derive(Default)]
struct Loading(Vec<String>);

impl Host for Loading {
    fn talking(&self) -> bool {
        false
    }

    fn restart(&mut self, _linked: bool) -> Result<()> {
        Ok(())
    }

    fn send_event(&mut self, _event: Value) -> Result<()> {
        Ok(())
    }

    fn read(&mut self) -> Result<Option<Value>> {
        Ok(None)
    }

    fn playing(&self) -> bool {
        false
    }

    fn play(&mut self, _pcm: Vec<i16>) {}

    fn silence(&mut self) -> Result<()> {
        Ok(())
    }

    fn show(&mut self, shown: Shown) {
        // A game that waits has no turns.
        if let Shown::Note(text) = shown {
            self.0.push(text);
        }
    }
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

impl Talk for Game {
    fn press(&mut self, runner: &mut impl Runner, _sink: &mut impl Sink) -> Result<bool> {
        // Marks the hold on the runner before any of its audio. The next pass follows at
        // once and silences the reply.
        self.speech_with(Instant::now(), |event| runner.send_event(event))?;
        Ok(false)
    }

    fn take_sent(&mut self, _now: Instant) {
        // The write can take seconds. The wait for speech starts after it.
        self.spoken(Instant::now());
    }

    fn release(&mut self) {
        self.unspoken();
    }
}

impl<S: Sink> Guest<Owner, S> for Game {
    fn tick(
        &mut self,
        runner: &mut Owner,
        sink: &mut S,
        queue: &mut Queue,
        voice: &mut impl Voice,
        console: &mut Console<'_, impl Write>,
    ) -> Result<Floor> {
        let mut desk = Desk {
            runner,
            sink,
            queue,
            shown: Vec::new(),
        };
        if voice.stopped() {
            // Later calls find nothing left to change.
            self.voice_lost();
        }
        let at = Instant::now();
        let pass = self.tick_with(&mut desk, voice.busy()).and_then(|changed| {
            // A press from before the link or during its setup must not reach the game.
            let speech = self.linked() && !changed && !self.configuring();
            if speech {
                voice.tick(self, desk.runner, desk.sink, Instant::now())?;
            }
            Ok((changed, speech))
        });
        let (changed, speech) = match pass {
            Ok(pass) => pass,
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
            (true, true) => {
                console.line("Type in the game. Lines typed here wait until it unlinks. Press Ctrl+C to quit.")?;
                Floor::Game
            }
            (true, false) if speech => Floor::Speech,
            (true, false) => Floor::Game,
            (false, true) => Floor::Back,
            (false, false) => Floor::Free,
        })
    }
}
