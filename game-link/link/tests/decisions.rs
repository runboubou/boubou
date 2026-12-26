use super::*;

#[test]
fn decision_turns_update_the_same_tool_in_declared_enum_order() {
    let reply = || Reply {
        tools: &["give_item"],
        ..text_reply("OK.")
    };
    let mut hello = decision_hello();
    hello["tools"][4]["parameters"]["properties"]["item"]["default"] = json!("pear");
    let mut game = Game::with_hello(talk(), vec![reply(), reply()], hello);
    game.status(0, false);
    game.send(
        json!({"t":"turn","id":"g1","gen":1,"input":"Fruit?","state":{},
        "offered":[{"name":"give_item","parameter":"item","values":["pear","apple"]}]}),
    );
    game.step(0);
    game.send(
        json!({"t":"event","id":"g2","gen":1,"kind":"break","facts":{},
        "offered":[{"name":"give_item","parameter":"item","values":["tea"]}]}),
    );
    game.step(0);
    let updates = &game.runner.sessions;
    let item = |i: usize| &updates[i]["tools"][0]["parameters"]["properties"]["item"];
    assert_eq!(item(1)["enum"], json!(["apple", "pear"]));
    assert_eq!(item(1)["default"], "pear");
    assert_eq!(item(2)["enum"], json!(["tea"]));
    assert!(item(2).get("default").is_none());
}

