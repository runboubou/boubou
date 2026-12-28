use super::*;

#[test]
fn a_held_press_says_whether_the_microphone_is_ready() {
    let mut rig = plain();
    let mut talk = Reports {
        mic: Some(Rc::clone(&rig.mic)),
        ..Reports::default()
    };
    // One that waits opens nothing.
    rig.press(100);
    rig.tick_with(&mut talk, 100);
    assert_eq!((rig.voice.mic(rig.base), talk.openings.len()), (None, 0));

    talk.seen.push(rig.at(100));
    rig.through(110);
    rig.tick_with(&mut talk, 110);
    assert_eq!(
        (rig.voice.mic(rig.base), &talk.openings[..]),
        (Some(false), &[0][..])
    );
    rig.record(120, 310);
    assert_eq!(rig.voice.mic(rig.base), Some(false));
    rig.record(310, 320);
    assert_eq!(rig.voice.mic(rig.base), Some(true));
    // A gap takes it back, and the hold goes on.
    rig.mic.capture().gap();
    rig.through(330);
    rig.tick_with(&mut talk, 330);
    assert_eq!(rig.voice.mic(rig.base), Some(false));
    rig.record(340, 540);
    assert_eq!(rig.voice.mic(rig.base), Some(true));
    rig.release(500);
    rig.tick_with(&mut talk, 545);
    assert_eq!(rig.voice.mic(rig.base), None);

    // The microphone is still open, so a second press can be ready at once.
    talk.seen.push(rig.at(600));
    rig.record(540, 600);
    rig.press(600);
    rig.tick_with(&mut talk, 600);
    assert_eq!(
        (rig.voice.mic(rig.base), talk.openings.len()),
        (Some(true), 1)
    );
    // The key is up, although the end of its audio is still to come.
    rig.release(620);
    rig.tick_with(&mut talk, 620);
    assert!(rig.voice.busy());
    assert_eq!(rig.voice.mic(rig.base), None);
}

#[test]
fn released_desktop_candidate_is_refused_when_sender_disconnects() {
    for disconnected in [false, true] {
        let base = Instant::now();
        let (link, keys) = link();
        let capture = Arc::new(Capture::new(RATE, 1).unwrap());
        let anchor = Anchor::sample(|| (base, StreamInstant::ZERO, base), 1, DEVICE_SLACK).unwrap();
        let live = Live::new(anchor, capture, keys, Feeder::new(RATE).unwrap());
        let hold = Hold::new(SOURCE, &hold_config(RATE)).unwrap();
        let mut held = Held::new(live, hold, SOURCE);
        let mut talk = Reports::default();
        let press = base + ms(140);
        let release = base + ms(400);
        talk.requirements.push((press, base + ms(200)));
        assert!(link.send(Key::StartBounds(Some(press))));
        assert!(link.send(Key::Edge(Edge::Press(press))));
        assert!(link.send(Key::Edge(Edge::Release(release))));
        let link = if disconnected {
            drop(link);
            None
        } else {
            Some(link)
        };
        held.tick(&mut talk, release).unwrap();
        assert_eq!(held.refused(), disconnected);
        assert_eq!(talk.presses, usize::from(!disconnected));
        if disconnected {
            assert!(talk.script.expected.is_none());
            assert!(talk.script.recordings.is_empty());
        }
        drop(link);
    }
}

