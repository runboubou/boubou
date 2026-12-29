use super::*;
use crate::trace;

#[test]
fn a_closed_microphone_opens_only_once_the_press_may_talk() {
    let mut rig = plain();
    let mut talk = Reports::default();
    rig.press(100);
    for at in [100, 500, 1_099] {
        rig.tick_with(&mut talk, at);
        assert_eq!(rig.mic.opens.get(), 0);
        assert!(!rig.voice.busy() && talk.presses == 0);
    }
    talk.seen.push(rig.at(100));
    rig.tick_with(&mut talk, 1_099);
    assert_eq!((rig.mic.opens.get(), talk.presses), (1, 1));
    assert!(rig.voice.busy());
    rig.record(1_200, 1_510);
    rig.release(1_500);
    rig.tick_with(&mut talk, 1_510);
    assert_eq!(talk.script.recordings.len(), 1);
    assert_eq!(talk.presses, 1);
}

#[test]
fn a_press_that_ends_or_waits_too_long_opens_nothing() {
    type End = fn(&Rig);
    let ends: [(End, u64); 5] = [
        (|rig| rig.release(300), 310),
        (|rig| rig.send(Key::Edge(Edge::Lost)), 310),
        (
            |rig| {
                rig.send(Key::Edge(Edge::Lost));
                rig.send(Key::Away);
            },
            310,
        ),
        (
            |rig| {
                rig.release(300);
                rig.press(305);
            },
            310,
        ),
        (|_| {}, 1_100),
    ];
    for (end, at) in ends {
        let mut rig = plain();
        let mut talk = Reports::default();
        rig.press(100);
        rig.tick_with(&mut talk, 100);
        end(&rig);
        rig.tick_with(&mut talk, at);
        let first = rig.at(100);
        let asked = |talk: &Reports| talk.asked.iter().filter(|(at, _)| *at == first).count();
        let before = asked(&talk);
        talk.seen.push(rig.at(100));
        rig.tick_with(&mut talk, at + 10);
        assert_eq!((rig.mic.opens.get(), talk.presses), (0, 0));
        assert_eq!(asked(&talk), before, "it is asked about no more");
        // A fresh press still works.
        rig.release(at + 20);
        rig.press(at + 30);
        talk.seen.push(rig.at(at + 30));
        rig.tick_with(&mut talk, at + 30);
        assert_eq!((rig.mic.opens.get(), talk.presses), (1, 1));
    }
}

#[test]
fn a_missed_press_traces_once_why_while_the_microphone_is_closed() {
    type End = fn(&mut Rig);
    let none = Refusal::NoReport;
    let ends: [(End, u64, Refusal, &str); 5] = [
        (|_| {}, 1_100, none, "Unseen why=NoReport"),
        (|rig| rig.release(300), 310, none, "Ended why=NoReport"),
        (
            |rig| {
                rig.release(300);
                rig.press(305);
            },
            310,
            none,
            "Ended why=NoReport",
        ),
        // The desktop stopped waiting, so the missing report is not why.
        (
            |rig| rig.voice.discard(rig.at(300)),
            310,
            none,
            "Interrupted",
        ),
        (
            |rig| rig.voice.discard(rig.at(300)),
            310,
            Refusal::Unarmed,
            "Interrupted why=Unarmed",
        ),
    ];
    for (end, at, refusal, reason) in ends {
        let mut rig = plain();
        let mut talk = Reports {
            refusal: Some(refusal),
            ..Reports::default()
        };
        rig.press(100);
        let lines = trace::traced(|| {
            rig.tick_with(&mut talk, 100);
            rig.tick_with(&mut talk, 200);
            end(&mut rig);
            rig.tick_with(&mut talk, at);
            rig.tick_with(&mut talk, at + 10);
        });
        let missed = lines.iter().filter(|line| line.starts_with("key.missed"));
        assert_eq!(
            missed.collect::<Vec<_>>(),
            [&format!("key.missed reason={reason}")]
        );
    }
}

#[test]
fn a_press_that_opens_no_microphone_traces_one_reason() {
    fn accepting(rig: &mut Rig, end: fn(&Link, Instant)) {
        let (link, at) = (Rc::clone(&rig.link), rig.at(100));
        rig.runner.on_press = Some(Box::new(move || end(&link, at)));
    }
    type End = fn(&mut Rig);
    let ends: [(End, &str); 6] = [
        // The key goes up, or its release is being checked, before the microphone opens.
        (
            |rig| {
                accepting(rig, |link, at| {
                    assert!(link.send(Key::Edge(Edge::Release(at))))
                })
            },
            "Ended",
        ),
        (
            |rig| accepting(rig, |link, at| assert!(link.send(Key::CheckingRelease(at)))),
            "Unconfirmed",
        ),
        (|rig| rig.voice.open = Box::new(|| Ok(None)), "Withdrawn"),
        (
            |rig| rig.voice.open = Box::new(|| Err(MicError::NoDevice)),
            "NoDevice",
        ),
        (
            |rig| {
                rig.mic.missing.set(true);
                rig.voice.off = Some((VoiceOff::Missing, rig.at(0)));
            },
            "Off",
        ),
        (|rig| rig.voice.discard(rig.at(100)), "Interrupted"),
    ];
    for (end, reason) in ends {
        let mut rig = plain();
        rig.press(100);
        let lines = trace::traced(|| {
            end(&mut rig);
            rig.tick(100);
            rig.tick(110);
            rig.voice.discard(rig.at(120));
        });
        let unsent = lines.iter().filter(|line| line.starts_with("hold.unsent"));
        let reasons: Vec<_> = unsent.map(|line| line.split(' ').nth(1).unwrap()).collect();
        assert_eq!(reasons, [format!("reason={reason}")], "{lines:?}");
    }

    // One that waited for its report has one line too.
    let mut rig = plain();
    let mut talk = Reports::default();
    rig.press(100);
    let lines = trace::traced(|| {
        rig.tick_with(&mut talk, 100);
        rig.voice.discard(rig.at(200));
    });
    let unsent = lines.iter().filter(|line| line.starts_with("hold.unsent"));
    assert_eq!(unsent.count(), 1, "{lines:?}");
}

