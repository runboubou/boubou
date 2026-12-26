use super::*;
use crate::host::console::{Floor, Guest, converse};
use crate::host::turn::queue::Queue;

#[test]
fn stalled_clear_cannot_revive_a_grant_or_reopen_the_same_press() {
    for observed in [false, true] {
        for clear_at in [1960, 1999, 2000, 2040] {
            let mut r = rig(&[(1900, 2200), (2300, 2700)], &ALWAYS, |_| Ok(()));
            in_front(&mut r.speech);
            r.status(0);
            r.tick(0);
            if observed {
                r.game.reports = Some(VecDeque::from([r.base + ms(1936)]));
            }
            r.sink.pending = 100;
            r.sink.clear_at = Some(r.base + ms(clear_at));
            r.tick(1960);
            assert_eq!(r.sink.pending, 0);
            let grant = Arc::clone(&r.speech.grant);
            if clear_at < 2000 {
                assert_eq!(r.opens.get(), 1);
                assert!(r.speech.busy());
                assert!(r.runner.expected.is_some());
                assert!(grant.allows(r.base + ms(clear_at) + OPENING - ms(1), || Some(&*PROGRAM)));
                assert!(!grant.allows(r.base + ms(clear_at) + OPENING, || Some(&*PROGRAM)));
                continue;
            }
            assert_eq!(r.opens.get(), 0);
            assert!(r.over());
            assert!(r.runner.expected.is_none());
            assert_eq!(r.sent(), 0);
            assert!(!r.speech.stopped());
            assert_eq!(says(r.menu), None);
            assert!(r.speech.offers(GAME));
            assert!(!grant.allows(r.base + ms(clear_at), || Some(&*PROGRAM)));

            r.status(2044);
            r.clock.set(r.base + ms(2044));
            assert_eq!(
                r.speech
                    .tick(&mut r.game, &mut r.runner, &mut r.sink, r.clock.get())
                    .unwrap(),
                None
            );
            r.keyboard.borrow_mut().read_at(2044);
            assert_eq!(
                r.speech
                    .tick(&mut r.game, &mut r.runner, &mut r.sink, r.clock.get())
                    .unwrap(),
                None
            );
            assert_eq!(r.opens.get(), 0);
            r.tick(2200);
            if observed {
                r.game
                    .reports
                    .as_mut()
                    .unwrap()
                    .push_back(r.base + ms(2336));
            }
            r.tick(2360);
            assert_eq!(r.opens.get(), 1);
            r.record(2370, 2710);
            r.tick(2710);
            assert_eq!(r.sent(), 1);
        }
    }
}

#[cfg(windows)]
#[test]
fn stalled_mailbox_report_does_not_open_a_microphone() {
    use crate::host::console::game::ObservedGame;
    use crate::link::DesktopKeyFixture;

    let mut fixture = DesktopKeyFixture::new();
    let base = fixture.base();
    let mut r = rig_at(base, Arc::default(), &[(100, 480)], &ALWAYS, |_| Ok(()));
    in_front(&mut r.speech);
    r.speech
        .tick(
            &mut ObservedGame(&mut fixture.game),
            &mut r.runner,
            &mut r.sink,
            base,
        )
        .unwrap();
    r.keyboard.borrow_mut().read_until(112);
    r.clock.set(base + ms(112));
    r.speech
        .tick(
            &mut ObservedGame(&mut fixture.game),
            &mut r.runner,
            &mut r.sink,
            base + ms(112),
        )
        .unwrap();
    fixture.key(32, 164);
    r.sink.pending = 4500;
    r.sink.clear_at = Some(fixture.game.talk_until().unwrap().2 + ms(40));
    r.keyboard.borrow_mut().read_until(200);
    r.clock.set(base + ms(200));
    r.speech
        .tick(
            &mut ObservedGame(&mut fixture.game),
            &mut r.runner,
            &mut r.sink,
            base + ms(200),
        )
        .unwrap();
    assert_eq!(r.sink.pending, 0);
    assert_eq!(r.opens.get(), 0);
    assert!(r.runner.expected.is_none());
    assert!(r.runner.recordings.is_empty());
    assert!(!r.speech.stopped());
}

