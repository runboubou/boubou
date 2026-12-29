use super::*;
use crate::windows::console::key::front::approved::tests::Folder;
use std::path::Path;
use std::sync::mpsc;

#[test]
fn voice_is_offered_only_where_it_can_work() {
    let mut rig = rig(&[(100, 200)], &ALWAYS, |_| Err(MicError::NoDevice));
    in_front(&mut rig.speech);
    assert!(rig.speech.offers(GAME) && !rig.speech.offers(OTHER));
    // The microphone does not open.
    rig.status(0);
    rig.tick(0);
    rig.tick(110);
    assert!(rig.speech.stopped() && !rig.speech.offers(GAME));

    // Windows denies the microphone, so not even the key is read.
    let mut speech = denied(menu(), Arc::default());
    in_front(&mut speech);
    assert!(speech.stopped() && !speech.offers(GAME));

    let refused = |_, _| Err(io::Error::other("no window"));
    let menu = menu();
    let mut speech = Speech::new(
        menu,
        Arc::default(),
        false,
        refused,
        unopened,
        || Some(Ok(())),
        Instant::now,
    );
    in_front(&mut speech);
    assert!(speech.stopped() && !speech.offers(GAME));
    assert_eq!(says(menu), Some(VoiceOff::Failed));
    drop(speech);

    // The key thread ends while the game is linked.
    let (stay, left) = mpsc::channel::<()>();
    let thread = |_, _| {
        Ok(thread::spawn(move || {
            let _ = left.recv();
        }))
    };
    let mut speech = Speech::new(
        menu,
        Arc::default(),
        false,
        thread,
        unopened,
        || Some(Ok(())),
        Instant::now,
    );
    // Dropped before `speech`, which waits for the thread, if an assertion fails.
    let stay = stay;
    in_front(&mut speech);
    assert!(!speech.stopped() && speech.offers(GAME));
    assert_eq!(says(menu), None);
    drop(stay);
    soon(|| speech.stopped());
    speech.discard(Instant::now());
    assert_eq!(says(menu), Some(VoiceOff::Failed));
    assert!(!speech.offers(GAME));
}

#[test]
fn voice_waits_until_the_games_own_program_has_been_in_front() {
    let mut rig = rig(&[(100, 200), (300, 400)], &ALWAYS, |_| Ok(()));
    let (_, grant) = rig.keyboard.borrow().started.clone().unwrap();
    let front = |path| {
        let image = Image::new(path);
        grant.allows(Instant::now(), || Some(&image))
    };
    let program = r"C:\Games\PZ\ProjectZomboid64.exe";
    assert!(!rig.speech.offers_first(GAME));
    // Started from a `.bat` file, the game is this program for as long as it runs.
    for _ in 0..3 {
        assert!(!front(r"C:\Games\PZ\jre64\bin\java.exe"));
        assert!(!rig.speech.offers(GAME));
    }
    // Nothing is broken, so the menu names no reason.
    assert_eq!(says(rig.menu), None);
    // Looking takes no key.
    assert!(!front(program));
    assert_eq!(rig.opens.get(), 0);
    assert!(rig.speech.offers(GAME));
    // Another window, a pause and a change of game do not take that back.
    front(r"C:\Windows\explorer.exe");
    rig.speech.discard(Instant::now());
    assert!(!rig.speech.offers(OTHER) && rig.speech.offers(GAME));
    // The next conversation can belong to another program.
    assert!(!rig.speech.offers_first(GAME));
    front(program);
    assert!(rig.speech.offers(GAME));
}

/// The person chooses this program for the app.
fn approve(approvals: &Approvals, windows: &Folder, program: &Path) {
    let windows = windows.0.join("Windows");
    std::fs::create_dir_all(&windows).unwrap();
    let chosen = approvals.approve("com.example.reader", program, &windows);
    assert_eq!(chosen, Ok(program.canonicalize().unwrap()));
}

