use super::*;

/// A v2 game that asked for at most 60 tokens for each reply.
fn limited(replies: Vec<Reply>, confirmed: bool) -> Game {
    let mut hello = vectors("valid.json")[0].clone();
    hello["v"] = json!(2);
    limited_with(replies, confirmed, hello)
}

fn limited_with(replies: Vec<Reply>, confirmed: bool, mut hello: Value) -> Game {
    hello["max_output_tokens"] = json!(60);
    let mut game = Game {
        link: Link::new("m2p7r4tz".into(), talk()),
        runner: Runner {
            replies: replies.into(),
            unconfirmed: !confirmed,
            ..Runner::default()
        },
        file: format!("{hello}\n"),
        s: 1,
        now: Instant::now(),
    };
    game.step(0);
    assert_eq!(game.runner.sessions[0]["max_output_tokens"], 60);
    let expected = confirmed.then(|| json!(60));
    assert_eq!(
        game.mail()[0].get("max_output_tokens"),
        expected.as_ref(),
        "an echo confirms nothing"
    );
    game.status(0, false);
    game
}

#[test]
fn a_cut_reply_keeps_its_words_and_only_a_confirmed_app_learns_of_the_cut() {
    for confirmed in [true, false] {
        for kind in ["typed", "held", "event", "follow-up"] {
            for text in ["Take the second", ""] {
                let cut = |tools| Reply {
                    tools,
                    ..text_reply(text)
                };
                let replies = match kind {
                    "event" => vec![cut(&[])],
                    "follow-up" => vec![FOLLOW_CALL, cut(&[])],
                    _ => vec![cut(ALL)],
                };
                let mut game = limited(replies, confirmed);
                game.runner.cut = kind != "follow-up";
                match kind {
                    "held" => game.speak(Some("Where?")),
                    "event" => game
                        .send(json!({"t":"event","id":"g1","gen":0,"kind":"arrival","facts":{}})),
                    _ => game.turn("g1", 1, "Where?"),
                }
                game.step(0);
                if kind == "follow-up" {
                    game.runner.cut = true;
                    game.send(json!({"t":"result","call":"c1","status":"done"}));
                }
                game.step(0);
                game.step(0);
                let case = format!("{kind} {text:?} {confirmed}");
                let mail = game.mail();
                let last = mail.iter().rfind(|m| m["t"] == "say").unwrap();
                assert_eq!(last["final"], true, "{case}");
                Message::parse_for(&last.to_string(), 2).unwrap();
                let incomplete = confirmed.then_some(&Value::Bool(true));
                assert_eq!(last.get("incomplete"), incomplete, "{case}");
                if confirmed || !text.is_empty() {
                    assert_eq!(last["text"], text, "{case}");
                    assert!(game.runner.readings.is_empty(), "{case}");
                    let record = game.link.out.turns.back().unwrap();
                    assert_eq!(record.reply, text, "{case}");
                } else {
                    let answers = matches!(kind, "typed" | "held");
                    assert_eq!(last["text"], if answers { "Say that again?" } else { "" });
                    assert_eq!(game.runner.readings.len(), usize::from(answers), "{case}");
                }
            }
        }
    }
}

#[test]
fn a_cut_reply_sends_no_action_and_the_next_one_is_whole() {
    let replies = || {
        let cut = Reply {
            text: "On my",
            ..FOLLOW_CALL
        };
        let whole = Reply {
            tools: ALL,
            ..text_reply("Here.")
        };
        vec![cut, whole]
    };
    let mut plain = Game::new(talk(), replies());
    plain.status(0, false);
    for mut game in [limited(replies(), true), limited(replies(), false), plain] {
        game.runner.cut = true;
        game.turn("g1", 1, "Follow me.");
        game.step(0);
        game.step(0);
        assert!(game.mail().iter().all(|m| m["t"] != "act"));
        assert_eq!(game.says().last().unwrap(), "On my");
        let failed = "failed: the reply did not finish";
        assert_eq!(game.runner.outputs, [("c1".into(), failed.into())]);
        game.turn("g2", 2, "Where are you?");
        game.step(0);
        let mail = game.mail();
        let last = mail.iter().rfind(|m| m["t"] == "say").unwrap();
        assert_eq!(
            (&last["turn"], &last["text"]),
            (&json!("g2"), &json!("Here."))
        );
        assert!(last.get("incomplete").is_none());
        assert!(game.runner.readings.is_empty());
    }
}

