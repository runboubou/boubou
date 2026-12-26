use super::*;

#[test]
fn held_speech_is_answered_after_its_release_and_a_tap_leaves_nothing_to_wait_for() {
    let mailbox = Mailbox::new();
    let mut host = Scripted::default();
    let mut game = Game::new(vec![mailbox.0.clone()], Ready::windows(true)).unwrap();
    mailbox.app(&[hello("k3h9x0qa")]);
    let welcome = until(&mut game, &mut host, &mailbox, |m| {
        m["t"] == "welcome" && m["text"] == true
    });
    assert_eq!(welcome["voice"], true);
    let key = if cfg!(windows) {
        "Hold Right Ctrl"
    } else {
        "Press Enter"
    };
    assert!(host.shown.concat().contains(key));
    mailbox.app(&[status("k3h9x0qa", 2, 1)]);

    // A press can silence its reply before the next tick, and only once.
    let silenced = host.silenced;
    game.silence(&mut host).unwrap();
    assert_eq!(host.silenced, silenced);

    // Each press marks its hold with the launcher secret.
    let press = |game: &mut Game, host: &mut Scripted| {
        game.speech_with(Instant::now(), |event| host.send_event(event))
            .unwrap();
        let hold = host.sent.last().unwrap().clone();
        let id = hold["event_id"].clone();
        assert!(id.is_string());
        assert_eq!(
            hold,
            json!({"type": HOLD, "event_id": id, "key": game.runner_key})
        );
        id
    };
    press(&mut game, &mut host);
    game.silence(&mut host).unwrap();
    assert_eq!(host.silenced, silenced + 1);
    game.tick_with(&mut host, true).unwrap();
    assert_eq!(host.silenced, silenced + 1);
    game.unspoken();
    assert!(game.link.epoch.as_ref().unwrap().speaking.is_none());

    let hold = press(&mut game, &mut host);
    host.events.extend([
        json!({"type": "input_audio_buffer.speech_started", "item_id": "take",
            "boubou_hold": hold}),
        json!({"type": "conversation.item.input_audio_transcription.completed",
            "item_id": "take", "transcript": "Hi."}),
    ]);
    // The first pass reads the transcript. The later ones could ask for the reply.
    for _ in 0..3 {
        game.tick_with(&mut host, true).unwrap();
    }
    assert!(
        host.sent
            .iter()
            .all(|event| event["type"] != "response.create")
    );
    // A press closes the line of the reply it cuts off, which reports no end.
    assert!(host.shown.iter().any(|line| line == "[done]"));
    game.spoken(Instant::now());
    // The end of the press does not take back a delivered recording.
    game.unspoken();
    let say = until(&mut game, &mut host, &mailbox, |m| {
        m["t"] == "say" && m["final"] == true
    });
    assert_eq!((&say["turn"], &say["heard"]), (&json!("b2"), &json!("Hi.")));

    // The host learns which replies answer something else than held speech.
    assert_eq!(host.asked, 0);
    for (asked, message) in [
        json!({"v": 1, "e": "k3h9x0qa", "s": 3, "t": "event", "id": "g1", "gen": 0,
            "kind": "door", "facts": {}}),
        json!({"v": 1, "e": "k3h9x0qa", "s": 4, "t": "turn", "id": "g2", "gen": 1, "input": "Hi.",
            "state": {}, "offered": []}),
    ]
    .into_iter()
    .enumerate()
    {
        let turn = message["id"].clone();
        mailbox.app(&[message]);
        until(&mut game, &mut host, &mailbox, |m| {
            m["t"] == "say" && m["final"] == true && m["turn"] == turn
        });
        assert_eq!(host.asked, asked + 1);
    }
}

#[test]
fn a_lost_microphone_is_withdrawn_on_the_same_epoch_and_from_later_ones() {
    let mailbox = Mailbox::new();
    let mut host = Scripted::default();
    let mut game = Game::new(vec![mailbox.0.clone()], Ready::windows(true)).unwrap();
    mailbox.app(&[hello("k3h9x0qa")]);
    let first = until(&mut game, &mut host, &mailbox, |m| {
        m["t"] == "welcome" && m["voice"] == true
    });
    mailbox.app(&[status("k3h9x0qa", 2, 1)]);
    game.voice_lost();
    let later = until(&mut game, &mut host, &mailbox, |m| {
        m["t"] == "welcome" && m["voice"] == false
    });
    assert_eq!((&later["e"], &later["b"]), (&first["e"], &first["b"]));
    assert!(later["s"].as_u64() > first["s"].as_u64());
    assert_eq!(
        (&later["text"], &later["model"]),
        (&json!(true), &first["model"])
    );
    // The session carries on.
    assert_eq!(host.restarts, [true]);
    assert!(game.linked());

    mailbox.app(&[hello("m4j0y1rb")]);
    let next = until(&mut game, &mut host, &mailbox, |m| {
        m["t"] == "welcome" && m["e"] == "m4j0y1rb" && m["text"] == true
    });
    assert_eq!(next["voice"], false);
}

