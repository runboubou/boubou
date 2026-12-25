//! The game link in `boubou run` and the desktop app. A linked game takes the runner for
//! typed, spoken and tool turns, and its replies play on the console's speaker.

use super::super::log;
use super::super::runner::{Cancelled, Owner};
use super::super::turn::{
    Requirement, Runner, Sink, Talk,
    queue::{Outcome, Queue},
};
use super::{Actions, Approvals, Console, Floor, Guest, Output, Voice, plain};
use crate::shared::link::app::App;
use crate::shared::link::{
    Button, DeliveryStatus, Game, Host, Ready, Shown, desktop::DesktopGroup,
};
use crate::trace::Refusal;
use anyhow::{Context, Result};
use serde_json::Value;
use std::io::Write;
use std::time::{Duration, Instant};

pub(in crate::windows) enum Games<'a> {
    None,
    Single(Box<Game>),
    Desktop {
        group: Box<DesktopGroup>,
        lease: Option<std::path::PathBuf>,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        actions: &'a mut Actions,
        approvals: std::sync::Arc<Approvals>,
    },
}

impl Games<'_> {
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
            // The desktop app asks `Voice::offers` for each conversation instead.
            Self::None | Self::Desktop { .. } => Ok(()),
            Self::Single(game) => hand_over(game.as_mut(), runner, voice),
        }
    }

    pub(in crate::windows) fn selected_lease(&self) -> Option<(&std::path::Path, bool)> {
        match self {
            Self::Desktop { group, .. } => group.selected_lease(),
            _ => None,
        }
    }

    pub(in crate::windows) fn holds(&self) -> bool {
        matches!(self, Self::Desktop { group, .. } if group.holds())
    }

    pub(in crate::windows) fn runner_failed(&mut self, now: Instant) {
        match self {
            Self::None => {}
            Self::Single(game) => game.as_mut().runner_failed(now),
            Self::Desktop { group, .. } => group.runner_failed(now),
        }
    }
}

impl<S: Sink> Guest<Owner, S> for Games<'_> {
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
                lease,
                stop,
                actions,
                approvals,
            } => {
                if stop.load(std::sync::atomic::Ordering::Acquire) {
                    return Ok(Floor::Release);
                }
                if approvals.take_changed() {
                    group.look_again();
                }
                let result = group.poll(|game, selected| {
                    let Some(epoch) = selected else {
                        wait(game, &mut *console.out)?;
                        return Ok(None);
                    };
                    runner.check()?;
                    if !game.linked() {
                        wait(game, &mut *console.out)?;
                        if !game.eligible() {
                            return Ok(Some(Floor::Waiting));
                        }
                        let key = runner
                            .check()?
                            .link_key
                            .as_deref()
                            .context("The T1 runner was started without a game link.")?;
                        game.activate_desktop(epoch, key, |app| voice.offers_first(app));
                    }
                    let floor = tick_game(game, runner, sink, queue, voice, console, true)?;
                    actions.tick(game, runner);
                    Ok(Some(floor))
                })?;
                if stop.load(std::sync::atomic::Ordering::Acquire)
                    || group.selected_lease().map(|(folder, _)| folder) != lease.as_deref()
                    // It ended while it waited for a game. The next one loads it again.
                    || result.is_none() && runner.check().is_err()
                {
                    Ok(Floor::Release)
                } else {
                    if let Some(showing) = &runner.showing {
                        let switch = group.asks_to_talk().and_then(|app| voice.switch(app));
                        showing.tell(group.connected(), switch, sink);
                    }
                    Ok(match result {
                        Some(Floor::Game) => Floor::Game,
                        Some(Floor::Speech) => Floor::Speech,
                        _ => Floor::Waiting,
                    })
                }
            }
        }
    }
}

