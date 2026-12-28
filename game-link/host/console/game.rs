//! Platform input and playback for the selected game's Rust session.
use super::{Approvals, State, VoiceOff, desktop_speech::Speech, desktop_state::Showing, key};
use crate::{
    host::{
        capture::hold::{PressPermit, next_identity},
        log,
        playback::{PlaybackError, Speaker},
        turn::{Sink, Talker, device::DefaultDevice, queue::Queue},
    },
    link::{Game, Mailboxes, Playback, app::App, desktop::DesktopGroup},
    session::Live,
};
use anyhow::{Result, ensure};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex, atomic::AtomicBool},
    time::{Duration, Instant},
};

/// Windows setup must not replace the desktop while a game has the mailbox.
pub static RESERVED: AtomicBool = AtomicBool::new(false);

pub struct Options {
    pub game_folders: Vec<PathBuf>,
    pub approvals: Arc<Approvals>,
    pub voice_off: &'static Mutex<Option<VoiceOff>>,
    pub state: &'static Mutex<Option<State>>,
}

impl Options {
    pub(crate) fn group(&self) -> DesktopGroup {
        DesktopGroup::new(
            Mailboxes::new(self.game_folders.clone()),
            key::front::win::running(self.approvals.clone()),
        )
    }

    pub(crate) fn approvals_changed(&self) -> bool {
        self.approvals.take_changed()
    }

    pub(crate) fn input(&self, game: &Game) -> Result<Input> {
        Ok(Input {
            voice: game
                .wants_input()
                .then(|| Speech::start(self.voice_off, self.approvals.clone())),
            showing: Showing::new(self.state),
            id: next_identity()?,
            permit: None,
        })
    }
}

pub(crate) struct Input {
    voice: Option<Speech>,
    showing: Showing,
    id: u64,
    permit: Option<PressPermit>,
}

impl Input {
    pub(crate) fn available(&mut self, app: App) -> bool {
        self.voice
            .as_mut()
            .is_some_and(|voice| voice.offers_first(app))
    }

    pub(crate) fn show(&self, group: &DesktopGroup, audio: &Audio) {
        let switch = group
            .asks_to_talk()
            .and_then(|app| self.voice.as_ref()?.switch(app));
        self.showing.tell(group.connected(), switch, &audio.sink);
    }

    pub(crate) fn poll(&mut self, game: &mut Game, live: &mut Live) -> Result<()> {
        let voice = &mut self.voice;
        let grant = voice.as_ref().and_then(Speech::grant_until);
        game.fence_expired_key(Instant::now(), grant);
        let direct = voice.is_some() && game.direct_input();
        game.offer_desktop_voice(|app| {
            direct && voice.as_mut().is_some_and(|voice| voice.offers(app))
        });
        // Revoke before a parked recording can enter a newly available slot.
        if voice.as_ref().is_some_and(Speech::take_loss) && game.takes_speech() {
            game.revoke_key();
        }
        let changed = game.tick_with(live, voice.as_ref().is_some_and(Speech::busy))?;
        game.check_desktop_key_clock();
        game.fence_expired_key(Instant::now(), grant);
        if game.take_key_reset()
            || changed
            || !game.takes_speech()
            || !direct
            || !game.direct_input()
        {
            if let Some(voice) = voice {
                voice.discard(Instant::now());
            }
            game.unspoken();
        } else if let Some(voice) = voice {
            let mut talker = Talker {
                game,
                host: live,
                id: self.id,
                permit: &mut self.permit,
            };
            voice.tick(&mut talker, Instant::now())?;
            if game.take_key_reset() {
                voice.discard(Instant::now());
                game.unspoken();
            }
        }
        game.show_mic(voice.as_ref().and_then(|voice| voice.mic(Instant::now())));
        Ok(())
    }
}

type Output = DefaultDevice<Speaker, fn() -> Result<Speaker, PlaybackError>>;

pub(crate) struct Audio {
    sink: Output,
    queue: Queue,
    enabled: bool,
    stuck: Option<Instant>,
}

impl Audio {
    pub(crate) fn new(enabled: bool) -> Self {
        Self {
            sink: DefaultDevice::new(Speaker::open),
            queue: Queue::default(),
            enabled,
            stuck: None,
        }
    }

    pub(crate) fn check(&mut self) -> Result<Vec<Playback>> {
        if !self.enabled {
            return Ok(vec![]);
        }
        let now = Instant::now();
        let played = self.queue.refill(&mut self.sink, now)?;
        if played || self.queue.idle(&self.sink)? {
            self.stuck = None;
        } else {
            ensure!(
                now.duration_since(*self.stuck.get_or_insert(now)) < Duration::from_secs(120),
                "Reply playback stopped making progress"
            );
        }
        Ok(self.queue.take_due())
    }

    pub(crate) fn full(&self) -> bool {
        self.queue.full()
    }
    pub(crate) fn playing(&self) -> bool {
        !self.queue.idle(&self.sink).unwrap_or(false) || self.sink.check().is_err()
    }
    pub(crate) fn play(&mut self, item: &str, pcm: Vec<i16>) {
        self.queue.push(item, pcm);
    }
    pub(crate) fn finish(&mut self) {
        if self.enabled {
            self.queue.finish();
        }
    }
    pub(crate) fn silence(&mut self) -> Result<Vec<Playback>> {
        self.queue.clear(&mut self.sink)
    }

    pub(crate) fn capture_after(&self) -> Option<Instant> {
        self.sink.current()?.capture_after()
    }
}

impl Drop for Audio {
    fn drop(&mut self) {
        let _ = self.sink.clear();
        log::released(None);
    }
}
