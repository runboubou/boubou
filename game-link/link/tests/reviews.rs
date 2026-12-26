use super::*;

#[test]
fn a_typed_app_reply_requires_negotiation_but_not_the_decision_model() {
    let mut examples = vectors("v2.json");
    let line = "You told me you like green.";
    let turn = json!({"t":"turn","id":"g1","gen":1,"input":"What color?","state":{},
                      "offered":[],"reply":line});
    for mut plain in [
        Game::new(talk(), vec![]),
        Game::with_hello(talk(), vec![], examples["hello"].clone()),
    ] {
        plain.send(turn.clone());
        assert!(plain.runner.inputs.is_empty());
        assert!(plain.runner.readings.is_empty());
    }

    examples["hello"]["app_reply"] = json!(true);
    let mut game = v2_pending(&examples, vec![]);
    let detection = game.runner.detection.as_ref().unwrap();
    assert_eq!(
        *detection,
        json!({"type":"server_vad","interrupt_response":false,
                                  "silence_duration_ms":30000,"create_response":false})
    );
    game.runner.events.clear();
    game.send(turn.clone());
    assert!(game.runner.inputs.is_empty());
    let rejected = examples["unconfirmed"].as_array().unwrap().last().unwrap();
    game.link.runner_event(rejected, game.now);
    let welcome = &game.mail()[0];
    assert_eq!(welcome["decision_model"], "unavailable");
    assert_eq!(welcome["app_reply"], true);
    game.send(turn.clone());
    game.send(turn);
    assert_eq!(game.runner.inputs, [format!("{STATE_MARK} {{}}")]);
    assert_eq!(game.says(), [line]);
    assert_eq!(game.runner.readings, [line]);
    assert_eq!(game.runner.played, [vec![1, -2]]);
    assert_eq!(game.runner.responses, 0);
    assert_eq!(game.link.out.turns.back().unwrap().reply, line);
}

#[test]
fn missing_or_lost_manual_detection_never_grants_an_automatic_reply() {
    let mut hello = vectors("v2.json")["hello"].clone();
    hello["app_reply"] = json!(true);
    let mut link = Link::new("m2p7r4tz".into(), talk());
    let now = Instant::now();
    link.read(&format!("{hello}\n"), now);
    let missing = json!({"type":"session.updated","session":{"id":"live"}});
    link.runner_event(&missing, now);
    assert!(link.session().is_none());
    let mut rejected = reviewed_game(vec![]);
    rejected.link.speech(rejected.now);
    rejected.runner.take(&mut rejected.link);
    let error = json!({"type":"error","error":{"event_id":rejected.runner.hold}});
    rejected.link.runner_event(&error, rejected.now);
    assert!(rejected.link.session().is_none());
    for unexpected in [
        missing,
        json!({"type":"response.created","response":{"id":"unexpected"}}),
    ] {
        let mut game = reviewed_game(vec![]);
        game.speak(Some("Hello."));
        game.link.runner_event(&unexpected, game.now);
        assert!(game.link.session().is_none() && game.mail().is_empty());
        assert!(game.runner.readings.is_empty());
    }
}