/// One pass while the runner loads. A game that says hello is told to wait.
pub(in crate::windows) fn wait(game: &mut Game, out: &mut impl Write) -> Result<()> {
    let notes = game.wait()?;
    let mut console = Console { out, open: false };
    for note in notes {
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

struct Desk<'a, S> {
    runner: &'a mut Owner,
    sink: &'a mut S,
    queue: &'a mut Queue,
    desktop: bool,
    /// Printed after the pass, where a closed console can end the run.
    shown: Vec<Shown>,
}

impl<S: Sink> Host for Desk<'_, S> {
    fn talking(&self) -> bool {
        true
    }

    fn restart(&mut self, linked: bool) -> Result<()> {
        if self.desktop && !linked {
            self.runner.disconnect_game_session();
            Ok(())
        } else {
            self.runner.reconnect(Duration::from_secs(15))
        }
    }

    fn send_event(&mut self, event: Value) -> Result<()> {
        self.runner.send_event(event)
    }

    fn read(&mut self) -> Result<Option<Value>> {
        self.runner.read()
    }

    // The console loop replaces a lost speaker after every pass, and drops what it had left.
    fn playing(&self) -> bool {
        !self.queue.idle(&*self.sink).unwrap_or(false) || self.sink.check().is_err()
    }

    fn playback_outcome(&mut self) -> DeliveryStatus {
        match self.queue.outcome() {
            Outcome::Played => DeliveryStatus::Completed,
            Outcome::Cut => DeliveryStatus::Interrupted,
            Outcome::TextOnly => DeliveryStatus::TextOnly,
        }
    }

    fn play(&mut self, pcm: Vec<i16>, item: Option<&str>) {
        self.queue.push(pcm, item);
    }

    fn finish(&mut self) {
        self.queue.finish();
    }

    fn silence(&mut self) -> Result<Vec<Value>> {
        self.queue.clear(&mut *self.sink)
    }

    fn asked(&mut self) {
        log::released(None);
    }

    fn show(&mut self, shown: Shown) {
        self.shown.push(shown);
    }
}

impl Talk for Game {
    fn required_through(
        &mut self,
        _earliest: Option<Instant>,
        _press: Instant,
        _previous: Option<Instant>,
    ) -> Option<Requirement> {
        Some(Requirement::Local)
    }

    fn press(&mut self, runner: &mut impl Runner, _sink: &mut impl Sink) -> Result<bool> {
        // Marks the hold on the runner before any of its audio. `tick_voice` silences the
        // reply after this.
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

    fn talk_until(&self) -> Option<(App<'_>, Button, Instant)> {
        Self::talk_until(self)
    }
}

/// Desktop speech requires a one-use observation from the current game epoch.
pub(super) struct ObservedGame<'a>(pub(super) &'a mut Game);

impl Talk for ObservedGame<'_> {
    fn required_through(
        &mut self,
        earliest: Option<Instant>,
        press: Instant,
        previous: Option<Instant>,
    ) -> Option<Requirement> {
        self.0
            .claim_talk_key(earliest, press, previous)
            .map(Requirement::Observed)
    }

    fn refusal(
        &self,
        earliest: Option<Instant>,
        press: Instant,
        previous: Option<Instant>,
    ) -> Option<Refusal> {
        Some(self.0.key_refusal(earliest, press, previous))
    }

    fn press(&mut self, runner: &mut impl Runner, sink: &mut impl Sink) -> Result<bool> {
        self.0.key_accepted();
        Talk::press(self.0, runner, sink)
    }

    fn opening(&mut self) {
        self.0.mic_opening();
    }

    fn take_sent(&mut self, now: Instant) {
        Talk::take_sent(self.0, now);
    }

    fn release(&mut self) {
        Talk::release(self.0);
    }

    fn talk_until(&self) -> Option<(App<'_>, Button, Instant)> {
        self.0.talk_until()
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
        tick_game(self, runner, sink, queue, voice, console, false)
    }
}

/// One pass of the talk key. A reply that its press stops is gone before the console refills
/// the speaker, which would otherwise play more of it until the next pass.
fn tick_voice<S: Sink>(
    game: &mut Game,
    desk: &mut Desk<'_, S>,
    voice: &mut impl Voice,
    desktop: bool,
) -> Result<()> {
    if desktop {
        voice.tick(
            &mut ObservedGame(game),
            desk.runner,
            desk.sink,
            Instant::now(),
        )?;
        if game.take_key_reset() {
            voice.discard(Instant::now());
            game.unspoken();
        }
    } else {
        voice.tick(game, desk.runner, desk.sink, Instant::now())?;
    }
    game.silence(desk)
}