#[test]
fn only_a_confirmed_token_limit_explains_an_unfinished_answer() {
    for (confirmed, status, detail, reason) in [
        (true, "incomplete", "max_output_tokens", "max_output_tokens"),
        (true, "incomplete", "content_filter", "error"),
        (true, "failed", "max_output_tokens", "error"),
        (false, "incomplete", "max_output_tokens", "error"),
        (false, "incomplete", "content_filter", "error"),
        (false, "failed", "max_output_tokens", "error"),
    ] {
        for spoken in [false, true] {
            let reply = Reply {
                tools: if spoken { ALL } else { &[] },
                ..text_reply("Room")
            };
            let mut game = limited(vec![reply], confirmed);
            if spoken {
                game.turn("g1", 1, "Which room?");
            } else {
                game.ask("a");
            }
            let end = game.runner.events.back_mut().unwrap();
            end["response"]["status"] = json!(status);
            end["response"]["status_details"] = json!({"reason": detail});
            game.step(0);
            if spoken {
                let kept = (status, detail) == ("incomplete", "max_output_tokens");
                assert_eq!(game.says(), [if kept { "Room" } else { "Say that again?" }]);
            } else {
                let answer = json!({"id":"a","status":"failed","reason":reason});
                assert_eq!(game.answers(), [answer]);
            }
        }
    }
}

#[test]
fn a_message_limit_covers_its_correction_and_follow_up_and_no_other_reply() {
    for kind in ["typed", "event", "held"] {
        let mut hello = decision_hello();
        hello["app_reply"] = json!(true);
        let again = Reply {
            calls: &[("c2", "follow", "{}")],
            ..FOLLOW_CALL
        };
        let replies = vec![
            FOLLOW_CALL,
            again,
            text_reply("Here we are."),
            text_reply("Hello."),
        ];
        let mut game = limited_with(replies, true, hello);
        send_limited(&mut game, kind, 0, json!(ALL), 1500);
        game.step(0);
        game.send(json!({"t":"result","call":"c1","status":"refused","reason":"Too far."}));
        game.step(0);
        game.send(json!({"t":"result","call":"c2","status":"done"}));
        game.step(0);
        game.step(0);
        assert_eq!(game.says(), ["Here we are."], "{kind}");
        game.send(json!({"t":"turn","id":"g2","gen":2,"input":"Hello.","state":{},"offered":[]}));
        game.step(0);
        assert_eq!(game.says().last().unwrap(), "Hello.", "{kind}");
        let own = Some(1500);
        assert_eq!(game.runner.limits, [own, own, own, None], "{kind}");
    }
}

#[test]
fn a_message_keeps_its_limit_while_it_waits() {
    // An event behind an ask, and a turn behind the result of an earlier action.
    let mut game = limited(
        vec![
            text_reply("41"),
            text_reply("Welcome."),
            FOLLOW_CALL,
            text_reply("Hello."),
        ],
        true,
    );
    game.ask("a");
    game.runner.withheld = true;
    send_limited(&mut game, "event", 0, json!([]), 90);
    assert_eq!(game.runner.limits, [None], "the event waits");
    game.runner.withheld = false;
    game.step(0);
    game.step(0);
    game.turn("g2", 1, "Follow me.");
    game.step(0);
    send_limited(&mut game, "typed", 1, json!([]), 200);
    assert_eq!(game.runner.limits, [None, Some(90), None], "the turn waits");
    game.send(json!({"t":"result","call":"c1","status":"cancelled","reason":"A new order."}));
    game.step(0);
    assert_eq!(game.runner.limits, [None, Some(90), None, Some(200)]);
    assert_eq!(game.says().last().unwrap(), "Hello.");
}

#[test]
fn an_impossible_message_limit_fails_only_that_message() {
    for kind in ["typed", "event", "held", "ask"] {
        let mut hello = vectors("valid.json")[0].clone();
        hello["v"] = json!(2);
        hello["app_reply"] = json!(true);
        let hi = Reply {
            tools: ALL,
            ..text_reply("Hello.")
        };
        let mut game = limited_with(vec![hi], true, hello);
        send_limited(&mut game, kind, 0, json!([]), 100_000);
        game.step(0);
        game.step(0);
        if kind == "ask" {
            let answer = json!({"id":"a","status":"failed","reason":"too_long"});
            assert_eq!(game.answers(), [answer]);
        } else {
            let line = if kind == "event" {
                ""
            } else {
                "Say that again?"
            };
            assert_eq!(game.says(), [line], "{kind}");
        }
        game.turn("g2", 2, "Hello.");
        game.step(0);
        assert_eq!(game.says().last().unwrap(), "Hello.", "{kind}");
        assert_eq!(game.runner.limits, [Some(100_000), None], "{kind}");
        assert!(game.link.session().is_some());
    }
}

#[test]
fn a_message_limit_without_a_confirmation_starts_no_reply() {
    for kind in ["typed", "event", "held", "ask"] {
        let mut hello = vectors("valid.json")[0].clone();
        hello["v"] = json!(2);
        hello["app_reply"] = json!(true);
        let mut game = limited_with(vec![text_reply("41")], false, hello);
        send_limited(&mut game, kind, 0, json!([]), 1500);
        game.step(0);
        assert!(game.runner.limits.is_empty(), "{kind}");
        assert!(game.says().is_empty() && game.answers().is_empty());
        // Messages without the field still work.
        game.ask("b");
        game.step(0);
        assert_eq!(game.answers()[0]["text"], "41", "{kind}");
    }
}
