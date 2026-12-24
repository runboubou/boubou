//! The link's host on macOS and Linux: a modular session, a speaker and the terminal panel.
use super::*;
use crate::{
    audio::{CaptureFrame, Device},
    live::Speaker,
    modular::{Server, Session},
    talk::Panel,
};
use std::{
    sync::{
        atomic::AtomicBool,
        mpsc::{Receiver, RecvTimeoutError, Sender, channel},
    },
    thread::{self, JoinHandle},
};

struct Terminal<'a> {
    talk: Option<(&'a mut Server, &'a mut Session, &'a Receiver<CaptureFrame>)>,
    manual: bool,
    speaker: &'a mut Speaker,
    audio: &'a mut dyn Device,
    panel: &'a mut Panel,
    stopped: &'a AtomicBool,
}

impl Terminal<'_> {
    fn session(&mut self) -> Result<&mut Session> {
        let (_, session, _) = self.talk.as_mut().context("No conversation")?;
        Ok(session)
    }
}

impl Host for Terminal<'_> {
    fn talking(&self) -> bool {
        self.talk.is_some()
    }

    fn restart(&mut self, linked: bool) -> Result<()> {
        let (server, session, captured) = self.talk.as_mut().context("No conversation")?;
        session.restart(server, linked || self.manual, self.stopped, captured)
    }

    fn send_event(&mut self, event: Value) -> Result<()> {
        self.session()?.send_event(event)
    }

    fn read(&mut self) -> Result<Option<Value>> {
        let event = self.session()?.read()?;
        // The app decides what the player gets instead. The runner's message can quote the app.
        if event.as_ref().is_some_and(|event| {
            event["type"] == "response.done" && event["response"]["status"] == "failed"
        }) {
            self.panel.reply_close();
            self.panel
                .notice("The voice runner could not finish a reply for the game.");
        }
        Ok(event)
    }

    fn playing(&self) -> bool {
        self.speaker.playing(self.audio) || self.audio.check_error().is_err()
    }

    fn playback_outcome(&mut self) -> DeliveryStatus {
        if self.audio.take_discarded() {
            DeliveryStatus::Interrupted
        } else {
            DeliveryStatus::Completed
        }
    }

    fn play(&mut self, pcm: Vec<i16>, item: Option<&str>) {
        self.speaker.push(pcm, item);
    }

    fn finish(&mut self) {
        self.speaker.finish();
    }

    fn silence(&mut self) -> Result<Vec<Value>> {
        self.speaker.clear(self.audio, self.panel)
    }

    fn show(&mut self, shown: Shown) {
        match shown {
            Shown::Note(text) => {
                self.panel.reply_close();
                self.panel.reply("Game link", &crate::talk::plain(&text));
                self.panel.reply_done();
            }
            Shown::Input(text) => self.panel.heard(&text),
            Shown::Reply(who, text) => self.panel.reply(&who, &text),
            Shown::ReplyDone => self.panel.reply_close(),
        }
    }
}

/// Answers games on a thread of its own while the model is prepared and loaded. Dropping it ends
/// the answers, so a failed or cancelled start leaves nothing behind.
pub(crate) struct Answering {
    /// The link key that the runner has to start with.
    pub runner_key: String,
    /// Dropping the sender stops the thread, which returns the game. That then gets what is ready.
    thread: Option<(Sender<()>, JoinHandle<Result<Game>>, Ready)>,
}

impl Answering {
    /// `ready` is what the games get once the runner has loaded.
    pub fn start(mailboxes: impl Into<Mailboxes>, ready: Ready) -> Result<Self> {
        let mut game = Game::new(mailboxes, Ready::waiting())?;
        let runner_key = game.runner_key.clone();
        let (sender, stop) = channel();
        let thread = thread::Builder::new()
            .name("loading-link".into())
            .spawn(move || {
                let mut notes = Vec::new();
                loop {
                    notes.extend(game.wait()?);
                    let next = stop.recv_timeout(Duration::from_millis(100));
                    if next != Err(RecvTimeoutError::Timeout) {
                        // The startup checklist had the terminal until now.
                        let shown = notes.into_iter().map(Shown::Note);
                        game.link.out.shown.extend(shown);
                        return Ok(game);
                    }
                }
            })?;
        Ok(Self {
            runner_key,
            thread: Some((sender, thread, ready)),
        })
    }

    /// The runner has loaded. The next tick links a game that has been waiting, on its own epoch.
    pub fn finish(mut self) -> Result<Game> {
        let (stop, thread, ready) = self.thread.take().context("The game link has stopped")?;
        drop(stop);
        let mut game = thread
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))?;
        game.activate(ready);
        Ok(game)
    }
}

impl Drop for Answering {
    fn drop(&mut self) {
        if let Some((stop, thread, _)) = self.thread.take() {
            drop(stop);
            let _ = thread.join();
        }
    }
}

impl Game {
    pub fn speech(&mut self, now: Instant, session: &mut Session) -> Result<()> {
        self.speech_with(now, |event| session.send_event(event))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn tick(
        &mut self,
        talk: Option<(&mut Server, &mut Session, &Receiver<CaptureFrame>)>,
        manual: bool,
        held: bool,
        speaker: &mut Speaker,
        audio: &mut dyn Device,
        panel: &mut Panel,
        stopped: &AtomicBool,
    ) -> Result<bool> {
        let mut terminal = Terminal {
            talk,
            manual,
            speaker,
            audio,
            panel,
            stopped,
        };
        self.tick_with(&mut terminal, held)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live::tests::{DeviceQueue, play};

    #[test]
    fn each_reply_of_a_linked_game_ends_on_the_device() {
        let mut speaker = Speaker::new();
        let mut device = DeviceQueue::default();
        let mut panel = Panel::new(false);
        let mut terminal = Terminal {
            talk: None,
            manual: false,
            speaker: &mut speaker,
            audio: &mut device,
            panel: &mut panel,
            stopped: &AtomicBool::new(false),
        };
        // The runner has to know what was not heard of a stopped one.
        terminal.play(vec![1; 480], Some("said"));
        let heard = terminal.silence().unwrap();
        assert_eq!((&heard[0]["item_id"], heard.len()), (&json!("said"), 1));
        for _ in 0..2 {
            terminal.play(vec![1; 480], None);
            terminal.finish();
        }
        let lines = crate::trace::traced(|| {
            for _ in 0..2 {
                speaker
                    .refill(&mut device, &mut panel, Instant::now())
                    .unwrap();
                play(&mut device, 0);
            }
        });
        let reply = "playback.reply gaps=0 gap_ms=0 longest_ms=0 low_ms=20";
        assert_eq!(lines, ["playback.first ", reply, "playback.first ", reply]);
    }
}
