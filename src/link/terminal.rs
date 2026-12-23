//! The link's host on macOS and Linux: a modular session, a speaker and the terminal panel.
use super::*;
use crate::{
    audio::{CaptureFrame, Device},
    live::Speaker,
    modular::{Server, Session},
    talk::Panel,
};
use std::sync::{atomic::AtomicBool, mpsc::Receiver};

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
        self.session()?.read()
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

    fn play(&mut self, pcm: Vec<i16>) {
        self.speaker.push(pcm);
    }

    fn finish(&mut self) {
        self.speaker.finish();
    }

    fn silence(&mut self) -> Result<()> {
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
