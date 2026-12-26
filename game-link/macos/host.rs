//! Keep polling every mailbox while a selected game opens its conversation.
use super::{audio::Audio, input::Input};
use crate::{
    DeliveryStatus, Host,
    link::{self, Game, desktop::Waiting},
    owner::MailboxWriter,
};
use anyhow::{Context, Result};
use boubou_runtime::{
    Runtime, check_cancel,
    models::catalog::Selection,
    realtime::{Mode, Session},
    workers::pool::Unavailable,
};
use serde_json::{Value, json};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::Receiver,
    },
    thread,
    time::{Duration, Instant},
};

pub enum Action {
    Start,
    Pause,
    Remove,
    Quit,
}

#[derive(PartialEq, Clone)]
pub enum Status {
    Standby,
    Checking,
    Download(u64, u64),
    WaitingForMemory,
    Paused,
    Ready,
    Loading,
    Connected(String),
    Attention(String),
    Removed,
}

struct Live {
    // Silence local audio before waiting for any blocked model to exit.
    audio: Audio,
    session: Session,
    pcm: Option<Vec<i16>>,
    attached: bool,
}

impl Host for Live {
    fn restart(&mut self, linked: bool) -> Result<()> {
        // A second attachment needs a new session, even if all models match.
        anyhow::ensure!(!linked || !self.attached, "Conversation already attached");
        self.attached = linked;
        Ok(())
    }

    fn send_event(&mut self, event: Value) -> Result<()> {
        self.session.send(event)
    }

    fn read(&mut self) -> Result<Option<Value>> {
        if self.audio.full() {
            return Ok(None);
        }
        let Some(next) = self.session.read()? else {
            return Ok(None);
        };
        self.pcm = next.pcm;
        Ok(Some(next.event))
    }
    fn take_pcm(&mut self) -> Option<Vec<i16>> {
        self.pcm.take()
    }
    fn playing(&self) -> bool {
        self.audio.playing()
    }
    fn playback_outcome(&mut self) -> DeliveryStatus {
        self.audio.outcome()
    }
    fn play(&mut self, pcm: Vec<i16>, item: Option<&str>) {
        self.audio.play(pcm, item)
    }
    fn finish(&mut self) {
        self.audio.finish()
    }
    fn silence(&mut self) -> Result<Vec<Value>> {
        self.audio.silence()
    }
}

impl Live {
    fn poll(&mut self, game: &mut Game, input: &mut Input) -> Result<()> {
        for event in self.audio.check() {
            self.session.send(event)?;
        }
        game.offer_desktop_voice(Input::available);
        game.tick_with(self, input.held())?;
        if self.attached
            && let Some(pcm) = input.poll(game, self)?
        {
            self.session.append(pcm)?;
            self.session
                .send(json!({"type":"input_audio_buffer.commit"}))?;
            game.spoken(Instant::now());
        }
        Ok(())
    }
}

struct Cancel<'a>(&'a AtomicBool);
impl Drop for Cancel<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

