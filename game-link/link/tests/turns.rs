use super::*;

#[test]
fn a_turn_that_does_not_raise_the_generation_is_ignored() {
    let lost =
        json!({"type":"session.updated","session":{"id":"live","decision_model":"disabled"}});
    for session in ["v1", "tool choice", "lost tool choice"] {
        let replies = vec![FOLLOW_CALL, FOLLOW_CALL, FOLLOW_CALL];
        let mut game = match session {
            "v1" => Game::new(talk(), replies),
            _ => choosing_game(replies, &[]),
        };
        game.turn("g1", 1, "Follow me.");
        game.step(0);
        game.send(json!({"t":"result","call":"c1","status":"started"}));
        game.step(0);
        if session == "lost tool choice" {
            let mut lost = lost.clone();
            lost["session"]["audio"]["input"]["turn_detection"] = json!(game.runner.detection);
            game.link.runner_event(&lost, game.now);
            game.step(0);
            let welcome = game
                .mail()
                .into_iter()
                .find(|m| m["t"] == "welcome")
                .unwrap();
            assert!(welcome.get("tool_choice").is_none());
        }
        let inputs = game.runner.inputs.clone();
        // Another line, then the first one again.
        for (id, input) in [("g2", "Wait."), ("g1", "Follow me.")] {
            game.turn(id, 1, input);
            game.step(0);
        }
        assert_eq!(game.runner.responses, 1, "{session}");
        assert_eq!(game.runner.inputs, inputs, "{session}");
        assert_eq!(game.runner.cancels, 0, "{session}");
    }

    // Nor does it take the words of a hold.
    let mut game = Game::new(talk(), vec![text_reply("Hello.")]);
    game.send(json!({"t":"status","ack":0,"gen":1,"paused":false,"state":{},"offered":[]}));
    game.link.speech(game.now);
    game.runner.take(&mut game.link);
    let item = game.runner.speech_started();
    game.runner.deliver(&mut game.link, game.now);
    game.turn("g1", 1, "Hi");
    game.link.spoken(game.now);
    game.runner.hear(&item, "Hello?");
    game.step(0);
    game.step(0);
    assert_eq!(game.says(), ["Hello."]);
    let say = game.mail().into_iter().find(|m| m["t"] == "say").unwrap();
    assert_eq!(say["heard"], "Hello?");
}

#[test]
fn rejected_inputs_settings_and_results_never_prompt_a_reply() {
    for rejected in ["input", "tools", "event", "result"] {
        let mut game = Game::new(
            talk(),
            vec![Reply {
                tools: ALL,
                text: "",
                calls: &[("c1", "wait", "{}")],
            }],
        );
        match rejected {
            "event" => game.append(json!({"t":"event","id":"g1","gen":1,"kind":"bell","facts":{}})),
            "result" => {
                game.turn("g1", 1, "Wait.");
                game.step(0);
                game.append(json!({"t":"result","call":"c1","status":"done"}));
            }
            _ => game.append(
                json!({"t":"turn","id":"g1","gen":1,"input":"Wait.","state":{},"offered":ALL}),
            ),
        }
        game.append(ask("a"));
        game.link.read(&game.file, game.now);
        game.link.tick(game.now);
        if rejected == "tools" {
            game.runner.take(&mut game.link);
            game.runner.deliver(&mut game.link, game.now);
            game.link.tick(game.now);
            assert_eq!(game.link.out.runner[0]["type"], "session.update");
        }
        let write = game.link.out.runner.pop().unwrap();
        game.runner.exchange(&mut game.link, game.now);
        assert!(game.runner.events.is_empty());
        let error = json!({"type":"error","error":{"type":"invalid_conversation_item",
            "event_id":write["event_id"],"message":"Private input."}});
        game.link.runner_event(&error, game.now);
        game.step(0);
        assert!(
            game.link.session().is_none() && game.mail().is_empty(),
            "{rejected}"
        );
        assert_eq!(game.runner.responses, u32::from(rejected == "result"));
        assert!(
            game.link
                .out
                .log
                .iter()
                .all(|line| !line.contains("Private input."))
        );
    }
}

#[test]
fn newer_receipts_and_heartbeats_do_not_extend_an_unacknowledged_input() {
    let mut game = Game::new(talk(), vec![]);
    game.append(json!({"t":"turn","id":"g1","gen":1,"input":"Hi.","state":{},"offered":[]}));
    game.link.read(&game.file, game.now);
    game.runner.take(&mut game.link);
    let missing = game.runner.events.pop_back().unwrap();
    for i in 1..=10 {
        game.status(if i > 5 { 2 } else { 1 }, false);
        if i == 5 {
            game.turn("g2", 2, "Hello?");
        }
        assert!(game.link.session().is_some());
        game.step(1_000);
    }
    game.link.runner_event(&missing, game.now);
    assert!(game.link.session().is_none() && game.mail().is_empty());
    assert_eq!(game.runner.responses, 0);
}

