use super::*;

#[test]
fn an_ask_is_one_isolated_request_and_never_plays_or_displays_its_text() {
    let text = "  {\"room\":23}\n";
    let mut game = Game::new(vec![
        Reply {
            tools: ALL,
            ..text_reply("Earlier.")
        },
        text_reply(text),
        text_reply("Welcome."),
        Reply {
            tools: ALL,
            ..text_reply("Later.")
        },
    ]);
    game.turn("g1", 1, "Hello.");
    game.step(0);
    game.link.out.shown.clear();
    game.ask("task-1");
    let created = game.runner.events.pop_front().unwrap();
    game.link.runner_event(&created, game.now);
    let id = &created["response"]["id"];
    assert_eq!(
        game.runner.asides,
        [json!({
            "conversation": "none", "output_modalities": ["text"], "tools": [], "tool_choice": "none",
            "instructions": "  Return a number.\n",
            "input": [{"type":"message","role":"user","content":[{"type":"input_text","text":"Room 23.\n"}]}],
            "metadata": created["response"]["metadata"],
        })]
    );
    for event in [
        json!({"type":"response.output_text.delta","response_id":"other","delta":"wrong"}),
        json!({"type":"response.output_audio_transcript.delta","response_id":id,"delta":"wrong"}),
        json!({"type":"response.output_audio.delta","response_id":id,"delta":"AQA="}),
        json!({"type":"response.function_call_arguments.done","response_id":id,"call_id":"c","name":"wait","arguments":"{}"}),
        json!({"type":"response.output_text.done","response_id":id,"text":"not terminal"}),
    ] {
        assert!(game.link.runner_event(&event, game.now).is_none());
    }
    game.link.heartbeat(true, false);
    assert_eq!(game.mail().last().unwrap()["mode"], "idle");
    assert!(game.answers().is_empty() && game.link.out.shown.is_empty());
    game.before_events(ask("busy"));
    game.before_events(json!({"t":"event","id":"g2","gen":1,"kind":"arrival","facts":{}}));
    assert_eq!(game.runner.responses, 2, "the event waits for the ask");
    game.step(1);
    assert_eq!(
        game.answers(),
        [
            json!({"id":"busy","status":"failed","reason":"busy"}),
            json!({"id":"task-1","status":"done","text":text}),
        ]
    );
    assert!(matches!(&game.link.out.shown[..], [Shown::Input(_)]));
    assert_eq!(game.link.out.turns.len(), 2);
    assert!(game.mail().iter().all(|message| message["t"] != "act"));
    game.step(0);
    game.turn("g3", 2, "Next.");
    game.step(0);
    assert_eq!(game.says(), ["Earlier.", "Welcome.", "Later."]);
    assert_eq!(game.runner.asides.len(), 1);
    assert!(game.runner.outputs.is_empty());
    assert_eq!(game.runner.inputs.len(), 5);
    assert!(!game.runner.inputs.join(" ").contains("23"));
    assert_eq!(game.runner.sessions.len(), 1);
    assert_eq!(game.runner.asides[0]["tool_choice"], "none");
}

#[test]
fn an_ask_waits_for_a_reply_the_tool_result_its_receipt_and_the_follow_up() {
    let mut game = Game::new(vec![
        FOLLOW_CALL,
        text_reply("On my way."),
        text_reply("23"),
    ]);
    game.turn("g1", 1, "Follow me.");
    game.before_events(ask("first"));
    game.before_events(ask("second"));
    game.step(0);
    assert_eq!(
        game.answers(),
        [json!({"id":"second","status":"failed","reason":"busy"})]
    );
    assert_eq!(game.runner.responses, 1);
    game.append(json!({"t":"result","call":"c1","status":"done"}));
    game.link.read(&game.file, game.now);
    game.link.tick(game.now);
    game.runner.take(&mut game.link);
    assert_eq!(game.runner.responses, 1);
    assert_eq!(game.runner.events[0]["item"]["call_id"], "c1");
    game.link.runner_event(
        &json!({"type":"conversation.item.created","item":{"id":"other"}}),
        game.now,
    );
    game.link.tick(game.now);
    assert!(game.link.out.runner.is_empty());
    game.step(0);
    assert_eq!(game.runner.responses, 2);
    assert!(game.runner.asides.is_empty());
    game.step(0);
    assert_eq!(game.runner.asides.len(), 1);
    game.step(0);
    assert_eq!(
        game.answers()[1],
        json!({"id":"first","status":"done","text":"23"})
    );
    assert_eq!(game.says(), ["On my way."]);
}

