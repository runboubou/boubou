use super::*;

#[test]
fn the_first_status_and_session_ack_get_their_full_window_after_handoff() {
    let mut link = Link::new("m2p7r4tz".into());
    let now = Instant::now();
    link.read(&format!("{}\n", vectors("valid.json")[0]), now);
    link.activate(|_| false, now);
    let ready = now + ACK_LIMIT + HEARTBEAT;
    link.session_ready(ready);
    link.tick(ready);
    assert!(link.session().is_some());
    let epoch = link.epoch.as_ref().unwrap();
    assert!(!epoch.missing_ack(ready + ACK_LIMIT - Duration::from_millis(1)));
    assert!(epoch.missing_ack(ready + ACK_LIMIT));
    link.tick(ready + SILENT + Duration::from_millis(1));
    assert!(
        link.session().is_none(),
        "a silent game must still time out"
    );
}

#[test]
fn v2_promotes_on_the_session_receipt_and_only_then_accepts_offers() {
    let examples = vectors("v2.json");
    let mut game = v2_pending(&examples, vec![V2_CALL]);
    game.step(0);
    assert_welcome(&mut game, &examples["ready"]);
    assert!(
        !game
            .link
            .epoch
            .as_mut()
            .unwrap()
            .take_ready_status(game.now)
    );
    game.send(examples["offer"].clone());
    let epoch = game.link.epoch.as_mut().unwrap();
    assert!(epoch.take_ready_status(game.now));
    assert!(!epoch.take_ready_status(game.now));
    game.send(examples["turn"].clone());
    game.step(0);
    assert_eq!(game.mail(), [examples["proposal"].clone()]);
}

#[test]
fn pending_offers_and_interrupted_replies_never_publish_calls() {
    let examples = vectors("v2.json");
    let mut game = v2_pending(&examples, vec![text_reply("Hello."), V2_CALL]);
    game.append(examples["offer"].clone());
    game.link.read(&game.file, game.now);
    game.step(0);
    game.speak(Some("Hello."));
    game.send(examples["turn"].clone());
    game.before_events(examples["interrupt"].clone());
    game.step(0);
    assert_eq!(game.runner.cancels, 1);
    assert!(game.mail().iter().all(|message| message["t"] != "act"));
}

#[test]
fn speech_cannot_use_status_offers_sent_before_activation() {
    let mut examples = vectors("v2.json");
    examples["empty"]["offered"] = json!(["follow"]);
    let mut game = v2_pending(&examples, vec![text_reply("Hello.")]);
    game.step(0);
    game.speak(Some("Hello."));
    assert_eq!(game.runner.requests[0]["tools"], json!([]));
}

#[test]
fn a_new_epoch_never_inherits_tools() {
    let examples = vectors("v2.json");
    let mut game = v2_pending(&examples, vec![V2_CALL]);
    game.step(0);
    game.send(examples["offer"].clone());
    game.send(examples["turn"].clone());
    game.step(0);
    let mut hello = examples["hello"].clone();
    hello["e"] = json!("p8d2w6mf");
    hello["tools"] = json!([]);
    game.file = format!("{hello}\n");
    game.runner.restart();
    game.step(0);
    let mail = game.mail();
    assert_eq!(mail.len(), 1);
    assert_eq!(game.runner.sessions.last().unwrap()["tools"], json!([]));
    assert_eq!(mail[0]["t"], "welcome");
}

#[test]
fn a_restarted_host_advertises_only_its_boot_for_a_used_v2_epoch() {
    let examples = vectors("v2.json");
    let mut game = v2_pending(&examples, vec![]);
    let old = game.runner.events.pop_front().unwrap();
    game.link = Link::new("q5n1c8vy".into());
    game.link.read(&game.file, game.now);
    game.link.runner_event(&old, game.now);
    game.send(examples["offer"].clone());
    assert!(game.link.session().is_none());
    assert_welcome(&mut game, &examples["restart"]);
}

