use super::*;

#[test]
fn held_speech_is_answered_after_its_release_and_a_tap_leaves_nothing_to_wait_for() {
    let mailbox = Mailbox::new();
    let (mut game, mut host, _) = connected(&mailbox, true);

    // A press can silence its reply before the next tick, and only once.
    let silenced = host.silenced;
    game.silence(&mut host).unwrap();
    assert_eq!(host.silenced, silenced);

    // Each press owns a distinct hold.
    let press = |game: &mut Game, host: &mut Scripted| {
        game.speech_with(Instant::now(), |event| host.send_event(event))
            .unwrap();
        let hold = host.sent.last().unwrap().clone();
        let id = hold["event_id"].clone();
        assert!(id.is_string());
        assert_eq!(hold, json!({"type": HOLD, "event_id": id}));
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
        json!({"v": 2, "e": "k3h9x0qa", "s": 4, "t": "event", "id": "g1", "gen": 0,
            "kind": "door", "facts": {}}),
        json!({"v": 2, "e": "k3h9x0qa", "s": 5, "t": "turn", "id": "g2", "gen": 1, "input": "Hi.",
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
            app(&f.mailbox, [paused]);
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

#[test]
fn every_conversation_asks_anew_whether_its_game_gets_voice() {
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
        first["talk_key"] = json!(true);
        first["named_key"] = json!(true);
        app(&mailbox, [first]);
        game.tick_with(&mut host, false).unwrap();
        app(&mailbox, [status(epoch, 2, 1)]);
        // Nothing is read until the last welcome's delivery is recorded.
        let deadline = Instant::now() + Duration::from_secs(5);
        while game.reserved() != Some(epoch) || !game.eligible() {
            assert!(Instant::now() < deadline);
            game.tick_with(&mut host, false).unwrap();
            std::thread::sleep(Duration::from_millis(5));
        }
        host.loading = false;
        let mut asked = Vec::new();
        game.activate(|app| {
            asked.push(app == App::Named(name));
            voice
        });
        assert_eq!(asked, [true]);
        let welcome = until(&mut game, &mut host, &mailbox, |m| {
            m["e"] == epoch && m["text"] == true
        });
        assert_eq!(welcome["voice"], voice, "{epoch}");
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
        app(&mailbox, [status("k3h9x0qa", n, s)]);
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
fn desktop_voice_requires_v2_opt_in_and_recovers_without_losing_text() {
    for wants in [false, true] {
        for initially_ready in [false, true] {
            let mailbox = Mailbox::new();
            let (mut game, mut host) = waiting(&mailbox);
            let mut greeting = hello("k3h9x0qa");
            if wants {
                greeting["talk_key"] = json!(true);
                greeting["named_key"] = json!(true);
            }
            app(&mailbox, [greeting]);
            until(&mut game, &mut host, &mailbox, |m| m["t"] == "welcome");
            app(&mailbox, [status("k3h9x0qa", 2, 1)]);
            game.tick_with(&mut host, false).unwrap();
            host.loading = false;
            game.activate(|_| initially_ready);
            let welcome = until(&mut game, &mut host, &mailbox, |m| m["text"] == true);
            assert_eq!(welcome["voice"], wants && initially_ready);
            assert_eq!(
                welcome.get("talk_key"),
                (wants && initially_ready).then_some(&json!(true))
            );
            let mut ack = welcome["s"].as_u64().unwrap();
            app(&mailbox, [status("k3h9x0qa", 3, ack)]);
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
                if wants && ready != previous {
                    let corrected = until(&mut game, &mut host, &mailbox, |m| {
                        m["text"] == true && m["s"].as_u64().is_some_and(|s| s > ack)
                    });
                    assert_eq!(corrected["voice"], ready);
                    assert_eq!(corrected.get("talk_key"), ready.then_some(&json!(true)));
                    ack = corrected["s"].as_u64().unwrap();
                    app(&mailbox, [status("k3h9x0qa", seq, ack)]);
                    seq += 1;
                    while game.connected_app().is_none() || game.talk_until().is_some() != ready {
                        game.tick_with(&mut host, false).unwrap();
                        assert!(Instant::now() < deadline);
                    }
                }
                previous = ready;
            }
            assert_eq!(game.talk_until().is_some(), wants);
            app(&mailbox, [turn(seq)]);
            answered_once(&mut game, &mut host, &mailbox, seq);
        }
    }
}

#[test]
fn a_microphone_that_is_back_before_the_ready_welcome_lands_stays_offered() {
    let mailbox = Mailbox::new();
    let (mut game, mut host, stage) = staged(&mailbox);
    game.offer_desktop_voice(|_| false);
    game.offer_desktop_voice(|_| true);
    game.tick_with(&mut host, false).unwrap();
    stage.replace();
    stage.record();
    app(&mailbox, [status("k3h9x0qa", 3, 1)]);
    let welcome = until(&mut game, &mut host, &mailbox, |m| m["text"] == true);
    assert_eq!(welcome["voice"], true);
    assert_eq!(welcome.get("talk_key"), Some(&json!(true)));
}
