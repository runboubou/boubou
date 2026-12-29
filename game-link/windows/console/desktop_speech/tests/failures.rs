use super::*;
use crate::windows::log::tests::logged;

#[test]
fn the_menu_says_why_the_microphone_did_not_open() {
    for (error, why) in [
        (MicError::Denied, VoiceOff::Denied),
        (MicError::NoDevice, VoiceOff::Missing),
        (MicError::Unsupported, VoiceOff::Format),
        (MicError::Failed, VoiceOff::Unopened),
        (MicError::Storage, VoiceOff::Failed),
        (MicError::Clock, VoiceOff::Failed),
    ] {
        let mut rig = rig(&[(100, 200)], &ALWAYS, move |_| Err(error));
        in_front(&mut rig.speech);
        assert!(rig.speech.offers(GAME));
        rig.status(0);
        rig.tick(0);
        assert_eq!(says(rig.menu), None);
        rig.tick(110);
        assert_eq!(says(rig.menu), Some(why));
        assert!(!rig.speech.offers(GAME));
        // The next press may work, so the game is offered voice. The reason stays if only
        // that press can tell.
        rig.speech.discard(rig.base + ms(60_000));
        assert!(rig.speech.offers(GAME));
        let settled = matches!(why, VoiceOff::Missing | VoiceOff::Format);
        assert_eq!(says(rig.menu), (!settled).then_some(why));
    }
}

#[test]
fn the_log_says_once_why_voice_is_off() {
    let events = logged("voice", || {
        let mut rig = rig(&[(100, 200)], &ALWAYS, |_| Err(MicError::Denied));
        in_front(&mut rig.speech);
        assert!(rig.speech.offers(GAME));
        rig.status(0);
        for at in [0, 110, 120] {
            rig.tick(at);
        }
    });
    assert_eq!(events, ["voice_off=Denied"]);
}

#[test]
fn the_menu_says_that_the_microphone_is_gone_until_there_is_one() {
    for paused in [false, true] {
        let mut rig = pressed(&[(100, 200)], &ALWAYS, 110);
        in_front(&mut rig.speech);
        assert!(rig.speech.offers(GAME));
        rig.tick(210);
        assert_eq!(says(rig.menu), None);
        rig.missing.set(true);
        rig.capture.fail();
        if paused {
            rig.game.until = None;
        }
        rig.tick(220);
        assert_eq!(says(rig.menu), Some(VoiceOff::Missing));
        assert!(!rig.speech.offers(GAME));
        rig.missing.set(false);
        rig.speech.discard(rig.base + ms(1_220));
        assert_eq!(says(rig.menu), None);
        assert!(rig.speech.offers(GAME) && rig.opens.get() == 1);
    }
}

#[test]
fn the_microphone_closes_once_the_key_can_no_longer_be_read() {
    let mut rig = pressed(&[(100, 200)], &ALWAYS, 110);
    in_front(&mut rig.speech);
    assert!(rig.speech.offers(GAME));
    rig.tick(210);
    // An open microphone holds its audio, and so does what opens it.
    assert_eq!(Arc::strong_count(&rig.capture), 3);
    rig.unreadable.store(true, Ordering::SeqCst);
    soon(|| rig.speech.stopped());
    // The game is told, and takes no held speech any more.
    rig.game.until = None;
    rig.tick(220);
    assert_eq!(Arc::strong_count(&rig.capture), 1);
    assert_eq!(says(rig.menu), Some(VoiceOff::Failed));
    assert!(rig.speech.stopped() && rig.over());
}

/// Raw keyboard input that Windows refuses `refusals` times, then holds Right Ctrl.
#[derive(Default)]
struct Raw {
    refusals: usize,
    on: bool,
    down: bool,
    reads: u8,
}

impl raw::Keyboard for Raw {
    fn start(&mut self, _button: Button) -> bool {
        self.on = self.refusals == 0;
        self.refusals = self.refusals.saturating_sub(1);
        self.on
    }

    fn stop(&mut self) -> bool {
        self.on = false;
        self.down = false;
        self.reads = 0;
        true
    }

    fn held(&self) -> bool {
        self.down
    }

    fn take(&mut self) -> Option<raw::Message> {
        if !self.on {
            return None;
        }
        self.reads = self.reads.saturating_add(1);
        if self.reads == 3 {
            self.down = true;
            Some(Report::Down.into())
        } else {
            None
        }
    }
}

#[test]
fn voice_turns_off_only_if_windows_keeps_refusing_the_key() {
    let menu = menu();
    // The last session follows one that Windows refused.
    for (refusals, off) in [(1, None), (usize::MAX, Some(VoiceOff::Failed)), (0, None)] {
        let thread = |link, grant: Arc<Grant>| {
            let mut reader = Reader::new(Raw {
                refusals,
                ..Raw::default()
            });
            let mut allowed = move || grant.button(Instant::now(), || Some(&*PROGRAM));
            Ok(thread::spawn(move || {
                watch(
                    || reader.read(&mut allowed),
                    |_| thread::sleep(ms(1)),
                    &link,
                );
            }))
        };
        // A press that gets through opens the microphone.
        let opened = Rc::new(Cell::new(false));
        let opens = Rc::clone(&opened);
        let open = move || {
            opens.set(true);
            let capture = Arc::new(Capture::new(RATE, 1).unwrap());
            Ok(microphone((), capture, Instant::now()))
        };
        let mut speech = Speech::new(
            menu,
            Arc::default(),
            false,
            thread,
            open,
            || Some(Ok(())),
            Instant::now,
        );
        soon(|| speech.offers(GAME));
        let mut game = Linked {
            until: Some(Instant::now() + ms(60_000)),
            ..Linked::default()
        };
        soon(|| {
            speech.tick(&mut game, Instant::now()).unwrap();
            opened.get() || speech.stopped()
        });
        assert_eq!(opened.get(), off.is_none());
        speech.discard(Instant::now());
        assert_eq!(says(menu), off);
        assert_eq!(speech.offers(GAME), off.is_none());
    }
}

#[test]
fn a_session_that_fails_during_a_press_ends_it_and_closes_the_microphone() {
    // It fails as the press is accepted, or once the recording is complete.
    for opened in [false, true] {
        let mut rig = rig(&[(100, 400)], &ALWAYS, |_| Ok(()));
        rig.status(0);
        rig.tick(0);
        let closed = Arc::strong_count(&rig.capture);
        if opened {
            rig.tick(110);
            rig.record(110, 410);
        }
        rig.game.broken = true;
        let at = if opened { 410 } else { 110 };
        rig.keyboard.borrow_mut().read_until(at);
        let now = rig.base + ms(at);
        assert!(rig.speech.tick(&mut rig.game, now).is_err());
        assert!(rig.over() && rig.sent() == 0);
        assert_eq!(rig.opens.get(), usize::from(opened));
        assert_eq!(Arc::strong_count(&rig.capture), closed);
    }
}

#[test]
fn only_a_game_that_would_get_voice_puts_a_reason_in_the_menu() {
    let menu = menu();
    let mut speech = denied(menu, Arc::default());
    // No game has asked yet.
    speech.discard(Instant::now());
    assert_eq!(says(menu), None);
    // The last one has loaded another save, which asks again.
    for (app, why) in [
        (OTHER, None),
        (GAME, Some(VoiceOff::Denied)),
        (OTHER, None),
        (GAME, Some(VoiceOff::Denied)),
        (GAME, Some(VoiceOff::Denied)),
    ] {
        assert!(!speech.offers(app));
        assert_eq!(says(menu), why);
        speech.discard(Instant::now());
        assert_eq!(says(menu), why);
    }
}