#[test]
fn repeated_call_notifications_settle_once_before_an_ask() {
    for conflicting in [false, true] {
        let mut game = Game::new(vec![FOLLOW_CALL, text_reply("23")]);
        game.turn("g1", 1, "Follow.");
        let created = game.runner.events.pop_front().unwrap();
        game.link.runner_event(&created, game.now);
        let mut repeated = game.runner.events[0].clone();
        if conflicting {
            repeated["name"] = json!("wait");
        }
        game.link.runner_event(&repeated, game.now);
        game.before_events(ask("a"));
        game.step(0);
        let acts = game.mail().into_iter().filter(|m| m["t"] == "act").count();
        assert_eq!(acts, usize::from(!conflicting));
        if conflicting {
            assert!(game.runner.outputs[0].1.starts_with("refused"));
            // Nothing answered the player, so a no_answer line comes before the ask.
            game.step(0);
            assert_eq!(game.runner.readings, ["Say that again?"]);
        } else {
            assert!(game.runner.outputs.is_empty());
            game.send(json!({"t":"result","call":"c1","status":"started"}));
        }
        game.step(0);
        assert_eq!(game.runner.outputs.len(), 1);
        assert_eq!(
            game.answers(),
            [json!({"id":"a","status":"done","text":"23"})]
        );
    }
}

#[test]
fn an_ask_arriving_during_a_hold_waits_for_the_spoken_reply() {
    let mut game = Game::new(vec![text_reply("Hi."), text_reply("23")]);
    game.link.speech(game.now);
    game.ask("a");
    assert!(game.runner.asides.is_empty());
    let item = game.runner.speech_started();
    game.runner.deliver(&mut game.link, game.now);
    game.link.spoken(game.now);
    game.step(0);
    assert!(game.runner.asides.is_empty());
    game.runner.hear(&item, "Hello.");
    game.step(0); // Request the spoken reply.
    game.step(0);
    game.step(0);
    assert_eq!(game.says(), ["Hi."]);
    assert_eq!(
        game.answers(),
        [json!({"id":"a","status":"done","text":"23"})]
    );
}

#[test]
fn a_new_hold_cancels_a_waiting_or_active_ask() {
    for waiting in [false, true] {
        let mut game = Game::new(vec![
            Reply {
                tools: if waiting { ALL } else { &[] },
                ..text_reply("Discard.")
            },
            Reply {
                tools: ALL,
                ..text_reply("Hi.")
            },
        ]);
        game.status(0, false);
        if waiting {
            game.turn("g1", 1, "Hello?");
        }
        game.before_events(ask("a"));
        game.speak(Some("Hello."));
        assert_eq!(game.answers(), [json!({"id":"a","status":"cancelled"})]);
        assert_eq!(game.says(), ["Hi."]);
        assert_eq!(game.runner.cancels, 1);
        assert_eq!(game.runner.asides.len(), usize::from(!waiting));
    }
}

#[test]
fn a_hold_interrupts_a_turn_still_waiting_for_its_receipts() {
    let mut game = Game::new(vec![text_reply("Stopping."), FOLLOW_CALL]);
    game.append(json!({"t":"turn","id":"g1","gen":1,"input":"Follow.","state":{},"offered":ALL}));
    game.append(ask("a"));
    game.link.read(&game.file, game.now);
    game.link.tick(game.now);
    game.speak(Some("Stop."));
    game.step(0);
    assert_eq!(game.answers(), [json!({"id":"a","status":"cancelled"})]);
    assert_eq!(game.says(), ["Stopping."]);
    assert!(game.mail().iter().all(|message| message["t"] != "act"));
    assert_eq!(game.runner.responses, 1);
}