#[test]
fn a_lost_microphone_is_withdrawn_from_a_welcome_that_waits_for_a_paused_game() {
    for version in [1, 2] {
        let mailbox = Mailbox::new();
        let (mut game, mut host) = waiting(&mailbox);
        let app = |mut line: Value| {
            line["v"] = json!(version);
            mailbox.app(&[line]);
        };
        app(hello("k3h9x0qa"));
        until(&mut game, &mut host, &mailbox, |m| m["t"] == "welcome");
        let mut paused = status("k3h9x0qa", 2, 1);
        paused["paused"] = json!(true);
        app(paused);
        until(&mut game, &mut host, &mailbox, |m| {
            m["t"] == "status" && m["ack"] == 2
        });
        host.loading = false;
        game.activate(Ready::windows(true));
        // The session opens, and the welcome waits for the game to resume.
        for _ in 0..5 {
            game.tick_with(&mut host, false).unwrap();
        }
        assert!(game.linked() && game.configuring());
        game.voice_lost();
        app(status("k3h9x0qa", 3, 1));
        let ready = until(&mut game, &mut host, &mailbox, |m| {
            m["t"] == "welcome" && m["text"] == true
        });
        assert_eq!(ready["voice"], false, "version {version}");
        assert!(!host.shown.concat().contains("to talk to the game"));
    }
}

#[test]
fn an_app_reads_when_the_microphone_is_ready() {
    let mut f = DesktopKeyFixture::new();
    let key = f.held();
    // The open can block for long, so this one does not wait for a tick.
    f.game.mic_opening();
    f.reads_mic(json!({"key": key, "state": "preparing"}));
    for (steady, state) in [(true, "ready"), (false, "preparing"), (true, "ready")] {
        f.game.show_mic(Some(steady));
        f.tick();
        f.reads_mic(json!({"key": key, "state": state}));
    }
    // A newer report changes nothing until its press is accepted.
    let (_, earliest, press, _) = key_times(f.sample);
    let newer = f.next_s;
    f.key(100, 400);
    assert!(f.game.claim_talk_key(Some(earliest), press, None).is_some());
    f.game.show_mic(Some(false));
    f.tick();
    f.reads_mic(json!({"key": key, "state": "preparing"}));
    f.game.key_accepted();
    f.game.show_mic(Some(true));
    f.tick();
    f.reads_mic(json!({"key": newer, "state": "ready"}));
    // Once over, a press never returns.
    f.game.show_mic(None);
    f.tick();
    f.reads_mic(Value::Null);
    f.game.show_mic(Some(true));
    assert_eq!(f.game.link.epoch.as_ref().unwrap().mic, None);
}

#[test]
fn a_pause_or_a_new_welcome_ends_the_microphone_state() {
    for pause in [true, false] {
        let mut f = DesktopKeyFixture::new();
        let key = f.held();
        f.game.show_mic(Some(true));
        f.tick();
        f.reads_mic(json!({"key": key, "state": "ready"}));
        if pause {
            let welcome = f.game.link.epoch.as_ref().unwrap().key_welcome.unwrap();
            let mut paused = status("k3h9x0qa", f.next_s, welcome);
            paused["paused"] = json!(true);
            app(&f.mailbox, 2, [paused]);
        } else {
            f.game.offer_desktop_voice(|_| false);
        }
        f.tick();
        f.reads_mic(Value::Null);
        // The hold ends only after this tick.
        assert!(f.game.take_key_reset());
        f.game.show_mic(Some(true));
        f.tick();
        f.reads_mic(Value::Null);
    }
}

#[test]
fn only_an_app_that_asks_gets_the_microphone_state() {
    for asks in [true, false] {
        let mut f = DesktopKeyFixture::asking(asks);
        let confirmed = |f: &DesktopKeyFixture| {
            let welcome = &f.game.link.epoch.as_ref().unwrap().welcome;
            (welcome.talk_key, welcome.mic_state)
        };
        assert_eq!(confirmed(&f), (Some(true), asks.then_some(true)));
        f.held();
        f.game.mic_opening();
        assert_eq!(f.game.link.epoch.as_ref().unwrap().mic.is_some(), asks);
        // Both go and come back together.
        f.game.offer_desktop_voice(|_| false);
        assert_eq!(confirmed(&f), (None, None));
        f.game.offer_desktop_voice(|_| true);
        assert_eq!(confirmed(&f), (Some(true), asks.then_some(true)));
    }
}

