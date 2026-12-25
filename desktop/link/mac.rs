//! The link's host in the Mac app: a modular session, a speaker and the captions.
use super::*;
use crate::{
    audio::Device,
    live::Speaker,
    talk::{Panel, plain},
};
use boubou_runtime::workers::unix::{Server, Session};
use std::sync::atomic::AtomicBool;

struct Mac<'a> {
    talk: Option<(&'a mut Server, &'a mut Session)>,
    manual: bool,
    speaker: &'a mut Speaker,
    audio: &'a mut dyn Device,
    panel: &'a mut Panel,
    stopped: &'a AtomicBool,
}

impl Mac<'_> {
    fn session(&mut self) -> Result<&mut Session> {
        let (_, session) = self.talk.as_mut().context("No conversation")?;
        Ok(session)
    }
}

impl Host for Mac<'_> {
    fn talking(&self) -> bool {
        self.talk.is_some()
    }

    fn restart(&mut self, linked: bool) -> Result<()> {
        let (server, session) = self.talk.as_mut().context("No conversation")?;
        session.restart(server, linked || self.manual, self.stopped)
    }

    fn send_event(&mut self, event: Value) -> Result<()> {
        self.session()?.send_event(event)
    }

    fn read(&mut self) -> Result<Option<Value>> {
        self.session()?.read()
    }

    fn playing(&self) -> bool {
        self.speaker.playing()
    }

    fn playback_outcome(&mut self) -> DeliveryStatus {
        DeliveryStatus::Completed
    }

    fn play(&mut self, pcm: Vec<i16>, item: Option<&str>) {
        self.speaker.push(pcm, item);
    }

    fn finish(&mut self) {}

    fn silence(&mut self) -> Result<Vec<Value>> {
        self.speaker.clear(self.audio)
    }

    fn show(&mut self, shown: Shown) {
        match shown {
            Shown::Note(text) => {
                self.panel.reply_close();
                self.panel.reply("Game link", &plain(&text));
                self.panel.reply_done();
            }
            Shown::Input(text) => self.panel.heard(&text),
            Shown::Reply(who, text) => self.panel.reply(&who, &text),
            Shown::ReplyDone => self.panel.reply_close(),
        }
    }
}

impl Game {
    #[allow(clippy::too_many_arguments)]
    pub fn tick(
        &mut self,
        talk: Option<(&mut Server, &mut Session)>,
        manual: bool,
        held: bool,
        speaker: &mut Speaker,
        audio: &mut dyn Device,
        panel: &mut Panel,
        stopped: &AtomicBool,
    ) -> Result<bool> {
        let mut mac = Mac {
            talk,
            manual,
            speaker,
            audio,
            panel,
            stopped,
        };
        self.tick_with(&mut mac, held)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stopped_reply_tells_the_runner_what_was_not_heard() {
        let mut speaker = Speaker::default();
        let mut panel = Panel::default();
        let mut mac = Mac {
            talk: None,
            manual: false,
            speaker: &mut speaker,
            audio: &mut crate::audio::Captions,
            panel: &mut panel,
            stopped: &AtomicBool::new(false),
        };
        mac.play(vec![1; 480], Some("said"));
        assert!(mac.playing());
        let heard = mac.silence().unwrap();
        assert_eq!((&heard[0]["item_id"], heard.len()), (&json!("said"), 1));
        assert!(!mac.playing());
    }
}