#[test]
fn a_disconnect_discards_work_and_late_events_cannot_claim_a_new_epoch() {
    for silent in [false, true] {
        let mut game = Game::new(vec![text_reply("Discard."), text_reply("Fresh.")]);
        game.status(0, false);
        game.ask("a");
        let stale = std::mem::take(&mut game.runner.events);
        if silent {
            game.step(5_001);
            assert!(game.link.session().is_none() && game.mail().is_empty());
        }
        game.runner.restart();
        let mut hello = vectors("valid.json")[0].clone();
        hello["e"] = json!("p8d2w6mf");
        game.file = format!("{hello}\n");
        game.step(0);
        let new = json!({"v":2,"s":2,"e":"p8d2w6mf","t":"ask","id":"a","instructions":"Count.","input":"Two."});
        game.file += &format!("{new}\n");
        game.step(0);
        for event in stale {
            game.link.runner_event(&event, game.now);
        }
        game.step(0);
        assert_eq!(
            game.answers(),
            [json!({"id":"a","status":"done","text":"Fresh."})]
        );
        assert_eq!(game.runner.responses, 2);
    }
}

fn guarded_promotion() -> Game {
    let mut game = Game::new(vec![]);
    let epoch = game.link.epoch.as_mut().unwrap();
    let Body::Welcome(mut pending) = Message::parse(&vectors("v2.json")["pending"].to_string())
        .unwrap()
        .body
    else {
        panic!("expected not_ready welcome");
    };
    pending.b.clone_from(&epoch.welcome.b);
    epoch.queue(Body::Welcome(pending));
    epoch.file(game.now);
    epoch.guarded_promotion = true;
    epoch.promoting = true;
    epoch.queue(Body::Welcome(epoch.welcome.clone()));
    game
}

#[test]
fn guarded_promotion_stages_only_fresh_unpaused_state_and_retries_with_a_gap() {
    let mut game = guarded_promotion();
    let now = game.now;
    let epoch = game.link.epoch.as_mut().unwrap();
    epoch.game = None;
    assert!(epoch.stage_promotion(now).is_none());
    epoch.game = Some(GameStatus {
        r#gen: 0,
        at: now,
        ack: 0,
        paused: true,
        state: Flat::default(),
        offered: Vec::new(),
        talk_key: None,
    });
    assert!(epoch.stage_promotion(now).is_none());
    epoch.game.as_mut().unwrap().paused = false;
    assert!(epoch.stage_promotion(now + STALE).is_none());
    assert!(
        epoch
            .stage_promotion(now + STALE + Duration::from_nanos(1))
            .is_none()
    );
    let ordinary: Vec<Value> = serde_json::from_str(&epoch.file(now)).unwrap();
    assert_eq!(ordinary.len(), 1);
    assert_eq!(ordinary[0]["error"]["code"], "not_ready");
    let (line, deadline) = epoch.stage_promotion(now).unwrap();
    assert_eq!(deadline, now + STALE);
    let candidate: Vec<Value> = serde_json::from_str(&line).unwrap();
    assert_eq!(candidate.len(), 1);
    let first = candidate[0]["s"].as_u64().unwrap();
    assert!(candidate[0].get("error").is_none());
    assert!(epoch.promoting);
    assert_eq!(epoch.awaiting_state, None);
    assert!(epoch.sent.iter().all(|message| message.s != first));
    assert!(epoch.stage_promotion(now).is_none());
    epoch.resolve_promotion(writer::Receipt::Retired);
    assert!(epoch.promoting);
    assert!(!epoch.game.as_mut().unwrap().paused);
    let retry: Vec<Value> = serde_json::from_str(&epoch.stage_promotion(now).unwrap().0).unwrap();
    assert_eq!(retry[0]["s"], first + 1);
    epoch.resolve_promotion(writer::Receipt::Delivered);
    assert!(!epoch.promoting);
    assert_eq!(epoch.awaiting_state, Some(first + 1));
    assert!(epoch.sent.iter().any(|message| message.s == first + 1));
    assert!(epoch.sent.iter().all(|message| message.s != first));
}

#[test]
fn guarded_promotion_allows_ordinary_heartbeat_before_staging() {
    let mut game = guarded_promotion();
    let now = game.now;
    game.link.heartbeat(false, false);
    let epoch = game.link.epoch.as_mut().unwrap();
    let mail: Vec<Value> = serde_json::from_str(&epoch.file(now)).unwrap();
    assert_eq!(mail[0]["error"]["code"], "not_ready");
    assert_eq!(mail[1]["t"], "status");
    assert!(epoch.promoting);
    assert_eq!(epoch.awaiting_state, None);
    assert!(matches!(epoch.waiting.front(), Some(Body::Welcome(w)) if w.error.is_none()));
}