/// An app in the shared folder, what the host approved for it, and that program in front.
fn approved_app() -> (Folder, App<'static>, Arc<Approvals>, &'static Image) {
    let folder = Folder::new();
    let program = folder.add("Reader.exe");
    let approvals = Arc::<Approvals>::default();
    approve(&approvals, &folder, &program);
    let image = Box::leak(Box::new(Image::new(program)));
    (folder, App::Shared("com.example.reader"), approvals, image)
}

#[test]
fn an_approved_app_gets_voice_from_its_program_in_front_and_loses_a_hold_with_it() {
    let (folder, app, approvals, program) = approved_app();
    let down = [(100, 500), (600, 900), (1_100, 1_300)];
    let front = [(0, 700), (1_000, 2_000)];
    let mut rig = rig_at(Instant::now(), approvals, &down, &front, |_| Ok(()));
    rig.game.app = Some(app);
    rig.keyboard.borrow_mut().program = program;
    let grant = Arc::clone(&rig.speech.grant);
    let look = |image: &Image| grant.allows(Instant::now(), || Some(image));
    assert!(!rig.speech.offers_first(app));
    for other in [&*PROGRAM, &Image::new(folder.add("Copy/Reader.exe"))] {
        assert!(!look(other) && !rig.speech.offers(app));
    }
    // Looking takes no key.
    assert!(!look(program) && rig.speech.offers(app));
    // Nor does it help an app that has no approval.
    for other in [App::Shared("projectzomboid"), OTHER] {
        assert!(!rig.speech.offers(other));
    }

    rig.status(0);
    rig.tick(0);
    rig.tick(110);
    rig.record(110, 510);
    rig.tick(510);
    assert_eq!((rig.opens.get(), rig.sent()), (1, 1));
    // The app loses the foreground in the middle of the next hold.
    rig.tick(610);
    assert!(rig.speech.busy());
    rig.record(610, 910);
    rig.tick(710);
    assert!(rig.over() && !rig.speech.stopped());
    rig.tick(910);
    assert_eq!((rig.opens.get(), rig.sent()), (1, 1));
    // Back in front, only a fresh press talks. It has to open the microphone again.
    rig.tick(1_050);
    assert_eq!(rig.opens.get(), 1);
    rig.tick(1_110);
    assert_eq!(rig.opens.get(), 2);
}

#[test]
fn an_approval_in_the_middle_of_a_session_counts_once_its_program_is_in_front() {
    let (folder, app, approvals, program) = approved_app();
    approvals.withdraw("com.example.reader");
    let mut rig = rig_at(Instant::now(), approvals.clone(), &[], &ALWAYS, |_| Ok(()));
    let grant = Arc::clone(&rig.speech.grant);
    let look = |image: &Image| grant.allows(Instant::now(), || Some(image));
    let on = |rig: &Rig| rig.speech.switch(app).unwrap().on;
    assert!(!rig.speech.offers_first(app) && !on(&rig));
    look(program);
    assert!(!rig.speech.offers(app));

    approve(&approvals, &folder, &folder.0.join("Reader.exe"));
    assert!(!rig.speech.offers(app) && on(&rig));
    look(program);
    assert!(rig.speech.offers(app));
    // Nobody approved anything for the next app.
    let writer = App::Shared("com.example.writer");
    assert!(!rig.speech.offers(writer) && !rig.speech.switch(writer).unwrap().on);

    // Another program for the same app has to be in front itself, even if no pass came between.
    let other = folder.add("Other.exe");
    approvals.withdraw("com.example.reader");
    approve(&approvals, &folder, &other);
    assert!(!rig.speech.offers(app));
    look(program);
    assert!(!rig.speech.offers(app));
    look(&Image::new(other));
    assert!(rig.speech.offers(app));
}