/// Only an app that asks for assistance waits for the files. It chats meanwhile, without actions.
#[test]
fn a_desktop_game_is_not_enabled_before_the_host_allows_it() {
    for (version, request, native) in [
        (1, Some("enabled"), true),
        (2, None, true),
        (2, Some("enabled"), false),
    ] {
        let mailbox = Mailbox::new();
        let mut first = hello("k3h9x0qa");
        first["tools"] = json!([{"name": "wait", "description": "Wait here.",
            "parameters": {"type": "object"}}]);
        first["turn_tool_choice"] = json!(true);
        if let Some(request) = request {
            first["decision_model"] = json!(request);
        }
        let (mut game, mut host, stage) = staged_by(&mailbox, version, first, |game, host| {
            host.decides = true;
            game.activate_desktop("k3h9x0qa", "test-runner-key", |_| true);
        });
        assert!(stage.replace());
        stage.record();
        let chat = until(&mut game, &mut host, &mailbox, |m| m["text"] == true);
        assert_eq!(
            chat.get("turn_tool_choice").is_some(),
            version == 2 && native
        );
        let s = chat["s"].as_u64().unwrap();
        let mut turn = turn(4);
        turn["offered"] = json!(["wait"]);
        app(&mailbox, version, [status("k3h9x0qa", 3, s), turn]);
        answered_once(&mut game, &mut host, &mailbox, 4);
        let sent = json!(host.sent).to_string();
        assert_eq!(sent.contains("Wait here."), native);
        assert!(!sent.contains("decision_model"));
        // Fresh, so that a slow machine does not count as a pause.
        let mut fresh = status("k3h9x0qa", 5, s);
        fresh["gen"] = json!(1);
        app(&mailbox, version, [fresh]);
        game.tick_with(&mut host, false).unwrap();
        assert_eq!(game.assistance(), (!native).then_some(false));
        assert!(game.takes_speech());
        assert_eq!(game.configure_assistance(true), !native);
        assert_eq!(game.takes_speech(), native, "not while the model loads");
        if native {
            continue;
        }

        assert!(game.assistance_pending());
        assert_eq!(chat["decision_model"], "unavailable");
        let ready = until(&mut game, &mut host, &mailbox, |m| {
            m["decision_model"] == "enabled"
        });
        assert_eq!((&ready["e"], &ready["b"]), (&chat["e"], &chat["b"]));
        assert_eq!(ready["turn_tool_choice"], true);
        assert_eq!(game.assistance(), None, "no acknowledgement yet");
        let mut seen = status("k3h9x0qa", 6, ready["s"].as_u64().unwrap());
        seen["gen"] = json!(1);
        app(&mailbox, version, [seen]);
        game.tick_with(&mut host, false).unwrap();
        assert_eq!(game.assistance(), Some(true));
        assert!(game.takes_speech());

        // The player turns it off.
        game.withdraw_assistance();
        let off = until(&mut game, &mut host, &mailbox, |m| {
            m["decision_model"] == "unavailable"
        });
        assert!(off.get("turn_tool_choice").is_none());
        assert!(game.configure_assistance(false));
        game.tick_with(&mut host, false).unwrap();
        assert!(!game.assistance_pending());
        let last = host.sent.last().unwrap();
        assert_eq!(last["session"]["decision_model"], "disabled");
    }
}

#[test]
fn every_conversation_asks_anew_whether_its_game_gets_voice() {
    for version in [1, 2] {
        let mailbox = Mailbox::new();
        let (mut game, mut host) = waiting(&mailbox);
        // The microphone stops between two saves. Then another game uses the same folder.
        for (epoch, name, voice) in [
            ("k3h9x0qa", "projectzomboid", true),
            ("m4j0y1rb", "projectzomboid", false),
            ("p8d2w6mf", "example", true),
        ] {
            let mut first = hello(epoch);
            first["game"] = json!(name);
            if version == 2 {
                first["talk_key"] = json!(true);
            }
            app(&mailbox, version, [first]);
            game.tick_with(&mut host, false).unwrap();
            app(&mailbox, version, [status(epoch, 2, 1)]);
            // Nothing is read until the last welcome's delivery is recorded.
            let deadline = Instant::now() + Duration::from_secs(5);
            while game.reserved() != Some(epoch) || !game.eligible() {
                assert!(Instant::now() < deadline);
                game.tick_with(&mut host, false).unwrap();
                std::thread::sleep(Duration::from_millis(5));
            }
            host.loading = false;
            let mut asked = Vec::new();
            game.activate_desktop(epoch, "test-runner-key", |app| {
                asked.push(app == App::Named(name));
                voice
            });
            assert_eq!(asked, [true]);
            let welcome = until(&mut game, &mut host, &mailbox, |m| {
                m["e"] == epoch && m["text"] == true
            });
            assert_eq!(
                welcome["voice"],
                voice && version == 2,
                "version {version}, {epoch}"
            );
        }
    }
}

