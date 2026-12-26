use super::*;

/// The final subtitles of turn `g1` and whether any act went out.
fn ending(game: &mut Game) -> (Vec<Value>, bool) {
    let mail = game.mail();
    let says = mail
        .iter()
        .filter(|m| m["t"] == "say" && m["final"] == true && m["turn"] == "g1")
        .cloned()
        .collect();
    (says, mail.iter().any(|m| m["t"] == "act"))
}

#[test]
fn a_player_turn_nothing_answered_ends_with_a_no_answer_line() {
    let refused = "refused: tool was not offered".to_owned();
    let cases: [(&str, Vec<Reply>, u32); 4] = [
        (
            "an empty reply",
            vec![Reply {
                tools: ALL,
                text: "",
                calls: &[],
            }],
            1,
        ),
        (
            "two proposals under one call ID",
            vec![Reply {
                tools: ALL,
                text: "",
                calls: &[("c1", "follow", "{}"), ("c1", "wait", "{}")],
            }],
            1,
        ),
        (
            "an empty call ID",
            vec![Reply {
                tools: ALL,
                text: "",
                calls: &[("", "follow", "{}")],
            }],
            1,
        ),
        (
            "an empty retry after a refusal",
            vec![
                Reply {
                    tools: ALL,
                    text: "",
                    calls: &[("c1", "follow", "[]")],
                },
                Reply {
                    tools: ALL,
                    text: "",
                    calls: &[],
                },
            ],
            2,
        ),
    ];
    for (case, replies, responses) in cases {
        let mut game = Game::new(talk(), replies);
        game.turn("g1", 1, "Hi");
        game.step(0);
        game.step(0);
        let (says, _) = ending(&mut game);
        assert_eq!(says.len(), 1, "{case}");
        assert_eq!(says[0]["text"], "Say that again?", "{case}");
        assert_eq!(game.runner.readings, ["Say that again?"], "{case}");
        assert_eq!(game.runner.responses, responses, "{case}");
        assert!(game.mail().iter().all(|m| m["t"] != "act"), "{case}");
    }

    // A turn the app reviewed down to no tools.
    let only_call = Reply {
        tools: &[],
        text: "",
        calls: &[("c1", "follow", "{}")],
    };
    let mut game = choosing_game(vec![only_call], &[]);
    game.status(0, false);
    game.send(
        json!({"t":"turn","id":"g1","gen":1,"input":"Stay quiet.","state":{},
        "offered":ALL,"tool_choice":"none"}),
    );
    game.step(0);
    game.step(0);
    let (says, acted) = ending(&mut game);
    assert_eq!(
        (says.len(), &says[0]["text"], acted),
        (
            1,
            &vectors("v2.json")["hello"]["fallback"]["no_answer"][0],
            false
        )
    );
    assert_eq!(game.runner.outputs, [("c1".to_owned(), refused)]);

    // Held speech keeps what was heard.
    let mut game = Game::new(
        talk(),
        vec![Reply {
            tools: &[],
            text: "",
            calls: &[],
        }],
    );
    game.speak(Some("Hello?"));
    game.step(0);
    let say = game
        .mail()
        .into_iter()
        .find(|m| m["t"] == "say" && m["final"] == true)
        .unwrap();
    assert_eq!(
        (&say["text"], &say["heard"]),
        (&json!("Say that again?"), &json!("Hello?"))
    );
}

fn silent_hello(lines: bool) -> Value {
    let mut hello = vectors("valid.json")[0].clone();
    hello["v"] = json!(2);
    hello["silent_failure"] = json!(true);
    hello["app_reply"] = json!(true);
    hello["event_reply"] = json!(true);
    hello["max_output_tokens"] = json!(60);
    if !lines {
        hello.as_object_mut().unwrap().remove("fallback");
    }
    hello
}

