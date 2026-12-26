use super::*;

#[test]
fn input_lost_while_the_microphone_opens_drops_the_hold() {
    let mut first = true;
    let mut rig = rig(move |link, _| {
        if std::mem::take(&mut first) {
            assert!(link.send(Key::Edge(Edge::Lost)));
        }
        Ok(())
    });
    rig.press(100);
    rig.tick(100);
    assert_eq!(rig.mic.opens.get(), 1);
    rig.tick(101);
    assert!(!rig.voice.busy() && !rig.voice.stopped());
    // The lost stream closes; a fresh press opens another and records.
    assert!(rig.mic.closed.get());
    rig.press(800);
    rig.tick(800);
    rig.record(810, 1_210);
    rig.release(1_200);
    rig.tick(1_210);
    assert_eq!(rig.runner.recordings, [audio(12_960..19_183)]);
    assert_eq!(rig.mic.opens.get(), 2);
}

#[test]
fn a_microphone_that_does_not_open_says_why() {
    let mut rig = rig(|_, _| Err(MicError::NoDevice));
    rig.reply();
    rig.press(100);
    // The reply was cut before the open was tried.
    assert_eq!(rig.tick(100), Some(Output::Interrupted));
    assert!(rig.mic.cut_first.get());
    assert!(rig.voice.stopped() && !rig.voice.busy());
    // Nothing opens again while held speech is off.
    rig.press(300);
    assert_eq!(rig.tick(300), None);
    assert_eq!(rig.voice.off(), Some(VoiceOff::Missing));
    assert_eq!(rig.mic.opens.get(), 1);
    assert_eq!(rig.runner.sent, [crate::gaps::cancel(true)]);
    // Nothing is left held: a later typed turn's reply plays.
    let done = json!({"type":"response.done","response":{"id":"a","status":"cancelled"}});
    rig.runner.events.push_back(Ok(done));
    rig.poll();
    rig.talk
        .say(&mut rig.runner, &rig.sink, "hello", rig.base)
        .unwrap();
    let created = json!({"type":"response.created","response":{"id":"b"}});
    let delta = json!({"type":"response.output_audio.delta","response_id":"b","delta":"AQACAA=="});
    let done = json!({"type":"response.done","response":{"id":"b","status":"completed"}});
    rig.runner.events.extend([Ok(created), Ok(delta), Ok(done)]);
    for _ in 0..3 {
        rig.poll();
    }
    assert_eq!(rig.sink.0.played, [1, 2]);
    let cancel = crate::gaps::cancel(true);
    assert_eq!(rig.runner.sent.iter().filter(|e| **e == cancel).count(), 1);
}

#[test]
fn the_limit_counts_from_the_press_that_opened_the_microphone() {
    let mut rig = plain();
    rig.press(100);
    rig.tick(100);
    rig.record(520, 1_000);
    for at in (1_000..31_000).step_by(1_000) {
        rig.through(at);
        rig.tick(at);
        assert!(rig.voice.busy());
        rig.record(at, at + 1_000);
    }
    rig.through(30_110);
    rig.tick(30_110);
    // From the first packet to 30 seconds after the press, less the inset.
    assert!(rig.runner.recordings == [audio(8_320..481_583)]);
    assert!(!rig.voice.busy());
    // The key is still down. Only its release arms it again.
    rig.through(30_500);
    rig.tick(30_500);
    assert_eq!(rig.runner.recordings.len(), 1);
    rig.release(30_600);
    rig.tick(30_600);
    rig.hold(30_700, 30_900);
    assert_eq!(rig.runner.recordings[1..], [audio(491_217..494_383)]);
}

#[test]
fn a_microphone_that_stops_is_closed_and_says_why() {
    let mut rig = plain();
    rig.press(100);
    rig.tick(100);
    rig.record(110, 400);
    rig.through(390);
    rig.tick(400);
    assert!(rig.voice.busy() && !rig.voice.stopped());
    rig.mic.missing.set(true);
    rig.mic.capture().fail();
    // The hold needs audio past the failure.
    rig.through(410);
    rig.tick(410);
    assert!(rig.mic.closed.get() && rig.voice.stopped() && !rig.voice.busy());
    assert!(rig.runner.recordings.is_empty());
    rig.release(420);
    rig.tick(420);
    assert_eq!(rig.voice.off(), Some(VoiceOff::Missing));
    assert_eq!(rig.mic.opens.get(), 1);

    // One that stops between holds is closed without a press.
    let mut rig = plain();
    rig.press(100);
    rig.tick(100);
    rig.release(100);
    rig.tick(120);
    rig.mic.missing.set(true);
    rig.mic.capture().fail();
    rig.tick(130);
    assert!(rig.mic.closed.get());
    assert_eq!(rig.voice.off(), Some(VoiceOff::Missing));
}