#[test]
fn a_value_subset_preserves_the_schema_requiredness() {
    for (required, calls, accepted) in [
        (false, &[("c", "give_item", "{}")][..], true),
        (true, &[("c", "give_item", "{}")][..], false),
        (
            false,
            &[("c", "give_item", r#"{"item":"pear"}"#)][..],
            false,
        ),
        (
            false,
            &[("c", "give_item", r#"{"item":"apple"}"#)][..],
            true,
        ),
    ] {
        let mut hello = decision_hello();
        hello["tools"][4]["parameters"]["required"] =
            if required { json!(["item"]) } else { json!([]) };
        let reply = Reply {
            tools: &["give_item"],
            calls,
            text: "",
        };
        let correction = Reply {
            tools: &["give_item"],
            ..text_reply("OK.")
        };
        let mut game = Game::with_hello(talk(), vec![reply, correction], hello);
        game.status(0, false);
        game.send(
            json!({"t":"turn","id":"g1","gen":1,"input":"Fruit?","state":{},
            "offered":[{"name":"give_item","parameter":"item","values":["apple"]}]}),
        );
        game.step(0);
        assert_eq!(game.mail().iter().any(|m| m["t"] == "act"), accepted);
    }
}

#[test]
fn decision_turns_never_widen_an_invalid_or_unconfirmed_offer() {
    for (confirmed, parameter, values) in [
        (true, "item", json!(["apple", "unknown"])),
        (true, "missing", json!(["apple"])),
        (false, "item", json!(["apple"])),
    ] {
        let mut hello = decision_hello();
        if !confirmed {
            hello.as_object_mut().unwrap().remove("decision_turns");
            hello["fallback"] = vectors("valid.json")[0]["fallback"].clone();
        }
        let mut game = Game::with_hello(talk(), vec![text_reply("Hi.")], hello);
        game.status(0, false);
        game.send(
            json!({"t":"turn","id":"g1","gen":1,"input":"Fruit?","state":{},
            "offered":[{"name":"give_item","parameter":parameter,"values":values}]}),
        );
        assert_eq!(game.runner.responses, 1);
    }
}

#[test]
fn decision_turns_require_both_peers_and_never_convert_an_event_into_user_speech() {
    let mut link = Link::new("m2p7r4tz".into(), talk());
    let now = Instant::now();
    link.read(&format!("{}\n", decision_hello()), now);
    assert!(!link.file(now).contains("decision_turns"));
    link.runner_event(
        &json!({"type":"session.updated","session":{"id":"live","decision_turns":true}}),
        now,
    );
    let file = link.file(now);
    assert!(
        link.session().is_some() && file.contains(r#""t":"welcome""#),
        "{file}"
    );
    assert!(!file.contains("decision_turns"), "{file}");

    let event = json!({"t":"event","id":"g1","gen":0,"kind":"bell",
        "facts":{"boubou.context":"The ferry arrived."},"offered":ALL});
    let mut ordinary = Game::with_hello(
        talk(),
        vec![FOLLOW_CALL],
        vectors("v2/valid.json")[0].clone(),
    );
    ordinary.send(event.clone());
    assert!(ordinary.runner.inputs.is_empty());

    let mut game = Game::with_hello(talk(), vec![FOLLOW_CALL], decision_hello());
    let mut future = event.clone();
    future["gen"] = json!(1);
    game.send(future);
    assert!(game.runner.inputs.is_empty());
    game.send(event);
    game.step(0);
    assert_eq!(
        game.runner.inputs,
        [format!("{EVENT_MARK} bell The ferry arrived.")]
    );
    assert!(
        game.mail()
            .iter()
            .any(|m| m["t"] == "act" && m["turn"] == "g1" && m["gen"] == 0)
    );
    game.send(json!({"t":"result","call":"c1","status":"silent"}));
    assert_eq!(game.runner.responses, 1);
    assert!(game.runner.readings.is_empty());
    assert_eq!(game.says(), [""]);
    let mail = game.mail();
    let say = mail.iter().find(|m| m["t"] == "say").unwrap();
    assert!(
        mail.iter()
            .any(|m| m["status"] == "silent" && m["say"] == say["s"])
    );
}

fn text_only(game: &mut Game) {
    for event in &mut game.runner.events {
        if event["type"] == "response.output_audio_transcript.delta" {
            event["type"] = json!("response.output_text.delta");
        }
    }
}

#[test]
fn decision_turns_report_only_the_correction_still_available() {
    for stale in [false, true] {
        let again = Reply {
            calls: &[("c2", "follow", "{}")],
            ..FOLLOW_CALL
        };
        let mut game = Game::with_hello(talk(), vec![FOLLOW_CALL, again], decision_hello());
        game.status(0, false);
        game.turn("g1", 1, "Follow me.");
        game.step(0);
        if stale {
            game.status(2, false);
        }
        let reason = "Missing \"target\".";
        for call in ["c1", "c2"] {
            game.send(json!({"t":"result","call":call,"status":"refused","reason":reason}));
            let can_retry = !stale && call == "c1";
            let output = &game.runner.outputs.last().unwrap().1;
            assert_eq!(
                serde_json::from_str::<Value>(output).unwrap(),
                json!({"status":"refused","reason":reason,"can_retry":can_retry})
            );
            game.step(0);
            if !can_retry {
                break;
            }
        }
        assert_eq!(game.runner.responses, if stale { 1 } else { 2 });
    }
}

#[test]
fn decision_turns_give_each_final_line_of_a_turn_its_own_receipt() {
    for (status, lines) in [("done", 2), ("failed", 2), ("silent", 1)] {
        let first = Reply {
            tools: ALL,
            text: "On my way.",
            calls: &[("c1", "follow", "{}")],
        };
        let mut replies = vec![first];
        if status != "silent" {
            replies.push(text_reply("Understood."));
        }
        let mut game = Game::with_hello(talk(), replies, decision_hello());
        game.status(0, false);
        game.send(
            json!({"t":"turn","id":"g1","gen":1,"input":"Follow me","state":{},"offered":ALL}),
        );
        text_only(&mut game);
        game.step(0);
        let mut result = json!({"t":"result","call":"c1","status":status});
        let mut expected = json!({"status":status});
        if status == "failed" {
            result["reason"] = json!("Path blocked.");
            expected = json!({"status":"failed","reason":"Path blocked.","can_retry":false});
        }
        game.send(result);
        let output = &game.runner.outputs[0].1;
        assert_eq!(serde_json::from_str::<Value>(output).unwrap(), expected);
        text_only(&mut game);
        game.step(0);
        text_only(&mut game);
        game.step(0);
        let mail = game.mail();
        let finals: Vec<_> = mail
            .iter()
            .filter(|m| m["t"] == "say" && m["final"] == true)
            .map(|m| (m["s"].clone(), "text_only"))
            .collect();
        let receipts: Vec<_> = mail
            .iter()
            .filter(|m| m["t"] == "delivery" && m["turn"] == "g1")
            .map(|m| (m["say"].clone(), m["status"].as_str().unwrap()))
            .collect();
        assert_eq!(finals.len(), lines, "{status}");
        assert_eq!(receipts, finals, "{status}");
    }
}

#[test]
fn decision_turns_only_unwrap_a_standalone_context() {
    let text = "The ferry arrived.\nGate \"A\".";
    let state = json!({"boubou.context": text});
    let mixed = json!({"boubou.context": text, "open": false});
    let ordinary = vectors("v2/valid.json")[0].clone();
    for (hello, state, expected) in [
        (decision_hello(), &state, text.to_owned()),
        (decision_hello(), &mixed, mixed.to_string()),
        (ordinary, &state, state.to_string()),
    ] {
        let mut game = Game::with_hello(talk(), vec![text_reply("Hi.")], hello);
        game.status(0, false);
        game.send(json!({"t":"turn","id":"g1","gen":1,"input":"Hi","state":state,"offered":[]}));
        game.step(0);
        assert_eq!(
            game.runner.inputs,
            [format!("{STATE_MARK} {expected}"), "Hi".to_owned()]
        );
    }
}

#[test]
fn reviewed_held_offers_can_only_narrow_and_do_not_use_the_next_heartbeat() {
    let subset = json!({"name":"give_item","parameter":"item","values":["apple"]});
    for (menu, expected) in [
        (Some(json!([subset])), Some(&["give_item"][..])),
        (
            Some(json!([subset, "follow"])),
            Some(&["follow", "give_item"][..]),
        ),
        (Some(json!([])), Some(&[][..])),
        (None, None),
        (Some(json!(["give_item"])), None),
        (Some(json!(["wait"])), None),
        (
            Some(json!([{"name":"give_item","parameter":"item","values":["tea"]}])),
            None,
        ),
    ] {
        let mut hello = decision_hello();
        hello["app_reply"] = json!(true);
        hello["review_offers"] = json!(true);
        let replies = expected
            .map(|tools| Reply {
                tools,
                ..text_reply("OK.")
            })
            .into_iter()
            .collect();
        let mut game = Game::with_hello(talk(), replies, hello);
        assert_eq!(game.mail().last().unwrap()["review_offers"], true);
        game.send(json!({"t":"status","ack":0,"gen":1,"paused":false,"state":{},
            "offered":["follow",{"name":"give_item","parameter":"item","values":["apple","pear"]}]}));
        game.speak(Some("Fruit?"));
        assert!(game.runner.tools.is_empty());
        let mut decision = review(&mut game);
        decision["offered"] = json!(["wait"]);
        if let Some(names) = menu {
            decision["review"]["offered"] = names;
        }
        game.send(decision);
        game.step(0);
        assert_eq!(game.runner.responses, u32::from(expected.is_some()));
        if expected.is_some_and(|tools| !tools.is_empty()) {
            let tools = game.runner.sessions.last().unwrap()["tools"]
                .as_array()
                .unwrap();
            let item = &tools.last().unwrap()["parameters"]["properties"]["item"];
            assert_eq!(item["enum"], json!(["apple"]));
        }
    }
}

#[test]
fn decision_turns_use_reviewed_state_with_the_original_speech_offers() {
    let mut hello = decision_hello();
    hello["app_reply"] = json!(true);
    let give = |calls| Reply {
        tools: &["give_item"],
        text: "",
        calls,
    };
    let replies = vec![
        give(&[("c1", "give_item", r#"{"item":"apple"}"#)]),
        give(&[("c2", "give_item", r#"{"item":"pear"}"#)]),
    ];
    let mut game = Game::with_hello(talk(), replies, hello);
    game.send(
        json!({"t":"status","ack":0,"gen":1,"paused":false,"state":{},
        "offered":[{"name":"give_item","parameter":"item","values":["apple"]}]}),
    );
    game.speak(Some("Fruit?"));
    assert!(game.runner.inputs.is_empty());
    let mut decision = review(&mut game);
    decision["offered"] = json!([{"name":"give_item","parameter":"item","values":["pear"]}]);
    decision["state"] = json!({"boubou.context":"The path goes east."});
    game.send(decision.clone());
    game.send(decision);
    assert_eq!(
        game.runner.inputs,
        [format!("{STATE_MARK} The path goes east.")]
    );
    assert_eq!(game.runner.responses, 1);
    assert!(
        game.mail()
            .iter()
            .any(|m| m["t"] == "act" && m["turn"] == "b1" && m["call"] == "c1")
    );
    game.send(json!({"t":"result","call":"c1","status":"refused","reason":"Missing quantity."}));
    game.step(0);
    assert_eq!(game.runner.outputs[1].1, "refused: value was not offered");
    assert!(
        game.mail()
            .iter()
            .all(|m| m["t"] != "act" || m["call"] != "c2")
    );
}

#[test]
fn decision_turns_distinguish_empty_and_missing_audio_from_text_only() {
    for (cut, text, expected) in [
        (false, "", "failed"),
        (false, "Transcript without samples", "failed"),
        (false, "Incomplete stream", "failed"),
        (false, "Written answer", "text_only"),
        (true, "", "failed"),
        (true, "Incomplete stream", "failed"),
        (true, "Written answer", "text_only"),
    ] {
        let mut game = Game::with_hello(talk(), vec![text_reply(text)], decision_hello());
        game.runner.cut = cut;
        game.send(json!({"t":"turn","id":"g1","gen":1,"input":"Hello","state":{},"offered":[]}));
        if expected == "text_only" {
            text_only(&mut game);
        } else if text == "Incomplete stream" {
            let id = game.runner.active.as_deref().unwrap();
            let end = game.runner.events.pop_back().unwrap();
            game.runner.events.extend([
                json!({"type":"response.output_audio.delta","response_id":id,"delta":"AQI="}),
                json!({"type":"response.output_audio.done","response_id":"previous"}),
                end,
            ]);
        }
        game.status(1, true);
        assert!(game.says().is_empty());
        game.status(1, false);
        assert_eq!(game.says(), [text]);
        assert!(game.runner.readings.is_empty());
        assert!(
            game.mail()
                .iter()
                .any(|m| m["t"] == "delivery" && m["status"] == expected)
        );
    }
}