#[test]
fn a_silent_failure_ends_a_player_turn_with_one_empty_line() {
    const REFUSED: Reply = Reply {
        calls: &[("c1", "missing", "{}")],
        ..FOLLOW_CALL
    };
    for lines in [true, false] {
        for case in [
            "empty",
            "failed",
            "too long",
            "stalled",
            "refused twice",
            "impossible limit",
            "held",
        ] {
            let first = |text| Reply {
                tools: ALL,
                ..text_reply(text)
            };
            let replies = match case {
                "impossible limit" => vec![],
                "empty" => vec![first("")],
                "held" => vec![text_reply("")],
                "refused twice" => vec![
                    REFUSED,
                    Reply {
                        calls: &[("c2", "missing", "{}")],
                        ..FOLLOW_CALL
                    },
                ],
                _ => vec![first("Partial.")],
            };
            let mut game = Game::with_hello(talk(), replies, silent_hello(lines));
            assert_eq!(game.mail()[0]["silent_failure"], true);
            match case {
                "impossible limit" => send_limited(&mut game, "typed", 0, json!([]), 100_000),
                "held" => {
                    game.speak(Some("Hello?"));
                    let decision = review(&mut game);
                    game.send(decision);
                }
                _ => game.turn("g1", 1, "Hello?"),
            }
            match case {
                "failed" | "too long" => {
                    let response = &mut game.runner.events.back_mut().unwrap()["response"];
                    response["status"] = json!("failed");
                    if case == "too long" {
                        response["status_details"] = json!({"error":{"type":"input_too_long"}});
                    }
                }
                "stalled" => {
                    game.runner.events.truncate(1);
                    for _ in 0..31 {
                        game.status(1, false);
                        game.step(1_000);
                    }
                    assert_eq!(game.runner.cancels, 1);
                }
                _ => {}
            }
            for _ in 0..3 {
                game.step(0);
            }
            assert_eq!(game.says(), [""], "{case}, lines: {lines}");
            let mail = game.mail();
            assert!(mail.iter().all(|m| m["t"] != "delivery"), "{case}");
            assert_eq!(mail.last().unwrap()["incomplete"], json!(null), "{case}");
            assert!(game.runner.readings.is_empty(), "{case}");
            // The link still answers.
            game.runner.replies.push_back(first("Hello."));
            game.turn("g2", 2, "Again?");
            game.step(0);
            assert_eq!(game.says().last().unwrap(), "Hello.", "{case}");
        }
    }
}

#[test]
fn a_silent_failure_keeps_a_refused_proposals_line_and_the_apps_own_lines() {
    let first = Reply {
        calls: &[("c1", "missing", "{}")],
        ..FOLLOW_CALL
    };
    let second = Reply {
        text: "Let me try.",
        ..FOLLOW_CALL
    };
    let replies = vec![first, second, FOLLOW_CALL];
    let mut game = Game::with_hello(talk(), replies, silent_hello(true));
    game.turn("g1", 1, "Follow me.");
    game.step(0);
    game.send(json!({"t":"result","call":"c1","status":"refused","reason":"Busy."}));
    game.step(0);
    assert_eq!(game.says(), ["Let me try."]);
    assert!(game.runner.readings.is_empty());

    game.send(
        json!({"t":"turn","id":"g2","gen":2,"input":"Hi.","state":{},"offered":[],
                     "reply":"Welcome."}),
    );
    game.step(0);
    game.send(
        json!({"t":"event","id":"g3","gen":2,"kind":"bell","facts":{},
                     "reply":"All aboard."}),
    );
    game.step(0);
    game.step(0);
    game.turn("g4", 3, "Follow me.");
    game.step(0);
    game.send(json!({"t":"result","call":"c1","status":"done","reply":"Following."}));
    game.step(0);
    let own = ["Welcome.", "All aboard.", "Following."];
    assert_eq!(game.runner.readings, own);
    assert_eq!(game.says()[1..], own);
}

#[test]
fn a_silent_failure_replaces_the_line_of_the_first_refused_proposal() {
    for calls in [&[("c2", "missing", "{}")][..], &[]] {
        let first = Reply {
            text: "Let me try.",
            calls: &[("c1", "missing", "{}")],
            ..FOLLOW_CALL
        };
        let second = Reply {
            calls,
            ..FOLLOW_CALL
        };
        let replies = vec![first, second];
        let mut game = Game::with_hello(talk(), replies, silent_hello(true));
        game.turn("g1", 1, "Follow me.");
        game.step(0);
        assert_eq!(game.says(), ["Let me try."]);
        game.step(0);
        assert_eq!(game.says(), [""]);
        assert_eq!(game.runner.responses, 2);
        assert!(game.runner.readings.is_empty());
    }
}

