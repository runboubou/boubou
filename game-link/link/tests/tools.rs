use super::*;

#[test]
fn tool_choice_applies_to_one_input_and_leaves_arguments_to_the_model() {
    let item = Reply {
        tools: &["give_item"],
        text: "",
        calls: &[("c9", "give_item", r#"{"item":"water"}"#)],
    };
    let mut game = choosing_game(vec![item, text_reply("Good."), FOLLOW_CALL], &["give_item"]);
    let turn = json!({"t":"turn","id":"g1","gen":1,"input":"Pass me some water.",
        "state":{},"offered":ALL,"tool_choice":{"type":"function","name":"give_item"}});
    game.send(turn.clone());
    game.send(turn);
    let act = game.mail().into_iter().find(|m| m["t"] == "act").unwrap();
    assert_eq!(act["name"], "give_item");
    assert_eq!(act["args"], json!({"item":"water"}));
    assert_eq!(game.runner.inputs.last().unwrap(), "Pass me some water.");
    assert_eq!(game.runner.responses, 1);
    game.send(json!({"t":"result","call":"c9","status":"done","reply":"Here."}));
    game.step(0);
    assert_eq!(game.runner.readings, ["Here."]);
    game.send(json!({"t":"turn","id":"g2","gen":2,"input":"How are you?",
        "state":{},"offered":ALL,"tool_choice":"none"}));
    game.step(0);
    assert!(game.says().contains(&"Good.".to_string()));
    game.turn("g3", 3, "Follow me.");
    game.step(0);
    assert!(
        game.mail()
            .iter()
            .any(|m| m["turn"] == "g3" && m["name"] == "follow")
    );
    assert_eq!(game.runner.responses, 3);
}

#[test]
fn tool_choice_limits_the_held_turn_and_its_one_correction() {
    let other = Reply {
        calls: &[("c2", "wait", "{}")],
        ..V2_CALL
    };
    let mut game = choosing_game(vec![V2_CALL, other], &["follow", "follow"]);
    game.status(1, false);
    game.speak(Some("Follow me."));
    let mut decision = review(&mut game);
    decision["review"]["tool_choice"] = json!({"type":"function","name":"follow"});
    game.send(decision.clone());
    game.send(decision);
    assert_eq!(game.runner.responses, 1);
    let act = &game.mail()[0];
    assert_eq!(act["turn"], "b1");
    assert_eq!(act["name"], "follow");
    game.send(json!({"t":"result","call":"c1","status":"refused","reason":"Try again."}));
    game.step(0);
    game.step(0);
    assert_eq!(game.runner.responses, 2);
    assert_eq!(game.runner.outputs[1].1, "refused: tool was not offered");
    assert!(!game.mail().iter().any(|m| m["call"] == "c2"));
    assert!(!game.runner.readings.is_empty());
}

#[test]
fn tool_choice_cannot_borrow_a_new_offer_or_reopen_a_hold() {
    let mut game = choosing_game(vec![], &[]);
    game.send(vectors("v2.json")["offer"].clone());
    game.speak(Some("Wait."));
    let pass = review(&mut game);
    let mut wrong = pass.clone();
    wrong["offered"] = json!(ALL);
    wrong["review"]["tool_choice"] = json!({"type":"function","name":"wait"});
    game.send(wrong);
    game.send(pass);
    game.speak(Some("Follow me."));
    let mut late = review(&mut game);
    late["review"]["tool_choice"] = json!({"type":"function","name":"follow"});
    game.send(json!({"t":"cancel","gen":2}));
    game.send(late);
    assert_eq!(game.runner.responses, 0);
    assert!(game.mail().iter().all(|m| m["t"] != "act"));
}

#[test]
fn tool_choice_needs_live_mutual_confirmation_and_known_tools() {
    let mut turn = vectors("v2.json")["turn"].clone();
    turn["tool_choice"] = json!({"type":"function","name":"follow"});
    let mut legacy = turn.clone();
    legacy["v"] = json!(1);
    assert!(Message::parse(&legacy.to_string()).is_err());
    let mut ordinary = reviewed_game(vec![]);
    turn["gen"] = json!(2);
    ordinary.send(turn.clone());
    ordinary.speak(Some("Follow."));
    let mut speech = review(&mut ordinary);
    speech["review"]["tool_choice"] = json!("none");
    ordinary.send(speech);
    assert_eq!(ordinary.runner.responses, 0);

    let mut game = choosing_game(vec![V2_CALL], &["follow"]);
    game.send(
        json!({"t":"turn","id":"g1","gen":1,"state":{},"input":"Hello.","offered":["missing"],
        "tool_choice":{"type":"function","name":"missing"}}),
    );
    game.turn("g1", 1, "Hello.");
    assert!(game.runner.inputs.is_empty());
    turn["id"] = json!("g2");
    game.send(turn);
    game.step(0);
    assert_eq!(game.runner.responses, 1);
    assert!(
        game.mail()
            .iter()
            .any(|m| m["t"] == "act" && m["name"] == "follow")
    );
}

#[test]
fn a_typed_turn_can_choose_a_tool_without_speech_review() {
    let mut hello = vectors("valid.json")[0].clone();
    hello["turn_tool_choice"] = json!(true);
    let item = Reply {
        tools: &["give_item"],
        text: "",
        calls: &[("c9", "give_item", r#"{"item":"water"}"#)],
    };
    let mut game = Game::with_hello(vec![item, text_reply("Good."), FOLLOW_CALL], hello);
    game.runner.named.push_back("give_item");
    let welcome = &game.mail()[0];
    assert_eq!(welcome["turn_tool_choice"], true);
    assert!(welcome.get("tool_choice").is_none());
    let sessions = game.runner.sessions.len();
    game.send(
        json!({"t":"turn","id":"g1","gen":1,"input":"Pass me some water.","state":{},
            "offered":ALL,"tool_choice":{"type":"function","name":"give_item"}}),
    );
    game.step(0);
    assert_eq!(game.runner.chosen[0]["tools"].as_array().unwrap().len(), 1);
    let act = game.mail().into_iter().find(|m| m["t"] == "act").unwrap();
    assert_eq!(
        (&act["name"], &act["args"]),
        (&json!("give_item"), &json!({"item":"water"}))
    );
    game.send(json!({"t":"result","call":"c9","status":"started"}));
    game.send(
        json!({"t":"turn","id":"g2","gen":2,"input":"How are you?","state":{},
            "offered":ALL,"tool_choice":"none"}),
    );
    game.step(0);
    assert_eq!(game.says(), ["Good."]);
    assert_eq!(game.runner.sessions.len(), sessions);
    // The next turn has every offer again.
    game.turn("g3", 3, "Follow me.");
    game.step(0);
    let mail = game.mail();
    assert!(
        mail.iter()
            .any(|m| m["turn"] == "g3" && m["name"] == "follow")
    );
}

fn chosen_item(kind: &str, replies: Vec<Reply>, menu: Value, choice: &str) -> Game {
    let mut hello = decision_hello();
    hello["turn_tool_choice"] = json!(true);
    if kind != "typed" {
        hello["app_reply"] = json!(true);
    }
    if kind == "narrowed" {
        hello["review_offers"] = json!(true);
    }
    let mut game = Game::with_hello(replies, hello);
    assert_eq!(game.mail()[0]["turn_tool_choice"], true);
    game.runner.named.extend(["give_item", "give_item"]);
    let choice = json!({"type":"function","name":choice});
    if kind == "typed" {
        game.send(
            json!({"t":"turn","id":"g1","gen":1,"input":"Fruit?","state":{},
            "offered":menu,"tool_choice":choice}),
        );
    } else {
        let held = if kind == "narrowed" {
            json!(["follow", "give_item"])
        } else {
            menu.clone()
        };
        game.send(json!({"t":"status","ack":0,"gen":1,"paused":false,"state":{},"offered":held}));
        game.speak(Some("Fruit?"));
        let mut decision = review(&mut game);
        decision["offered"] = json!(ALL);
        decision["review"]["tool_choice"] = choice;
        if kind == "narrowed" {
            decision["review"]["offered"] = menu;
        }
        game.send(decision);
    }
    game.step(0);
    game
}

#[test]
fn a_chosen_tool_keeps_its_narrowed_value_through_the_one_correction() {
    for kind in ["typed", "held", "narrowed"] {
        let give = |calls| Reply {
            tools: &["give_item"],
            text: "",
            calls,
        };
        let replies = vec![
            give(&[("c1", "give_item", r#"{"item":"apple"}"#)]),
            // The runner ignores the choice.
            give(&[("c2", "follow", "{}")]),
        ];
        let menu = json!(["follow", {"name":"give_item","parameter":"item","values":["apple"]}]);
        let mut game = chosen_item(kind, replies, menu, "give_item");
        let sessions = game.runner.sessions.len();
        let mail = game.mail();
        assert!(
            mail.iter().any(|m| m["t"] == "act" && m["call"] == "c1"),
            "{kind}"
        );
        game.send(json!({"t":"result","call":"c1","status":"refused","reason":"Which one?"}));
        game.step(0);
        assert_eq!(game.runner.responses, 2, "{kind}");
        for request in &game.runner.chosen {
            let [tool] = request["tools"].as_array().unwrap().as_slice() else {
                panic!("{kind}: one tool");
            };
            assert_eq!(
                tool["parameters"]["properties"]["item"]["enum"],
                json!(["apple"])
            );
        }
        assert_eq!(game.runner.sessions.len(), sessions, "{kind}");
        assert_eq!(game.runner.outputs[1].1, "refused: tool was not offered");
        assert!(game.mail().iter().all(|m| m["call"] != "c2"), "{kind}");
    }
}

#[test]
fn a_chosen_tool_outside_the_offers_starts_no_reply() {
    let bad = json!([{"name":"give_item","parameter":"item","values":["unknown"]}]);
    for (kind, menu, choice) in [
        ("typed", json!(["follow", "missing"]), "missing"),
        ("typed", bad.clone(), "give_item"),
        ("held", json!(["follow"]), "give_item"),
        ("held", bad, "give_item"),
        // The review took `follow` away.
        ("narrowed", json!(["give_item"]), "follow"),
    ] {
        let mut game = chosen_item(kind, vec![], menu, choice);
        assert_eq!(game.runner.responses, 0, "{kind} {choice}");
        assert!(
            game.mail().iter().all(|m| m["t"] != "act"),
            "{kind} {choice}"
        );
    }
}

#[test]
fn only_offered_tools_reach_the_runner_regardless_of_catalogue_size() {
    let mut hello = decision_hello();
    let prefix = "A\n\t\\\u{8}雪";
    assert_eq!(ascii(&prefix), r#""A\n\t\\\u0008\u96ea""#);
    hello["instructions"] = json!(format!("{prefix}{}", "雪".repeat(1000)));
    let tools = hello["tools"].as_array_mut().unwrap();
    for n in 0..1000 {
        tools.push(json!({"name":format!("t{n}"),"description":"Pick one.","parameters":{"type":"object"}}));
    }
    let names = &[
        "t999", "t9", "t8", "t7", "t6", "t5", "t4", "t3", "t2", "t1", "t0",
    ];
    let mut game = Game::with_hello(
        vec![Reply {
            tools: names,
            ..text_reply("OK.")
        }],
        hello.clone(),
    );
    assert_eq!(
        game.runner.sessions[0]["instructions"],
        hello["instructions"]
    );
    assert_eq!(game.runner.sessions[0]["tools"], json!([]));
    let all = (0..1000).map(|i| format!("t{i}")).collect::<Vec<_>>();
    game.send(json!({"t":"status","ack":0,"gen":0,"paused":false,"state":{},"offered":all}));
    let epoch = game.link.epoch.as_ref().unwrap();
    assert_eq!(epoch.game.as_ref().unwrap().offered.len(), all.len());
    game.send(json!({"t":"turn","id":"g1","gen":1,"input":"Pick.","state":{},"offered":names}));
    game.step(0);
    let tools = game.runner.requests[0]["tools"].as_array().unwrap();
    assert_eq!(tools.iter().map(|t| &t["name"]).collect::<Vec<_>>(), names);
}

#[test]
fn an_older_status_cannot_restore_withdrawn_speech_offers() {
    let mut game = Game::with_hello(vec![text_reply("OK.")], decision_hello());
    game.send(json!({"t":"status","ack":0,"gen":2,"paused":false,
        "state":{"room":"new"},"offered":[]}));
    game.step(900);
    game.send(json!({"t":"status","ack":0,"gen":1,"paused":false,
        "state":{"room":"old"},"offered":["follow"]}));
    game.speak(Some("Hello."));
    assert_eq!(game.runner.requests.len(), 1);
    assert!(game.runner.inputs[0].contains("new"));
    let status = game.link.epoch.as_ref().unwrap().game.as_ref().unwrap();
    assert_eq!(
        game.now.duration_since(status.at),
        Duration::from_millis(900)
    );
}

#[test]
fn typed_and_held_turns_offer_only_the_selected_functions() {
    let replies = vec![
        Reply {
            tools: &["give_item", "follow"],
            text: "One.",
            calls: &[],
        },
        Reply {
            tools: &["wait"],
            text: "Two.",
            calls: &[],
        },
        Reply {
            tools: &[],
            text: "Three.",
            calls: &[],
        },
    ];
    let mut game = Game::new(replies);
    game.send(
        json!({"t":"status", "ack":1, "gen":0, "paused":false, "state":{}, "offered":["wait"]}),
    );
    game.send(json!({"t":"turn", "id":"g1", "gen":1, "input":"One?", "state":{}, "offered":["give_item","unknown","follow"]}));
    let mut tool = vectors("valid.json")[0]["tools"][4].clone();
    tool["type"] = json!("function");
    assert_eq!(game.runner.requests[0]["tools"][0], tool);
    game.step(0);
    game.speak(Some("Two?"));
    game.send(json!({"t":"turn", "id":"g2", "gen":2, "input":"Three?", "state":{}, "offered":[]}));
    game.step(0);
    assert_eq!(game.says(), ["One.", "Two.", "Three."]);
}

#[test]
fn failed_results_and_unknown_offers_disable_tools_for_one_reply() {
    let mut game = Game::new(vec![
        FOLLOW_CALL,
        text_reply("Blocked."),
        text_reply("Hello."),
        Reply {
            tools: ALL,
            ..text_reply("Ready.")
        },
    ]);
    game.turn("g1", 1, "Follow me.");
    game.step(0);
    game.send(json!({"t":"result","call":"c1","status":"failed","reason":"Path blocked."}));
    game.step(0);
    game.send(json!({"t":"turn","id":"g2","gen":2,"input":"Hi.","state":{},"offered":["unknown"]}));
    game.step(0);
    game.turn("g3", 3, "Ready?");
    game.step(0);
    assert_eq!(
        game.runner.outputs,
        [("c1".to_owned(), "failed: Path blocked.".to_owned())]
    );
    assert_eq!(game.says(), ["Blocked.", "Hello.", "Ready."]);
    assert_eq!(game.runner.sessions.len(), 1);
    assert!(game.runner.replies.is_empty());
}