#[test]
fn one_held_input_needs_release_a_final_transcript_and_its_own_ack() {
    let mut game = reviewed_game(vec![]);
    game.link.speech(game.now);
    game.runner.take(&mut game.link);
    let item = game.runner.speech_started();
    game.runner.hear("unknown", "Wrong input.");
    game.runner.hear(&item, "What color?");
    game.step(0);
    assert!(game.mail().iter().all(|m| m["t"] != "say"));
    game.link.spoken(game.now);
    game.status(1, true);
    assert!(game.mail().iter().all(|m| m["t"] != "say"));
    game.status(1, false);
    let mut decision = review(&mut game);
    for (field, wrong) in [
        ("ack", json!(0)),
        ("ack", json!(999)),
        ("gen", json!(0)),
        ("paused", json!(true)),
        ("review", json!({"turn":"b2"})),
    ] {
        let mut invalid = decision.clone();
        invalid[field] = wrong;
        game.send(invalid);
    }
    let line = "You said green.";
    decision["review"]["reply"] = json!(line);
    game.send(decision.clone());
    // A local answer must not leave an unanswered question in the next prompt.
    assert_eq!(game.runner.events[0]["type"], "conversation.item.deleted");
    assert_eq!(game.runner.events[0]["item_id"], item);
    assert!(game.runner.readings.is_empty());
    for wrong in [
        json!({"type":"conversation.item.created","item":{"id":item}}),
        json!({"type":"conversation.item.deleted","item_id":"someone-else"}),
    ] {
        game.link.runner_event(&wrong, game.now);
        game.link.tick(game.now);
        assert!(game.link.out.runner.is_empty());
    }
    game.send(decision);
    game.step(0);
    assert_eq!(game.says(), [line]);
    assert_eq!(game.runner.readings, [line]);
    assert_eq!(game.runner.played, [vec![1, -2]]);
    assert_eq!(game.runner.responses, 0);
    let record = game.link.out.turns.back().unwrap();
    assert_eq!(
        (&*record.turn, &*record.input, &*record.reply),
        ("b1", "What color?", line)
    );
    assert_eq!(game.mail()[0]["heard"], "What color?");
}

#[test]
fn passing_a_review_uses_the_original_input_and_offers_once() {
    let mut game = reviewed_game(vec![V2_CALL]);
    game.speak(Some("Follow me."));
    let decision = review(&mut game);
    assert_eq!(game.runner.responses, 0);
    game.send(decision.clone());
    game.send(decision);
    assert_eq!(game.runner.inputs, [format!("{STATE_MARK} {{}}")]);
    assert_eq!(game.runner.responses, 1);
    assert!(game.runner.readings.is_empty() && game.runner.asides.is_empty());
    let mail = game.mail();
    assert_eq!(mail.len(), 1, "{mail:?}");
    assert_eq!(mail[0]["t"], "act");
    assert_eq!(mail[0]["turn"], "b1");
    assert_eq!(mail[0]["name"], "follow");
}

#[test]
fn a_heard_turn_that_expires_while_paused_reports_the_timeout_once() {
    let mut game = reviewed_game(vec![]);
    game.status(1, true);
    game.speak(Some("Take the first one."));
    game.now += REPLY_LIMIT + HEARTBEAT;
    game.status(1, true);
    assert_eq!(game.runner.events[0]["type"], "conversation.item.deleted");
    game.status(1, false);
    assert_eq!(
        game.link
            .out
            .shown
            .iter()
            .filter(|s| matches!(s, Shown::Note(text) if text.contains("paused")))
            .count(),
        1
    );
    assert!(
        game.mail()
            .iter()
            .all(|m| m["t"] != "say" && m["t"] != "act")
    );
    assert_eq!(game.runner.responses, 0);
}

#[test]
fn expired_or_interrupted_reviews_cannot_answer_later() {
    let mut game = reviewed_game(vec![]);
    game.speak(Some("First."));
    let first = review(&mut game);
    game.now += REVIEW_LIMIT;
    game.send(first);
    assert!(
        game.link
            .out
            .shown
            .iter()
            .any(|s| matches!(s, Shown::Note(text) if text.contains("in time")))
    );
    game.speak(Some("Second."));
    let mut second = review(&mut game);
    second["review"]["reply"] = json!("Too late.");
    game.speak(Some("Third."));
    game.send(second);
    let third = review(&mut game);
    game.status(2, false);
    game.send(third);
    game.speak(Some("  "));
    game.step(0);
    assert!(
        game.mail()
            .iter()
            .all(|m| m["t"] != "say" && m["t"] != "act")
    );
    assert!(game.runner.readings.is_empty() && game.runner.played.is_empty());
    assert_eq!((game.runner.responses, game.runner.cancels), (0, 0));
}