#[test]
fn a_typed_request_stays_after_the_result_for_the_previous_turn() {
    for delivered in [true, false] {
        let reply = Reply {
            tools: ALL,
            text: "Here.",
            calls: &[],
        };
        let mut game = choosing_game(vec![FOLLOW_CALL, reply], &[]);
        game.turn("g1", 1, "Follow.");
        if delivered {
            game.step(0);
        } else {
            // The runner finished the call but Link hasn't read its events.
            game.runner.active = None;
        }
        let sent = game.runner.inputs.len();
        game.before_events(
            json!({"t":"turn","id":"g2","gen":2,"input":"Rest.","state":{},"offered":ALL}),
        );
        game.before_events(json!({"t":"turn","id":"g3","gen":3,"input":"Wait.","state":{"health":100},"offered":ALL}));
        assert_eq!(game.runner.inputs.len(), sent);
        if delivered {
            game.before_events(
                json!({"t":"result","call":"c1","status":"cancelled","reason":"New turn."}),
            );
        } else {
            game.step(0);
        }
        assert_eq!(game.runner.outputs.len(), 1);
        assert!(game.runner.outputs[0].1.starts_with("cancelled:"));
        assert_eq!(
            &game.runner.inputs[sent..],
            [
                format!(r#"{STATE_MARK} {{"health":100}}"#),
                "Wait.".to_owned()
            ]
        );
        game.step(0);
        assert_eq!(game.says(), ["Here."]);
    }
}

#[test]
fn a_result_after_key_down_settles_the_call_without_retrying_it() {
    let mut game = Game::new(
        talk(),
        vec![FOLLOW_CALL, text_reply("Stopping."), text_reply("23")],
    );
    game.turn("g1", 1, "Follow.");
    game.step(0);
    game.link.speech(game.now);
    game.send(json!({"t":"result","call":"c1","status":"refused","reason":"Busy."}));
    game.ask("a");
    let item = game.runner.speech_started();
    game.runner.deliver(&mut game.link, game.now);
    game.link.spoken(game.now);
    game.runner.hear(&item, "Stop.");
    game.step(0); // Request the spoken reply.
    game.step(0);
    game.step(0);
    assert_eq!(
        game.runner.outputs,
        [("c1".into(), "refused: Busy.".into())]
    );
    assert_eq!(game.says(), ["Stopping."]);
    assert_eq!(
        game.answers(),
        [json!({"id":"a","status":"done","text":"23"})]
    );
}

#[test]
fn a_new_turn_can_race_response_created_without_losing_its_reply() {
    for already_created in [false, true] {
        let mut game = Game::new(talk(), vec![text_reply("Discard."), text_reply("Hi.")]);
        game.ask("a");
        let old = game.runner.events.clone();
        if already_created {
            for _ in 0..2 {
                game.link
                    .runner_event(&game.runner.events.pop_front().unwrap(), game.now);
            }
        }
        game.before_events(
            json!({"t":"turn","id":"g1","gen":1,"input":"Hello.","state":{},"offered":[]}),
        );
        assert_eq!(game.runner.responses, 1);
        assert_eq!(game.answers(), [json!({"id":"a","status":"cancelled"})]);
        game.step(1);
        assert_eq!(game.runner.responses, 2);
        // Even a duplicate create, delayed text and a successful terminal for the old
        // request must not bind to the new create or send a second cancellation.
        for event in old {
            assert!(game.link.runner_event(&event, game.now).is_none());
        }
        game.step(1);
        assert_eq!(game.says(), ["Hi."]);
        assert_eq!(game.answers().len(), 1);
        assert_eq!(game.runner.cancels, 1);
    }
}

#[test]
fn only_the_users_own_stop_is_marked_for_the_runner() {
    let stop = [Some("boubou-stopped")];
    for (end, expected) in [
        ("hold", &stop[..]),
        ("cancel", &stop),
        ("turn", &[None]),
        ("event", &[None]),
        ("status", &[None]),
    ] {
        let mut game = Game::new(talk(), vec![FOLLOW_CALL]);
        game.turn("g1", 1, "Follow me.");
        assert_eq!(game.runner.responses, 1);
        match end {
            "hold" => game.link.speech(game.now),
            "cancel" => game.append(json!({"t":"cancel","gen":2})),
            "turn" => game.append(
                json!({"t":"turn","id":"g2","gen":2,"input":"Come.","state":{},"offered":[]}),
            ),
            "event" => game.append(json!({"t":"event","id":"g2","gen":2,"kind":"door","facts":{}})),
            _ => game.append(
                json!({"t":"status","ack":0,"gen":2,"paused":false,"state":{},"offered":[]}),
            ),
        }
        game.link.read(&game.file, game.now);
        let cancels: Vec<_> = (game.link.out.runner.iter())
            .filter(|event| event["type"] == "response.cancel")
            .map(|event| event["event_id"].as_str())
            .collect();
        assert_eq!(cancels, expected, "{end}");
    }
}

#[test]
fn a_missing_cancel_acknowledgement_ends_the_link_without_another_request() {
    let mut game = Game::new(talk(), vec![text_reply("Discard.")]);
    game.ask("a");
    game.before_events(json!({"t":"cancel","gen":1}));
    game.runner.events.clear();
    game.ask("b");
    for _ in 0..10 {
        game.status(1, false);
        assert!(game.link.session().is_some());
        game.step(1_000);
    }
    assert!(game.link.session().is_none());
    assert!(game.mail().is_empty());
    assert_eq!(game.runner.cancels, 1);
    assert_eq!(game.runner.responses, 1);
}

#[test]
fn a_runner_error_fails_one_turn_not_the_link() {
    let replies = vec![
        Reply {
            tools: ALL,
            text: "Hello.",
            calls: &[],
        },
        Reply {
            tools: ALL,
            text: "Hi, Sam.",
            calls: &[],
        },
    ];
    let mut game = Game::new(talk(), replies);
    game.status(0, false);
    game.turn("g1", 1, "Hi");
    // The runner refuses that response.create instead of answering it.
    let request = &game.runner.events[0]["response"]["metadata"]["boubou_request"];
    let error = json!({"type": "error", "error": {"message": "busy", "event_id": request}});
    (game.runner.events, game.runner.active) = Default::default();
    game.link.runner_event(&error, game.now);
    assert!(
        game.link
            .out
            .log
            .back()
            .unwrap()
            .contains("rejected response.create for the player reply")
    );
    assert_eq!(game.says(), ["Say that again?"]);
    game.step(0);
    game.step(0);
    assert_eq!(game.runner.readings, ["Say that again?"]);
    assert_eq!(game.runner.played, [vec![1, -2]]);
    assert!(game.link.session().is_some());
    game.turn("g2", 2, "Hello?");
    game.step(100);
    assert_eq!(game.says(), ["Say that again?", "Hi, Sam."]);
}

#[test]
fn a_runner_error_for_a_cancelled_reply_says_nothing() {
    let reply = Reply {
        tools: ALL,
        text: "Hello.",
        calls: &[],
    };
    let mut game = Game::new(talk(), vec![reply]);
    game.status(0, false);
    game.turn("g1", 1, "Hi");
    // The player holds the key, which cancels the reply, before the runner refuses it.
    let request = &game.runner.events[0]["response"]["metadata"]["boubou_request"];
    let error = json!({"type": "error", "error": {"message": "busy", "event_id": request}});
    (game.runner.events, game.runner.active) = Default::default();
    game.link.speech(game.now);
    game.runner.take(&mut game.link);
    game.link.runner_event(&error, game.now);
    assert_eq!(game.says(), Vec::<String>::new());
    game.step(0);
    assert!(game.runner.readings.is_empty());
}

#[test]
fn a_reply_cancelled_before_the_runner_reports_it_is_cancelled_once() {
    let reply = |text| Reply {
        tools: ALL,
        text,
        calls: &[],
    };
    let mut game = Game::new(talk(), vec![reply("Once upon a time."), reply("Coming.")]);
    game.status(0, false);
    game.turn("g1", 1, "Tell me a story.");
    // The next turn comes before the runner's response.created for the first reply.
    game.append(json!({"t": "turn", "id": "g2", "gen": 2, "input": "Follow me.", "state": {}, "offered": ALL}));
    game.link.read(&game.file, game.now);
    game.link.tick(game.now);
    game.runner.take(&mut game.link);
    assert_eq!(game.runner.responses, 1, "wait for response.done");
    game.step(0);
    game.step(0);
    assert_eq!(game.says(), ["Coming."]);
}

#[test]
fn a_cancel_terminal_can_confirm_a_stalled_reply_before_its_create_receipt() {
    let mut game = Game::new(talk(), vec![FOLLOW_CALL, text_reply("23")]);
    game.turn("g1", 1, "Follow me.");
    let late = game.runner.events.clone();
    game.runner.events.clear();
    for _ in 0..30 {
        game.status(1, false);
        game.step(1_000);
    }
    assert_eq!(game.runner.cancels, 1);
    let mut end = game.runner.events.pop_front().unwrap();
    let request = &late[0]["response"]["metadata"];
    end["response"]["metadata"] = json!({"boubou_request":"other"});
    game.link.runner_event(&end, game.now);
    game.ask("a");
    assert!(game.runner.readings.is_empty() && game.runner.asides.is_empty());
    end["response"]["metadata"] = request.clone();
    game.link.runner_event(&end, game.now);
    game.step(0);
    assert_eq!(game.runner.readings, ["Say that again?"]);
    for event in late {
        assert!(game.link.runner_event(&event, game.now).is_none());
    }
    game.step(0);
    game.step(0);
    assert_eq!(game.runner.played, [vec![1, -2]]);
    assert_eq!(game.says(), game.runner.readings);
    assert!(game.mail().iter().all(|message| message["t"] != "act"));
    assert_eq!(
        game.answers(),
        [json!({"id":"a","status":"done","text":"23"})]
    );
}

#[test]
fn matching_terminal_failures_without_create_receipts_release_a_waiting_ask() {
    let mut game = Game::new(talk(), vec![text_reply("Discard."), text_reply("23")]);
    game.send(json!({"t":"turn","id":"g1","gen":1,"input":"Hi","state":{},"offered":[]}));
    game.before_events(ask("a"));
    // Drop response.created for both the failed reply and the failed reading.
    for _ in 0..2 {
        let mut end = game.runner.events.pop_back().unwrap();
        game.runner.events.clear();
        end["response"]["status"] = json!("failed");
        game.runner.events.push_back(end);
        game.step(0);
    }
    game.step(0);
    assert_eq!(game.runner.readings, ["Say that again?"]);
    assert!(game.runner.played.is_empty());
    assert_eq!(game.says(), game.runner.readings);
    assert_eq!(
        game.answers(),
        [json!({"id":"a","status":"done","text":"23"})]
    );
}

#[test]
fn a_turn_waits_for_the_result_of_an_action() {
    let replies = vec![
        Reply {
            tools: ALL,
            text: "Coming.",
            calls: &[("c1", "follow", "{}")],
        },
        Reply {
            tools: ALL,
            text: "Fine, I'll stay.",
            calls: &[],
        },
    ];
    let mut game = Game::new(talk(), replies);
    game.status(0, false);
    game.turn("g1", 1, "Follow me.");
    game.step(100);
    game.turn("g2", 2, "No, wait here.");
    assert_eq!(
        game.runner.replies.len(),
        1,
        "no response while c1 waits for its result"
    );
    game.send(json!({"t": "result", "call": "c1", "status": "cancelled", "reason": "The player gave a new order."}));
    game.step(100);
    assert_eq!(game.says(), ["Coming.", "Fine, I'll stay."]);
}

#[test]
fn a_reply_that_stops_or_never_comes_fails_its_turn() {
    let reply = |text| Reply {
        tools: ALL,
        text,
        calls: &[],
    };
    let mut game = Game::new(talk(), vec![reply("Hi."), reply("Hello.")]);
    let wait = |game: &mut Game| {
        for _ in 0..8 {
            game.status(1, false);
            game.step(4_000);
        }
        game.status(1, false);
    };
    game.status(0, false);
    game.turn("g1", 1, "Hello?");
    // The runner starts the first reply and stops after its first words.
    game.runner.events.truncate(2);
    wait(&mut game);
    assert_eq!(game.runner.readings, ["Say that again?"]);
    game.turn("g2", 2, "Still there?");
    // It never starts the second.
    game.runner.events.clear();
    wait(&mut game);
    assert_eq!(game.says(), ["Say that again?", "Say that again?"]);
    // The second response never acquired an ID. Do not speak over unconfirmed work.
    assert_eq!(game.runner.readings.len(), 1);
    assert_eq!(game.runner.played, [vec![1, -2]]);
}

#[test]
fn quiet_time_never_starts_a_request() {
    let mut game = Game::new(
        talk(),
        vec![Reply {
            tools: ALL,
            text: "Hi.",
            calls: &[],
        }],
    );
    game.turn("g1", 1, "Hi.");
    for _ in 0..21 {
        game.status(1, false);
        game.step(1_000);
    }
    assert_eq!(game.runner.responses, 1);
}
