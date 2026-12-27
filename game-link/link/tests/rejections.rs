use super::*;

/// A v2 game that asked for everything a `rejected` can name, or for the same without them.
fn rejecting(replies: Vec<Reply>, asked: bool) -> Game {
    let mut hello = vectors("valid.json")[0].clone();
    hello["v"] = json!(2);
    for flag in ["app_reply", "event_reply", "ask_timeout"] {
        hello[flag] = json!(true);
    }
    hello["max_output_tokens"] = json!(60);
    if asked {
        hello["rejections"] = json!(true);
    }
    let mut game = Game::with_hello(replies, hello);
    let welcome = &game.mail()[0];
    assert_eq!(welcome.get("rejections"), asked.then_some(&json!(true)));
    assert!(welcome.get("context_budget").is_none(), "nobody asked");
    game.status(0, false);
    game
}

impl Game {
    /// The rejections without their envelope. Each has a rule and reads back.
    fn rejected(&mut self) -> Vec<Value> {
        let mut mail = self.mail();
        mail.retain(|m| m["t"] == "rejected");
        for message in &mut mail {
            Message::parse(&message.to_string()).unwrap();
            let fields = message.as_object_mut().unwrap();
            for key in ["t", "s", "v", "e", "rule"] {
                fields.remove(key).unwrap();
            }
        }
        mail
    }
}

#[test]
fn each_dropped_message_gets_one_rejection_that_never_quotes_it() {
    const PRIVATE: &str = "zq-private";
    let turn = json!({"t":"turn","id":"g1","gen":1,"input":PRIVATE,"state":{},"offered":["wait"]});
    let event = json!({"t":"event","id":"g1","gen":0,"kind":"bell","facts":{}});
    let result = json!({"t":"result","call":PRIVATE,"status":"done"});
    let status = json!({"t":"status","ack":0,"gen":0,"paused":false,"state":{},"offered":[]});
    let review = |review: Value| {
        let mut status = status.clone();
        status["review"] = review;
        status
    };
    let with = |message: &Value, field: &str, value: Value| {
        let mut message = message.clone();
        message[field] = value;
        message
    };
    let without = |message: &Value, field: &str| {
        let mut message = message.clone();
        message.as_object_mut().unwrap().remove(field);
        message
    };
    let ask = ask("a");
    let unknown = json!({"type":"function","name":PRIVATE});
    let cases = [
        // The shape is wrong.
        (with(&turn, "gen", json!(PRIVATE)), Some("gen")),
        (with(&turn, "offered", json!([[PRIVATE]])), Some("offered")),
        (
            with(&turn, "tool_choice", json!(PRIVATE)),
            Some("tool_choice"),
        ),
        (with(&turn, "reply", json!(null)), Some("reply")),
        (with(&turn, PRIVATE, json!(1)), None),
        (
            with(&event, "tool_choice", json!("none")),
            Some("tool_choice"),
        ),
        (with(&status, "mic", json!(1)), Some("mic")),
        (with(&turn, PRIVATE, json!(null)), None),
        (with(&event, "id", json!([PRIVATE])), Some("id")),
        (with(&result, "status", json!(PRIVATE)), Some("status")),
        (with(&ask, "input", json!([PRIVATE])), Some("input")),
        (without(&event, "facts"), Some("facts")),
        (without(&ask, "instructions"), Some("instructions")),
        (without(&status, "paused"), Some("paused")),
        (json!({"t":"cancel","gen":{PRIVATE:1}}), Some("gen")),
        (json!({"t":PRIVATE}), Some("t")),
        (json!({"gen":1}), Some("t")),
        (
            json!({"t":"say","turn":"g1","gen":0,"text":PRIVATE,"final":true}),
            Some("t"),
        ),
        // One value breaks a rule.
        (with(&turn, "input", json!("")), Some("input")),
        (with(&turn, "input", json!(" \t ")), Some("input")),
        (with(&turn, "state", json!({PRIVATE:[]})), Some("state")),
        (with(&event, "kind", json!(PRIVATE)), Some("kind")),
        (with(&event, "facts", json!({PRIVATE:null})), Some("facts")),
        (with(&result, "status", json!("failed")), Some("reason")),
        (json!({"t":"cancel","gen":0}), Some("gen")),
        (with(&ask, "id", json!("")), Some("id")),
        (review(json!({"turn":PRIVATE})), Some("review")),
        (
            review(json!({"turn":"b1","reply":"zq-private\n"})),
            Some("review.reply"),
        ),
        (
            review(json!({"turn":"b1","offered":["wait","wait"]})),
            Some("review.offered"),
        ),
        // Nobody confirmed these.
        (with(&event, "offered", json!(["wait"])), Some("offered")),
        (
            json!({"t":"result","call":PRIVATE,"status":"silent"}),
            Some("status"),
        ),
        (
            with(&turn, "tool_choice", json!("none")),
            Some("tool_choice"),
        ),
        (json!({"t":"key","up":1,"at":2}), Some("t")),
        (
            with(
                &with(&turn, "offered", json!([PRIVATE])),
                "tool_choice",
                unknown,
            ),
            Some("tool_choice"),
        ),
    ];
    for asked in [true, false] {
        for (message, field) in &cases {
            let mut game = rejecting(vec![], asked);
            let before = game.link.out.log.len();
            game.send(message.clone());
            game.step(100);
            let expected = match field {
                Some(field) => json!({"message": game.s, "field": field}),
                None => json!({"message": game.s}),
            };
            let expected = if asked { vec![expected] } else { vec![] };
            assert_eq!(game.rejected(), expected, "{message}");
            assert!(!json!(game.mail()).to_string().contains(PRIVATE));
            let log = game.link.out.log.range(before..);
            assert!(
                log.into_iter().all(|line| !line.contains(PRIVATE)),
                "{message}"
            );
            assert!(game.runner.inputs.is_empty() && game.runner.limits.is_empty());
        }
    }
}