#[test]
fn an_ask_passes_the_complete_input_to_the_model() {
    let input = "雪".repeat(1000);
    let mut game = Game::new(vec![text_reply("Result.")]);
    game.send(json!({"t":"ask","id":"a","instructions":"\n😀","input":input}));
    assert_eq!(
        game.runner.asides[0]["input"][0]["content"][0]["text"],
        input
    );
    game.step(1);
    assert_eq!(
        game.answers(),
        [json!({"id":"a","status":"done","text":"Result."})]
    );
}

#[test]
fn ask_errors_and_unsuccessful_terminals_discard_partial_text() {
    for status in [
        "rejected",
        "input_too_long",
        "overflow",
        "failed",
        "incomplete",
        "cancelled",
    ] {
        let mut game = Game::new(vec![text_reply("Discard."), text_reply("Fresh.")]);
        notes(&mut game);
        game.ask("a");
        let request = &game.runner.events[0]["response"]["metadata"]["boubou_request"];
        let error =
            json!({"type":"error","error":{"event_id":request,"code":status,"message":"Room 23."}});
        if matches!(status, "rejected" | "input_too_long") {
            game.runner.events.clear();
            game.runner.active = None;
            game.link.runner_event(&error, game.now);
        } else {
            let mut end = game.runner.events.pop_back().unwrap();
            if status == "overflow" {
                end["response"]["status"] = json!("failed");
                end["response"]["status_details"] =
                    json!({"error":{"type":"invalid_request_error","code":"input_too_long"}});
            } else {
                end["response"]["status"] = json!(status);
            }
            game.runner
                .events
                .push_back(json!({"type":"error","error":{"message":"Room 23."}}));
            game.step(0);
            assert!(game.answers().is_empty(), "wait for response.done");
            game.runner.active = None;
            game.link.runner_event(&end, game.now);
            game.link.runner_event(&end, game.now);
        }
        let expected = if status == "cancelled" {
            json!({"id":"a","status":"cancelled"})
        } else if matches!(status, "input_too_long" | "overflow") {
            json!({"id":"a","status":"failed","reason":"too_long"})
        } else {
            json!({"id":"a","status":"failed","reason":"error"})
        };
        assert_eq!(game.answers(), [expected]);
        let diagnostic = game.link.out.log.back().unwrap();
        match status {
            "rejected" | "input_too_long" => {
                assert!(diagnostic.contains("rejected response.create for the app query"))
            }
            "overflow" => assert!(diagnostic.contains("app query with status failed")),
            "cancelled" => assert!(diagnostic.ends_with("The session reported an error.")),
            _ => assert!(diagnostic.contains(&format!("app query with status {status}"))),
        }
        game.ask("b");
        game.link.runner_event(&error, game.now);
        game.step(1);
        assert!(
            game.link
                .out
                .log
                .iter()
                .all(|line| !line.contains("Room 23."))
        );
        assert_eq!(
            game.answers()[1],
            json!({"id":"b","status":"done","text":"Fresh."})
        );
        assert_eq!(game.runner.asides.len(), 2);
        assert!(game.says().is_empty());
        assert!(notes(&mut game).is_empty(), "the player asked nothing");
        assert!(game.runner.readings.is_empty() && game.runner.played.is_empty());
    }
}

#[test]
fn the_ask_deadline_includes_queue_time_and_never_restarts_on_a_delta() {
    // Without the welcome's word, with it, and with a time of the app's own.
    let cases = [
        (false, None, 30),
        (true, None, 30),
        (true, Some(5_000), 5),
        (true, Some(60_000), 60),
    ];
    for (waiting, (confirmed, timeout, seconds)) in [false, true]
        .map(|w| cases.map(|c| (w, c)))
        .into_iter()
        .flatten()
    {
        let first = if waiting {
            FOLLOW_CALL
        } else {
            text_reply("Discard.")
        };
        let replies = vec![first, text_reply("Fresh.")];
        let mut game = if confirmed {
            timed(replies)
        } else {
            Game::new(replies)
        };
        if waiting {
            game.turn("g1", 1, "Follow me.");
        }
        game.send(timed_ask("a", timeout.map(Value::from)));
        let mut events = std::mem::take(&mut game.runner.events);
        // Keep the game alive past the deadline. The runner is silent until its last millisecond.
        for _ in 1..seconds {
            game.step(1_000);
            game.status(u64::from(waiting), false);
        }
        game.step(999);
        for event in events.drain(..events.len().saturating_sub(1)) {
            game.link.runner_event(&event, game.now);
        }
        assert!(game.answers().is_empty());
        game.step(1);
        assert_eq!(
            game.answers(),
            [json!({"id":"a","status":"failed","reason":"timeout"})]
        );
        if waiting {
            game.send(json!({"t":"result","call":"c1","status":"started"}));
        } else {
            game.link
                .runner_event(&events.pop_back().unwrap(), game.now);
        }
        game.ask("b");
        game.step(1);
        assert_eq!(game.runner.cancels, u32::from(!waiting));
        assert_eq!(game.answers().len(), 2);
        assert_eq!(
            game.answers()[1],
            json!({"id":"b","status":"done","text":"Fresh."})
        );
        assert!(game.says().is_empty());
    }
}

