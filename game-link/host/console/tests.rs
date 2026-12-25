use super::held::{Edge, Held, Scripted};
use super::*;
use crate::host::capture::hold::Hold;
use crate::host::turn::device::{DefaultDevice, LOOK, only};
use crate::host::turn::{Conversation, FakeSink, Holds, Script};
use anyhow::bail;
use cpal::{SampleFormat, SupportedBufferSize, SupportedStreamConfig};
use serde_json::{Value, json};
use std::cell::Cell;
use std::collections::VecDeque;
use std::sync::mpsc;

const SOURCE: u64 = 7;

fn ms(value: u64) -> Duration {
    Duration::from_millis(value)
}

fn instant() -> FakeSink {
    FakeSink {
        instant: true,
        ..FakeSink::default()
    }
}

/// A link that follows a script, then releases the runner. Its first linked pass stops the
/// speaker, as a handover does, and queues `pcm`.
struct Visit {
    steps: VecDeque<Result<Floor, &'static str>>,
    pcm: Option<Vec<i16>>,
}

impl Visit {
    fn new(steps: impl IntoIterator<Item = Floor>, pcm: &[i16]) -> Self {
        Self {
            steps: steps.into_iter().map(Ok).collect(),
            pcm: Some(pcm.to_vec()),
        }
    }
}

impl<R, S: Sink> Guest<R, S> for Visit {
    fn tick(
        &mut self,
        _: &mut R,
        sink: &mut S,
        queue: &mut Queue,
        _: &mut impl Voice,
    ) -> Result<Floor> {
        let floor = self
            .steps
            .pop_front()
            .unwrap_or(Ok(Floor::Release))
            .map_err(anyhow::Error::msg)?;
        if matches!(floor, Floor::Game)
            && let Some(pcm) = self.pcm.take()
        {
            queue.clear(sink)?;
            queue.push(pcm, None);
            queue.finish();
        }
        Ok(floor)
    }
}

/// Runs until `guest` fails or releases the runner, with a clock that advances by `step` on
/// every reading.
fn visited(mut guest: Visit, sink: &mut impl Sink, step: Duration) -> Result<()> {
    let mut at = Instant::now();
    converse(
        &mut guest,
        &mut Script::default(),
        sink,
        &mut None::<Held<Scripted>>,
        || {
            at += step;
            at
        },
    )
}

/// A linked game whose every pass is `F`.
struct Passes<F>(F);

impl<R, S, F: FnMut(&mut S, &mut Queue) -> Result<Floor>> Guest<R, S> for Passes<F> {
    fn tick(
        &mut self,
        _: &mut R,
        sink: &mut S,
        queue: &mut Queue,
        _: &mut impl Voice,
    ) -> Result<Floor> {
        (self.0)(sink, queue)
    }
}

/// Runs a linked game on `sink` until `pass` returns none, with a clock that stands still.
/// Returns what the runner was sent.
fn linked<S: Sink>(
    sink: &mut S,
    mut pass: impl FnMut(&mut S, &mut Queue) -> Option<()>,
) -> Vec<Value> {
    let mut runner = Script::default();
    let at = Instant::now();
    converse(
        &mut Passes(|sink: &mut S, queue: &mut Queue| {
            Ok(pass(sink, queue).map_or(Floor::Release, |()| Floor::Game))
        }),
        &mut runner,
        sink,
        &mut None::<Held<Scripted>>,
        || at,
    )
    .unwrap();
    runner.sent
}

/// A link that follows `steps`, then releases the runner. It runs the talk key on `Speech`.
struct Keyed<'a> {
    steps: VecDeque<Floor>,
    talk: Conversation,
    clock: &'a Cell<Instant>,
}

impl<R: Holds, S: Sink> Guest<R, S> for Keyed<'_> {
    fn tick(
        &mut self,
        runner: &mut R,
        sink: &mut S,
        _: &mut Queue,
        voice: &mut impl Voice,
    ) -> Result<Floor> {
        let floor = self.steps.pop_front().unwrap_or(Floor::Release);
        if matches!(floor, Floor::Speech) {
            voice.tick(&mut self.talk, runner, sink, self.clock.get())?;
        }
        Ok(floor)
    }
}

