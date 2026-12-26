use super::*;
use crate::host::turn::queue::Queue;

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
fn the_press_that_opens_the_microphone_also_cuts_the_reply() {
    let mut rig = plain();
    rig.reply();
    rig.press(100);
    assert_eq!(rig.tick(100), Some(Output::Interrupted));
    assert!(rig.mic.cut_first.get());
    assert!(rig.voice.busy());
    assert_eq!(rig.tick(110), None);
    assert_eq!(rig.runner.sent, [crate::gaps::cancel(true)]);
    assert_eq!(rig.mic.opens.get(), 1);

    // It also cuts a finished reply that only the speaker still has.
    let mut rig = plain();
    rig.sink.0.pending = 1;
    rig.press(100);
    assert_eq!(rig.tick(100), Some(Output::Interrupted));
}

/// Counts the presses that reach the talker.
#[derive(Default)]
struct Listener {
    presses: usize,
    releases: usize,
}

impl Talk for Listener {
    fn required_through(
        &mut self,
        _: Option<Instant>,
        _: Instant,
        _: Option<Instant>,
    ) -> Option<Requirement> {
        Some(Requirement::Local)
    }

    fn press(&mut self, _: &mut impl Runner, _: &mut impl Sink) -> Result<bool> {
        self.presses += 1;
        Ok(false)
    }

    fn take_sent(&mut self, _: Instant) {}

    fn release(&mut self) {
        self.releases += 1;
    }
}

#[test]
fn cold_open_rechecks_boundaries_after_clearing() {
    for boundary in 0..6 {
        let mut rig = plain();
        let link = Rc::clone(&rig.link);
        let at = rig.at(100);
        *rig.mic.on_clear.borrow_mut() = Some(Box::new(move || {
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
        let mut talk = Listener::default();
        rig.press(100);
        rig.voice
            .tick(&mut talk, &mut rig.runner, &mut rig.sink, at)
            .unwrap();
        assert_eq!(
            (rig.mic.opens.get(), talk.presses, talk.releases),
            (0, 1, 1),
            "boundary {boundary}"
        );
        rig.voice
            .tick(&mut talk, &mut rig.runner, &mut rig.sink, at)
            .unwrap();
        if boundary == 5 {
            assert_eq!((rig.mic.opens.get(), talk.presses), (1, 2));
        } else {
            assert_eq!((rig.mic.opens.get(), talk.presses), (0, 1));
        }
    }
}

#[test]
fn cold_open_defers_queued_release_until_next_tick() {
    let mut rig = rig(|link, base| {
        assert!(link.send(Key::Edge(Edge::Release(base + ms(120)))));
        Ok(())
    });
    let mut talk = Listener::default();
    rig.press(100);
    let at = rig.at(200);
    rig.voice
        .tick(&mut talk, &mut rig.runner, &mut rig.sink, at)
        .unwrap();
    assert_eq!(
        (rig.mic.opens.get(), talk.presses, talk.releases),
        (1, 1, 0)
    );
    rig.voice
        .tick(&mut talk, &mut rig.runner, &mut rig.sink, at)
        .unwrap();
    assert_eq!((talk.presses, talk.releases), (1, 0));
    let drained = rig.at(230);
    rig.voice
        .tick(&mut talk, &mut rig.runner, &mut rig.sink, drained)
        .unwrap();
    assert_eq!((talk.presses, talk.releases), (1, 1));
}

#[test]
fn each_press_reaches_the_talker_once() {
    let mut rig = plain();
    let mut talk = Listener::default();
    let tick = |rig: &mut Rig, talk: &mut Listener, at| {
        let now = rig.at(at);
        rig.voice
            .tick(talk, &mut rig.runner, &mut rig.sink, now)
            .unwrap()
    };
    // A press that is already over opens nothing. The one after it waits in the same tick.
    rig.press(100);
    rig.release(150);
    rig.press(200);
    tick(&mut rig, &mut talk, 210);
    assert_eq!(talk.presses, 1);
    rig.release(300);
    tick(&mut rig, &mut talk, 310);
    rig.press(400);
    tick(&mut rig, &mut talk, 400);
    assert_eq!(talk.presses, 2);
}

#[test]
fn a_reply_that_the_talker_leaves_playing_stops_before_the_microphone_opens() {
    let mut rig = plain();
    rig.press(100);
    for (at, cleared) in [(99, false), (100, true)] {
        let now = rig.at(at);
        // It ignores the speaker, as a linked game does until its next pass.
        let mut talk = Listener::default();
        rig.voice
            .tick(&mut talk, &mut rig.runner, &mut rig.sink, now)
            .unwrap();
        assert_eq!(rig.mic.cleared.get(), cleared);
    }
    assert!(rig.mic.cut_first.get());
}

#[test]
fn what_a_press_stops_before_the_microphone_opens_counts_as_not_heard() {
    let mut rig = plain();
    rig.sink.0.instant = false;
    // More than the speaker takes at once, of which 100 ms play.
    let mut queue = Queue::default();
    queue.push(vec![1; 10 * 24_000], Some("said"));
    let now = rig.at(0);
    queue.refill(&mut rig.sink, now).unwrap();
    rig.sink.0.pending -= 2_400;
    rig.press(100);
    let now = rig.at(100);
    rig.voice
        .tick(
            &mut Listener::default(),
            &mut rig.runner,
            &mut rig.sink,
            now,
        )
        .unwrap();
    assert_eq!((rig.mic.opens.get(), rig.sink.0.pending), (1, 0));
    // A linked game drops the rest after this tick.
    let heard = queue.clear(&mut rig.sink).unwrap();
    assert_eq!(heard.len(), 1);
    assert_eq!(heard[0]["item_id"], "said");
    assert_eq!(heard[0]["audio_end_ms"], 100);
    assert!(queue.clear(&mut rig.sink).unwrap().is_empty());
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
    rig.reply();
    // A tap that one read of the key saw ends where it began.
    rig.press(100);
    rig.release(100);
    assert_eq!(rig.tick(120), None);
    assert_eq!(rig.mic.opens.get(), 0);
    assert!(!rig.voice.busy() && rig.runner.sent.is_empty());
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
    let mut talk = Listener::default();
    rig.press(100);
    let at = rig.at(100);
    rig.voice
        .tick(&mut talk, &mut rig.runner, &mut rig.sink, at)
        .unwrap();
    assert_eq!(talk.presses, 1);
    rig.through(200);
    let at = rig.at(200);
    rig.voice
        .tick(&mut talk, &mut rig.runner, &mut rig.sink, at)
        .unwrap();
    assert_eq!(talk.presses, 1);
    rig.record(110, 310);
    rig.release(300);
    let at = rig.at(310);
    rig.voice
        .tick(&mut talk, &mut rig.runner, &mut rig.sink, at)
        .unwrap();
    assert_eq!(talk.presses, 1);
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