#[test]
fn a_late_transcript_or_review_cannot_cross_a_hold_or_boot() {
    let mut game = reviewed_game(vec![]);
    game.link.speech(game.now);
    game.runner.take(&mut game.link);
    let old = game.runner.speech_started();
    game.step(0);
    game.link.spoken(game.now);
    game.link.speech(game.now);
    game.runner.take(&mut game.link);
    let current = game.runner.speech_started();
    game.link.spoken(game.now);
    game.runner.hear(&old, "Old input.");
    game.step(0);
    assert!(game.mail().iter().all(|m| m["t"] != "say"));
    game.runner.hear(&current, "Current input.");
    game.step(0);
    let mut decision = review(&mut game);
    assert_eq!(decision["review"]["turn"], "b2");
    assert_eq!(game.mail().last().unwrap()["heard"], "Current input.");
    decision["review"]["reply"] = json!("Stale.");
    game.append(decision);
    game.now += SILENT + Duration::from_millis(1);
    game.link.tick(game.now);
    assert!(game.link.session().is_none());
    game.link = Link::new("q5n1c8vy".into(), talk());
    game.step(0);
    assert!(game.link.session().is_none());
    assert_eq!(game.mail()[0]["error"]["code"], "not_ready");
    assert!(game.mail()[0].get("app_reply").is_none());
    assert!(game.runner.readings.is_empty() && game.runner.played.is_empty());
}

#[test]
fn a_delayed_speech_start_cannot_assign_an_old_command_to_a_new_hold() {
    let mut game = reviewed_game(vec![]);
    game.link.speech(game.now);
    game.runner.take(&mut game.link);
    let old = game.runner.speech_started();
    game.link.spoken(game.now);
    // The VAD has not delivered even the first onset when the next hold ends.
    game.link.speech(game.now);
    game.runner.take(&mut game.link);
    game.link.spoken(game.now);
    game.runner.hear(&old, "Old intent.");
    game.runner
        .events
        .push_back(json!({"type":"input_audio_buffer.speech_started","item_id":"untagged"}));
    game.runner.hear("untagged", "Unknown intent.");
    game.step(0);
    assert!(game.mail().iter().all(|m| m["t"] != "say"));
    let current = game.runner.speech_started();
    game.runner.hear(&current, "New intent.");
    game.step(0);
    let say = game.mail().pop().unwrap();
    assert_eq!(say["turn"], "b2");
    assert_eq!(say["heard"], "New intent.");
}

#[test]
fn a_spoken_call_includes_the_request_before_the_action_even_without_reply_text() {
    let mut examples = vectors("v2.json");
    let mut current = v2_pending(&examples, vec![V2_CALL]);
    current.step(0);
    examples["offer"]["gen"] = json!(3);
    current.send(examples["offer"].clone());
    let mut legacy = Game::new(talk(), vec![FOLLOW_CALL]);
    legacy.status(3, false);
    for mut game in [legacy, current] {
        game.speak(Some("Follow me."));
        let mail = game.mail();
        let messages: Vec<_> = mail
            .iter()
            .filter(|m| m["t"] == "say" || m["t"] == "act")
            .collect();
        assert_eq!(messages.len(), 2, "{mail:?}");
        let (heard, act) = (messages[0], messages[1]);
        assert_eq!(heard["t"], "say");
        assert_eq!(heard["text"], "");
        assert_eq!(heard["final"], false);
        assert_eq!(heard["heard"], "Follow me.");
        assert_eq!(act["t"], "act");
        assert_eq!(heard["turn"], act["turn"]);
        assert_eq!(heard["gen"], 3);
        assert_eq!(act["gen"], 3);
        assert!(game.says().is_empty());
    }
}

#[test]
fn app_replies_wait_for_the_result_receipt_and_never_run_the_model_again() {
    let examples = vectors("v2.json");
    let line = "The path is closed. Try the bridge?";
    for status in ["failed", "done"] {
        let mut game = v2_pending(&examples, vec![V2_CALL]);
        game.step(0);
        game.send(examples["offer"].clone());
        game.send(examples["turn"].clone());
        game.step(0);
        assert_eq!(game.mail(), [examples["proposal"].clone()]);
        let result =
            json!({"t":"result","call":"c1","status":status,"reason":"detour","reply":line});
        game.append(result.clone());
        game.link.read(&game.file, game.now);
        game.link.tick(game.now);
        game.runner.take(&mut game.link);
        assert!(game.runner.readings.is_empty() && game.says().is_empty());
        assert_eq!(
            game.runner.outputs,
            [("c1".into(), format!("{status}: detour"))]
        );
        game.step(0);
        game.send(result);
        assert_eq!(game.says(), [line]);
        assert_eq!(game.runner.readings, [line]);
        assert_eq!(game.link.out.turns.back().unwrap().reply, line);
        assert_eq!(game.runner.played, [vec![1, -2]]);
        assert_eq!(game.runner.responses, 1);
    }
}