/// Runs `steps` 10 milliseconds apart from `base`. Returns what the runner got.
fn keyed(steps: impl IntoIterator<Item = Floor>, voice: &mut impl Voice, base: Instant) -> Script {
    let clock = Cell::new(base);
    let mut runner = Script::default();
    let mut guest = Keyed {
        steps: steps.into_iter().collect(),
        talk: Conversation::new(base),
        clock: &clock,
    };
    converse(&mut guest, &mut runner, &mut instant(), voice, || {
        clock.set(clock.get() + ms(10));
        clock.get()
    })
    .unwrap();
    runner
}

/// Nonzero 16 kHz samples between these milliseconds.
fn spoken(from: u64, to: u64) -> Vec<i16> {
    let n = ((to - from) * 16) as usize;
    (0..n).map(|i| (i % 200) as i16 + 1).collect()
}

/// The key is pressed and released at these milliseconds. Speech is captured during the last hold.
fn hands(base: Instant, holds: &[(u64, u64)]) -> Held<Scripted> {
    let mut hands = Scripted::new(base);
    for &(press, release) in holds {
        hands.edges.push_back(Edge::Press(base + ms(press)));
        hands.edges.push_back(Edge::Release(base + ms(release)));
    }
    let &(press, release) = holds.last().unwrap();
    hands.capture(ms(press), &spoken(press, release), 320);
    let config =
        SupportedStreamConfig::new(1, 16_000, SupportedBufferSize::Unknown, SampleFormat::I16);
    Held::new(hands, Hold::new(SOURCE, &config).unwrap(), SOURCE)
}

#[test]
fn a_hold_lasts_only_while_the_game_takes_speech() {
    let base = Instant::now();
    let runner = keyed([Floor::Speech; 40], &mut hands(base, &[(0, 200)]), base);
    assert_eq!(runner.recordings, [spoken(0, 200)]);

    // One pass without speech, before the press is seen or during its hold. The key stays down.
    for pause in [Floor::Game, Floor::Waiting] {
        for before in [0, 5] {
            let steps = std::iter::repeat_n(Floor::Speech, before)
                .chain([pause])
                .chain([Floor::Speech; 40]);
            let mut voice = hands(base, &[(0, 200)]);
            let runner = keyed(steps, &mut voice, base);
            assert!(runner.recordings.is_empty());
            assert_eq!(runner.expected.is_some(), before > 0);
            assert!(runner.expected.is_none_or(|permit| permit.revoked()));
            assert!(!voice.busy());
        }
    }
}

#[test]
fn the_talk_key_does_nothing_while_a_game_sets_up() {
    let base = Instant::now();
    let steps = [Floor::Game; 30].into_iter().chain([Floor::Speech; 40]);
    let mut voice = hands(base, &[(0, 100), (150, 250), (400, 600)]);
    let runner = keyed(steps, &mut voice, base);
    assert_eq!(runner.recordings, [spoken(400, 600)]);
    assert!(runner.sent.is_empty());
}

#[test]
fn a_runner_error_ends_the_run_unchanged_and_reports_the_reply_it_cut_off() {
    let mut speech = Some(vec![1; 2_880]);
    let mut guest = Passes(|_: &mut FakeSink, queue: &mut Queue| {
        let Some(pcm) = speech.take() else {
            bail!("The T1 runner stopped.");
        };
        queue.push(pcm, None);
        Ok(Floor::Game)
    });
    let mut sink = instant();
    let lines = crate::trace::traced(|| {
        let error = converse(
            &mut guest,
            &mut Script::default(),
            &mut sink,
            &mut None::<Held<Scripted>>,
            Instant::now,
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "The T1 runner stopped.");
    });
    assert_eq!(sink.played, [1; 2_880]);
    let last = lines.last().unwrap();
    assert!(last.starts_with("playback.reply gaps=0 "), "{lines:?}");
}