#[test]
fn a_stopped_microphone_is_closed_only_after_the_open_press() {
    // It stopped after the release, which is still on its way.
    let mut rig = plain();
    rig.press(100);
    rig.tick(100);
    rig.record(110, 610);
    rig.through(595);
    rig.tick(606);
    rig.mic.missing.set(true);
    rig.mic.capture().fail();
    rig.tick(612);
    assert!(rig.voice.stopped() && rig.voice.busy() && !rig.mic.closed.get());
    rig.release(600);
    rig.tick(620);
    assert_eq!(rig.runner.recordings, [audio(1_760..9_583)]);
    assert!(rig.mic.closed.get() && rig.voice.stopped());

    // A press seen with the failure gets no hold. Its release lets replies play.
    let mut rig = plain();
    rig.press(100);
    rig.tick(100);
    rig.release(100);
    rig.tick(120);
    rig.mic.missing.set(true);
    rig.mic.capture().fail();
    rig.press(200);
    rig.tick(200);
    assert!(rig.voice.busy() && !rig.mic.closed.get());
    rig.release(300);
    rig.tick(300);
    assert!(!rig.voice.busy() && rig.mic.closed.get());
    rig.reply();
    assert!(rig.runner.sent.is_empty());
}

#[test]
fn a_microphone_that_stops_while_presses_are_discarded_is_closed_too() {
    let mut rig = plain();
    rig.press(100);
    rig.tick(100);
    rig.mic.missing.set(true);
    rig.mic.capture().fail();
    // A game has the floor, so the open press goes with its hold.
    rig.voice.discard(rig.base + ms(120));
    assert!(rig.mic.closed.get() && rig.voice.stopped() && !rig.voice.busy());
    rig.voice.discard(rig.base + ms(130));
    rig.tick(140);
    assert_eq!(rig.voice.off(), Some(VoiceOff::Missing));
}

#[test]
fn later_holds_use_the_open_microphone() {
    let mut rig = plain();
    rig.press(100);
    rig.tick(100);
    rig.record(110, 1_000);
    rig.release(400);
    rig.tick(410);
    rig.hold(600, 900);
    // The second hold starts at its press, inside the clock's inset.
    let holds = [audio(1_760..6_383), audio(9_617..14_383)];
    assert_eq!(rig.runner.recordings, holds);
    // Audio missing inside a later hold still loses it.
    rig.record(1_000, 1_200);
    rig.mic.capture().gap();
    rig.record(1_200, 1_500);
    rig.hold(1_100, 1_400);
    assert!(!rig.voice.busy());
    assert_eq!(rig.runner.recordings.len(), 2);
    assert_eq!(rig.mic.opens.get(), 1);
}

#[test]
fn a_discarded_press_opens_nothing() {
    let mut rig = plain();
    rig.press(100);
    rig.voice.discard(rig.base + ms(120));
    rig.tick(130);
    rig.release(200);
    rig.tick(200);
    assert_eq!(rig.mic.opens.get(), 0);
    rig.press(300);
    rig.tick(300);
    assert!(rig.voice.busy());
    assert_eq!(rig.mic.opens.get(), 1);
    // Play was interrupted, so the microphone closes. Voice still works.
    rig.voice.discard(rig.base + ms(320));
    assert!(!rig.voice.busy() && rig.mic.closed.get() && !rig.voice.stopped());
    // The key is still down. Only a fresh press opens it again, as its first hold.
    rig.release(350);
    rig.tick(360);
    assert_eq!(rig.mic.opens.get(), 1);
    rig.press(400);
    rig.tick(400);
    assert_eq!(rig.mic.opens.get(), 2);
    rig.record(520, 910);
    rig.release(900);
    rig.tick(910);
    assert_eq!(rig.runner.recordings, [audio(8_320..14_383)]);
}

#[test]
fn the_microphone_closes_once_the_key_stops_counting() {
    // Between holds, with the key up.
    let mut rig = plain();
    rig.press(100);
    rig.tick(100);
    rig.record(110, 410);
    rig.release(400);
    rig.tick(410);
    assert!(!rig.mic.closed.get());
    rig.send(Key::Away);
    rig.tick(420);
    assert!(rig.mic.closed.get() && !rig.voice.stopped());
    // Back in the game. Nothing opens until a press, even if the player leaves again.
    rig.send(Key::Away);
    rig.tick(430);
    assert_eq!(rig.mic.opens.get(), 1);
    rig.press(500);
    rig.tick(500);
    assert!(rig.voice.busy() && !rig.mic.closed.get());
    rig.record(520, 910);

    // With the key down, the hold goes too.
    rig.send(Key::Edge(Edge::Lost));
    rig.send(Key::Away);
    rig.tick(910);
    assert!(rig.mic.closed.get() && !rig.voice.busy());
    assert_eq!(rig.runner.recordings, [audio(1_760..6_383)]);

    // Away and back before the console looks: a new microphone takes the press.
    rig.press(1_000);
    rig.tick(1_000);
    rig.send(Key::Edge(Edge::Lost));
    rig.send(Key::Away);
    rig.press(1_100);
    rig.tick(1_110);
    assert!(rig.mic.closed.get());
    rig.tick(1_120);
    assert!(rig.voice.busy() && !rig.mic.closed.get());
    assert_eq!(rig.mic.opens.get(), 4);
}