#[test]
fn desktop_voice_does_not_depend_on_assistance_gate() {
    let mailbox = Mailbox::new();
    let (mut game, _host, _) = connected(&mailbox, true);
    for gate in [DecisionGate::WaitingForFiles, DecisionGate::WaitingForApp] {
        let epoch = game.link.epoch.as_mut().unwrap();
        epoch.hello.decision_model = Some(DecisionRequest::Enabled);
        epoch.welcome.decision_model = Some(DecisionStatus::Unavailable);
        epoch.decision_gate = gate;
        assert!(game.takes_speech());
        assert!(game.talk_until().is_some());
    }
}

#[test]
fn a_microphone_that_works_again_is_offered_on_the_same_conversation() {
    let mailbox = Mailbox::new();
    let (mut game, mut host, mut s) = connected(&mailbox, true);
    let restarts = host.restarts.clone();
    for (n, voice) in [(4, false), (5, true)] {
        game.offer_desktop_voice(|_| voice);
        // Saying it again changes nothing.
        game.offer_desktop_voice(|_| voice);
        let welcome = until(&mut game, &mut host, &mailbox, |m| m["voice"] == voice);
        let newer = welcome["s"].as_u64().unwrap();
        assert!(newer > s && welcome["e"] == "k3h9x0qa" && welcome["text"] == true);
        s = newer;
        app(&mailbox, 2, [status("k3h9x0qa", n, s)]);
        let deadline = Instant::now() + Duration::from_secs(5);
        while game.talk_until().is_some() != voice {
            game.tick_with(&mut host, false).unwrap();
            assert!(Instant::now() < deadline);
        }
    }
    assert!(game.linked());
    assert_eq!(host.restarts, restarts);
}