#[test]
fn one_hitch_report_cannot_cut_either_press() {
    for warm in [false, true] {
        for first_waits in [false, true] {
            for report_time in 0..3 {
                let (mut rig, mut talk) = primed(warm);
                let opens = rig.mic.opens.get();
                let presses = talk.presses;
                if report_time == 0 {
                    talk.observations.push((rig.at(80), rig.at(396)));
                }
                rig.press(140);
                rig.through(300);
                if first_waits {
                    rig.tick_with(&mut talk, 400);
                    assert_eq!((rig.mic.opens.get(), talk.presses), (opens, presses));
                    assert!(!rig.voice.busy());
                }
                rig.release(310);
                rig.press(345);
                rig.through(400);
                if report_time == 1 {
                    talk.observations.push((rig.at(80), rig.at(396)));
                }
                rig.tick_with(&mut talk, 402);
                if report_time == 2 {
                    talk.observations.push((rig.at(80), rig.at(396)));
                    rig.tick_with(&mut talk, 403);
                }
                assert_eq!((rig.mic.opens.get(), talk.presses), (opens, presses));
                assert!(!rig.voice.busy());
                assert!(talk.script.recordings.is_empty());
                rig.release(600);
                rig.tick_with(&mut talk, 700);
                if warm {
                    assert!(rig.mic.closed.get());
                }
                talk.observations.push((rig.at(750), rig.at(820)));
                rig.press(800);
                rig.through(820);
                rig.tick_with(&mut talk, 820);
                assert_eq!(talk.presses, presses + 1);
                assert_eq!(rig.mic.opens.get(), opens + 1);
            }
        }
    }
}

#[test]
fn a_report_waits_for_its_own_down_mark_once() {
    for warm in [false, true] {
        for report_first in [false, true] {
            let (mut rig, mut talk) = primed(warm);
            let presses = talk.presses;
            rig.press(140);
            if report_first {
                talk.observations.push((rig.at(130), rig.at(300)));
            }
            rig.through(250);
            rig.tick_with(&mut talk, 260);
            if !report_first {
                talk.observations.push((rig.at(130), rig.at(300)));
                rig.tick_with(&mut talk, 270);
            }
            assert_eq!(talk.presses, presses);
            rig.through(300);
            rig.tick_with(&mut talk, 300);
            assert_eq!(talk.presses, presses + 1);
            assert!(talk.observations.is_empty());
            rig.tick_with(&mut talk, 301);
            assert_eq!(talk.presses, presses + 1);
        }
    }
}

#[test]
fn separate_reports_can_confirm_each_press_without_reusing_a_claim() {
    for warm in [false, true] {
        let (mut rig, mut talk) = primed(warm);
        let baseline = talk.presses;
        rig.press(140);
        rig.through(300);
        rig.release(310);
        rig.press(345);
        rig.through(400);
        talk.observations.push((rig.at(80), rig.at(300)));
        talk.observations.push((rig.at(330), rig.at(396)));
        rig.tick_with(&mut talk, 400);
        assert_eq!(talk.presses, baseline + if warm { 2 } else { 1 });
        rig.release(450);
        rig.press(500);
        rig.through(550);
        rig.tick_with(&mut talk, 550);
        assert_eq!(talk.presses, baseline + if warm { 2 } else { 1 });
    }
}

#[test]
fn a_previous_press_at_the_report_start_is_ambiguous() {
    for warm in [false, true] {
        let (mut rig, mut talk) = primed(warm);
        let baseline = talk.presses;
        rig.press(140);
        rig.release(310);
        rig.press(345);
        rig.through(400);
        talk.observations.push((rig.at(140), rig.at(396)));
        rig.tick_with(&mut talk, 400);
        assert_eq!(talk.presses, baseline);
    }
}

#[test]
fn a_cold_claim_is_dropped_on_release_loss_or_discard() {
    for end in 0..3 {
        let mut rig = plain();
        let mut talk = Reports::default();
        rig.press(100);
        rig.through(200);
        talk.observations.push((rig.at(90), rig.at(300)));
        rig.tick_with(&mut talk, 250);
        assert!(talk.observations.is_empty());
        match end {
            0 => rig.release(310),
            1 => rig.send(Key::Edge(Edge::Lost)),
            _ => {
                let now = rig.at(260);
                rig.voice.discard(now);
            }
        }
        rig.tick_with(&mut talk, 320);
        assert_eq!((rig.mic.opens.get(), talk.presses), (0, 0));
    }
}

