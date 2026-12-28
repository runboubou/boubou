use super::*;

#[test]
fn no_microphone_opens_before_a_press() {
    let mut rig = plain();
    rig.tick(0);
    // The ends of a press that nobody held.
    rig.release(10);
    rig.send(Key::Edge(Edge::Lost));
    rig.tick(20);
    // A press counts from its own time.
    rig.press(100);
    rig.tick(99);
    assert_eq!(rig.mic.opens.get(), 0);
    assert!(!rig.voice.busy() && !rig.voice.stopped());
    rig.tick(100);
    assert_eq!(rig.mic.opens.get(), 1);
}

#[test]
fn a_press_that_the_game_refuses_opens_nothing() {
    let mut rig = plain();
    rig.runner.refuses = true;
    rig.press(100);
    rig.tick(100);
    rig.through(110);
    rig.tick(110);
    // It is asked about once, and nothing has to end.
    assert_eq!(rig.runner.log, ["refuse"]);
    assert_eq!(rig.mic.opens.get(), 0);
    assert!(!rig.voice.busy() && !rig.voice.stopped());
    rig.release(120);
    // With the microphone open, it closes again.
    rig.runner.refuses = false;
    rig.press(130);
    rig.tick(130);
    rig.record(140, 410);
    rig.release(400);
    rig.tick(410);
    assert!(!rig.mic.closed.get());
    rig.runner.refuses = true;
    rig.press(500);
    rig.tick(500);
    assert!(rig.mic.closed.get() && !rig.voice.busy());
    assert_eq!(rig.runner.recordings.len(), 1);
}

#[test]
fn cold_open_rechecks_boundaries_after_the_press_is_accepted() {
    for boundary in 0..6 {
        let mut rig = plain();
        let link = Rc::clone(&rig.link);
        let at = rig.at(100);
        rig.runner.on_press = Some(Box::new(move || {
            let key = match boundary {
                0 => Key::Edge(Edge::Release(at)),
                1 => Key::Edge(Edge::Lost),
                2 => Key::CheckingRelease(at),
                3 => Key::Away,
                4 => Key::Skipped {
                    at,
                    multiple: false,
                },
                _ => Key::Edge(Edge::Release(at)),
            };
            assert!(link.send(key));
            if boundary == 5 {
                assert!(link.send(Key::StartBounds(Some(at))));
                assert!(link.send(Key::Edge(Edge::Press(at))));
            }
        }));
        rig.press(100);
        rig.tick(100);
        assert_eq!(rig.mic.opens.get(), 0, "boundary {boundary}");
        assert_eq!(rig.runner.log, ["press", "end"], "boundary {boundary}");
        rig.tick(100);
        assert_eq!(rig.mic.opens.get(), usize::from(boundary == 5));
        let after: &[&str] = if boundary == 5 { &["press"] } else { &[] };
        assert_eq!(rig.runner.log[2..], *after);
    }
}

#[test]
fn cold_open_defers_queued_release_until_next_tick() {
    let mut rig = rig(|link, base| {
        assert!(link.send(Key::Edge(Edge::Release(base + ms(120)))));
        Ok(())
    });
    rig.press(100);
    for _ in 0..2 {
        rig.tick(200);
        assert_eq!(rig.mic.opens.get(), 1);
        assert_eq!(rig.runner.log, ["press"]);
    }
    rig.tick(230);
    assert_eq!(rig.runner.log, ["press", "end"]);
}

#[test]
fn each_press_reaches_the_talker_once() {
    let mut rig = plain();
    // Before the microphone opens, which can take long.
    let mic = Rc::clone(&rig.mic);
    rig.runner.on_press = Some(Box::new(move || assert_eq!(mic.opens.get(), 0)));
    // A press that is already over opens nothing. The one after it waits in the same tick.
    rig.press(100);
    rig.release(150);
    rig.press(200);
    rig.tick(210);
    assert_eq!(rig.runner.log, ["press"]);
    rig.release(300);
    rig.tick(310);
    rig.press(400);
    rig.tick(400);
    assert_eq!(rig.runner.log, ["press", "press"]);
}