#[test]
fn guarded_promotion_keeps_newer_welcome_across_old_receipt() {
    for old_result in [writer::Receipt::Retired, writer::Receipt::Delivered] {
        let mut game = guarded_promotion();
        let now = game.now;
        let epoch = game.link.epoch.as_mut().unwrap();
        epoch.game = Some(GameStatus {
            r#gen: 0,
            at: now,
            ack: 0,
            paused: false,
            state: Flat::default(),
            offered: Vec::new(),
            talk_key: None,
        });
        let old: Vec<Value> = serde_json::from_str(&epoch.stage_promotion(now).unwrap().0).unwrap();
        let first = old[0]["s"].as_u64().unwrap();
        let mut newer = epoch.welcome.clone();
        newer.voice = Some(false);
        epoch.queue(Body::Welcome(newer.clone()));
        let before: Vec<Value> = serde_json::from_str(&epoch.file(now)).unwrap();
        assert_eq!(before[0]["error"]["code"], "not_ready");
        epoch.resolve_promotion(writer::Receipt::Pending);
        epoch.resolve_promotion(writer::Receipt::Admitted);
        assert!(epoch.provisional_welcome.is_some());
        epoch.resolve_promotion(old_result);
        // Once the game can read a ready welcome, its turns count and a newer one needs no guard.
        let delivered = old_result == writer::Receipt::Delivered;
        assert_eq!(epoch.promoting, !delivered);
        assert!(!epoch.take_ready_status(now));
        assert!(matches!(epoch.waiting.front(), Some(Body::Welcome(w)) if w == &newer));
        assert!(epoch.sent.iter().all(|message| message.s != first));
        let line = if delivered {
            epoch.file(now)
        } else {
            epoch.stage_promotion(now).unwrap().0
        };
        let next: Vec<Value> = serde_json::from_str(&line).unwrap();
        assert_eq!(next[0]["s"], first + 1);
        assert_eq!(next[0]["voice"], false);
        epoch.game.as_mut().unwrap().ack = first;
        assert!(!epoch.take_ready_status(now));
        epoch.game.as_mut().unwrap().ack = first + 1;
        epoch.resolve_promotion(writer::Receipt::Delivered);
        assert!(!epoch.promoting);
        assert_eq!(epoch.awaiting_state, Some(first + 1));
        assert_eq!(
            epoch.sent.iter().any(|message| message.s == first + 1),
            delivered
        );
    }
}

#[test]
fn a_paused_game_gets_each_answer_once_when_it_resumes() {
    let mut game = Game::new(vec![text_reply("23")]);
    game.status(0, true);
    game.ask("a");
    game.step(1);
    assert!(game.answers().is_empty());
    game.status(0, false);
    assert_eq!(
        game.answers(),
        [json!({"id":"a","status":"done","text":"23"})]
    );
    game.send(json!({"t":"status","ack":2,"gen":0,"paused":false,"state":{},"offered":[]}));
    game.step(1);
    assert!(game.answers().is_empty());
    assert_eq!(game.runner.responses, 1);
}