/// A game whose welcome lets it set the deadline of each ask.
fn timed(replies: Vec<Reply>) -> Game {
    let mut hello = vectors("valid.json")[0].clone();
    hello["v"] = json!(2);
    hello["ask_timeout"] = json!(true);
    let mut game = Game::with_hello(replies, hello);
    assert_eq!(
        game.mail()[0]["ask_timeout"],
        json!({"default_ms": 30_000, "maximum_ms": 2_147_483_647})
    );
    // The host keeps the deadline to itself.
    assert!(game.runner.sessions[0].get("ask_timeout").is_none());
    game.status(0, false);
    game
}

fn timed_ask(id: &str, timeout: Option<Value>) -> Value {
    let mut ask = ask(id);
    if let Some(timeout) = timeout {
        ask["timeout_ms"] = timeout;
    }
    ask
}

#[test]
fn a_long_ask_can_finish_after_the_default_deadline_while_an_event_waits() {
    for timeout in [60_000, ASK_TIMEOUT.maximum_ms] {
        let mut game = timed(vec![text_reply("Slow."), text_reply("Welcome.")]);
        game.send(timed_ask("a", Some(json!(timeout))));
        assert_eq!(game.runner.asides.len(), 1);
        assert!(game.runner.asides[0].get("timeout_ms").is_none());
        game.runner.withheld = true;
        game.send(json!({"t":"event","id":"g1","gen":0,"kind":"arrival","facts":{}}));
        for _ in 0..40 {
            game.step(1_000);
            game.status(0, false);
        }
        assert!(game.answers().is_empty());
        assert_eq!(game.runner.responses, 1, "the event waits for the ask");
        game.runner.withheld = false;
        game.step(0);
        assert_eq!(
            game.answers(),
            [json!({"id":"a","status":"done","text":"Slow."})]
        );
        game.step(0);
        game.step(0);
        assert_eq!(game.says(), ["Welcome."]);
        assert_eq!(game.runner.cancels, 0);
    }
}

#[test]
fn stopping_playback_while_an_expired_ask_awaits_its_terminal_event() {
    let mut game = timed(vec![text_reply("Discard.")]);
    game.send(timed_ask("a", Some(json!(100))));
    game.runner.withheld = true;
    game.step(100);
    assert_eq!(
        game.answers(),
        [json!({"id":"a","status":"failed","reason":"timeout"})]
    );
    assert_eq!(game.runner.cancels, 1);
    game.append(json!({"t":"cancel","gen":1}));
    game.link.read(&game.file, game.now);
    assert_eq!(game.link.out.runner, [gaps::cancel(true)]);
}

#[test]
fn a_long_ask_still_yields_to_a_cancel_a_hold_and_a_silent_app() {
    for end in ["cancel", "hold", "silence"] {
        let mut game = timed(vec![text_reply("Discard.")]);
        game.send(timed_ask("a", Some(json!(ASK_TIMEOUT.maximum_ms))));
        game.runner.withheld = true;
        for _ in 0..40 {
            game.step(1_000);
            game.status(0, false);
        }
        match end {
            "cancel" => game.send(json!({"t":"cancel","gen":1})),
            "hold" => {
                game.link.speech(game.now);
                game.runner.exchange(&mut game.link, game.now);
            }
            _ => game.step(5_001),
        }
        if end == "silence" {
            assert!(game.link.session().is_none() && game.mail().is_empty());
            continue;
        }
        assert_eq!(game.answers(), [json!({"id":"a","status":"cancelled"})]);
        assert_eq!(game.runner.cancels, 1);
        // A runner that ignores the cancel loses the link after the usual ten seconds.
        for _ in 0..10 {
            assert!(game.link.session().is_some());
            game.step(1_000);
            game.status(1, false);
        }
        assert!(game.link.session().is_none());
    }
}

