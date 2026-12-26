use super::*;

#[test]
fn held_speech_keeps_its_transcript_when_the_reply_stalls() {
    let mut game = Game::new(talk(), vec![text_reply("Unsent"), text_reply("23")]);
    game.link.speech(game.now);
    game.runner.take(&mut game.link);
    let item = game.runner.speech_started();
    game.link.spoken(game.now);
    game.runner.hear(&item, "Hello?");
    game.step(0);
    let created = game.runner.events.pop_front().unwrap();
    assert_eq!(created["type"], "response.created");
    game.link.runner_event(&created, game.now);
    game.runner.events.clear();
    for _ in 0..31 {
        game.status(0, false);
        game.step(1_000);
    }
    assert_eq!(game.runner.cancels, 1);
    assert_eq!(game.runner.readings, ["Say that again?"]);
    game.before_events(ask("a"));
    game.step(0);
    game.step(0);
    let say = game.mail().into_iter().find(|m| m["t"] == "say").unwrap();
    assert_eq!(
        (say["turn"].as_str(), say["gen"].as_u64()),
        (Some("b1"), Some(0))
    );
    assert_eq!(say["heard"], "Hello?");
    assert_eq!(say["text"], game.runner.readings[0]);
    assert_eq!(game.runner.played, [vec![1, -2]]);
    assert_eq!(game.runner.responses, 2);
    assert_eq!(
        game.answers(),
        [json!({"id":"a","status":"done","text":"23"})]
    );
}

#[test]
fn a_voice_detection_without_a_transcript_or_reply_stays_silent() {
    let mut game = Game::new(talk(), vec![text_reply("23")]);
    game.link.speech(game.now);
    game.runner.take(&mut game.link);
    // Both runners can discard a segment after just this one event.
    game.runner.speech_started();
    game.runner.deliver(&mut game.link, game.now);
    game.link.spoken(game.now);
    for _ in 0..32 {
        game.status(0, false);
        game.step(1_000);
    }
    assert!(game.runner.readings.is_empty() && game.runner.played.is_empty());
    assert!(game.says().is_empty());
    game.ask("a");
    game.step(0);
    assert_eq!(
        game.answers(),
        [json!({"id":"a","status":"done","text":"23"})]
    );
}