#[test]
fn only_status_goes_out_while_paused_stale_or_full() {
    let long = "a".repeat(9_000).leak();
    let replies = vec![
        Reply {
            tools: ALL,
            text: long,
            calls: &[],
        },
        Reply {
            tools: ALL,
            text: "Short.",
            calls: &[],
        },
        Reply {
            tools: ALL,
            text: "Later.",
            calls: &[],
        },
    ];
    let mut game = Game::new(replies);
    game.status(0, true);
    game.turn("g1", 1, "Tell me everything.");
    game.step(100);
    game.link.heartbeat(false, false);
    let kinds = |mail: Vec<Value>| {
        mail.iter()
            .map(|m| m["t"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(kinds(game.mail()), ["welcome", "status"]);
    // Unpaused, the long say goes out; the file is then full, and the next say waits.
    game.status(1, false);
    assert_eq!(kinds(game.mail()), ["welcome", "status", "say"]);
    game.turn("g2", 2, "And?");
    game.step(100);
    assert_eq!(kinds(game.mail()), ["welcome", "status", "say"]);
    // Acknowledged, the long say leaves and the next goes out.
    game.send(
        json!({"t": "status", "ack": 3, "gen": 2, "paused": false, "state": {}, "offered": ALL}),
    );
    assert_eq!(game.says(), ["Short."]);
    // A game status older than 2 s holds everything but status too.
    game.now += STALE;
    game.turn("g3", 3, "Hello?");
    game.step(100);
    game.link.heartbeat(false, false);
    assert_eq!(kinds(game.mail()), ["say", "status"]);
    assert_eq!(game.says(), ["Short."]);
}

#[test]
fn the_link_closes_after_five_seconds_without_the_game_status() {
    let mut game = Game::new(vec![]);
    game.status(0, false);
    game.step(5_000);
    assert!(game.link.session().is_some());
    game.step(1);
    assert!(game.link.session().is_none() && game.link.out.silence);
    assert_eq!(game.link.file(game.now), "[]\n");
}

#[test]
fn a_closed_epoch_does_not_open_again_from_its_hello() {
    let mut game = Game::new(vec![]);
    game.status(0, false);
    game.step(5_001);
    assert!(game.link.session().is_none());
    // The game writes on, and its hello is still the file's first line.
    game.status(0, false);
    assert!(game.link.session().is_none());
    assert_eq!(game.link.file(game.now), "[]\n");
}

#[test]
fn a_game_that_missed_the_welcome_opens_the_epoch_again() {
    let mut game = Game::new(vec![]);
    // The game reads no welcome within 5 s, so it sends its hello again.
    game.step(5_001);
    assert!(game.link.session().is_none());
    let hello = game.file.clone();
    game.file += &hello;
    game.step(0);
    assert!(game.link.session().is_some());
    assert_eq!(game.mail()[0]["t"], "welcome");
}

#[test]
fn a_new_load_keeps_no_turn_of_the_last() {
    let reply = Reply {
        tools: ALL,
        text: "Hi.",
        calls: &[],
    };
    let mut game = Game::new(vec![reply]);
    game.status(0, false);
    game.turn("g1", 1, "I like tea.");
    game.step(100);
    // The player loads a save: a new epoch empties the file and starts with its hello.
    let mut hello = vectors("valid.json")[0].clone();
    hello["e"] = json!("p8d2w6mf");
    let report = json!({"v": 2, "e": "p8d2w6mf", "s": 2, "t": "report", "note": "Odd.", "turns": [], "mods": [], "log": "game.log"});
    game.file = format!("{hello}\n{report}\n");
    game.step(0);
    let report = game.link.out.report.take().expect("a report");
    let bundle = game.link.bundle(&report, &std::env::temp_dir());
    assert!(!bundle.contains("I like tea."), "{bundle}");
}

#[test]
fn a_restart_counts_the_lines_already_read_as_handled() {
    let mut game = Game::new(vec![]);
    let turn = json!({"v": 2, "e": "k3h9x0qa", "s": 2, "t": "turn", "id": "g1", "gen": 1, "input": "Hi", "state": {}, "offered": []});
    game.file += &format!("{turn}\n");
    // BouBou starts again: it answers the hello and leaves the turn, which it may have answered.
    game.link = Link::new("q5n1c8vy".into());
    game.runner.restart();
    let sessions = game.runner.sessions.len();
    game.step(0);
    assert!(game.link.session().is_none());
    assert_eq!(game.runner.sessions.len(), sessions);
    game.link.heartbeat(false, false);
    let mail = game.mail();
    assert_eq!(
        (&mail[0]["b"], &mail[1]["ack"]),
        (&json!("q5n1c8vy"), &json!(2))
    );
}

#[test]
fn an_inherited_epoch_only_advertises_the_new_boot() {
    let now = Instant::now();
    let hello = vectors("valid.json")[0].clone();
    let mut game = Game {
        link: Link::new("q5n1c8vy".into()),
        runner: Runner::default(),
        file: format!("{hello}\n"),
        s: 1,
        now,
    };
    game.append(json!({"t":"status","ack":1,"gen":0,"paused":false,"state":{},"offered":[]}));
    assert_eq!(game.link.read(&game.file, now), [1]);
    assert!(game.link.session().is_none());
    assert!(game.link.out.runner.is_empty());
    assert!(game.link.epoch.as_ref().unwrap().receipts.is_empty());
    game.link.heartbeat(false, false);
    let initial = game.mail();
    assert_eq!(
        initial,
        [
            json!({"v":2,"e":"k3h9x0qa","s":1,"t":"welcome","b":"q5n1c8vy",
                "boubou":env!("CARGO_PKG_VERSION"),"error":{"code":"not_ready","fix":"BouBou restarted. Start a new epoch."}}),
            json!({"v":2,"e":"k3h9x0qa","s":2,"t":"status","b":"q5n1c8vy","ack":2,"mode":"idle"}),
        ]
    );
    let snapshot = game.file.clone();
    assert!(game.link.read(&snapshot, now).is_empty());

    for ack in [2, 100] {
        game.append(json!({"t":"status","ack":ack,"gen":4,"paused":true,
            "state":{"health":42},"offered":["follow"]}));
        assert!(game.link.read(&game.file, now).is_empty());
        assert_eq!(game.mail(), initial);
    }

    // The app rewrites the file without the greeting or the acknowledged prefix.
    game.file.clear();
    for body in [
        json!({"t":"turn","id":"g1","gen":4,"input":"Follow me.","state":{},"offered":["follow"]}),
        json!({"t":"event","id":"g2","gen":4,"kind":"arrival","facts":{}}),
        ask("a"),
        json!({"t":"cancel","gen":5}),
        json!({"t":"result","call":"c1","status":"done"}),
        json!({"t":"report","note":"Odd.","turns":[],"mods":[],"log":"game.log"}),
    ] {
        game.append(body);
        assert!(Message::parse(game.file.lines().last().unwrap()).is_ok());
    }
    let malformed = r#"{"e":"k3h9x0qa","s":20,"v":2,"t":"report","note":"Old diagnostic"}"#;
    assert!(Message::parse(malformed).is_err());
    game.file += &format!("{malformed}\n");
    let log_len = game.link.out.log.len();
    assert!(game.link.read(&game.file, now).is_empty());
    assert!(game.link.read(&snapshot, now).is_empty());
    game.link.speech(now);
    game.link.spoken(now);
    assert!(
        game.link
            .runner_event(
                &json!({"type":"response.created","response":{"id":"late"}}),
                now
            )
            .is_none()
    );
    game.link.tick(now);
    let epoch = game.link.epoch.as_ref().unwrap();
    assert_eq!(epoch.r#gen, 0);
    assert_eq!(epoch.requests, 0);
    assert!(epoch.game.is_none() && epoch.ask.is_none() && epoch.speaking.is_none());
    assert!(game.link.out.report.is_none());
    assert!(game.link.out.turns.is_empty() && game.link.out.shown.is_empty());
    assert_eq!(game.link.out.log.len(), log_len);
    assert!(
        game.link
            .out
            .log
            .iter()
            .all(|line| !line.contains("example"))
    );
    assert!(game.link.out.runner.is_empty());
    game.link.heartbeat(false, false);
    assert_eq!(
        game.mail(),
        [
            initial[0].clone(),
            json!({"v":2,"e":"k3h9x0qa","s":3,"t":"status","b":"q5n1c8vy","ack":20,"mode":"idle"}),
        ]
    );
}

#[test]
fn a_fresh_epoch_opens_before_or_after_the_inherited_advertisement_expires() {
    for expire in [false, true] {
        let start = Instant::now();
        let published = start + Duration::from_millis(100);
        let mut hello = vectors("valid.json")[0].clone();
        let mut old_ask = ask("old");
        (old_ask["v"], old_ask["e"], old_ask["s"]) = (json!(2), hello["e"].clone(), json!(2));
        let snapshot = format!("{hello}\n{old_ask}\n");
        let mut link = Link::new("q5n1c8vy".into());
        assert_eq!(link.read(&snapshot, start), [1]);
        assert!(link.session().is_none());
        link.heartbeat(false, false);
        let initial = link.file(published);
        let mut now = published;
        if expire {
            let last_status = json!({"v":2,"e":"k3h9x0qa","s":3,"t":"status","ack":2,
                "gen":2,"paused":false,"state":{},"offered":[]});
            let rewritten = format!("{hello}\n{last_status}\n");
            now = published + Duration::from_millis(4_999);
            assert!(link.read(&rewritten, now).is_empty());
            now += Duration::from_millis(1);
            link.tick(now);
            assert_eq!(link.file(now), initial);
            now += Duration::from_millis(1);
            link.tick(now);
            assert_eq!(link.file(now), "[]\n");
            assert!(link.session().is_none() && link.out.shown.is_empty());
            assert!(link.read(&format!("{hello}\n"), now).is_empty());
            old_ask["s"] = json!(4);
            assert!(
                link.read(&format!("{rewritten}{old_ask}\n"), now)
                    .is_empty()
            );
            assert_eq!(link.file(now), "[]\n");
        }

        hello["e"] = json!("p8d2w6mf");
        hello["instructions"] = json!("Fresh instructions.");
        hello["voices"] = json!({});
        assert_eq!(link.read(&format!("{hello}\n"), now), [1]);
        link.activate(|_| false, now);
        assert_eq!(link.session(), Some("p8d2w6mf"));
        let mail: Vec<Value> = serde_json::from_str(&link.file(now)).unwrap();
        assert_eq!(mail.len(), 1);
        assert_eq!(
            (&mail[0]["e"], &mail[0]["s"], &mail[0]["b"]),
            (&hello["e"], &json!(1), &json!("q5n1c8vy"))
        );
        let epoch = link.epoch.as_ref().unwrap();
        assert_eq!(epoch.r#gen, 0);
        assert!(epoch.game.is_none() && epoch.ask.is_none());
        assert!(link.out.report.is_none() && link.out.turns.is_empty());
        let mut runner = Runner {
            replies: [text_reply("Once.")].into(),
            ..Runner::default()
        };
        runner.exchange(&mut link, now);
        assert_eq!(
            runner.sessions,
            [
                json!({"type":"realtime","instructions":"Fresh instructions.","tools":[],
                 "audio":{"input":{"turn_detection":null},"output":{"voice":"alba"}}})
            ]
        );
        let mail: Value = serde_json::from_str(&link.file(now)).unwrap();
        assert_eq!(mail[0]["text"], true);
        let mut fresh_ask = ask("fresh");
        (fresh_ask["v"], fresh_ask["e"], fresh_ask["s"]) = (json!(2), hello["e"].clone(), json!(2));
        assert_eq!(link.read(&format!("{fresh_ask}\n"), now), [2]);
        link.tick(now);
        runner.exchange(&mut link, now);
        runner.deliver(&mut link, now);
        let answered = link.file(now);
        let mail: Vec<Value> = serde_json::from_str(&answered).unwrap();
        assert_eq!(mail.len(), 2);
        assert_eq!(
            mail[1],
            json!({"v":2,"e":"p8d2w6mf","s":3,"t":"answer","id":"fresh",
            "status":"done","text":"Once."})
        );

        assert!(link.read(&snapshot, now).is_empty());
        assert_eq!(link.session(), Some("p8d2w6mf"));
        assert_eq!(link.epoch.as_ref().unwrap().handled, 2);
        assert!(link.out.runner.is_empty());
        assert_eq!(link.file(now), answered);
        assert_eq!(runner.responses, 1);
    }
}

#[test]
fn startup_waits_for_a_complete_snapshot_unless_its_prefix_proves_inheritance() {
    let now = Instant::now();
    let hello = vectors("valid.json")[0].clone();
    let status = json!({"v":2,"e":"k3h9x0qa","s":2,"t":"status","ack":0,"gen":0,
        "paused":false,"state":{},"offered":[]});
    let mut link = Link::new("q5n1c8vy".into());
    for first in [
        String::new(),
        "{\n".into(),
        format!("{hello}"),
        format!("{hello}\n{status}"),
    ] {
        assert!(link.read(&first, now).is_empty(), "{first}");
        assert_eq!(link.file(now), "[]\n");
    }
    assert_eq!(link.read(&format!("{hello}\n{status}\n"), now), [1]);
    assert!(link.session().is_none());

    let mut link = Link::new("q5n1c8vy".into());
    let malformed = json!({"v":2,"e":"k3h9x0qa","s":7,"t":"turn"});
    assert!(Message::parse(&malformed.to_string()).is_err());
    assert_eq!(
        link.read(&format!("{hello}\r\n{malformed}\r\n{hello}\r\n{{"), now),
        [1]
    );
    assert!(link.session().is_none());
    link.heartbeat(false, false);
    let mail: Vec<Value> = serde_json::from_str(&link.file(now)).unwrap();
    assert_eq!(mail[1]["ack"], 7);
}

#[test]
fn startup_notes_an_unreadable_greeting_once_without_opening_a_session() {
    let now = Instant::now();
    let hello = &vectors("valid.json")[0];
    let status = json!({"v":2,"e":"k3h9x0qa","s":2,"t":"status","ack":0,"gen":0,
        "paused":false,"state":{},"offered":[]});
    let private = "synthetic private report note";
    let report = json!({"v":2,"e":"k3h9x0qa","s":7,"t":"report","note":private,"turns":true});
    assert!(Message::parse(&report.to_string()).is_err());

    for invalid in [
        r#"{"t":"hello","e":"k3h9x0qa","v":2,"s":1,"tools":true}"#,
        r#"{"e":"k3h9x0qa","v":2,"s":1,"t":"hello","fallback":"bad"}"#,
        "bad wire",
    ] {
        let mut link = Link::new("q5n1c8vy".into());
        assert!(link.read("", now).is_empty());
        assert!(link.read(invalid, now).is_empty());
        assert!(link.out.log.is_empty());

        for copies in 1..=4 {
            assert!(
                link.read(&format!("{invalid}\n").repeat(copies), now)
                    .is_empty()
            );
            assert_eq!(link.out.log.len(), 1, "{invalid}");
            assert!(link.session().is_none() && link.out.runner.is_empty());
            assert_eq!(link.file(now), "[]\n");
        }
        let diagnostic = link.out.log.back().unwrap();
        assert!(diagnostic.contains("Could not read the game") && diagnostic.contains("hello"));

        assert!(link.read(&format!("{status}\n{report}\n"), now).is_empty());
        assert_eq!(link.out.log.len(), 1);
        assert!(!link.out.log.back().unwrap().contains(private));
        assert!(link.out.report.is_none());

        assert_eq!(link.read(&format!("{hello}\n{status}\n"), now), [1]);
        assert!(link.session().is_none() && link.out.runner.is_empty());
        let mail: Vec<Value> = serde_json::from_str(&link.file(now)).unwrap();
        assert_eq!(mail.len(), 1);
        assert_eq!(mail[0]["t"], "welcome");
        assert_eq!(mail[0]["b"], "q5n1c8vy");
    }
}

#[test]
fn only_identifiable_activity_of_the_startup_greeting_counts() {
    let now = Instant::now();
    let hello = vectors("valid.json")[0].clone();
    let other = json!({"v":2,"e":"p8d2w6mf","s":20,"t":"cancel","gen":1});
    let unreadable = json!({"v":2,"e":"k3h9x0qa","s":"21","t":"cancel","gen":1});
    let snapshot = format!("{other}\n{unreadable}\n{hello}\n{hello}\n");
    let mut link = Link::new("q5n1c8vy".into());
    assert!(link.read("bad wire\n", now).is_empty());
    assert!(link.read(&format!("{snapshot}{{"), now).is_empty());
    assert_eq!(link.read(&snapshot, now), [1]);
    assert!(link.read(&snapshot, now).is_empty());
    let mut runner = Runner::default();
    link.activate(|_| false, now);
    runner.exchange(&mut link, now);
    assert_eq!(link.session(), Some("k3h9x0qa"));
    assert_eq!(runner.sessions.len(), 1);
    assert_eq!(runner.sessions[0]["instructions"], hello["instructions"]);
    assert_eq!(runner.sessions[0]["audio"]["output"]["voice"], "alba");
}

#[test]
fn rereading_an_older_hello_repeats_nothing() {
    let mut game = Game::new(vec![]);
    game.link = Link::new("q5n1c8vy".into());
    // The game starts again with a new epoch.
    let mut hello = vectors("valid.json")[0].clone();
    hello["e"] = json!("p8d2w6mf");
    game.file += &format!("{hello}\n");
    game.step(0);
    assert_eq!(game.link.session(), Some("p8d2w6mf"));
    // Rereading the old hello must not restart this epoch or repeat its request.
    let mut ask = ask("a");
    (ask["v"], ask["s"], ask["e"]) = (json!(2), json!(2), hello["e"].clone());
    game.file += &format!("{ask}\n");
    game.runner.replies.push_back(text_reply("Once."));
    game.step(0);
    game.step(0);
    assert_eq!(
        game.answers(),
        [json!({"id":"a","status":"done","text":"Once."})]
    );
    assert_eq!(game.runner.responses, 1);
}

#[test]
fn a_superseded_greeting_cannot_return_after_the_newer_one_is_compacted() {
    let start = Instant::now();
    let first = decision_hello();
    let mut fresh = first.clone();
    fresh["e"] = json!("p8d2w6mf");
    let status = json!({"v":2,"e":fresh["e"],"s":2,"t":"status","ack":1,"gen":0,
        "paused":false,"state":{},"offered":[]});
    let snapshot = format!("{first}\n{fresh}\n{status}\n");
    let mut restart = Link::new("q5n1c8vy".into());
    assert_eq!(restart.read(&snapshot, start), [1]);
    assert!(restart.read(&snapshot, start).is_empty());
    assert_eq!(restart.epoch.unwrap().e, "p8d2w6mf");

    for expire in [false, true] {
        let mut link = Link::new("q5n1c8vy".into());
        let mut now = start;
        assert_eq!(link.read(&format!("{first}\n"), now), [1]);
        if expire {
            now += SILENT + HEARTBEAT;
            link.tick(now);
        }
        let mut skipped = first.clone();
        skipped["e"] = json!("m4j0y1rb");
        assert_eq!(link.read(&format!("{skipped}\n{fresh}\n"), now), [1]);
        link.activate(|_| false, now);
        assert_eq!(link.session(), Some("p8d2w6mf"));
        for stale in [&first, &skipped] {
            assert!(link.read(&format!("{stale}\n"), now).is_empty());
            assert_eq!(link.session(), Some("p8d2w6mf"));
        }
    }
}

#[test]
fn delayed_snapshots_cannot_reopen_a_settled_action() {
    for restart in [false, true] {
        let mut game = Game::with_hello(vec![FOLLOW_CALL], decision_hello());
        let greeting = game.file.clone();
        game.status(0, false);
        let ready = game.file.clone();
        game.turn("g1", 1, "Follow.");
        let pending = game.file.clone();
        game.step(0);
        assert!(
            game.mail()
                .iter()
                .any(|m| m["t"] == "act" && m["call"] == "c1")
        );
        game.send(json!({"t":"result","call":"c1","status":"silent"}));
        game.step(0);

        game.runner.restart();
        let next = greeting.replace("k3h9x0qa", "p8d2w6mf");
        if restart {
            // A restart can see both epochs in the same file.
            game.link = Link::new("q5n1c8vy".into());
            game.file += &next;
        } else {
            game.file = ready.replace("k3h9x0qa", "p8d2w6mf");
        }
        game.step(1);
        assert_eq!(game.link.session(), Some("p8d2w6mf"));
        for old in [&ready, &pending, &greeting] {
            assert!(game.link.read(old, game.now).is_empty());
            assert_eq!(game.link.session(), Some("p8d2w6mf"));
            assert!(game.link.out.runner.is_empty());
        }
        assert_eq!(game.runner.responses, 1);
    }
}

#[test]
fn compacted_work_from_a_previous_boot_cannot_displace_a_fresh_greeting() {
    let now = Instant::now();
    let mut link = Link::new("q5n1c8vy".into());
    let old = decision_hello();
    let mut fresh = old.clone();
    fresh["e"] = json!("p8d2w6mf");
    let status = json!({"v":2,"e":old["e"],"s":2,"t":"status","ack":1,"gen":0,
        "paused":false,"state":{},"offered":[]});
    assert!(link.read(&format!("{status}\n"), now).is_empty());
    link.read(&format!("{old}\n"), now);
    link.activate(|_| false, now);
    assert!(link.session().is_none());
    let later = now + SILENT + HEARTBEAT;
    link.tick(later);
    assert_eq!(link.read(&format!("{fresh}\n"), later), [1]);
    link.activate(|_| false, later);
    assert_eq!(link.session(), Some("p8d2w6mf"));
    fresh["e"] = json!("k3h9x0qb");
    assert_eq!(link.read(&format!("{fresh}\n{old}\n"), later), [1]);
    link.activate(|_| false, later);
    assert_eq!(link.session(), Some("k3h9x0qb"));
}

#[test]
fn a_used_snapshot_outside_the_epoch_history_cannot_displace_a_fresh_handshake() {
    let mut game = Game::new(vec![]);
    game.status(0, false);
    let old = game.file;
    let next = old.replace("k3h9x0qa", "p8d2w6mf");
    let (greeting, status) = next.split_once('\n').unwrap();
    for restart in [false, true] {
        let mut link = Link::new("q5n1c8vy".into());
        if restart {
            assert_eq!(link.read(&next, game.now), [1]);
        } else {
            // A long-running host can still admit new IDs after history rolls over.
            for n in 0..=EPOCHS_KEPT {
                let id = format!("e{n:07}");
                let hello = greeting.replace("p8d2w6mf", &id);
                assert_eq!(link.read(&format!("{hello}\n"), game.now), [1]);
                assert_eq!(link.read(&status.replace("p8d2w6mf", &id), game.now), [2]);
            }
            assert_eq!(link.retired.len(), EPOCHS_KEPT);
        }
        assert!(link.read(&old, game.now).is_empty());
        let fresh = greeting.replace("p8d2w6mf", "m4j0y1rb");
        assert_eq!(link.read(&format!("{fresh}\n"), game.now), [1]);
        link.activate(|_| false, game.now);
        assert_eq!(link.session(), Some("m4j0y1rb"));
    }
}