/// A game that supplies `line` in one kind of message. `asked` and `confirmed` are about long_reply.
fn supplied(kind: &str, line: &str, asked: bool, confirmed: bool) -> Game {
    let mut hello = vectors("valid.json")[0].clone();
    hello["v"] = json!(2);
    hello["app_reply"] = json!(true);
    hello["event_reply"] = json!(true);
    if asked {
        hello["long_reply"] = json!(true);
    }
    let mut game = Game {
        link: Link::new("m2p7r4tz".into(), talk()),
        runner: Runner {
            replies: [FOLLOW_CALL].into(),
            unconfirmed: !confirmed,
            ..Runner::default()
        },
        file: format!("{hello}\n"),
        s: 1,
        now: Instant::now(),
    };
    game.step(0);
    let expected = (asked && confirmed).then(|| json!({"maximum_characters": 4096}));
    assert_eq!(game.mail()[0].get("long_reply"), expected.as_ref());
    assert!(
        !json!(game.runner.sessions)
            .to_string()
            .contains("long_reply")
    );
    game.status(0, false);
    match kind {
        "turn" => game.send(
            json!({"t":"turn","id":"g1","gen":1,"input":"Read it.","state":{},
                                   "offered":[],"reply":line}),
        ),
        "review" => {
            game.speak(Some("Read it."));
            let mut decision = review(&mut game);
            decision["review"]["reply"] = json!(line);
            game.send(decision);
        }
        "event" => game.send(
            json!({"t":"event","id":"g1","gen":0,"kind":"arrival","facts":{},
                                    "reply":line}),
        ),
        "result" => {
            game.turn("g1", 1, "Follow me.");
            game.step(0);
            game.send(json!({"t":"result","call":"c1","status":"done","reply":line}));
        }
        _ => unreachable!(),
    }
    game.step(0);
    game.step(0);
    game
}

#[test]
fn a_confirmed_long_reply_reaches_the_voice_and_the_caption_whole() {
    let line = |length| -> String {
        "Room 41 is open. 请先登记。😀"
            .chars()
            .cycle()
            .take(length)
            .collect()
    };
    for kind in ["turn", "review", "event", "result"] {
        for line in [line(257), line(4096), "😀".repeat(4096)] {
            let mut game = supplied(kind, &line, true, true);
            assert_eq!(game.runner.readings, [&*line], "{kind}");
            assert_eq!(game.says(), [&*line], "{kind}");
            assert_eq!(game.runner.played, [vec![1, -2]], "{kind}");
            assert_eq!(game.link.out.turns.back().unwrap().reply, line);
        }
        for (length, asked, confirmed) in [
            (4097, true, true),
            (257, true, false),
            (257, false, true),
            (257, false, false),
        ] {
            let mut game = supplied(kind, &line(length), asked, confirmed);
            assert!(game.runner.readings.is_empty(), "{kind} {length}");
            assert!(game.says().is_empty(), "{kind} {length}");
        }
        let mut game = supplied(kind, &line(256), false, false);
        assert_eq!(game.says(), [line(256)], "{kind}");
    }
}

#[test]
fn cancelling_while_the_result_is_pending_suppresses_both_caption_and_voice() {
    let examples = vectors("v2.json");
    let mut game = v2_pending(&examples, vec![V2_CALL]);
    game.step(0);
    game.send(examples["offer"].clone());
    game.send(examples["turn"].clone());
    game.step(0);
    game.append(json!({"t":"result","call":"c1","status":"done","reply":"On my way."}));
    game.link.read(&game.file, game.now);
    game.runner.take(&mut game.link);
    game.before_events(json!({"t":"cancel","gen":2}));
    game.step(0);
    assert_eq!(game.runner.outputs, [("c1".into(), "done".into())]);
    assert!(game.says().is_empty() && game.runner.readings.is_empty());
    assert_eq!(game.runner.responses, 1);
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