#[test]
fn after_an_action_the_turn_keeps_its_last_line() {
    let only_call = Reply {
        tools: &[],
        text: "",
        calls: &[("c2", "wait", "{}")],
    };
    const FOLLOWING: Reply = Reply {
        tools: ALL,
        text: "Following.",
        calls: &[("c1", "follow", "{}")],
    };
    for (case, first, follow_up) in [
        ("a call-only follow-up", FOLLOW_CALL, only_call),
        ("an empty follow-up after a line", FOLLOWING, text_reply("")),
        (
            "a failed follow-up after a line",
            FOLLOWING,
            text_reply("Partial."),
        ),
    ] {
        let mut game = Game::new(talk(), vec![first, follow_up]);
        game.turn("g1", 1, "Follow me.");
        game.step(0);
        let before = game.says();
        game.send(json!({"t":"result","call":"c1","status":"done"}));
        if case.contains("failed") {
            game.runner.events.back_mut().unwrap()["response"]["status"] = json!("failed");
        }
        game.step(0);
        game.step(0);
        // Asking again could have the player repeat an order that already ran. A failed
        // follow-up clears what it streamed with an empty final line.
        let after = if case.contains("failed") {
            vec![String::new()]
        } else {
            before
        };
        assert_eq!(game.says(), after, "{case}");
        assert!(game.runner.readings.is_empty(), "{case}");
        assert_eq!(game.runner.responses, 2, "{case}");
        let acts = game.mail().iter().filter(|m| m["t"] == "act").count();
        assert!(acts <= 1, "{case}");
    }
}