#[test]
fn a_games_speech_is_bounded_and_a_stuck_speaker_ends_the_run() {
    use super::desktop_trouble::Trouble;

    let run = |sink: &mut FakeSink, pcm: Option<Vec<i16>>| {
        let mut guest = Visit {
            steps: (0..200).map(|_| Ok(Floor::Game)).collect(),
            pcm,
        };
        guest.steps.push_back(Err("end"));
        let error = visited(guest, sink, ms(1_000)).unwrap_err();
        (error.to_string(), Trouble::from(error))
    };
    let mut stuck = FakeSink::default();
    let (text, trouble) = run(&mut stuck, Some(vec![1; 5_000]));
    assert_eq!(
        text,
        "Reply playback stopped making progress. Check the output device and restart."
    );
    // A stall can also follow sleep, so the desktop does not blame the sound output.
    assert_eq!(trouble, Trouble::Failed);
    assert_eq!(stuck.writes, [2_400, 2_400, 200]);
    // Silence is no stall.
    assert_eq!(run(&mut FakeSink::default(), None).0, "end");
}

#[test]
fn a_linked_game_goes_on_when_the_sound_output_changes_during_a_reply() {
    let mut sink = DefaultDevice::new(|| Ok(FakeSink::default()));
    sink.reopen(Instant::now() - LOOK).unwrap();
    let (began, mut step) = (Instant::now(), 0);
    let sent = linked(&mut sink, |sink, queue| {
        step += 1;
        match step {
            1 => queue.push(vec![1; 4_800], Some("a")),
            2 => {
                sink.device().pending -= 2_400;
                sink.device().lost = true;
            }
            // Until the new device is there.
            _ if !sink.available() => {
                assert!(began.elapsed() < Duration::from_secs(10), "no new device");
                step = 2;
            }
            3 => queue.push(vec![1; 4_800], Some("a")),
            4 => queue.finish(),
            5 => {
                assert!(sink.device().played.is_empty());
                queue.push(vec![2; 4_800], Some("b"));
                queue.finish();
            }
            6 => assert_eq!(sink.device().played, [2; 4_800]),
            _ => return None,
        }
        Some(())
    });
    let heard = json!({"type":"conversation.item.truncate","event_id":crate::gaps::HEARD,
        "item_id":"a","content_index":0,"audio_end_ms":100});
    assert_eq!(sent, [heard]);
}

#[test]
fn a_linked_game_goes_on_when_the_only_sound_output_is_lost_and_later_comes_back() {
    let mut sink = only(Some(FakeSink::default()));
    sink.device().lost = true;
    let mut quiet = 0;
    let sent = linked(&mut sink, |sink, queue| {
        quiet += 1;
        queue.push(vec![1; 4_800], Some("a"));
        queue.finish();
        match quiet {
            0..50 => {}
            // Something else found it.
            50 => *sink = only(Some(FakeSink::default())),
            _ => return None,
        }
        Some(())
    });
    // The first reply was lost with the device. Nobody expected to hear the others.
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["audio_end_ms"], 0);
    assert!(!sink.device().played.is_empty());
}

#[test]
fn a_games_speech_without_a_speaker_neither_stalls_nor_ends_the_run() {
    // 200 passes a second apart outlast the stall bound.
    let guest = Visit::new([Floor::Game; 200], &[1; 5_000]);
    visited(guest, &mut only(None), ms(1_000)).unwrap();
}

#[test]
fn each_link_of_the_desktop_takes_the_output_that_is_the_default_then() {
    // The output changed, or the first one was connected, while no game was linked.
    for lost in [true, false] {
        let mut sink = DefaultDevice::new(|| Ok(FakeSink::default()));
        if lost {
            sink.reopen(Instant::now()).unwrap();
            sink.device().lost = true;
        }
        let guest = Visit::new([Floor::Waiting, Floor::Game], &[1; 100]);
        visited(guest, &mut sink, ms(10)).unwrap();
        assert_eq!(sink.device().played, [1; 100]);
    }
    let mut sink = only(Some(FakeSink::default()));
    let guest = Visit::new([Floor::Game, Floor::Waiting], &[]);
    visited(guest, &mut sink, ms(10)).unwrap();
    assert!(!sink.available(), "closed while no game is linked");
}

