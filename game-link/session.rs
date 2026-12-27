//! Keep polling every mailbox while a selected game opens its conversation.
#[cfg(not(windows))]
use crate::link::Game;
#[cfg(windows)]
use crate::windows::{Audio, Options, RESERVED};
use crate::{DeliveryStatus, Host, link::desktop::Waiting, owner::MailboxWriter};
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
use crate::{
    link::desktop::DesktopGroup,
    macos::{Audio, Input},
};
use anyhow::{Context, Result};
use boubou_runtime::{
    Runtime, check_cancel,
    models::catalog::Selection,
    realtime::Session,
    workers::{InferenceError, pool::Unavailable},
};
use serde_json::Value;
#[cfg(not(windows))]
use serde_json::json;
use std::{
    sync::{
        Mutex,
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

pub(crate) struct Live {
    // Silence local audio before waiting for any blocked model to exit.
    pub(crate) audio: Audio,
    pub(crate) session: Session,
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

    #[cfg(windows)]
    fn asked(&mut self) {
        crate::host::log::released(None);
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
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    fn poll(&mut self, game: &mut Game, input: &mut Input) -> Result<()> {
        for event in self.audio.check() {
            self.session.send(event)?;
        }
        let direct = game.direct_input();
        game.offer_desktop_voice(|app| direct && Input::available(app));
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
        #[cfg(windows)]
        RESERVED.store(false, Ordering::Release);
    }
}

pub fn run(
    runtime: &Runtime,
    actions: &Receiver<Action>,
    show: impl Fn(Status),
    #[cfg(windows)] options: Options,
) -> Result<Action> {
    let _owner = MailboxWriter::claim()?.context("Quit the other copy of BouBou and try again.")?;
    #[cfg(not(windows))]
    let mut group = DesktopGroup::new(crate::link::Mailboxes::new(Vec::new()), |_| false);
    #[cfg(windows)]
    let mut group = options.group();
    let mut live: Option<Live> = None;
    #[cfg(not(windows))]
    let mut input = Input::default();
    #[cfg(windows)]
    let mut input: Option<crate::windows::Input> = None;
    let mut paused = false;
    let mut failed = None;
    let mut ready = false;
    let mut previous = None;
    let stop = AtomicBool::new(false);
    let preparation = Mutex::new((Waiting::Loading, Status::Checking));
    thread::scope(|scope| {
        let _cancel = Cancel(&stop);
        let mut opening: Option<thread::ScopedJoinHandle<'_, Result<Session>>> = None;
        loop {
            for action in actions.try_iter() {
                match action {
                    Action::Quit => {
                        drop(input);
                        if let Some(session) = &mut live {
                            let _ = session.silence();
                        }
                        group.finish(Duration::from_secs(2));
                        return Ok(Action::Quit);
                    }
                    Action::Pause if live.is_none() => {
                        stop.store(true, Ordering::Release);
                        paused = true;
                    }
                    Action::Start => {
                        paused = false;
                        failed = None;
                        previous = None;
                    }
                    Action::Remove if live.is_none() && opening.is_none() && !group.holds() => {
                        return Ok(Action::Remove);
                    }
                    _ => (),
                }
            }
            #[cfg(windows)]
            if options.approvals_changed() {
                group.look_again();
            }
            let (reason, progress) = preparation.lock().unwrap().clone();
            let waiting = if paused {
                Waiting::Paused
            } else if let Some(failure) = failed {
                failure
            } else {
                reason
            };
            group.poll(waiting, |game| {
                let Some(session) = &mut live else {
                    return game.wait();
                };
                #[cfg(not(windows))]
                let ticked = session.poll(game, &mut input);
                #[cfg(windows)]
                let ticked = input.as_mut().expect("live input").poll(game, session);
                if ticked.is_err() {
                    game.runner_lost(Instant::now());
                    input = Default::default();
                    live = None;
                    failed = Some(Waiting::Failed);
                    show(Status::Attention(
                        "The conversation stopped. Try again.".into(),
                    ));
                }
                Ok(())
            })?;
            #[cfg(windows)]
            {
                RESERVED.store(group.holds(), Ordering::Release);
                if let (Some(input), Some(live)) = (&input, &live) {
                    input.show(&group, &live.audio);
                }
            }
            let mut selected = group.active();
            if selected.is_none() {
                stop.store(true, Ordering::Release);
                input = Default::default();
                live = None;
                failed = None;
            }
            if opening.as_ref().is_some_and(|task| task.is_finished()) {
                let result = opening.take().unwrap().join().expect("session preparation");
                *preparation.lock().unwrap() = (Waiting::Loading, Status::Checking);
                if !stop.load(Ordering::Acquire)
                    && let Some(game) = &mut selected
                {
                    match result {
                        Ok(session) => {
                            let direct = game.direct_input();
                            #[cfg(not(windows))]
                            game.activate(|app| direct && Input::available(app));
                            #[cfg(windows)]
                            {
                                let mut keys = options.input(game)?;
                                game.activate(|app| direct && keys.available(app));
                                input = Some(keys);
                            }
                            live = Some(Live {
                                session,
                                #[cfg(not(windows))]
                                audio: Audio::default(),
                                #[cfg(windows)]
                                audio: Audio::new(game.selection().unwrap().tts.is_some()),
                                pcm: None,
                                attached: false,
                            });
                            ready = true;
                        }
                        Err(error) => {
                            failed = Some(
                                if matches!(
                                    error.downcast_ref(),
                                    Some(InferenceError::MissingFiles)
                                ) {
                                    Waiting::MissingFiles
                                } else {
                                    Waiting::Failed
                                },
                            );
                            let message = if let Some(space) =
                                error.downcast_ref::<boubou_runtime::assets::NoSpace>()
                            {
                                space.to_string()
                            } else if error
                                .downcast_ref::<std::io::Error>()
                                .is_some_and(|e| e.kind() == std::io::ErrorKind::StorageFull)
                            {
                                "Free up disk space, then try again.".into()
                            } else {
                                "Could not prepare the selected models. Try again.".into()
                            };
                            show(Status::Attention(message));
                        }
                    }
                }
            }
            if failed.is_none()
                && !paused
                && live.is_none()
                && opening.is_none()
                && let Some(game) = &selected
                && game.eligible()
                && let Some(models) = game.selection()
            {
                stop.store(false, Ordering::Release);
                let (stop, preparation) = (&stop, &preparation);
                opening = Some(scope.spawn(move || open(runtime, models, stop, preparation)));
            }
            if failed.is_none() {
                let status = if paused {
                    Status::Paused
                } else if let Some(game) = &selected {
                    if live.is_some() {
                        game.connected_app()
                            .map_or(Status::Loading, |name| Status::Connected(name.to_owned()))
                    } else {
                        progress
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
    preparation: &Mutex<(Waiting, Status)>,
) -> Result<Session> {
    // Poll file sizes at the menu's cadence, on the preparation thread.
    // Don't publish a new checking state for an immediately refused retry.
    let refresh = std::cell::Cell::new(Instant::now());
    let progress = || {
        check_cancel(stop)?;
        if Instant::now() >= refresh.get() {
            let (done, total) = runtime.download_progress(models)?;
            let status = if done < total {
                Status::Download(done, total)
            } else {
                Status::Checking
            };
            *preparation.lock().unwrap() = (Waiting::Loading, status);
            refresh.set(Instant::now() + Duration::from_millis(80));
        }
        Ok(())
    };
    loop {
        check_cancel(stop)?;
        #[cfg(windows)]
        let result = runtime.open_game_with_downloads(models, &progress);
        #[cfg(not(windows))]
        let result = {
            if models.tts.is_some() {
                anyhow::ensure!(Audio::available(), "No audio output device");
            }
            runtime.open(models, boubou_runtime::realtime::Mode::Game, &progress)
        };
        let error = match result {
            Ok(session) => return Ok(session),
            Err(error) => error,
        };
        *preparation.lock().unwrap() = match error.downcast_ref::<Unavailable>() {
            Some(Unavailable::Capacity) => (Waiting::Memory, Status::WaitingForMemory),
            Some(Unavailable::Busy) => (Waiting::Busy, Status::Checking),
            None => return Err(error),
        };
        for _ in 0..10 {
            check_cancel(stop)?;
            thread::sleep(Duration::from_millis(100));
        }
        refresh.set(Instant::now() + Duration::from_millis(80));
    }
}
