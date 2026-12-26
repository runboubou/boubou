use super::*;

#[test]
fn desktop_guarded_promotion_retires_paused_stage_and_delivers_fresh_welcome() {
    use std::sync::mpsc::channel;

    for version in [1, 2] {
        let mailbox = Mailbox::new();
        let mut group = desktop::DesktopGroup::new(vec![mailbox.0.clone()], |_| false);
        let mut host = Scripted::default();
        let mut waiting = Scripted {
            loading: true,
            ..Scripted::default()
        };
        let (staged, reached) = channel();
        let (release, blocked) = channel();
        let (completed, results) = channel();
        let mut ready_attempts = 0;
        let mut writer = Some(
            Writer::start(move |folder, contents, current| {
                let ready =
                    contents.contains("\"t\":\"welcome\"") && contents.contains("\"text\":true");
                let gated = ready && ready_attempts < 2;
                ready_attempts += usize::from(gated);
                let result = writer::attempt(folder, contents, &|| {
                    if gated {
                        staged.send(contents.to_owned()).unwrap();
                        blocked.recv_timeout(Duration::from_secs(5)).unwrap();
                    }
                    current()
                });
                completed
                    .send((ready, result.as_ref().is_ok_and(|value| *value)))
                    .unwrap();
                result
            })
            .unwrap(),
        );
        let mut greeting = hello("k3h9x0qa");
        greeting["v"] = json!(version);
        mailbox.app(&[greeting]);
        group
            .poll(|game, _| {
                game.writer = writer.take().unwrap();
                game.tick_with(&mut waiting, false)?;
                Ok(None::<()>)
            })
            .unwrap();
        assert_eq!(
            results.recv_timeout(Duration::from_secs(5)).unwrap(),
            (false, true)
        );
        let not_ready = mailbox
            .host()
            .into_iter()
            .find(|m| m["error"]["code"] == "not_ready")
            .unwrap();
        let boot = not_ready["b"].clone();

        let mut fresh = status("k3h9x0qa", 2, 0);
        fresh["v"] = json!(version);
        mailbox.app(&[fresh.clone()]);
        group
            .poll(|game, _| {
                game.tick_with(&mut waiting, false)?;
                Ok(None::<()>)
            })
            .unwrap();
        group_tick(&mut group, &mut host, false).unwrap();
        let first = reached.recv_timeout(Duration::from_secs(5)).unwrap();
        let first: Vec<Value> = serde_json::from_str(&first).unwrap();
        let first_s = first.iter().find(|m| m["t"] == "welcome").unwrap()["s"]
            .as_u64()
            .unwrap();
        assert!(
            mailbox
                .host()
                .iter()
                .any(|m| m["error"]["code"] == "not_ready")
        );

        let mut paused = fresh.clone();
        paused["s"] = json!(3);
        paused["paused"] = json!(true);
        let early = json!({"v":version,"e":"k3h9x0qa","s":4,"t":"turn","id":"g1",
            "gen":1,"input":"Before ready","state":{"health":40},"offered":[]});
        mailbox.app(&[paused, early]);
        group_tick(&mut group, &mut host, false).unwrap();
        release.send(()).unwrap();
        loop {
            let result = results.recv_timeout(Duration::from_secs(5)).unwrap();
            if result.0 {
                assert!(!result.1);
                break;
            }
        }
        assert!(
            mailbox
                .host()
                .iter()
                .any(|m| m["error"]["code"] == "not_ready")
        );

        fresh["s"] = json!(5);
        mailbox.app(&[fresh]);
        group_tick(&mut group, &mut host, false).unwrap();
        let second = reached.recv_timeout(Duration::from_secs(5)).unwrap();
        let second: Vec<Value> = serde_json::from_str(&second).unwrap();
        let welcome = second.iter().find(|m| m["t"] == "welcome").unwrap();
        let ready_s = welcome["s"].as_u64().unwrap();
        assert!(ready_s > first_s);
        assert_eq!(welcome["e"], "k3h9x0qa");
        assert_eq!(welcome["b"], boot);
        release.send(()).unwrap();
        loop {
            let result = results.recv_timeout(Duration::from_secs(5)).unwrap();
            if result.0 {
                assert!(result.1);
                break;
            }
        }
        group_tick(&mut group, &mut host, false).unwrap();
        let before_ack = mailbox.host();
        let mut ack = status("k3h9x0qa", 6, ready_s);
        ack["v"] = json!(version);
        mailbox.app(&[ack]);
        group_tick(&mut group, &mut host, false).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !mailbox
            .host()
            .iter()
            .any(|m| m["t"] == "status" && m["ack"] == 6)
        {
            group_tick(&mut group, &mut host, false).unwrap();
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        let after_ack = mailbox.host();
        assert_ne!(before_ack, after_ack);
        assert!(
            after_ack
                .iter()
                .any(|m| m["t"] == "status" && m["ack"] == 6)
        );
        group
            .poll(|game, _| {
                let epoch = game.link.epoch.as_ref().unwrap();
                assert_eq!(epoch.e, "k3h9x0qa");
                assert!(!epoch.promoting);
                assert!(epoch.game.as_ref().unwrap().ack >= ready_s);
                Ok(None::<()>)
            })
            .unwrap();
        assert!(
            host.sent
                .iter()
                .all(|event| event["type"] != "response.create")
        );
        let turn = json!({"v":version,"e":"k3h9x0qa","s":7,"t":"turn","id":"g2",
            "gen":2,"input":"After ready","state":{"health":92},"offered":[]});
        mailbox.app(&[turn]);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !host
            .sent
            .iter()
            .any(|event| event["type"] == "response.create")
        {
            group_tick(&mut group, &mut host, false).unwrap();
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        assert_eq!(
            host.sent
                .iter()
                .filter(|event| event["type"] == "response.create")
                .count(),
            1
        );
        let sent = serde_json::to_string(&host.sent).unwrap();
        assert!(sent.contains("After ready"));
        assert!(!sent.contains("Before ready"));
    }
}

#[test]
fn the_first_turn_is_answered_once_before_or_after_the_ready_welcome_is_recorded() {
    for version in [1, 2] {
        for (recorded, turn_first) in [(false, false), (false, true), (true, false), (true, true)] {
            let mailbox = Mailbox::new();
            let (mut game, mut host, stage) = staged(&mailbox, version);
            assert!(stage.replace());
            let ack = ready(&mailbox).unwrap();
            if recorded {
                stage.record();
                let deadline = Instant::now() + Duration::from_secs(5);
                while game.configuring() {
                    game.tick_with(&mut host, false).unwrap();
                    assert!(Instant::now() < deadline);
                }
            }
            let lines = if turn_first {
                // A turn goes before any status with the generation it raises.
                let mut after = status("k3h9x0qa", 4, ack);
                after["gen"] = json!(1);
                [turn(3), after]
            } else {
                [status("k3h9x0qa", 3, ack), turn(4)]
            };
            app(&mailbox, version, lines);
            game.tick_with(&mut host, false).unwrap();
            if !recorded {
                stage.record();
            }
            answered_once(&mut game, &mut host, &mailbox, 4);
        }
    }
}

/// The welcome can also land, and be answered, while BouBou reads the game's file. A pipe in the
/// file's place keeps that read open.
#[cfg(unix)]
#[test]
fn the_first_turn_is_answered_once_if_the_ready_welcome_lands_during_the_read() {
    use std::{
        io::Write,
        os::unix::{ffi::OsStrExt, fs::OpenOptionsExt},
    };

    for version in [1, 2] {
        for recorded in [false, true] {
            let mailbox = Mailbox::new();
            let (mut game, mut host, stage) = staged(&mailbox, version);
            let path = mailbox.0.join("to_boubou.txt");
            let before = fs::read(&path).unwrap();
            fs::remove_file(&path).unwrap();
            let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
            // SAFETY: the path is terminated and outlives the call.
            assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
            let stage = std::thread::scope(|scope| {
                let answer = scope.spawn(|| {
                    // Without waiting, the pipe opens only once BouBou is reading it.
                    let mut options = fs::OpenOptions::new();
                    options.write(true).custom_flags(libc::O_NONBLOCK);
                    let deadline = Instant::now() + Duration::from_secs(5);
                    let mut pipe = loop {
                        match options.open(&path) {
                            Ok(pipe) => break pipe,
                            Err(error) => assert!(Instant::now() < deadline, "{error}"),
                        }
                        std::thread::yield_now();
                    };
                    assert!(stage.replace());
                    let ack = ready(&mailbox).unwrap();
                    if recorded {
                        stage.record();
                        // Usually enough for the receipt. The turn counts once either way.
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    // The next read finds an ordinary file with the same lines.
                    fs::remove_file(&path).unwrap();
                    fs::write(&path, &before).unwrap();
                    app(&mailbox, version, [status("k3h9x0qa", 3, ack), turn(4)]);
                    pipe.write_all(&fs::read(&path).unwrap()).unwrap();
                    stage
                });
                game.tick_with(&mut host, false).unwrap();
                answer.join().unwrap()
            });
            if !recorded {
                stage.record();
            }
            answered_once(&mut game, &mut host, &mailbox, 4);
        }
    }
}

#[test]
fn a_ready_welcome_that_is_never_recorded_does_not_hold_the_game() {
    for version in [1, 2] {
        let mailbox = Mailbox::new();
        let (mut game, mut host, stage) = staged(&mailbox, version);
        assert!(stage.replace());
        let ack = ready(&mailbox).unwrap();
        app(&mailbox, version, [status("k3h9x0qa", 3, ack), turn(4)]);
        game.tick_with(&mut host, false).unwrap();
        game.link.epoch.as_mut().unwrap().heard = Instant::now() - SILENT - HEARTBEAT;
        game.tick_with(&mut host, false).unwrap();
        assert!(game.link.epoch.is_none() && !game.linked());
        // The game heard nothing either, so it starts over while the writer is still stuck.
        app(&mailbox, version, [hello("m4j0y1rb")]);
        game.tick_with(&mut host, false).unwrap();
        assert_eq!(game.link.epoch.as_ref().unwrap().e, "m4j0y1rb");
        stage.record();
        let welcome = until(&mut game, &mut host, &mailbox, |m| m["e"] == "m4j0y1rb");
        assert_eq!(welcome["error"]["code"], "not_ready");
        assert!(!json!(host.sent).to_string().contains("Hi."));
    }
}

#[test]
fn a_turn_sent_before_a_ready_welcome_that_failed_to_land_is_still_too_early() {
    for version in [1, 2] {
        let mailbox = Mailbox::new();
        let (mut game, mut host, stage) = staged(&mailbox, version);
        // A folder in the file's place makes the replacement fail.
        let path = mailbox.0.join("to_game.json");
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(!stage.replace());
        let mut early = turn(3);
        early["input"] = json!("Too early.");
        app(&mailbox, version, [early]);
        game.tick_with(&mut host, false).unwrap();
        stage.record();
        let deadline = Instant::now() + Duration::from_secs(1);
        while game.link.epoch.as_ref().unwrap().handled < 3 {
            game.tick_with(&mut host, false).unwrap();
            assert!(Instant::now() < deadline);
        }
        // The writer keeps trying the same line.
        fs::remove_dir(&path).unwrap();
        until(&mut game, &mut host, &mailbox, |m| m["text"] == true);
        let ack = ready(&mailbox).unwrap();
        app(&mailbox, version, [status("k3h9x0qa", 4, ack), turn(5)]);
        answered_once(&mut game, &mut host, &mailbox, 5);
    }
}

#[test]
fn a_microphone_lost_before_the_session_opens_brings_no_early_welcome() {
    for version in [1, 2] {
        let mailbox = Mailbox::new();
        let (mut game, mut host) = waiting(&mailbox);
        app(&mailbox, version, [hello("k3h9x0qa")]);
        game.tick_with(&mut host, false).unwrap();
        app(&mailbox, version, [status("k3h9x0qa", 2, 1)]);
        game.tick_with(&mut host, false).unwrap();
        host.loading = false;
        game.activate_desktop("k3h9x0qa", "test-runner-key", |_| true);
        game.voice_lost();
        // The runner has not confirmed the session yet.
        assert!(game.link.epoch.as_ref().unwrap().waiting.is_empty());
        // Fresh, so that a slow machine does not hold the welcome back.
        app(&mailbox, version, [status("k3h9x0qa", 3, 1)]);
        let welcome = until(&mut game, &mut host, &mailbox, |m| m["text"] == true);
        assert_eq!(welcome["voice"], false);
    }
}

#[test]
fn a_lost_microphone_takes_back_a_ready_welcome_that_has_not_landed() {
    for version in [1, 2] {
        let mailbox = Mailbox::new();
        let (mut game, mut host, stage) = staged(&mailbox, version);
        game.voice_lost();
        game.tick_with(&mut host, false).unwrap();
        assert_eq!(stage.replace(), version == 1);
        stage.record();
        // Fresh, so that a slow machine does not hold the next welcome back.
        app(&mailbox, version, [status("k3h9x0qa", 3, 1)]);
        let welcome = until(&mut game, &mut host, &mailbox, |m| m["text"] == true);
        assert_eq!(welcome["voice"], false);
    }
}

#[test]
fn the_first_turn_is_answered_once_if_the_microphone_stops_while_the_welcome_lands() {
    for version in [1, 2] {
        let mailbox = Mailbox::new();
        let (mut game, mut host, stage) = staged(&mailbox, version);
        assert!(stage.replace());
        let first = ready(&mailbox).unwrap();
        // The game answers the welcome that offers voice before BouBou can correct it.
        game.voice_lost();
        app(&mailbox, version, [status("k3h9x0qa", 3, first), turn(4)]);
        game.tick_with(&mut host, false).unwrap();
        stage.record();
        // Version 1 was never offered voice, so no newer welcome follows.
        let ack = if version == 1 {
            first
        } else {
            let newer = until(&mut game, &mut host, &mailbox, |m| m["voice"] == false);
            newer["s"].as_u64().unwrap()
        };
        let mut answer = status("k3h9x0qa", 5, ack);
        answer["gen"] = json!(1);
        app(&mailbox, version, [answer]);
        answered_once(&mut game, &mut host, &mailbox, 5);
    }
}

#[test]
fn a_decision_model_withdrawn_while_the_ready_welcome_lands_is_reported() {
    for (landed, recorded) in [(false, false), (true, false), (true, true)] {
        let mailbox = Mailbox::new();
        let mut asking = hello("k3h9x0qa");
        asking["decision_model"] = json!("enabled");
        let (mut game, mut host, stage) = staged_by(&mailbox, 2, asking, |game, host| {
            host.decides = true;
            game.activate(Ready::windows(true));
            game.link.epoch.as_mut().unwrap().guarded_promotion = true;
            // The model is asked for once the session is open.
            game.tick_with(host, false).unwrap();
        });
        if landed {
            assert!(stage.replace());
            let mail = mailbox.host();
            assert!(mail.iter().any(|m| m["decision_model"] == "enabled"));
        }
        if recorded {
            stage.record();
            let deadline = Instant::now() + Duration::from_secs(5);
            while game.configuring() {
                game.tick_with(&mut host, false).unwrap();
                assert!(Instant::now() < deadline);
            }
        }
        host.events.push_back(json!({"type": "session.updated",
            "session": {"id": "session", "decision_model": "disabled"}}));
        game.tick_with(&mut host, false).unwrap();
        if !landed {
            assert!(!stage.replace());
        }
        if !recorded {
            stage.record();
        }
        // Fresh, so that a slow machine does not hold the next welcome back.
        app(&mailbox, 2, [status("k3h9x0qa", 3, 1)]);
        let newest = until(&mut game, &mut host, &mailbox, |m| {
            m["decision_model"] == "unavailable"
        });
        // The chat goes on.
        let ack = newest["s"].as_u64().unwrap();
        app(&mailbox, 2, [status("k3h9x0qa", 4, ack), turn(5)]);
        answered_once(&mut game, &mut host, &mailbox, 5);
    }
}