/// No game would hear of the failure, and none has to wait for the person to try again.
#[cfg(windows)]
#[test]
fn a_runner_that_ended_while_no_game_was_linked_is_released() {
    use crate::link::desktop::DesktopGroup;
    use std::sync::Mutex;

    static OFF: AtomicBool = AtomicBool::new(false);
    static MENU: Mutex<Option<Status>> = Mutex::new(None);
    let mut games = game::Games::Desktop {
        group: Box::new(DesktopGroup::new(Vec::new(), |_| true)),
        lease: None,
        stop: Default::default(),
        actions: &mut Actions::new(Default::default(), &OFF, &OFF, &MENU),
        approvals: Default::default(),
    };
    converse(
        &mut games,
        &mut crate::host::runner::Owner::default(),
        &mut instant(),
        &mut None::<Held<Scripted>>,
        Instant::now,
    )
    .unwrap();
}

#[test]
fn a_release_clears_audio_and_sends_nothing() {
    let mut runner = Script::default();
    let mut sink = FakeSink::default();
    converse(
        &mut Visit::new([Floor::Game], &[1; 100]),
        &mut runner,
        &mut sink,
        &mut None::<Held<Scripted>>,
        Instant::now,
    )
    .unwrap();
    assert_eq!((sink.played.len(), sink.pending), (100, 0));
    assert!(runner.sent.is_empty());
}

#[test]
fn desktop_start_watch_cancels_only_its_attempt_and_joins_before_successor() {
    use super::desktop_lifecycle::{Action, Lifecycle};
    use std::path::Path;
    use std::sync::atomic::AtomicUsize;

    for quit in [false, true] {
        let tray = AtomicBool::new(false);
        let cancel = AtomicBool::new(false);
        let ticks = AtomicUsize::new(0);
        let mut lifecycle = Lifecycle::default();
        let a = Path::new("a");
        let b = Path::new("b");
        assert!(matches!(
            lifecycle.observe(Some(a), true, false),
            Some(Action::Start { attempt: 1, .. })
        ));
        let (ready, worker_ready) = mpsc::sync_channel(0);
        let worker_cancel = &cancel;
        beside(
            &cancel,
            || {
                let step = ticks.fetch_add(1, Ordering::Relaxed);
                if step == 0 {
                    lifecycle.watch(Some(a), false, false, &cancel);
                    assert!(!cancel.load(Ordering::Acquire));
                    lifecycle.watch(Some(a), true, false, &cancel);
                    assert!(!cancel.load(Ordering::Acquire));
                    ready.send(()).unwrap();
                } else {
                    if quit {
                        tray.store(true, Ordering::Release);
                    }
                    lifecycle.watch(None, false, tray.load(Ordering::Acquire), &cancel);
                }
                Ok(())
            },
            move || {
                worker_ready.recv_timeout(Duration::from_secs(2)).unwrap();
                let deadline = Instant::now() + Duration::from_secs(2);
                while !worker_cancel.load(Ordering::Acquire) {
                    assert!(Instant::now() < deadline, "attempt was not cancelled");
                    thread::yield_now();
                }
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(tray.load(Ordering::Acquire), quit);
        lifecycle.completed(1, Ok(()));
        assert_eq!(lifecycle.observe(Some(b), true, false), None);
        lifecycle.stopped(1);
        let next = lifecycle.observe(Some(b), true, false);
        if quit {
            assert_eq!(next, None);
        } else {
            assert!(matches!(next, Some(Action::Start { attempt: 2, .. })));
        }
    }
}

#[test]
fn games_are_answered_while_the_runner_loads_and_a_failed_answer_stops_it() {
    use std::sync::atomic::AtomicUsize;

    let (stop, ticks) = (AtomicBool::new(false), AtomicUsize::new(0));
    let error = beside(
        &stop,
        || {
            ticks.fetch_add(1, Ordering::Relaxed);
            Ok(())
        },
        || {
            while ticks.load(Ordering::Relaxed) < 2 {
                thread::sleep(ms(1));
            }
            bail!("load failed")
        },
    )
    .unwrap_err();
    assert_eq!(error.to_string(), "load failed");
    assert!(!stop.load(Ordering::Acquire));

    let error = beside(
        &stop,
        || bail!("closed"),
        || {
            while !stop.load(Ordering::Acquire) {
                thread::sleep(ms(1));
            }
            bail!("cancelled")
        },
    )
    .unwrap_err();
    assert_eq!(error.to_string(), "closed");
}