#[test]
fn the_first_hold_starts_at_the_first_packet() {
    let mut rig = plain();
    rig.press(100);
    rig.tick(100);
    // The first packet comes 420 ms after the press.
    rig.record(520, 910);
    rig.release(900);
    rig.tick(910);
    // The clock's inset trims 17 samples before the release, and none at the start.
    assert_eq!(rig.runner.recordings, [audio(8_320..14_383)]);
    assert!(!rig.voice.busy());
}

#[test]
fn the_first_hold_maps_back_from_a_clock_read_after_the_press() {
    let mut rig = plain();
    // As live: the clocks are read once the microphone is open.
    rig.mic.anchored.set(500);
    rig.press(100);
    rig.tick(100);
    rig.record(520, 910);
    rig.release(900);
    rig.tick(910);
    assert_eq!(rig.runner.recordings, [audio(8_320..14_383)]);
}

#[test]
fn a_slow_open_does_not_lose_the_hold() {
    // The key thread goes on reading the key while the microphone takes 800 ms.
    let mut rig = rig(|link, base| {
        let mut at = base + ms(100);
        let mut gate = Gate::Down {
            press: at,
            last_before: at,
            checking: false,
        };
        while at < base + ms(900) {
            let previous = Some(at);
            at += POLL;
            let sample = Sample {
                eligible: true,
                away: false,
                down: true,
                skipped: 0,
                checking_release: false,
                pending: None,
                up: Up::Unknown,
                before: at,
                after: at,
            };
            assert!(gate.step(sample, previous, &mut |key| link.send(key)));
        }
        Ok(())
    });
    rig.press(100);
    rig.tick(100);
    assert!(rig.voice.busy());
    rig.record(920, 1_410);
    rig.release(1_400);
    rig.tick(1_410);
    assert_eq!(rig.runner.recordings, [audio(14_720..22_383)]);
}

#[test]
fn a_release_before_the_first_packet_sends_nothing() {
    for heard in [true, false] {
        // The key goes up while the microphone opens.
        let mut rig = rig(|link, base| {
            assert!(link.send(Key::Edge(Edge::Release(base + ms(500)))));
            Ok(())
        });
        rig.press(100);
        rig.tick(100);
        assert!(rig.voice.busy());
        if heard {
            rig.record(520, 540);
        }
        rig.tick(540);
        // Without any audio, the hold waits 100 ms for it.
        assert_eq!(rig.voice.busy(), !heard);
        rig.tick(600);
        assert!(!rig.voice.busy() && !rig.voice.stopped());
        assert!(rig.runner.recordings.is_empty());
        assert!(rig.runner.expected.as_ref().unwrap().revoked());
    }
}

#[test]
fn a_tap_never_opens_the_microphone_and_sends_nothing() {
    let mut rig = plain();
    // A tap that one read of the key saw ends where it began.
    rig.press(100);
    rig.release(100);
    rig.tick(120);
    assert_eq!(rig.mic.opens.get(), 0);
    assert!(!rig.voice.busy() && rig.runner.log.is_empty());
    // With the microphone open, one sends nothing either.
    rig.press(130);
    rig.tick(130);
    rig.release(140);
    rig.tick(150);
    rig.tick(250);
    assert!(!rig.voice.busy() && !rig.mic.closed.get());
    rig.record(150, 910);
    rig.hold(600, 900);
    assert_eq!(rig.runner.recordings, [audio(9_617..14_383)]);
    assert_eq!(rig.mic.opens.get(), 1);
}

#[test]
fn disagreement_during_open_does_not_repeat_the_committed_press() {
    let mut rig = rig(|link, base| {
        assert!(link.send(Key::CheckingRelease(base + ms(100))));
        Ok(())
    });
    rig.press(100);
    rig.tick(100);
    rig.through(200);
    rig.tick(200);
    assert_eq!(rig.runner.log, ["press"]);
    rig.record(110, 310);
    rig.release(300);
    rig.tick(310);
    assert_eq!(rig.runner.log, ["press", "sent", "end"]);
    assert_eq!(rig.runner.recordings, [audio(1_760..4_783)]);
    assert!(!rig.voice.busy());
}

#[test]
fn a_second_press_before_the_first_packet_is_kept_too() {
    let mut rig = plain();
    rig.press(100);
    rig.tick(100);
    rig.release(150);
    rig.press(200);
    rig.tick(210);
    rig.record(520, 910);
    rig.release(900);
    rig.tick(910);
    assert_eq!(rig.runner.recordings, [audio(8_320..14_383)]);
}