#[test]
fn a_disconnected_sender_drops_a_cached_cold_claim() {
    let base = Instant::now();
    let (link, keys) = link();
    let opens = Cell::new(0);
    let mut voice = Lazy::new(
        keys,
        || -> Result<Option<Opening<()>>, MicError> {
            opens.set(opens.get() + 1);
            Err(MicError::NoDevice)
        },
        || Some(Ok(())),
    );
    let mut talk = Reports::default();
    assert!(link.send(Key::StartBounds(Some(base))));
    assert!(link.send(Key::Edge(Edge::Press(base))));
    talk.requirements.push((base, base + ms(200)));
    voice.tick(&mut talk, base + ms(100)).unwrap();
    assert!(talk.requirements.is_empty());
    drop(link);
    voice.tick(&mut talk, base + ms(200)).unwrap();
    assert_eq!((opens.get(), talk.presses), (0, 0));
}

#[test]
fn disagreement_during_permission_lookup_suspends_cold_and_warm() {
    for warm in [false, true] {
        let (mut rig, mut talk) = primed(warm);
        let link = Rc::clone(&rig.link);
        talk.on_lookup = Some(Box::new(move |press| {
            assert!(link.send(Key::CheckingRelease(press)));
        }));
        let presses = talk.presses;
        talk.requirements.push((rig.at(140), rig.at(140)));
        rig.press(140);
        rig.tick_with(&mut talk, 140);
        assert_eq!(talk.presses, presses);
        rig.through(150);
        rig.tick_with(&mut talk, 150);
        assert_eq!(talk.presses, presses + 1);
    }
}

#[test]
fn equal_time_replacement_during_lookup_needs_its_own_claim() {
    let mut rig = plain();
    let at = rig.at(100);
    let link = Rc::clone(&rig.link);
    let mut talk = Reports {
        on_lookup: Some(Box::new(move |press| {
            assert!(link.send(Key::Edge(Edge::Release(press))));
            assert!(link.send(Key::StartBounds(Some(press))));
            assert!(link.send(Key::Edge(Edge::Press(press))));
        })),
        ..Reports::default()
    };
    talk.requirements.push((at, at));
    rig.press(100);
    rig.tick_with(&mut talk, 100);
    assert_eq!((rig.mic.opens.get(), talk.presses), (0, 0));
    assert!(talk.requirements.is_empty());
    talk.requirements.push((at, at));
    rig.tick_with(&mut talk, 100);
    assert_eq!((rig.mic.opens.get(), talk.presses), (1, 1));
    assert!(talk.requirements.is_empty());
}

#[test]
fn observation_age_is_not_mailbox_or_release_age() {
    for (required, admitted) in [(99, false), (599, true), (600, true), (601, false)] {
        let mut rig = plain();
        let mut talk = Reports::default();
        rig.press(100);
        rig.through(650);
        talk.requirements.push((rig.at(100), rig.at(required)));
        rig.tick_with(&mut talk, 750);
        assert_eq!(rig.mic.opens.get() == 1, admitted, "required {required}");
    }
    for (now, admitted) in [(1099, true), (1100, false)] {
        let mut rig = plain();
        let mut talk = Reports::default();
        rig.press(100);
        rig.tick_with(&mut talk, 100);
        rig.through(600);
        talk.requirements.push((rig.at(100), rig.at(600)));
        rig.tick_with(&mut talk, now);
        assert_eq!(rig.mic.opens.get() == 1, admitted, "tick {now}");
    }
    let mut rig = plain();
    let mut talk = Reports::default();
    rig.press(100);
    talk.requirements.push((rig.at(100), rig.at(600)));
    rig.tick_with(&mut talk, 100);
    rig.tick_with(&mut talk, 1100);
    rig.through(600);
    rig.tick_with(&mut talk, 1101);
    assert_eq!(rig.mic.opens.get(), 0);
}