fn tick_game<S: Sink>(
    game: &mut Game,
    runner: &mut Owner,
    sink: &mut S,
    queue: &mut Queue,
    voice: &mut impl Voice,
    console: &mut Console<'_, impl Write>,
    desktop: bool,
) -> Result<Floor> {
    let mut desk = Desk {
        runner,
        sink,
        queue,
        desktop,
        shown: Vec::new(),
    };
    if desktop {
        game.offer_desktop_voice(|app| voice.offers(app));
    } else if voice.stopped() {
        // Later calls find nothing left to change.
        game.voice_lost();
    }
    let at = Instant::now();
    let grant = voice.grant_until();
    if desktop {
        game.fence_expired_key(at, grant);
    }
    let pass = game.tick_with(&mut desk, voice.busy()).and_then(|changed| {
        if desktop {
            game.check_desktop_key_clock();
            // The previous grant can also expire during mailbox or runner I/O.
            if grant.is_some_and(|until| Instant::now() >= until) {
                game.fence_expired_key(Instant::now(), grant);
            }
            if game.take_key_reset() {
                voice.discard(Instant::now());
                game.unspoken();
            }
        }
        // A press from before the link or during its setup must not reach the game.
        let speech = !changed && game.takes_speech();
        if speech {
            tick_voice(game, &mut desk, voice, desktop)?;
        }
        if desktop {
            game.show_mic(voice.mic(Instant::now()));
        }
        Ok((changed, speech))
    });
    let (changed, speech) = match pass {
        Ok(pass) => pass,
        Err(error) => {
            // The runner has stopped by now, which can take ten seconds. Judge the
            // game's last status by when the pass began, or its messages are held back.
            if !error.is::<Cancelled>() {
                game.runner_failed(at);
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
    Ok(match (game.linked(), changed) {
        (true, true) => {
            console.line(
                "Type in the game. Lines typed here wait until it unlinks. Press Ctrl+C to quit.",
            )?;
            Floor::Game
        }
        (true, false) if speech => Floor::Speech,
        (true, false) => Floor::Game,
        (false, true) => Floor::Back,
        (false, false) => Floor::Free,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::link::DesktopKeyFixture;
    use crate::windows::turn::{FakeSink, Holds, Script, device::only};

    /// Presses once. Like `Lazy`, it clears the speaker but cannot reach the queue, and then opens
    /// the microphone, which takes this long.
    struct Pressed(Duration);

    impl Voice for Pressed {
        fn busy(&self) -> bool {
            true
        }

        fn tick(
            &mut self,
            talk: &mut impl Talk,
            _runner: &mut impl Holds,
            sink: &mut impl Sink,
            _now: Instant,
        ) -> Result<Option<Output>> {
            talk.press(&mut Script::default(), sink)?;
            sink.clear().unwrap();
            std::thread::sleep(self.0);
            Ok(None)
        }

        fn discard(&mut self, _now: Instant) {}
    }

    #[test]
    fn a_refill_after_a_press_plays_nothing_of_the_stopped_reply() {
        for desktop in [false, true] {
            let mut fixture = DesktopKeyFixture::new();
            let mut sink = FakeSink::default();
            let mut queue = Queue::default();
            // More than the speaker takes at once.
            queue.push(vec![1; 10 * 24_000], Some("said"));
            queue.refill(&mut sink, Instant::now()).unwrap();
            let played = sink.played.len();
            assert!(played > 0 && !queue.idle(&sink).unwrap());
            let mut desk = Desk {
                runner: &mut Owner::default(),
                sink: &mut sink,
                queue: &mut queue,
                desktop,
                shown: Vec::new(),
            };
            let mut voice = Pressed(Duration::ZERO);
            tick_voice(&mut fixture.game, &mut desk, &mut voice, desktop).unwrap();
            // The runner learns of it with the next events of the game.
            let mut sent = Vec::new();
            (fixture.game)
                .speech_with(Instant::now(), |event| {
                    sent.push(event);
                    Ok(())
                })
                .unwrap();
            assert_eq!(sent[0]["type"], "conversation.item.truncate");
            assert_eq!(
                (&sent[0]["item_id"], &sent[0]["audio_end_ms"]),
                (&"said".into(), &0.into())
            );
            queue.refill(&mut sink, Instant::now()).unwrap();
            assert_eq!((sink.played.len(), sink.pending), (played, 0));
        }
    }

    /// The burst of https://github.com/runboubou/boubou/issues/1074.
    #[test]
    #[ignore = "needs a sound output"]
    fn a_real_output_is_silent_after_a_press() {
        use crate::windows::playback::{
            Speaker,
            loopback::{Recorder, tone},
        };
        use crate::windows::turn::device::DefaultDevice;

        let recorder = Recorder::open();
        for desktop in [false, true, false, true] {
            let mut fixture = DesktopKeyFixture::new();
            let mut sink = DefaultDevice::new(Speaker::open);
            sink.reopen(Instant::now()).unwrap();
            let mut queue = Queue::default();
            let start = recorder.now();
            // More than the speaker takes at once.
            queue.push(tone(10), Some("said"));
            queue.refill(&mut sink, Instant::now()).unwrap();
            std::thread::sleep(Duration::from_millis(500));

            let mut desk = Desk {
                runner: &mut Owner::default(),
                sink: &mut sink,
                queue: &mut queue,
                desktop,
                shown: Vec::new(),
            };
            let stop = recorder.now();
            let mut voice = Pressed(Duration::from_millis(60));
            tick_voice(&mut fixture.game, &mut desk, &mut voice, desktop).unwrap();
            desk.queue.refill(desk.sink, Instant::now()).unwrap();
            // The runner waits this long for an event. The next pass then silences what plays.
            std::thread::sleep(Duration::from_millis(10));
            fixture.game.silence(&mut desk).unwrap();
            std::thread::sleep(Duration::from_secs(1));
            recorder.stopped(start, stop);
        }
    }

    #[test]
    fn the_receipt_of_a_reply_says_what_became_of_its_audio() {
        let now = Instant::now();
        for (device, lost, status) in [
            (true, false, DeliveryStatus::Completed),
            (true, true, DeliveryStatus::Interrupted),
            (false, false, DeliveryStatus::TextOnly),
        ] {
            let mut sink = only(device.then(FakeSink::default));
            let mut queue = Queue::default();
            queue.push(vec![1; 4_800], Some("said"));
            queue.finish();
            queue.refill(&mut sink, now).unwrap();
            if device {
                assert!(!queue.idle(&sink).unwrap());
                if lost {
                    sink.device().lost = true;
                    queue.refill(&mut sink, now).unwrap();
                } else {
                    sink.device().pending = 0;
                }
            }
            let mut desk = Desk {
                runner: &mut Owner::default(),
                sink: &mut sink,
                queue: &mut queue,
                desktop: true,
                shown: Vec::new(),
            };
            assert!(!desk.playing());
            assert_eq!(desk.playback_outcome(), status);
        }
    }

    #[test]
    fn each_reply_of_a_linked_game_ends_on_the_speaker() {
        let mut sink = FakeSink {
            instant: true,
            ..FakeSink::default()
        };
        let mut queue = Queue::default();
        let mut desk = Desk {
            runner: &mut Owner::default(),
            sink: &mut sink,
            queue: &mut queue,
            desktop: false,
            shown: Vec::new(),
        };
        for _ in 0..2 {
            desk.play(vec![1; 480], None);
            desk.finish();
        }
        let lines = crate::trace::traced(|| {
            for _ in 0..2 {
                queue.refill(&mut sink, Instant::now()).unwrap();
            }
        });
        let reply = "playback.reply gaps=0 gap_ms=0 longest_ms=0 low_ms=20";
        assert_eq!(lines, ["playback.first ", reply, "playback.first ", reply]);
    }
}