#[cfg(windows)]
#[test]
fn desktop_mailbox_report_admits_only_the_matching_press() {
    use crate::host::console::game::ObservedGame;
    use crate::link::DesktopKeyFixture;

    for (down, report, polls, accepted) in [
        (&[(100, 480)][..], true, &[112, 200, 500][..], true),
        (&[(100, 480)][..], false, &[112, 200, 500][..], false),
        (
            &[(92, 124), (200, 632)][..],
            true,
            &[104, 384, 652][..],
            false,
        ),
    ] {
        let mut fixture = DesktopKeyFixture::new();
        let base = fixture.base();
        let mut r = rig_at(base, Arc::default(), down, &ALWAYS, |_| Ok(()));
        r.sink.pending = 4500;
        in_front(&mut r.speech);
        r.speech
            .tick(
                &mut ObservedGame(&mut fixture.game),
                &mut r.runner,
                &mut r.sink,
                base,
            )
            .unwrap();

        for (index, &at) in polls.iter().enumerate() {
            if index == 1 && report {
                if accepted {
                    fixture.key(32, 164);
                } else {
                    fixture.key(32, 348);
                }
            }
            if index == 2 && accepted {
                r.record(210, 500);
            }
            r.keyboard.borrow_mut().read_until(at);
            r.clock.set(base + ms(at));
            r.speech
                .tick(
                    &mut ObservedGame(&mut fixture.game),
                    &mut r.runner,
                    &mut r.sink,
                    base + ms(at),
                )
                .unwrap();
            if index == 1 && accepted {
                // Told before the open, without another pass of the link.
                fixture.reads_mic(serde_json::json!({"key": 5, "state": "preparing"}));
            }
            assert_eq!(
                r.speech.mic(base),
                (accepted && index == 1).then_some(false)
            );
            let count = |kind: &str| r.runner.sent.iter().filter(|e| e["type"] == kind).count();
            let admitted = accepted && index >= 1;
            assert_eq!(count("response.cancel"), usize::from(admitted));
            assert_eq!(count("boubou.link.hold"), usize::from(admitted));
            assert_eq!(r.opens.get(), usize::from(admitted));
            assert_eq!(r.sink.pending, if admitted { 0 } else { 4500 });
            assert_eq!(r.runner.expected.is_some(), admitted && index < 2);
            assert_eq!(
                r.runner.recordings.len(),
                usize::from(admitted && index == 2)
            );
        }
        r.speech
            .tick(
                &mut ObservedGame(&mut fixture.game),
                &mut r.runner,
                &mut r.sink,
                base + ms(*polls.last().unwrap()),
            )
            .unwrap();
        if accepted {
            assert_eq!(r.runner.recordings[0].len(), 4239);
            assert_eq!(r.runner.recordings.len(), 1);
            assert!(r.runner.expected.is_none());
        }
    }
}

#[cfg(windows)]
#[test]
fn a_press_without_a_game_report_says_so_in_the_trace() {
    use crate::host::console::game::ObservedGame;
    use crate::link::DesktopKeyFixture;

    let mut fixture = DesktopKeyFixture::new();
    let base = fixture.base();
    let mut r = rig_at(base, Arc::default(), &[(100, 480)], &ALWAYS, |_| Ok(()));
    in_front(&mut r.speech);
    let lines = crate::trace::traced(|| {
        for at in [0, 112, 500] {
            r.keyboard.borrow_mut().read_until(at);
            r.clock.set(base + ms(at));
            r.speech
                .tick(
                    &mut ObservedGame(&mut fixture.game),
                    &mut r.runner,
                    &mut r.sink,
                    base + ms(at),
                )
                .unwrap();
        }
    });
    let missed = lines.iter().filter(|line| line.starts_with("key.missed"));
    assert_eq!(
        missed.collect::<Vec<_>>(),
        ["key.missed reason=Ended why=NoReport"]
    );
}

#[test]
fn the_trace_tells_when_the_key_was_closed_to_a_press() {
    let mut r = rig(&[(1_000, 4_000)], &ALWAYS, |_| Ok(()));
    in_front(&mut r.speech);
    let lines = crate::trace::traced(|| {
        r.status(0);
        r.tick(0);
        r.tick(30);
        r.game.until = None;
        for at in (50..5_250).step_by(50) {
            r.tick(at);
        }
        r.status(5_250);
        r.tick(5_250);
        r.tick(5_300);
    });
    assert_eq!(lines, ["key.opened ", "key.closed ", "key.opened "]);
    assert_eq!(r.opens.get(), 0);
}