#[test]
fn only_the_original_live_press_can_start_a_slow_device() {
    use std::{
        sync::{
            atomic::{AtomicUsize, Ordering},
            mpsc,
        },
        thread,
    };

    for interruption in ["none", "release", "away", "discard", "limit"] {
        let base = Instant::now();
        let (link, keys) = link();
        let (ready, complete) = mpsc::channel();
        let mut complete = Some(complete);
        let started = Arc::new(AtomicUsize::new(0));
        let capture = Arc::new(Capture::new(RATE, 1).unwrap());
        let mut lazy = Lazy::new(
            keys,
            || {
                let complete = complete.take();
                let stream = started.clone();
                let capture = capture.clone();
                Ok(Some(Opening::Worker(
                    thread::spawn(move || {
                        if let Some(complete) = complete {
                            complete.recv().unwrap();
                        }
                        let anchor =
                            Anchor::sample(|| (base, StreamInstant::ZERO, base), 1, DEVICE_SLACK)
                                .unwrap();
                        Ok(Microphone {
                            stream,
                            capture,
                            anchor,
                            rate: RATE,
                            source: SOURCE,
                        })
                    }),
                    |stream| {
                        stream.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    },
                )))
            },
            || Some(Ok(())),
        );
        let mut talk = Script::default();
        let at = |ms_| base + ms(ms_);
        let press = |t| {
            assert!(link.send(Key::StartBounds(Some(at(t - 4)))));
            assert!(link.send(Key::Edge(Edge::Press(at(t)))));
        };
        press(100);
        lazy.tick(&mut talk, at(100)).unwrap();
        assert_eq!(lazy.mic(at(100)), Some(false));
        for now in (200..=5600).step_by(100) {
            assert!(link.send(Key::Through(at(now))));
            lazy.tick(&mut talk, at(now)).unwrap();
            assert!(lazy.busy() && !lazy.captures());
        }
        assert_eq!(talk.log, ["press"]);
        let end = if interruption == "limit" { 30100 } else { 5700 };
        match interruption {
            "release" => assert!(link.send(Key::Edge(Edge::Release(at(end))))),
            "away" => assert!(link.send(Key::Away)),
            "discard" => lazy.discard(at(end)),
            _ => assert!(link.send(Key::Through(at(end)))),
        }
        if interruption != "none" {
            lazy.tick(&mut talk, at(end)).unwrap();
            assert!(!lazy.busy());
            assert_eq!(lazy.off(), Some(VoiceOff::Unopened), "{interruption}");
            // A key that goes down while the old driver is still blocked is ineligible.
            press(end + 20);
            lazy.tick(&mut talk, at(end + 25)).unwrap();
            assert_eq!(started.load(Ordering::SeqCst), 0);
        }
        ready.send(()).unwrap();
        let until = Instant::now() + ms(5000);
        while lazy.opening.is_some() {
            lazy.tick(&mut talk, at(end + 40)).unwrap();
            assert!(Instant::now() < until);
            thread::yield_now();
        }
        if interruption != "none" {
            assert!(!lazy.busy() && !lazy.captures(), "{interruption}");
            assert_eq!(started.load(Ordering::SeqCst), 0);
            assert!(talk.expected.is_none());
            assert!(!lazy.stopped());
            assert!(link.send(Key::Edge(Edge::Release(at(end + 70)))));
            press(end + 100);
            lazy.tick(&mut talk, at(end + 100)).unwrap();
            while lazy.opening.is_some() {
                lazy.tick(&mut talk, at(end + 100)).unwrap();
                assert!(Instant::now() < until);
                thread::yield_now();
            }
        }
        assert!(lazy.busy() && lazy.captures());
        assert_eq!(started.load(Ordering::SeqCst), 1);
        for at in (end + 110..end + 410).step_by(10) {
            capture.write(
                &[1000_i16; 160],
                InputStreamTimestamp {
                    capture: StreamInstant::from_millis(at),
                    callback: StreamInstant::from_millis(at + 10),
                },
            );
        }
        assert!(link.send(Key::Edge(Edge::Release(at(end + 400)))));
        lazy.tick(&mut talk, at(end + 410)).unwrap();
        assert_eq!(talk.recordings.len(), 1, "{interruption}");
    }
}
