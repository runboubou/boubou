//! Platform input and playback for the selected game's Rust session.
use super::{
    Approvals, State, VoiceOff, desktop_speech::Speech, desktop_state::Showing, held::Voice, key,
};
use crate::{
    DeliveryStatus,
    host::{
        capture::hold::{PressPermit, next_identity},
        log,
        playback::{PlaybackError, Speaker},
        turn::{
            Holds, Requirement, Runner, Sink, Talk,
            device::DefaultDevice,
            queue::{Outcome, Queue},
        },
    },
    link::{
        Game, Mailboxes,
        app::{App, Button},
        desktop::DesktopGroup,
    },
    session::Live,
    trace::Refusal,
};
use anyhow::{Result, ensure};
use boubou_runtime::realtime::Session;
use serde_json::{Value, json};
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
        self.voice.offers_first(app)
    }

    pub(crate) fn show(&self, group: &DesktopGroup, audio: &Audio) {
        let switch = group
            .asks_to_talk()
            .and_then(|app| self.voice.as_ref()?.switch(app));
        self.showing.tell(group.connected(), switch, &audio.sink);
    }

    pub(crate) fn poll(&mut self, game: &mut Game, live: &mut Live) -> Result<()> {
        live.audio.refill(&live.session)?;
        let voice = &mut self.voice;
        let grant = voice.grant_until();
        game.fence_expired_key(Instant::now(), grant);
        let direct = voice.is_some() && game.direct_input();
        game.offer_desktop_voice(|app| direct && voice.offers(app));
        let changed = game.tick_with(live, voice.busy())?;
        game.check_desktop_key_clock();
        game.fence_expired_key(Instant::now(), grant);
        if game.take_key_reset()
            || changed
            || !game.takes_speech()
            || !direct
            || !game.direct_input()
        {
            voice.discard(Instant::now());
            game.unspoken();
        } else {
            let mut hold = Capture {
                id: self.id,
                permit: &mut self.permit,
                session: &live.session,
            };
            voice.tick(game, &mut hold, &mut live.audio.sink, Instant::now())?;
            if game.take_key_reset() {
                voice.discard(Instant::now());
                game.unspoken();
            }
        }
        game.show_mic(voice.mic(Instant::now()));
        game.silence(live)
    }
}

struct Capture<'a> {
    id: u64,
    permit: &'a mut Option<PressPermit>,
    session: &'a Session,
}

impl Runner for Capture<'_> {
    fn send_event(&mut self, event: Value) -> Result<()> {
        self.session.send(event)
    }
}

impl Holds for Capture<'_> {
    fn session(&self) -> u64 {
        self.id
    }
    fn permit(&mut self) -> &mut Option<PressPermit> {
        self.permit
    }

    fn commit(&mut self, pcm: Vec<i16>) -> Result<()> {
        self.session.append(pcm)?;
        self.session
            .send(json!({"type":"input_audio_buffer.commit"}))
    }
}

impl Talk for Game {
    fn required_through(
        &mut self,
        earliest: Option<Instant>,
        press: Instant,
        previous: Option<Instant>,
    ) -> Option<Requirement> {
        self.claim_talk_key(earliest, press, previous)
            .map(Requirement::Observed)
    }

    fn refusal(
        &self,
        earliest: Option<Instant>,
        press: Instant,
        previous: Option<Instant>,
    ) -> Option<Refusal> {
        Some(self.key_refusal(earliest, press, previous))
    }

    fn press(&mut self, runner: &mut impl Runner, sink: &mut impl Sink) -> Result<bool> {
        self.key_accepted();
        sink.clear().map_err(super::super::turn::playback)?;
        self.speech_with(Instant::now(), |event| runner.send_event(event))?;
        Ok(false)
    }

    fn opening(&mut self) {
        self.mic_opening();
    }
    fn take_sent(&mut self, now: Instant) {
        self.spoken(now);
    }
    fn release(&mut self) {
        self.unspoken();
    }

    fn talk_until(&self) -> Option<(App<'_>, Button, Instant)> {
        Game::talk_until(self)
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

    fn refill(&mut self, session: &Session) -> Result<()> {
        if !self.enabled {
            return Ok(());
        }
        let now = Instant::now();
        let played = self.queue.refill(&mut self.sink, now)?;
        for event in self.queue.take_due() {
            session.send(event)?;
        }
        if played || self.queue.idle(&self.sink)? {
            self.stuck = None;
        } else {
            ensure!(
                now.duration_since(*self.stuck.get_or_insert(now)) < Duration::from_secs(120),
                "Reply playback stopped making progress"
            );
        }
        Ok(())
    }

    pub(crate) fn full(&self) -> bool {
        self.queue.full()
    }
    pub(crate) fn playing(&self) -> bool {
        !self.queue.idle(&self.sink).unwrap_or(false) || self.sink.check().is_err()
    }
    pub(crate) fn outcome(&self) -> DeliveryStatus {
        match self.queue.outcome() {
            Outcome::Played => DeliveryStatus::Completed,
            Outcome::Cut => DeliveryStatus::Interrupted,
            Outcome::TextOnly => DeliveryStatus::TextOnly,
        }
    }
    pub(crate) fn play(&mut self, pcm: Vec<i16>, item: Option<&str>) {
        self.queue.push(pcm, item);
    }
    pub(crate) fn finish(&mut self) {
        if self.enabled {
            self.queue.finish();
        }
    }
    pub(crate) fn silence(&mut self) -> Result<Vec<Value>> {
        self.queue.clear(&mut self.sink)
    }
}

impl Drop for Audio {
    fn drop(&mut self) {
        let _ = self.sink.clear();
        log::released(None);
    }
}