#[test]
fn raw_disagreement_requires_a_fresh_desktop_press() {
    struct RawKey {
        reports: Rc<RefCell<VecDeque<Report>>>,
        held: Rc<Cell<bool>>,
    }
    impl raw::Keyboard for RawKey {
        fn start(&mut self, _button: Button) -> bool {
            true
        }
        fn stop(&mut self) -> bool {
            true
        }
        fn held(&self) -> bool {
            self.held.get()
        }
        fn take(&mut self) -> Option<raw::Message> {
            self.reports.borrow_mut().pop_front().map(Into::into)
        }
    }

    let mut rig = rig(&[], &ALWAYS, |_| Ok(()));
    rig.status(0);
    rig.tick(0);
    let (link, grant) = rig.keyboard.borrow().started.clone().unwrap();
    let reports = Rc::new(RefCell::new(VecDeque::new()));
    let held = Rc::new(Cell::new(false));
    let mut reader = Reader::new(RawKey {
        reports: Rc::clone(&reports),
        held: Rc::clone(&held),
    });
    let mut gate = Gate::new();
    let mut previous = None;
    let base = rig.base;
    let mut read = |at, report| {
        if let Some(report) = report {
            reports.borrow_mut().push_back(report);
        }
        let now = base + ms(at);
        let sample = reader
            .read(&mut || grant.button(now, || Some(&*PROGRAM)))
            .unwrap();
        let sample = Sample {
            before: now,
            after: now,
            ..sample
        };
        assert!(gate.step(sample, previous, &mut |key| link.send(key)));
        previous = Some(now);
    };
    read(4, None);
    read(8, None);
    held.set(true);
    read(100, Some(Report::Down));
    read(104, None);
    held.set(false);
    read(108, None);
    rig.speech
        .tick(
            &mut rig.game,
            &mut rig.runner,
            &mut rig.sink,
            rig.base + ms(108),
        )
        .unwrap();
    assert_eq!(rig.opens.get(), 0);
    assert!(!rig.game.open);
    held.set(true);
    read(112, None);
    rig.speech
        .tick(
            &mut rig.game,
            &mut rig.runner,
            &mut rig.sink,
            rig.base + ms(112),
        )
        .unwrap();
    assert_eq!(rig.opens.get(), 0);
    assert!(!rig.game.open);
    held.set(false);
    read(116, Some(Report::Up));
    held.set(true);
    read(120, Some(Report::Down));
    rig.clock.set(rig.base + ms(120));
    rig.speech
        .tick(
            &mut rig.game,
            &mut rig.runner,
            &mut rig.sink,
            rig.base + ms(120),
        )
        .unwrap();
    assert_eq!(rig.opens.get(), 1);
    assert!(rig.game.open);
}

#[test]
fn only_a_press_in_the_linked_game_opens_the_microphone() {
    let down = [(100, 200), (300, 400), (500, 600)];
    let mut rig = rig(&down, &[(0, 250), (450, 900)], |_| Ok(()));
    // Pressed before the game takes held speech, and still down when it does.
    rig.tick(0);
    rig.tick(150);
    rig.status(160);
    rig.tick(160);
    rig.tick(210);
    // Pressed in another window.
    rig.tick(410);
    assert_eq!(rig.opens.get(), 0);
    rig.tick(510);
    assert_eq!(rig.opens.get(), 1);
}

#[test]
fn a_slow_microphone_keeps_the_first_hold() {
    // It takes three seconds, and the status before it counts for two.
    let mut rig = pressed(&[(100, 3_600)], &ALWAYS, 3_100);
    assert!(rig.speech.busy() && rig.game.open);
    // The key is read a few times more before this pass, the first with a newer status.
    rig.status(3_120);
    rig.tick(3_120);
    assert!(rig.speech.busy() && rig.game.open);
    rig.record(3_120, 3_610);
    rig.tick(3_610);
    assert_eq!(rig.sent(), 1);
    assert!(rig.over());
}

#[test]
fn leaving_the_game_while_the_microphone_opens_ends_the_hold() {
    // The player is back before the microphone is open, with the key still down.
    let front = [(0, 1_000), (2_000, 9_000)];
    let mut rig = pressed(&[(100, 3_600), (3_700, 4_100)], &front, 3_100);
    rig.status(3_120);
    rig.tick(3_120);
    assert!(rig.over());
    rig.record(3_100, 3_610);
    rig.tick(3_610);
    assert_eq!(rig.sent(), 0);
    // A fresh press talks.
    rig.record(3_610, 4_110);
    rig.tick(3_710);
    rig.tick(4_110);
    assert_eq!(rig.sent(), 1);
}