#[test]
fn a_rejection_names_the_range_of_a_value() {
    let mut game = rejecting(vec![], true);
    game.send(
        json!({"t":"event","id":"g1","gen":0,"kind":"bell","facts":{},"reply":"a".repeat(257)}),
    );
    let mut asked = ask("a");
    asked["max_output_tokens"] = json!(0);
    game.send(asked);
    assert_eq!(
        game.rejected(),
        [
            json!({"message": 3, "field": "reply", "maximum": 256}),
            json!({"message": 4, "field": "max_output_tokens", "minimum": 1}),
        ]
    );
    // A deadline out of range keeps its own answer.
    let mut asked = ask("b");
    asked["timeout_ms"] = json!(0);
    game.send(asked);
    assert_eq!(game.rejected().len(), 2);
    assert_eq!(game.answers()[0]["field"], "timeout_ms");
}

#[test]
fn an_unconfirmed_capability_is_named() {
    let mut hello = vectors("valid.json")[0].clone();
    hello["v"] = json!(2);
    hello["rejections"] = json!(true);
    let mut review = json!({"t":"status","ack":0,"gen":0,"paused":false,"state":{},"offered":[]});
    review["review"] = json!({"turn":"b1","reply":"At nine."});
    let mut timed = ask("a");
    timed["timeout_ms"] = json!(1);
    let mut limited = ask("a");
    limited["max_output_tokens"] = json!(1);
    let turn = json!({"t":"turn","id":"g1","gen":1,"input":"Hi.","state":{},"offered":[]});
    let (mut answered, mut short) = (turn.clone(), turn);
    answered["reply"] = json!("Hello.");
    short["max_output_tokens"] = json!(1);
    let event = json!({"t":"event","id":"g1","gen":0,"kind":"bell","facts":{}});
    let (mut read, mut brief) = (event.clone(), event);
    read["reply"] = json!("Ding.");
    brief["max_output_tokens"] = json!(1);
    for (message, field) in [
        (review, "review"),
        (timed, "timeout_ms"),
        (limited, "max_output_tokens"),
        (answered, "reply"),
        (short, "max_output_tokens"),
        (read, "reply"),
        (brief, "max_output_tokens"),
    ] {
        let mut game = Game::with_hello(vec![], hello.clone());
        game.send(message);
        assert_eq!(game.rejected(), [json!({"message": 2, "field": field})]);
    }
}

#[test]
fn an_event_that_cannot_offer_tools_now_is_rejected() {
    let mut hello = decision_hello();
    hello["rejections"] = json!(true);
    let mut game = Game::with_hello(vec![], hello);
    game.status(0, false);
    let event = |r#gen| json!({"t":"event","id":"g1","gen":r#gen,"kind":"bell","facts":{},"offered":["wait"]});
    game.send(event(1));
    game.link.speech(game.now);
    game.send(event(0));
    let expected = [
        json!({"message": 3, "field": "gen"}),
        json!({"message": 4, "field": "offered"}),
    ];
    assert_eq!(game.rejected(), expected);
}