#[test]
fn a_speech_turn_cancels_the_reply_and_answers_with_what_was_heard() {
    let reply = |tools, text, calls| Reply { tools, text, calls };
    let replies = vec![
        reply(ALL, "Let me think about that one.", &[]),
        reply(
            ALL,
            "Here.",
            &[("c1", "give_item", r#"{"item":"bandage"}"#)],
        ),
        reply(&[], "Take care with it.", &[]),
    ];
    let mut game = Game::new(talk(), replies);
    game.send(json!({"t": "status", "ack": 0, "gen": 0, "paused": false, "state": {"bag": "bandage"}, "offered": ALL}));
    game.turn("g1", 1, "Tell me a story.");
    game.link.heartbeat(false, true);
    assert_eq!(game.mail().last().unwrap()["mode"], "listening");
    game.speak(Some("Give me a bandage."));
    assert_eq!(
        game.runner.inputs.last().unwrap(),
        r#"[context, not said by the user] {"bag":"bandage"}"#
    );
    let mail = game.mail();
    let act = mail.iter().find(|m| m["t"] == "act").expect("an act");
    assert_eq!(
        (&act["turn"], &act["name"]),
        (&json!("b1"), &json!("give_item"))
    );
    game.send(json!({"t": "result", "call": "c1", "status": "done"}));
    game.step(0);
    let mail = game.mail();
    let says: Vec<_> = mail.iter().filter(|m| m["t"] == "say").collect();
    assert!(says.iter().all(|say| say["turn"] == "b1"), "{says:?}");
    assert!(says.iter().all(|say| say["heard"] == "Give me a bandage."));
    assert_eq!(game.says(), ["Take care with it."]);
}

#[test]
fn a_hold_with_nothing_heard_leaves_the_next_turns_their_replies() {
    let reply = |text| Reply {
        tools: ALL,
        text,
        calls: &[],
    };
    let mut game = Game::new(talk(), vec![reply("Coming."), reply("Hi.")]);
    game.status(0, false);
    // A tap, then speech, then a typed line: each answer goes to its own turn.
    game.speak(None);
    game.speak(Some("Follow me."));
    game.step(2_100);
    game.status(0, false);
    game.turn("g1", 1, "Hello.");
    game.step(0);
    let mail = game.mail();
    let says: Vec<_> = mail.iter().filter(|m| m["t"] == "say").collect();
    let last = |turn: &str| says.iter().rev().find(|say| say["turn"] == turn).cloned();
    assert!(last("b1").is_none(), "{says:?}");
    let b2 = last("b2").expect("b2 answered");
    assert_eq!(
        (&b2["text"], &b2["heard"]),
        (&json!("Coming."), &json!("Follow me."))
    );
    assert_eq!(last("g1").expect("g1 answered")["text"], "Hi.");
    assert!(game.runner.readings.is_empty() && game.runner.played.is_empty());
}

#[test]
fn a_spoken_answer_the_player_moved_on_from_is_cancelled() {
    let reply = |text| Reply {
        tools: ALL,
        text,
        calls: &[],
    };
    for stale in [FOLLOW_CALL, reply("Following.")] {
        let mut game = Game::new(talk(), vec![stale, reply("Stopping.")]);
        game.status(0, false);
        game.link.speech(game.now);
        game.runner.take(&mut game.link);
        let item = game.runner.speech_started();
        game.runner.deliver(&mut game.link, game.now);
        game.link.spoken(game.now);
        game.runner.hear(&item, "Follow me.");
        game.step(0);
        // The player types before the runner's pending answer is delivered.
        game.before_events(
            json!({"t":"turn","id":"g1","gen":1,"input":"Stop.","state":{},"offered":ALL}),
        );
        game.step(0);
        game.step(0);
        let mail = game.mail();
        assert!(
            mail.iter()
                .all(|m| m["t"] != "act" && (m["t"] != "say" || m["turn"] == "g1")),
            "{mail:?}"
        );
        assert_eq!(game.says(), ["Stopping."]);
    }
}

#[test]
fn a_rejected_private_hold_cannot_become_an_automatic_reply() {
    let mut game = Game::new(talk(), vec![]);
    game.link.speech(game.now);
    game.runner.exchange(&mut game.link, game.now);
    let id = game.runner.hold.as_deref().unwrap();
    let rejected = json!({"type":"error","error":{"event_id":id}});
    game.link.runner_event(&rejected, game.now);
    assert!(game.link.session().is_none());
    assert!(game.mail().is_empty());
    assert_eq!(game.runner.responses, 0);
}

#[test]
fn late_audio_cannot_borrow_a_new_hold_or_its_actions() {
    for version in [1, 2] {
        let example = vectors("v2.json");
        let mut game = if version == 2 {
            let mut game = v2_pending(&example, vec![V2_CALL]);
            game.step(0);
            game
        } else {
            Game::new(talk(), vec![FOLLOW_CALL])
        };
        let mut status = example["offer"].clone();
        status["gen"] = json!(3);
        status["offered"] = json!([]);
        game.send(status.clone());
        game.link.speech(game.now);
        game.runner.exchange(&mut game.link, game.now);
        let first = game.runner.hold.clone().unwrap();
        game.link.spoken(game.now);

        // VAD is still draining the first recording when a silent tap gets new permissions.
        status["offered"] = if version == 2 {
            json!(["follow"])
        } else {
            json!(ALL)
        };
        game.send(status);
        game.link.speech(game.now);
        game.runner.exchange(&mut game.link, game.now);
        assert_ne!(game.runner.hold.as_ref(), Some(&first));
        game.link.spoken(game.now);
        for (id, marker) in [("first", json!(first)), ("unknown", Value::Null)] {
            game.runner
                .events
                .push_back(json!({"type":"input_audio_buffer.speech_started",
                "item_id":id, "boubou_hold":marker}));
            game.runner.hear(id, "Follow me.");
        }
        game.step(0);
        assert_eq!(game.runner.responses, 0);
        // Even an automatic response from the old session has no matching request.
        for e in [
            json!({"type":"response.created","response":{"id":"old"}}),
            json!({"type":"response.function_call_arguments.done","response_id":"old","call_id":"old","name":"follow","arguments":"{}"}),
            json!({"type":"response.done","response":{"id":"old","status":"completed"}}),
        ] {
            assert!(game.link.runner_event(&e, game.now).is_none());
        }
        game.step(0);
        assert!(
            game.mail()
                .iter()
                .all(|m| m["t"] != "say" && m["t"] != "act")
        );

        // The next valid hold can still use its own offers, but only once released.
        game.link.speech(game.now);
        game.runner.exchange(&mut game.link, game.now);
        let live = game.runner.speech_started();
        game.runner.hear(&live, "Follow me.");
        game.step(0);
        assert_eq!(game.runner.responses, 0);
        game.link.spoken(game.now);
        game.step(0);
        game.step(0);
        let mail = game.mail();
        let calls: Vec<_> = mail.iter().filter(|m| m["t"] == "act").collect();
        assert_eq!(calls.len(), 1, "{mail:?}");
        assert_eq!(calls[0]["turn"], "b3");
        assert_eq!(calls[0]["name"], "follow");
        assert_eq!(calls[0]["gen"], 3);
        assert!(
            mail.iter()
                .any(|m| m["t"] == "say" && m["turn"] == "b3" && m["heard"] == "Follow me.")
        );
    }
}

#[test]
fn a_tap_after_speech_cancels_the_answer_still_coming() {
    let reply = |text| Reply {
        tools: ALL,
        text,
        calls: &[],
    };
    let mut game = Game::new(talk(), vec![reply("Following you.")]);
    game.status(0, false);
    game.link.speech(game.now);
    game.runner.take(&mut game.link);
    let item = game.runner.speech_started();
    game.runner.deliver(&mut game.link, game.now);
    game.link.spoken(game.now);
    game.runner.hear(&item, "Follow me.");
    game.step(500);
    // A tap before the runner's answer to b1 starts.
    game.link.speech(game.now);
    let cancels = game
        .link
        .out
        .runner
        .iter()
        .filter(|e| e["type"] == "response.cancel")
        .count();
    assert_eq!(cancels, 1);
    game.runner.take(&mut game.link);
    game.link.spoken(game.now);
    game.step(500);
    game.step(0);
    assert!(
        game.mail().iter().all(|m| m["t"] != "say"),
        "{:?}",
        game.mail()
    );
}

#[test]
fn speech_with_no_words_leaves_the_next_turn_its_reply() {
    let reply = |text| Reply {
        tools: ALL,
        text,
        calls: &[],
    };
    let mut game = Game::new(talk(), vec![reply("Hi there.")]);
    game.status(0, false);
    game.link.speech(game.now);
    game.runner.take(&mut game.link);
    let item = game.runner.speech_started();
    game.runner.deliver(&mut game.link, game.now);
    game.link.spoken(game.now);
    // A cough: the runner transcribes nothing and answers nothing.
    game.runner.hear(&item, "");
    game.step(0);
    game.turn("g1", 1, "Hello.");
    game.step(0);
    assert_eq!(game.says(), ["Hi there."]);
    assert!(game.runner.readings.is_empty() && game.runner.played.is_empty());
}