/// The microphone is open while the menu says that voice is on.
#[test]
fn withdrawing_the_approval_ends_a_hold_and_closes_the_microphone_first() {
    // The key is still down, or it is up and the audio is complete but not sent yet.
    for up in [900, 500] {
        let (folder, app, approvals, program) = approved_app();
        let down = [(100, up), (1_000, 1_300)];
        let mut rig = rig_at(
            Instant::now(),
            approvals.clone(),
            &down,
            &ALWAYS,
            |_| Ok(()),
        );
        rig.game.app = Some(app);
        rig.keyboard.borrow_mut().program = program;
        rig.status(0);
        rig.tick(0);
        rig.tick(110);
        rig.record(110, 510);
        assert!(rig.speech.busy());
        let closed = Arc::strong_count(&rig.capture) - 1;
        rig.keyboard.borrow_mut().read_until(508);

        approvals.withdraw("com.example.reader");
        let on = |rig: &Rig| rig.speech.switch(app).unwrap().on;
        assert!(!rig.speech.offers(app) && on(&rig), "still open");
        rig.tick(510);
        assert!(rig.over() && !on(&rig));
        assert_eq!(Arc::strong_count(&rig.capture), closed);
        // Neither the rest of that hold nor a fresh press does anything.
        rig.tick(910);
        rig.tick(1_010);
        rig.tick(1_310);
        assert_eq!((rig.opens.get(), rig.sent()), (1, 0));

        // The same program approved again does not bring the old hold back.
        approve(&approvals, &folder, &folder.0.join("Reader.exe"));
        rig.tick(1_320);
        assert_eq!((rig.opens.get(), rig.sent()), (1, 0));
    }
}

#[test]
fn an_approval_withdrawn_while_the_microphone_opens_sends_nothing() {
    // The key is still down, or it went up before.
    for up in [900, 400] {
        let (folder, app, approvals, program) = approved_app();
        let gone = approvals.clone();
        let mut rig = rig_at(
            Instant::now(),
            approvals,
            &[(100, up)],
            &ALWAYS,
            move |keyboard| {
                keyboard.read_until(420);
                gone.withdraw("com.example.reader");
                keyboard.read_until(500);
                // Back before the link looks again.
                approve(&gone, &folder, &folder.0.join("Reader.exe"));
                Ok(())
            },
        );
        rig.game.app = Some(app);
        rig.keyboard.borrow_mut().program = program;
        rig.status(0);
        rig.tick(0);
        rig.tick(110);
        assert!(rig.speech.busy());
        rig.record(110, 510);
        assert!(rig.speech.take_loss());
        rig.tick(510);
        assert!(rig.over());
        rig.tick(520);
        assert_eq!((rig.opens.get(), rig.sent()), (1, 0));
    }
}

#[test]
fn the_menu_can_switch_voice_only_for_an_app_in_the_shared_folder() {
    let (folder, app, _, _) = approved_app();
    let program = folder.0.join("Reader.exe").canonicalize().unwrap();
    let approved = [("com.example.reader".into(), program)];
    for (given, fixed) in [(true, true), (false, false)] {
        let (options, stored) = if given {
            (approved.clone().into(), Default::default())
        } else {
            (Default::default(), approved.clone().into())
        };
        let speech = denied(menu(), Arc::new(Approvals::new(options, stored)));
        let switch = Switch {
            app_id: "com.example.reader".into(),
            on: true,
            fixed,
        };
        assert_eq!(speech.switch(app), Some(switch));
        for other in [GAME, App::Named("com.example.reader")] {
            assert_eq!(speech.switch(other), None);
        }
    }
}

#[test]
fn an_approved_app_gets_no_voice_while_windows_denies_the_microphone() {
    let (_folder, app, approvals, program) = approved_app();
    let menu = menu();
    let mut speech = denied(menu, approvals);
    assert!(!speech.offers_first(app));
    speech.grant.allows(Instant::now(), || Some(program));
    assert!(speech.grant.seen() && !speech.offers(app));
    assert_eq!(says(menu), Some(VoiceOff::Denied));
}