#[test]
fn a_rejected_result_leaves_its_call_open_for_a_corrected_one() {
    let mut game = rejecting(vec![FOLLOW_CALL], true);
    game.turn("g1", 1, "Follow me.");
    game.step(0);
    let result = |call, reply| json!({"t":"result","call":call,"status":"done","reply":reply});
    game.send(result("c1", "One.\nTwo."));
    game.send(result("c9", "Coming."));
    game.step(0);
    assert!(game.runner.outputs.is_empty() && game.says().is_empty());
    let expected = [
        json!({"message": 4, "field": "reply"}),
        json!({"message": 5, "field": "call"}),
    ];
    assert_eq!(game.rejected(), expected);
    game.send(result("c1", "Coming."));
    game.step(0);
    assert_eq!(game.says(), ["Coming."]);
    // Settled already.
    game.send(result("c1", "Coming."));
    assert_eq!(game.rejected(), expected);
}

#[test]
fn a_result_that_does_not_fit_can_be_shortened_without_repeating_the_action() {
    let mut game = rejecting(vec![FOLLOW_CALL], true);
    game.turn("g1", 1, "Follow me.");
    game.step(0);
    let result = |reason, line| json!({"t":"result","call":"c1","status":"done","reason":reason,"reply":line});
    game.append(result("Too long here.", "Wrong line."));
    game.append(result("Duplicate.", "Wrong line."));
    game.link.read(&game.file, game.now);
    let [write] = game.link.out.runner.as_slice() else {
        panic!("one pending result")
    };
    let error =
        json!({"type":"error","error":{"code":"input_too_long","event_id":write["event_id"]}});
    game.link.out.runner.clear();
    game.link.runner_event(&error, game.now);
    game.step(0);
    assert_eq!(game.rejected(), [json!({"message":4,"field":"reason"})]);
    assert!(game.says().is_empty() && game.runner.readings.is_empty());
    game.send(result("OK", "Coming."));
    game.step(0);
    game.send(result("Duplicate.", "Wrong line."));
    assert_eq!(game.says(), ["Coming."]);
    assert_eq!(game.runner.outputs, [("c1".into(), "done: OK".into())]);
    assert_eq!(game.runner.responses, 1);
}

#[test]
fn a_turn_that_does_not_fit_names_the_budget_before_it_ends() {
    for asked in [true, false] {
        for kind in ["typed", "event", "held", "ask"] {
            let hello = Reply {
                tools: ALL,
                ..text_reply("Hello.")
            };
            let mut game = rejecting(vec![text_reply(""), hello], asked);
            game.runner.too_long = true;
            match kind {
                "typed" => game.send(json!({"t":"turn","id":"g1","gen":1,"input":"My diary.",
                                            "state":{},"offered":[]})),
                "event" => {
                    game.send(json!({"t":"event","id":"g1","gen":0,"kind":"bell","facts":{}}));
                }
                "ask" => game.ask("a"),
                _ => {
                    game.send(
                        json!({"t":"status","ack":0,"gen":0,"paused":false,"state":{},
                                     "offered":[]}),
                    );
                    game.speak(Some("My diary."));
                    let decision = review(&mut game);
                    game.send(decision);
                }
            }
            game.step(0);
            let field = "context_budget.total_tokens";
            let expected = match kind {
                "ask" => None,
                "held" => Some(json!({"turn": "b1", "field": field, "maximum": 8192})),
                _ => Some(json!({"message": 3, "field": field, "maximum": 8192})),
            };
            let expected: Vec<_> = expected.into_iter().filter(|_| asked).collect();
            assert_eq!(game.rejected(), expected, "{kind}");
            let end = game.mail().pop().unwrap();
            if kind == "ask" {
                assert_eq!(end["reason"], "too_long");
            } else {
                assert_eq!((&end["t"], &end["final"]), (&json!("say"), &json!(true)));
            }
            game.turn("g2", 2, "Hi.");
            game.step(0);
            game.step(0);
            assert_eq!(game.says().last().unwrap(), "Hello.", "{kind}");
            assert_eq!(game.rejected().len(), expected.len(), "{kind}");
        }
    }
}

#[test]
fn an_impossible_message_limit_names_the_largest_one() {
    for kind in ["typed", "event", "held", "ask"] {
        let mut game = rejecting(vec![], true);
        send_limited(&mut game, kind, 0, json!([]), 100_000);
        game.step(0);
        let field = "max_output_tokens";
        let expected = match kind {
            "held" => {
                json!({"turn":"b1","field":"review.max_output_tokens","minimum":1,"maximum":8191})
            }
            _ => json!({"message":3,"field":field,"minimum":1,"maximum":8191}),
        };
        assert_eq!(game.rejected(), [expected], "{kind}");
        assert_eq!(game.answers().len() + game.says().len(), 1, "{kind}");
    }
}