#[test]
fn the_game_hears_that_voice_is_off_while_action_assistance_loads() {
    for (decides, withdrawn, paused) in [
        (true, false, false),
        (true, false, true),
        (false, false, true),
        (true, true, true),
    ] {
        let mailbox = Mailbox::new();
        let mut greeting = hello("k3h9x0qa");
        greeting["decision_model"] = json!("enabled");
        let (mut game, mut host, s) = connected_by(&mailbox, true, greeting);
        let welcomes = |mailbox: &Mailbox| {
            let mut mail = mailbox.host();
            mail.retain(|m| m["t"] == "welcome");
            mail
        };
        // One pass of the desktop, which always offers its microphone.
        let pass = |game: &mut Game, host: &mut Scripted| {
            game.offer_desktop_voice(|_| true);
            game.tick_with(host, false).unwrap();
            std::thread::sleep(Duration::from_millis(5));
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        assert!(game.talk_until().is_some());

        host.decides = decides;
        host.withheld = true;
        assert!(game.configure_assistance(true));
        let off = loop {
            pass(&mut game, &mut host);
            if let Some(off) = welcomes(&mailbox).pop().filter(|m| m["s"] != s) {
                break off;
            }
            assert!(Instant::now() < deadline);
        };
        assert_eq!((&off["voice"], &off["text"]), (&json!(false), &json!(true)));
        assert_eq!((&off["e"], off.get("talk_key")), (&json!("k3h9x0qa"), None));
        let loading = off["s"].as_u64().unwrap();
        let mut seen = status("k3h9x0qa", 4, s);
        seen["paused"] = json!(paused);
        app(&mailbox, 2, [seen]);
        for _ in 0..5 {
            pass(&mut game, &mut host);
        }
        assert_eq!(welcomes(&mailbox), [off]);
        assert!(!game.takes_speech() && game.talk_until().is_none());

        // The runner answers. The game has only seen the welcome before that.
        if withdrawn {
            game.withdraw_assistance();
        }
        host.withheld = false;
        while game.assistance_pending() {
            pass(&mut game, &mut host);
            assert!(Instant::now() < deadline);
        }
        app(&mailbox, 2, [status("k3h9x0qa", 5, loading)]);
        let enabled = decides && !withdrawn;
        let on = loop {
            pass(&mut game, &mut host);
            let epoch = game.link.epoch.as_ref().unwrap();
            assert!(!enabled || epoch.decision_gate == DecisionGate::WaitingForApp);
            if let Some(on) = welcomes(&mailbox).pop().filter(|m| m["s"] != loading) {
                break on;
            }
            assert!(Instant::now() < deadline);
        };
        // A withdrawal ends before the runner answers, so voice follows it.
        let on = if withdrawn {
            until(&mut game, &mut host, &mailbox, |m| m["voice"] == true)
        } else {
            on
        };
        assert_eq!(
            (&on["voice"], &on["talk_key"]),
            (&json!(true), &json!(true))
        );
        let state = if enabled { "enabled" } else { "unavailable" };
        assert_eq!(on["decision_model"], state);
        app(
            &mailbox,
            2,
            [status("k3h9x0qa", 6, on["s"].as_u64().unwrap())],
        );
        while game.talk_until().is_none() {
            pass(&mut game, &mut host);
            assert!(Instant::now() < deadline);
        }
        assert_eq!(game.assistance(), Some(enabled));
        assert!(game.takes_speech() && host.restarts.len() == 1);
    }
}

#[test]
fn desktop_voice_requires_v2_opt_in_and_recovers_without_losing_text() {
    for version in [1, 2] {
        for wants in [false, true] {
            for initially_ready in [false, true] {
                let mailbox = Mailbox::new();
                let (mut game, mut host) = waiting(&mailbox);
                let mut greeting = hello("k3h9x0qa");
                if wants {
                    greeting["talk_key"] = json!(true);
                }
                app(&mailbox, version, [greeting]);
                until(&mut game, &mut host, &mailbox, |m| m["t"] == "welcome");
                app(&mailbox, version, [status("k3h9x0qa", 2, 1)]);
                game.tick_with(&mut host, false).unwrap();
                host.loading = false;
                game.activate_desktop("k3h9x0qa", "test-runner-key", |_| initially_ready);
                let welcome = until(&mut game, &mut host, &mailbox, |m| m["text"] == true);
                let capable = version == 2 && wants;
                assert_eq!(welcome["voice"], capable && initially_ready);
                assert_eq!(
                    welcome.get("talk_key"),
                    (capable && initially_ready).then_some(&json!(true))
                );
                let mut ack = welcome["s"].as_u64().unwrap();
                app(&mailbox, version, [status("k3h9x0qa", 3, ack)]);
                let deadline = Instant::now() + Duration::from_secs(5);
                while game.connected_app().is_none() {
                    game.tick_with(&mut host, false).unwrap();
                    assert!(Instant::now() < deadline);
                }
                let mut seq = 4;
                let mut previous = initially_ready;
                for ready in [!initially_ready, true] {
                    game.offer_desktop_voice(|_| ready);
                    game.offer_desktop_voice(|_| ready);
                    if capable && ready != previous {
                        let corrected = until(&mut game, &mut host, &mailbox, |m| {
                            m["text"] == true && m["s"].as_u64().is_some_and(|s| s > ack)
                        });
                        assert_eq!(corrected["voice"], ready);
                        assert_eq!(corrected.get("talk_key"), ready.then_some(&json!(true)));
                        ack = corrected["s"].as_u64().unwrap();
                        app(&mailbox, version, [status("k3h9x0qa", seq, ack)]);
                        seq += 1;
                        while game.connected_app().is_none() || game.talk_until().is_some() != ready
                        {
                            game.tick_with(&mut host, false).unwrap();
                            assert!(Instant::now() < deadline);
                        }
                    }
                    previous = ready;
                }
                assert_eq!(game.talk_until().is_some(), capable);
                app(&mailbox, version, [turn(seq)]);
                answered_once(&mut game, &mut host, &mailbox, seq);
            }
        }
    }
}

#[test]
fn a_microphone_that_is_back_before_the_ready_welcome_lands_stays_offered() {
    for version in [1, 2] {
        let mailbox = Mailbox::new();
        let (mut game, mut host, stage) = staged(&mailbox, version);
        game.offer_desktop_voice(|_| false);
        game.offer_desktop_voice(|_| true);
        game.tick_with(&mut host, false).unwrap();
        stage.replace();
        stage.record();
        app(&mailbox, version, [status("k3h9x0qa", 3, 1)]);
        let welcome = until(&mut game, &mut host, &mailbox, |m| m["text"] == true);
        assert_eq!(welcome["voice"], version == 2);
        assert_eq!(
            welcome.get("talk_key"),
            (version == 2).then_some(&json!(true))
        );
    }
}