#[test]
fn a_hold_released_just_before_leaving_is_still_sent() {
    let mut rig = plain();
    rig.press(100);
    rig.tick(100);
    rig.record(110, 390);
    rig.release(400);
    rig.send(Key::Away);
    // Its last audio is still on the way.
    rig.tick(401);
    assert!(rig.voice.busy() && !rig.mic.closed.get());
    rig.record(390, 410);
    rig.tick(415);
    assert_eq!(rig.runner.recordings, [audio(1_760..6_383)]);
    assert!(rig.mic.closed.get());
}

#[cfg(windows)]
#[test]
fn the_real_microphone_fits() {
    use crate::host::console::mic::aside;
    let (_link, keys) = link();
    let voice = Lazy::new(
        keys,
        || Microphone::open().map(Some),
        aside(Microphone::check),
    );
    assert!(!voice.busy() && !voice.stopped());
}

#[test]
fn a_new_default_microphone_waits_for_a_fresh_press() {
    let mut rig = plain();
    rig.press(100);
    rig.tick(100);
    rig.record(110, 400);
    rig.through(390);
    rig.tick(400);
    // The default one changes during the hold, and the new one works.
    rig.mic.capture().fail();
    rig.through(410);
    rig.tick(410);
    assert!(rig.mic.closed.get() && !rig.voice.busy() && !rig.voice.stopped());
    assert_eq!(rig.voice.trouble(), None);
    // The key is still down, and its release opens nothing.
    rig.through(500);
    rig.release(510);
    rig.tick(520);
    assert_eq!(rig.mic.opens.get(), 1);
    rig.press(600);
    rig.tick(600);
    assert_eq!(rig.mic.opens.get(), 2);
    rig.record(620, 910);
    rig.release(900);
    rig.tick(910);
    assert_eq!(rig.runner.recordings, [audio(9_920..14_383)]);
}

#[test]
fn a_missing_microphone_is_looked_for_once_a_second_and_never_opened() {
    let mut rig = plain();
    rig.press(100);
    rig.tick(100);
    rig.release(100);
    rig.tick(120);
    rig.mic.missing.set(true);
    rig.mic.capture().fail();
    for at in (200..2_200).step_by(10) {
        rig.tick(at);
        assert!(rig.voice.stopped());
    }
    assert_eq!(rig.mic.looks.get(), 2);
    // A press meanwhile does nothing, not even later.
    rig.press(2_195);
    rig.mic.missing.set(false);
    // A paused game discards instead.
    rig.voice.discard(rig.base + ms(2_300));
    assert!(!rig.voice.stopped());
    rig.tick(2_310);
    assert_eq!((rig.mic.opens.get(), rig.mic.looks.get()), (1, 3));
    rig.press(2_400);
    rig.tick(2_400);
    assert_eq!(rig.mic.opens.get(), 2);
}

#[test]
fn a_press_while_voice_is_off_opens_nothing_once_it_is_back() {
    let mut rig = plain();
    rig.press(100);
    rig.tick(100);
    rig.release(100);
    rig.tick(120);
    rig.mic.missing.set(true);
    rig.mic.capture().fail();
    rig.tick(200);
    rig.mic.missing.set(false);
    // This pass reads the press and finds the microphone.
    rig.press(1_250);
    rig.tick(1_300);
    rig.tick(1_310);
    assert!(!rig.voice.stopped());
    assert_eq!(rig.mic.opens.get(), 1);
}

#[test]
fn a_press_tries_again_after_one_that_opened_nothing() {
    let busy = Rc::new(Cell::new(true));
    let other = Rc::clone(&busy);
    let mut rig = rig(move |_, _| (!other.get()).then_some(()).ok_or(MicError::Failed));
    rig.press(100);
    rig.tick(100);
    assert_eq!(rig.voice.off(), Some(VoiceOff::Unopened));
    // It looks usable, and only a press can tell. The reason stays until one works.
    rig.tick(60_000);
    assert!(!rig.voice.stopped());
    assert_eq!(rig.voice.trouble(), Some(VoiceOff::Unopened));
    assert_eq!(rig.mic.opens.get(), 1);
    busy.set(false);
    rig.press(60_100);
    rig.tick(60_100);
    assert!(rig.voice.busy());
    assert_eq!((rig.voice.trouble(), rig.mic.opens.get()), (None, 2));
}

#[test]
fn held_speech_stays_off_until_the_check_answers() {
    let mut rig = plain();
    rig.press(100);
    rig.tick(100);
    rig.release(100);
    rig.tick(120);
    rig.mic.slow.set(true);
    rig.mic.capture().fail();
    rig.tick(200);
    rig.tick(210);
    assert_eq!(rig.voice.off(), Some(VoiceOff::Stopped));
    // The answer counts as soon as it comes.
    rig.mic.slow.set(false);
    rig.tick(220);
    assert!(!rig.voice.stopped() && rig.mic.opens.get() == 1);
}