pub fn run(
    runtime: &Runtime,
    actions: &Receiver<Action>,
    show: impl Fn(Status) + Sync,
) -> Result<Action> {
    let _owner = MailboxWriter::claim()?.context("Quit the other copy of BouBou and try again.")?;
    let mut mailboxes = link::Mailboxes::new(Vec::new());
    let mut games: Vec<Game> = Vec::new();
    let mut selected: Option<(usize, String)> = None;
    let mut live: Option<Live> = None;
    let mut input = Input::default();
    let mut paused = false;
    let mut failed = false;
    let mut ready = false;
    let mut previous = None;
    let stop = AtomicBool::new(false);
    let waiting_for_memory = AtomicBool::new(false);
    thread::scope(|scope| {
        let _cancel = Cancel(&stop);
        let mut opening: Option<thread::ScopedJoinHandle<'_, Result<Session>>> = None;
        loop {
            for action in actions.try_iter() {
                match action {
                    Action::Quit => return Ok(Action::Quit),
                    Action::Pause if live.is_none() => {
                        stop.store(true, Ordering::Release);
                        paused = true;
                    }
                    Action::Start => {
                        paused = false;
                        failed = false;
                        previous = None;
                    }
                    Action::Remove
                        if live.is_none()
                            && opening.is_none()
                            && selected.is_none()
                            && games.iter().all(|g| g.reserved().is_none()) =>
                    {
                        return Ok(Action::Remove);
                    }
                    _ => (),
                }
            }
            link::desktop::find_games(
                &mut mailboxes,
                &mut games,
                [selected.as_ref().map(|s| s.0), None],
            );
            for (i, game) in games.iter_mut().enumerate() {
                let owns = selected.as_ref().is_some_and(|s| s.0 == i);
                game.waits(if paused {
                    Waiting::Paused
                } else if selected.is_some() && !owns {
                    Waiting::Busy
                } else if failed {
                    Waiting::Failed
                } else if owns && waiting_for_memory.load(Ordering::Acquire) {
                    Waiting::Memory
                } else {
                    Waiting::Loading
                });
                if owns && let Some(session) = &mut live {
                    if session.poll(game, &mut input).is_err() {
                        game.runner_lost(Instant::now());
                        input = Input::default();
                        live = None;
                        failed = true;
                        show(Status::Attention(
                            "The conversation stopped. Try again.".into(),
                        ));
                    }
                } else {
                    game.wait()?;
                }
            }
            if let Some((index, epoch)) = &selected
                && games[*index].reserved() != Some(epoch.as_str())
            {
                stop.store(true, Ordering::Release);
                input = Input::default();
                live = None;
                selected = None;
                failed = false;
            }
            if opening.as_ref().is_some_and(|task| task.is_finished()) {
                let result = opening.take().unwrap().join().expect("session preparation");
                waiting_for_memory.store(false, Ordering::Release);
                if !stop.load(Ordering::Acquire)
                    && let Some((i, _)) = &selected
                {
                    match result {
                        Ok(session) => {
                            games[*i].activate_mac(Input::available);
                            live = Some(Live {
                                session,
                                audio: Audio::default(),
                                pcm: None,
                                attached: false,
                            });
                            ready = true;
                        }
                        Err(_) => {
                            failed = true;
                            show(Status::Attention(
                                "Could not prepare the selected models. Try again.".into(),
                            ));
                        }
                    }
                }
            }
            if selected.is_none() && opening.is_none() && !paused {
                selected = games.iter().enumerate().find_map(|(i, g)| {
                    (g.eligible() && g.selection().is_some())
                        .then(|| (i, g.reserved().unwrap().to_owned()))
                });
            }
            if !failed
                && !paused
                && live.is_none()
                && opening.is_none()
                && let Some((i, _)) = selected
                && games[i].eligible()
                && let Some(models) = games[i].selection()
            {
                stop.store(false, Ordering::Release);
                let (stop, show, waiting) = (&stop, &show, &waiting_for_memory);
                opening = Some(scope.spawn(move || open(runtime, models, stop, waiting, show)));
            }
            if !failed {
                let status = if paused {
                    Status::Paused
                } else if let Some((i, _)) = &selected {
                    if live.is_some() {
                        games[*i]
                            .connected_app()
                            .map_or(Status::Loading, |name| Status::Connected(name.to_owned()))
                    } else if waiting_for_memory.load(Ordering::Acquire) {
                        Status::WaitingForMemory
                    } else {
                        Status::Checking
                    }
                } else if ready {
                    Status::Ready
                } else {
                    Status::Standby
                };
                if previous.as_ref() != Some(&status) {
                    show(status.clone());
                    previous = Some(status);
                }
            }
            thread::sleep(Duration::from_millis(if live.is_some() { 10 } else { 80 }));
        }
    })
}

fn open(
    runtime: &Runtime,
    models: Selection,
    stop: &AtomicBool,
    waiting: &AtomicBool,
    show: &impl Fn(Status),
) -> Result<Session> {
    let reported = std::cell::Cell::new(None);
    let progress = || {
        check_cancel(stop)?;
        let bytes = runtime.download_progress(models);
        if reported.replace(Some(bytes)) != Some(bytes) {
            show(if bytes.0 < bytes.1 {
                Status::Download(bytes.0, bytes.1)
            } else {
                Status::Checking
            });
        }
        Ok(())
    };
    loop {
        check_cancel(stop)?;
        if models.tts.is_some() {
            anyhow::ensure!(Audio::available(), "No audio output device");
        }
        match runtime.open(models, Mode::Game, &progress) {
            Err(error) if matches!(error.downcast_ref(), Some(Unavailable::Capacity)) => {
                waiting.store(true, Ordering::Release);
                for _ in 0..10 {
                    check_cancel(stop)?;
                    thread::sleep(Duration::from_millis(100));
                }
            }
            result => return result,
        }
    }
}