#[test]
fn an_expired_press_cannot_open_even_on_the_first_lookup() {
    for waited in [true, false] {
        let mut rig = plain();
        let mut talk = Reports::default();
        rig.press(100);
        if waited {
            rig.tick_with(&mut talk, 100);
        }
        talk.seen.push(rig.at(100));
        rig.tick_with(&mut talk, 1_100);
        assert_eq!(rig.mic.opens.get(), 0);
        rig.tick_with(&mut talk, 1_110);
        assert_eq!(talk.presses, 0);
    }
}

#[test]
fn the_talker_learns_the_press_before() {
    let mut rig = plain();
    let mut talk = Reports::default();
    // The first one is over before anyone looks.
    rig.press(100);
    rig.release(150);
    rig.press(200);
    talk.seen.push(rig.at(200));
    rig.tick_with(&mut talk, 210);
    assert_eq!(talk.asked, [(rig.at(200), Some(rig.at(100)))]);
    // With the microphone open.
    rig.release(300);
    rig.press(400);
    rig.tick_with(&mut talk, 400);
    assert_eq!(talk.asked[1..], [(rig.at(400), Some(rig.at(200)))]);
}

#[test]
fn the_opening_press_lets_no_later_press_talk() {
    for second in [100, 300] {
        let mut rig = rig(move |link, base| {
            let release = if second == 100 { 100 } else { 200 };
            assert!(link.send(Key::Edge(Edge::Release(base + ms(release)))));
            assert!(link.send(Key::StartBounds(Some(base + ms(second)))));
            assert!(link.send(Key::Edge(Edge::Press(base + ms(second)))));
            Ok(())
        });
        let mut talk = Reports::default();
        rig.press(100);
        talk.requirements.push((rig.at(100), rig.at(100)));
        rig.tick_with(&mut talk, 100);
        rig.tick_with(&mut talk, 320);
        assert_eq!((rig.mic.opens.get(), talk.presses), (1, 1));
        talk.requirements.push((rig.at(second), rig.at(second)));
        rig.tick_with(&mut talk, 320);
        assert_eq!(talk.presses, 2);
        assert!(talk.requirements.is_empty());
    }
}

#[test]
fn an_open_microphone_closes_after_a_press_that_never_may_talk() {
    let open = || {
        let mut rig = plain();
        let mut talk = Reports::default();
        rig.press(100);
        talk.seen.push(rig.at(100));
        rig.tick_with(&mut talk, 100);
        rig.record(110, 1_900);
        rig.release(400);
        rig.tick_with(&mut talk, 410);
        assert!(!rig.voice.busy() && talk.script.recordings.len() == 1);
        (rig, talk)
    };
    let (mut rig, mut talk) = open();
    rig.press(600);
    rig.tick_with(&mut talk, 600);
    rig.tick_with(&mut talk, 1_599);
    assert!(!rig.mic.closed.get() && !rig.voice.busy());
    rig.tick_with(&mut talk, 1_600);
    assert!(rig.mic.closed.get() && !rig.voice.stopped());
    assert_eq!((talk.presses, talk.script.recordings.len()), (1, 1));
    // The key is still down. A fresh press opens it again.
    rig.tick_with(&mut talk, 1_620);
    rig.release(1_700);
    rig.press(1_800);
    talk.seen.push(rig.at(1_800));
    rig.tick_with(&mut talk, 1_800);
    assert_eq!((rig.mic.opens.get(), talk.presses), (2, 2));

    // A newer press closes the stream before its own admission.
    let (mut rig, mut talk) = open();
    rig.press(600);
    rig.tick_with(&mut talk, 600);
    rig.release(650);
    rig.press(700);
    rig.tick_with(&mut talk, 710);
    assert!(rig.mic.closed.get());
    // A late answer for the old key cannot confirm the parked press.
    talk.seen.push(rig.at(600));
    rig.tick_with(&mut talk, 720);
    assert_eq!(talk.presses, 1);
    talk.seen.push(rig.at(700));
    rig.tick_with(&mut talk, 730);
    assert_eq!((rig.mic.opens.get(), talk.presses), (2, 2));
    assert_eq!(talk.asked.last(), Some(&(rig.at(700), Some(rig.at(600)))));

    // Leaving invalidates a press that has not yet been admitted.
    for seen in [true, false] {
        let (mut rig, mut talk) = open();
        rig.press(600);
        rig.release(900);
        rig.send(Key::Away);
        rig.tick_with(&mut talk, 910);
        assert!(rig.mic.closed.get());
        if seen {
            talk.seen.push(rig.at(600));
        }
        rig.tick_with(&mut talk, 950);
        assert_eq!(talk.script.recordings.len(), 1);
        rig.tick_with(&mut talk, 1_000);
        assert!(rig.mic.closed.get());
    }
}