#[test]
fn an_ask_timeout_out_of_range_gets_the_range_and_never_runs() {
    let mut game = timed(vec![text_reply("Fresh.")]);
    let timeouts = [
        json!(0),
        json!(-1),
        json!(1.5),
        json!("5000"),
        json!(null),
        json!([5000]),
        json!(2_147_483_648u64),
        json!(1e30),
    ];
    let refused = |id: &str| {
        json!({"id":id,"status":"failed","reason":"invalid","field":"timeout_ms",
            "minimum":1,"maximum":2_147_483_647})
    };
    for (index, timeout) in timeouts.iter().enumerate() {
        game.send(timed_ask(&index.to_string(), Some(timeout.clone())));
        assert_eq!(
            game.answers().last(),
            Some(&refused(&index.to_string())),
            "{timeout}"
        );
    }
    let mail = game.mail();
    let answer = mail.iter().find(|m| m["t"] == "answer").unwrap();
    Message::parse(&answer.to_string()).unwrap();
    assert!(game.runner.asides.is_empty());
    // Not even behind one that runs.
    game.ask("a");
    game.before_events(timed_ask("b", Some(json!(0))));
    assert_eq!(game.answers().last(), Some(&refused("b")));
    game.step(1);
    assert_eq!(game.answers().last().unwrap()["text"], "Fresh.");
    assert_eq!(game.answers().len(), timeouts.len() + 2);
}

#[test]
fn a_status_or_event_with_a_higher_generation_cancels_the_ask() {
    for message in [
        json!({"t":"status","ack":1,"gen":1,"paused":false,"state":{},"offered":[]}),
        json!({"t":"event","id":"g1","gen":1,"kind":"arrived","facts":{}}),
        json!({"t":"cancel","gen":1}),
    ] {
        let mut game = Game::new(vec![text_reply("Discard."), text_reply("Hello.")]);
        game.ask("a");
        game.before_events(message.clone());
        game.step(0);
        game.step(0);
        assert_eq!(game.answers(), [json!({"id":"a","status":"cancelled"})]);
        assert_eq!(game.runner.cancels, 1);
        assert_eq!(game.says().len(), usize::from(message["t"] == "event"));
    }
}

#[test]
fn a_call_completed_during_cancellation_is_settled_before_an_ask() {
    for (status, rolled_back) in [
        ("completed", false),
        ("cancelled", false),
        ("cancelled", true),
    ] {
        let mut game = Game::new(vec![FOLLOW_CALL, text_reply("23")]);
        game.turn("g1", 1, "Follow me.");
        // The runner already completed the call but the link hasn't read its events yet.
        game.runner.active = None;
        game.before_events(json!({"t":"cancel","gen":2}));
        game.before_events(ask("a"));
        let mut done = game.runner.events.pop_back().unwrap();
        assert_eq!(done["type"], "response.done");
        done["response"]["status"] = json!(status);
        game.runner.deliver(&mut game.link, game.now);
        game.link.runner_event(&done, game.now);
        game.runner.take(&mut game.link);
        if rolled_back {
            let receipt = game.runner.events.pop_front().unwrap();
            let error = json!({"type":"error","error":{"type":"invalid_conversation_item",
            "event_id":receipt["item"]["id"]}});
            game.link.runner_event(&error, game.now);
        }
        game.step(0);
        assert_eq!(
            game.runner.outputs,
            [("c1".into(), "cancelled: the player moved on".into())]
        );
        assert!(game.mail().iter().all(|message| message["t"] != "act"));
        game.step(0);
        assert_eq!(
            game.answers(),
            [json!({"id":"a","status":"done","text":"23"})]
        );
    }
}