#[test]
fn a_pause_seen_after_the_microphone_opened_sends_nothing() {
    let mut rig = pressed(&[(100, 3_600), (3_700, 4_100)], &ALWAYS, 3_100);
    assert!(rig.speech.busy() && rig.game.open);
    rig.record(3_100, 3_610);
    // The key has just gone up, and this pass reads that the game is paused.
    rig.game.until = None;
    rig.tick(3_610);
    assert!(rig.over());
    rig.status(3_620);
    rig.tick(3_620);
    assert_eq!(rig.sent(), 0);
    // A fresh press talks.
    rig.record(3_610, 4_110);
    rig.tick(3_710);
    rig.tick(4_110);
    assert_eq!(rig.sent(), 1);
}

#[test]
fn a_microphone_that_takes_too_long_loses_the_hold() {
    let mut rig = pressed(&[(100, 90_000)], &ALWAYS, 60_000);
    rig.tick(60_000);
    assert!(rig.over());
}

/// A game link that takes `steps` in turn and runs the voice on `Speech`. The second part of a
/// step is whether the game lets the player talk.
struct Steps {
    steps: VecDeque<(Floor, bool)>,
    grant: Arc<Grant>,
    /// Whether the talk key counted before each step.
    counted: Vec<bool>,
}

impl<R: Holds, S: Sink> Guest<R, S> for Steps {
    fn tick(
        &mut self,
        runner: &mut R,
        sink: &mut S,
        _: &mut Queue,
        voice: &mut impl Voice,
    ) -> Result<Floor> {
        let now = Instant::now();
        self.counted
            .push(self.grant.allows(now, || Some(&*PROGRAM)));
        let (floor, talks) = self.steps.pop_front().unwrap();
        if matches!(floor, Floor::Speech) {
            let mut game = Linked {
                app: None,
                until: talks.then_some(now + ms(60_000)),
                open: false,
                reports: None,
            };
            voice.tick(&mut game, runner, sink, now)?;
        }
        Ok(floor)
    }
}

#[test]
fn the_talk_key_counts_only_while_the_game_takes_held_speech() {
    let mut rig = rig(&[], &ALWAYS, |_| Ok(()));
    let (_, grant) = rig.keyboard.borrow().started.clone().unwrap();
    let talks = (Floor::Speech, true);
    let steps = [
        talks,
        // Linked, but paused or silent, or it has not read that voice is available.
        (Floor::Speech, false),
        talks,
        // It has just linked, or its session is being set up.
        (Floor::Game, true),
        talks,
        // It is no longer linked.
        (Floor::Waiting, true),
        talks,
        // Another game is selected, or BouBou quits.
        (Floor::Release, true),
    ];
    let mut link = Steps {
        steps: steps.into(),
        grant: Arc::clone(&grant),
        counted: Vec::new(),
    };
    converse(
        &mut link,
        &mut rig.runner,
        &mut rig.sink,
        &mut rig.speech,
        Instant::now,
    )
    .unwrap();
    let (t, f) = (true, false);
    assert_eq!(link.counted, [f, t, f, t, f, t, f, t]);
    assert!(!grant.allows(Instant::now(), || Some(&*PROGRAM)));
}

#[test]
fn an_interruption_closes_the_microphone_and_a_fresh_press_opens_it_again() {
    // The game, the opener and an open microphone hold its audio.
    let open = |rig: &Rig| Arc::strong_count(&rig.capture) == 3;
    // Between holds, the player uses another window from 500 to 700.
    let down = [(100, 400), (800, 1_100), (1_300, 1_600)];
    let mut rig = pressed(&down, &[(0, 500), (700, 9_000)], 110);
    rig.record(110, 410);
    rig.tick(410);
    assert!(open(&rig) && rig.sent() == 1);
    rig.tick(510);
    assert!(!open(&rig) && rig.over() && !rig.speech.stopped());
    // Being back is not enough.
    rig.tick(790);
    assert!(!open(&rig) && rig.opens.get() == 1);
    rig.tick(810);
    assert!(open(&rig) && rig.opens.get() == 2);
    // The test's microphones share one buffer, so this one starts before the press.
    rig.record(790, 1_110);
    rig.tick(1_110);
    assert_eq!(rig.sent(), 2);
    // The game pauses, and says so.
    rig.game.until = None;
    rig.tick(1_150);
    assert!(!open(&rig) && !rig.speech.stopped());
    rig.status(1_200);
    rig.tick(1_200);
    rig.tick(1_290);
    assert!(!open(&rig));
    rig.tick(1_310);
    assert!(open(&rig) && rig.opens.get() == 3);
    assert_eq!(says(rig.menu), None);
}