#[test]
fn only_the_newest_rejected_status_waits_in_the_mailbox() {
    let mut game = rejecting(vec![], true);
    game.send(json!({"t":"cancel","gen":0}));
    for _ in 0..4 {
        game.send(json!({"t":"status","ack":0,"gen":0,"paused":"no","state":{},"offered":[]}));
        game.step(400);
        let expected = [
            json!({"message": 3, "field": "gen"}),
            json!({"message": game.s, "field": "paused"}),
        ];
        assert_eq!(game.rejected(), expected);
    }
}

#[test]
fn a_rejected_status_shows_while_the_app_is_paused_or_its_last_good_status_is_old() {
    for paused in [true, false] {
        let mut game = rejecting(vec![], true);
        game.status(0, paused);
        for _ in 0..5 {
            game.now += Duration::from_millis(900);
            game.send(
                json!({"t":"status","ack":0,"gen":0,"paused":false,"state":{"hp":null},
                             "offered":[]}),
            );
            let expected = [json!({"message": game.s, "field": "state"})];
            assert_eq!(game.rejected(), expected);
        }
    }
}

#[test]
fn a_repeated_result_is_no_error_while_another_call_waits() {
    let second = Reply {
        calls: &[("c2", "follow", "{}")],
        ..FOLLOW_CALL
    };
    let mut game = rejecting(vec![FOLLOW_CALL, second], true);
    let started = json!({"t":"result","call":"c1","status":"started"});
    game.turn("g1", 1, "Follow me.");
    game.step(0);
    game.send(started.clone());
    game.turn("g2", 2, "Follow me.");
    game.step(0);
    assert!(game.mail().iter().any(|m| m["call"] == "c2"));
    game.send(started);
    assert!(game.rejected().is_empty());
}

#[test]
fn a_result_for_an_unknown_call_is_rejected_without_a_waiting_call() {
    let mut game = rejecting(vec![], true);
    game.send(json!({"t":"result","call":"c9","status":"done"}));
    assert_eq!(game.rejected(), [json!({"message": 3, "field": "call"})]);
}

#[test]
fn a_review_is_rejected_once_and_a_repeated_one_never() {
    for (offers, choice) in [(true, false), (false, true), (false, false)] {
        let wrong = offers || choice;
        let mut game = rejecting(
            if wrong {
                vec![]
            } else {
                vec![Reply {
                    tools: ALL,
                    ..text_reply("Hello.")
                }]
            },
            true,
        );
        game.speak(Some("Hi."));
        let mut decision = review(&mut game);
        if offers {
            decision["review"]["offered"] = json!(["wait"]);
        }
        if choice {
            decision["review"]["tool_choice"] = json!("none");
        }
        for _ in 0..3 {
            game.send(decision.clone());
            game.step(100);
        }
        let field = if offers {
            "review.offered"
        } else {
            "review.tool_choice"
        };
        let expected = wrong.then(|| json!({"message": 3, "field": field}));
        assert_eq!(game.rejected(), expected.as_slice());
    }
}

#[test]
fn stale_cancelled_and_reread_messages_get_no_rejection() {
    let mut game = rejecting(vec![text_reply("41")], true);
    game.send(json!({"t":"cancel","gen":5}));
    // Stale, even with a field that nobody confirmed.
    game.send(json!({"t":"turn","id":"g1","gen":5,"input":"Hi.","state":{},"offered":[]}));
    game.send(json!({"t":"event","id":"g2","gen":4,"kind":"bell","facts":{},"offered":["wait"]}));
    game.send(json!({"t":"cancel","gen":2}));
    game.ask("a");
    game.send(json!({"t":"cancel","gen":6}));
    assert!(game.rejected().is_empty());

    game.send(json!({"t":"cancel","gen":0}));
    assert_eq!(
        game.rejected(),
        [json!({"message": game.s, "field": "gen"})]
    );
    let ack = game.mail().last().unwrap()["s"].clone();
    game.append(json!({"t":"status","ack":ack,"gen":6,"paused":false,"state":{},"offered":[]}));
    game.step(0);
    assert!(game.rejected().is_empty());
    // The app compacts its file, still with the bad line.
    let kept: Vec<_> = game.file.lines().rev().take(2).collect();
    game.file = format!("{}\n{}\n", kept[1], kept[0]);
    game.step(100);
    assert!(game.rejected().is_empty());
}

#[test]
fn rejections_wait_like_other_messages_while_the_file_is_full() {
    let mut game = rejecting(vec![], true);
    for _ in 0..200 {
        game.send(json!({"t":"cancel","gen":0}));
    }
    let shown = game.rejected().len();
    assert!(shown < 200 && game.link.file(game.now).len() < FULL + 200);
    let ack = game.mail().last().unwrap()["s"].clone();
    game.send(json!({"t":"status","ack":ack,"gen":0,"paused":false,"state":{},"offered":[]}));
    assert_eq!(game.rejected()[0]["message"], shown + 3);
}
