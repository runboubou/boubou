use super::*;

#[test]
fn decision_turns_report_only_the_matched_line_after_playback_drains_or_is_cut() {
    for expected in ["completed", "interrupted", "text_only"] {
        let mailbox = Mailbox::new();
        let mut host = Scripted {
            playing: true,
            no_speaker: expected == "text_only",
            ..Scripted::default()
        };
        let mut game = Game::new(vec![mailbox.0.clone()], Ready::windows(false)).unwrap();
        let epoch = "k3h9x0qa";
        let mut greeting = hello(epoch);
        greeting.as_object_mut().unwrap().remove("fallback");
        greeting["decision_turns"] = json!(true);
        app(&mailbox, 2, [greeting]);
        let welcome = until(&mut game, &mut host, &mailbox, |m| {
            m["decision_turns"] == true
        });
        assert_eq!(welcome["decision_model"], "disabled");
        app(
            &mailbox,
            2,
            [status(epoch, 2, welcome["s"].as_u64().unwrap()), turn(3)],
        );
        let say = until(&mut game, &mut host, &mailbox, |m| {
            m["t"] == "say" && m["final"] == true
        });
        assert_eq!(host.played, [1, -2]);
        let mut ack = status(epoch, 4, say["s"].as_u64().unwrap());
        ack["gen"] = json!(1);
        app(&mailbox, 2, [ack]);
        game.beat = Instant::now();
        until(&mut game, &mut host, &mailbox, |m| {
            m["t"] == "status" && m["ack"] == 4
        });
        assert!(mailbox.host().iter().all(|m| m["t"] != "delivery"));
        if expected == "interrupted" {
            app(&mailbox, 2, [json!({"e":epoch,"s":5,"t":"cancel","gen":2})]);
        } else {
            host.playing = false;
        }
        let delivery = until(&mut game, &mut host, &mailbox, |m| m["t"] == "delivery");
        assert_eq!(delivery["status"], expected);
        assert_eq!(delivery["b"], welcome["b"]);
        assert_eq!(delivery["say"], say["s"]);
        for key in ["turn", "e", "gen"] {
            assert_eq!(delivery[key], say[key]);
        }
    }
}

#[test]
fn a_reply_cut_at_its_limit_plays_to_its_end() {
    for confirmed in [true, false] {
        let mailbox = Mailbox::new();
        let mut host = Scripted {
            maximum: confirmed.then_some(8192),
            cuts: true,
            ..Scripted::default()
        };
        let mut game = Game::new(vec![mailbox.0.clone()], Ready::windows(false)).unwrap();
        let mut greeting = v2(hello("k3h9x0qa"));
        greeting.as_object_mut().unwrap().remove("fallback");
        greeting["decision_turns"] = json!(true);
        greeting["max_output_tokens"] = json!(60);
        mailbox.app(&[greeting]);
        let welcome = until(&mut game, &mut host, &mailbox, |m| m["text"] == true);
        assert_eq!(welcome.get("max_output_tokens").is_some(), confirmed);
        let silenced = host.silenced;
        mailbox.app(&[
            v2(status("k3h9x0qa", 2, welcome["s"].as_u64().unwrap())),
            first_turn("k3h9x0qa"),
        ]);
        let delivery = until(&mut game, &mut host, &mailbox, |m| m["t"] == "delivery");
        let mail = mailbox.host();
        let say = mail.iter().find(|m| m["final"] == true).unwrap();
        assert_eq!(host.played, [1, -2]);
        assert_eq!(delivery["status"], "completed");
        assert_eq!(say["text"], "Hello.");
        let incomplete = confirmed.then_some(&Value::Bool(true));
        assert_eq!(say.get("incomplete"), incomplete);
        // The turn itself silences what played before it.
        assert_eq!(host.silenced, silenced + 1);
    }
}