#[test]
fn event_replies_need_their_own_confirmation_and_wait_for_the_event_receipt() {
    let line = "The ferry is at the east dock.";
    let event = json!({"t":"event","id":"g1","gen":0,"kind":"ferry_arrived",
                       "facts":{"dock":"east"},"call":"c1","reply":line});
    for mut plain in [Game::new(talk(), vec![]), reviewed_game(vec![])] {
        assert!(plain.mail().iter().all(|m| m.get("event_reply").is_none()));
        plain.send(event.clone());
        assert!(plain.runner.inputs.is_empty() && plain.runner.readings.is_empty());
    }

    let mut hello = vectors("v2/valid.json")[0].clone();
    hello["event_reply"] = json!(true);
    let mut game = Game::with_hello(talk(), vec![text_reply("All aboard.")], hello);
    let welcome = &game.mail()[0];
    assert_eq!(welcome["decision_model"], "disabled");
    assert_eq!(welcome["event_reply"], true);
    assert!(welcome.get("app_reply").is_none());
    game.append(event);
    game.link.read(&game.file, game.now);
    game.link.tick(game.now);
    game.runner.take(&mut game.link);
    assert_eq!(
        game.runner.inputs,
        [r#"[event, not said by the user] ferry_arrived {"dock":"east"} (call c1)"#]
    );
    assert!(game.runner.readings.is_empty() && game.says().is_empty());
    game.step(0);
    game.step(0);
    assert_eq!(game.says(), [line]);
    assert_eq!(game.runner.readings, [line]);
    assert_eq!(game.runner.played, [vec![1, -2]]);
    assert_eq!(game.runner.responses, 0);
    game.send(json!({"t":"event","id":"g2","gen":0,"kind":"boarding","facts":{}}));
    game.step(0);
    assert_eq!(game.says(), [line, "All aboard."]);
}

#[test]
fn an_interrupted_event_receipt_cannot_start_a_reading() {
    let mut hello = vectors("v2.json")["hello"].clone();
    hello["event_reply"] = json!(true);
    for hold in [false, true] {
        let mut game = Game::with_hello(talk(), vec![text_reply("Hi.")], hello.clone());
        // One event awaits its receipt and another waits behind it.
        for id in ["g1", "g2"] {
            game.append(json!({"t":"event","id":id,"gen":0,"kind":"bell","facts":{},
                               "reply":"Boarding now."}));
        }
        game.link.read(&game.file, game.now);
        game.link.tick(game.now);
        game.runner.take(&mut game.link);
        assert_eq!(game.runner.inputs.len(), 1);
        if hold {
            game.speak(Some("Hello."));
        } else {
            game.before_events(json!({"t":"cancel","gen":1}));
        }
        game.step(0);
        assert_eq!(game.says().len(), usize::from(hold));
        assert!(game.runner.readings.is_empty());
    }
}

#[test]
fn an_event_reply_with_nothing_to_say_ends_without_a_line() {
    for case in ["empty", "only a call", "failed", "stalled"] {
        let reply = match case {
            "only a call" => Reply {
                tools: &[],
                text: "",
                calls: &[("c1", "follow", "{}")],
            },
            "empty" => text_reply(""),
            _ => text_reply("Partial."),
        };
        let mut game = Game::new(talk(), vec![reply, text_reply("23")]);
        game.send(json!({"t":"event","id":"g1","gen":1,"kind":"bell","facts":{}}));
        match case {
            "failed" => {
                game.runner.events.back_mut().unwrap()["response"]["status"] = json!("failed");
            }
            "stalled" => {
                let created = game.runner.events.pop_front().unwrap();
                game.link.runner_event(&created, game.now);
                game.runner.events.clear();
                for _ in 0..31 {
                    game.status(1, false);
                    game.step(1_000);
                }
                assert_eq!(game.runner.cancels, 1);
            }
            _ => {}
        }
        game.step(0);
        game.step(0);
        let (says, acted) = ending(&mut game);
        assert_eq!(says.len(), 1, "{case}");
        assert_eq!(says[0]["text"], "", "{case}");
        assert!(says[0].get("heard").is_none() && !acted, "{case}");
        assert!(game.runner.readings.is_empty(), "{case}");
        assert!(game.runner.played.is_empty(), "{case}");
        assert_eq!(game.runner.responses, 1, "{case}");
        // The next request is not held up.
        game.ask("a");
        game.step(0);
        assert_eq!(
            game.answers(),
            [json!({"id":"a","status":"done","text":"23"})],
            "{case}"
        );
    }
}

#[test]
fn an_event_cannot_act_even_if_the_model_asks() {
    let mut game = Game::new(
        talk(),
        vec![Reply {
            tools: &[],
            text: "Hello.",
            calls: &[("c1", "follow", "{}")],
        }],
    );
    game.send(json!({"t":"event", "id":"g1", "gen":0, "kind":"arrival", "facts":{}}));
    game.step(0);
    assert_eq!(game.says(), ["Hello."]);
    assert!(game.mail().iter().all(|message| message["t"] != "act"));
    assert_eq!(
        game.runner.outputs,
        [("c1".to_owned(), "refused: tool was not offered".to_owned())]
    );
}

#[test]
fn events_are_marked_and_leave_tools_available_for_the_next_turn() {
    let reply = |tools, text, calls| Reply { tools, text, calls };
    let replies = vec![
        reply(ALL, "On my way.", &[("c1", "go_to_marker", "{}")]),
        reply(&[], "I'm here.", &[]),
        reply(&[], "Welcome home.", &[]),
        reply(ALL, "Sure.", &[]),
    ];
    let mut game = Game::new(talk(), replies);
    game.status(0, false);
    game.turn("g1", 1, "Go to the marker.");
    game.send(json!({"t": "result", "call": "c1", "status": "started"}));
    game.send(json!({
        "t": "event", "id": "g2", "gen": 1, "kind": "arrived_4",
        "call": "c1", "facts": {"safe": true}
    }));
    game.send(json!({
        "t": "event", "id": "g3", "gen": 1, "kind": "gate_open",
        "facts": {"hours": 3, "place": "home"}
    }));
    game.turn("g4", 2, "Follow me.");
    assert_eq!(
        game.runner.inputs,
        [
            r#"[context, not said by the user] {"health":100}"#,
            "Go to the marker.",
            r#"[event, not said by the user] arrived_4 {"safe":true} (call c1)"#,
            r#"[event, not said by the user] gate_open {"hours":3,"place":"home"}"#,
            r#"[context, not said by the user] {"health":100}"#,
            "Follow me.",
        ]
    );
    assert!(game.runner.replies.is_empty());
    assert_eq!(
        game.runner.sessions.len(),
        2,
        "events keep the session tools"
    );
}