#[test]
fn a_stopped_reply_is_cut_to_what_was_heard_before_the_next_request() {
    let mailbox = Mailbox::new();
    let mut host = Scripted::default();
    let mut game = Game::new(vec![mailbox.0.clone()], Ready::windows(false)).unwrap();
    let cut = |item: &str| {
        json!({"type": "conversation.item.truncate", "event_id": HEARD, "item_id": item,
            "content_index": 0, "audio_end_ms": 40})
    };
    let turn = |s: u64, round: u64| {
        json!({"v": 1, "e": "k3h9x0qa", "s": s, "t": "turn", "id": format!("g{round}"), "gen": round,
            "input": "Hi.", "state": {}, "offered": []})
    };
    // The kinds that the runner got since the last look. The state is a message of its own.
    let mut looked = 0;
    let mut sent = |host: &Scripted| {
        let kinds: Vec<_> = host.sent[looked..]
            .iter()
            .map(|event| event["type"].as_str().unwrap().to_owned())
            .filter(|kind| kind != "session.update")
            .collect();
        looked = host.sent.len();
        kinds
    };
    let truncate = "conversation.item.truncate";
    let input = "conversation.item.create";

    mailbox.app(&[hello("k3h9x0qa")]);
    until(&mut game, &mut host, &mailbox, |m| m["text"] == true);
    mailbox.app(&[status("k3h9x0qa", 2, 1), turn(3, 1)]);
    until(&mut game, &mut host, &mailbox, |m| m["final"] == true);
    assert!(!sent(&host).contains(&truncate.to_owned()));

    // The reply is complete but still plays. The next turn must not see what was not heard.
    (host.playing, host.hangs) = (true, true);
    host.heard = vec![cut("said")];
    mailbox.app(&[turn(4, 2)]);
    game.tick_with(&mut host, false).unwrap();
    let mut kinds = sent(&host);
    assert_eq!(kinds[..2], [truncate, input], "{kinds:?}");
    let deadline = Instant::now() + Duration::from_secs(5);
    while kinds.last().unwrap() != "response.create" {
        assert!(Instant::now() < deadline, "{kinds:?}");
        game.tick_with(&mut host, false).unwrap();
        kinds.extend(sent(&host));
    }

    // This one is not complete, so it is cancelled first.
    host.heard = vec![cut("said"), cut("then")];
    mailbox.app(&[turn(5, 3)]);
    game.tick_with(&mut host, false).unwrap();
    let kinds = sent(&host);
    assert_eq!(
        kinds[..3],
        ["response.cancel", truncate, truncate],
        "{kinds:?}"
    );

    // A runner that refuses it changes nothing.
    let noted = game.link.out.log.len();
    host.events
        .push_back(json!({"type": "error", "error": {"event_id": HEARD, "message": "No."}}));
    game.tick_with(&mut host, false).unwrap();
    assert!(host.events.is_empty());
    assert_eq!(game.link.out.log.len(), noted, "{:?}", game.link.out.log);

    // The items of the last session mean nothing to the next one.
    let before = host.sent.len();
    host.heard = vec![cut("said")];
    mailbox.app(&[hello("m4j0y1rb")]);
    until(&mut game, &mut host, &mailbox, |m| m["e"] == "m4j0y1rb");
    assert_eq!(host.restarts, [true, true]);
    assert!(host.heard.is_empty());
    assert!(host.sent[before..].iter().all(|e| e["type"] != truncate));

    // This session ends while the runner's events are read, and the next one opens on the next tick.
    host.withheld = true;
    let mut first = turn(3, 1);
    first["e"] = json!("m4j0y1rb");
    mailbox.app(&[status("m4j0y1rb", 2, 1), first]);
    let before = host.sent.len();
    let deadline = Instant::now() + Duration::from_secs(5);
    let refused = loop {
        game.tick_with(&mut host, false).unwrap();
        if let Some(sent) = (host.sent[before..].iter()).find(|event| event["type"] == input) {
            break sent["event_id"].clone();
        }
        assert!(Instant::now() < deadline);
    };
    let before = host.sent.len();
    host.events = [json!({"type": "error", "error": {"event_id": refused}})].into();
    (host.withheld, host.heard) = (false, vec![cut("said")]);
    game.tick_with(&mut host, false).unwrap();
    assert!(game.link.session().is_none() && host.heard.is_empty());
    mailbox.app(&[hello("p7w2c5td")]);
    until(&mut game, &mut host, &mailbox, |m| m["e"] == "p7w2c5td");
    assert_eq!(host.restarts, [true, true, true]);
    assert!(host.sent[before..].iter().all(|e| e["type"] != truncate));
}

#[test]
fn a_reply_that_fails_while_it_plays_is_cut_on_the_next_tick() {
    let mailbox = Mailbox::new();
    let mut host = Scripted {
        hangs: true,
        ..Scripted::default()
    };
    let mut game = Game::new(vec![mailbox.0.clone()], Ready::windows(false)).unwrap();
    mailbox.app(&[hello("k3h9x0qa")]);
    until(&mut game, &mut host, &mailbox, |m| m["text"] == true);
    let mut turn = first_turn("k3h9x0qa");
    turn["v"] = json!(1);
    mailbox.app(&[status("k3h9x0qa", 2, 1), turn]);
    let deadline = Instant::now() + Duration::from_secs(5);
    let request = loop {
        game.tick_with(&mut host, false).unwrap();
        if let Some(sent) = (host.sent.iter()).find(|event| event["type"] == "response.create") {
            break sent["response"]["metadata"].clone();
        }
        assert!(Instant::now() < deadline);
    };
    let response = |status| json!({"id": "reply", "status": status, "metadata": request});
    host.events.extend([
        json!({"type": "response.created", "response": response("in_progress")}),
        json!({"type": "response.output_audio.delta", "response_id": "reply", "item_id": "said",
            "delta": STANDARD.encode([1, 0])}),
        json!({"type": "response.done", "response": response("failed")}),
    ]);
    let heard = json!({"type": "conversation.item.truncate", "item_id": "said"});
    host.heard = vec![heard.clone()];
    game.tick_with(&mut host, false).unwrap();
    assert!(host.heard.is_empty() && !host.sent.contains(&heard));
    game.tick_with(&mut host, false).unwrap();
    assert!(host.sent.contains(&heard));
}
