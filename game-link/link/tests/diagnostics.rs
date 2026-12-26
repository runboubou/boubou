use super::*;

#[test]
fn malformed_ask_values_do_not_appear_in_diagnostics() {
    let mut game = Game::new(talk(), vec![]);
    let mut invalid = ask("a");
    invalid["input"] = json!(720913);
    game.send(invalid);
    let diagnostic = game.link.out.log.back().unwrap();
    assert!(diagnostic.contains("Dropped") && !diagnostic.contains("720913"));
}

#[test]
fn a_broken_rule_names_its_field_and_never_quotes_the_message() {
    let line = |body: &str| format!(r#"{{"v":2,"e":"k3h9x0qa","s":3,{body}}}"#);
    for (body, field) in [
        (r#""t":"cancel","gen":"zq""#, Some("gen")),
        (r#""t":"cancel""#, Some("gen")),
        (r#""t":"cancel","gen":1,"zq":1"#, None),
        (r#""t":"cancel","gen":1,"zq":null"#, None),
        (r#""t":"zq""#, Some("t")),
        (
            r#""t":"result","call":"zq","status":"done","reply":" ""#,
            Some("reply"),
        ),
    ] {
        let fault = Message::parse_for(&line(body), 2).unwrap_err();
        assert_eq!(fault.field, field, "{body}");
        assert!(!format!("{fault:?} {fault}").contains("zq"), "{fault}");
    }
}

/// The runner's own sentence, so a new wording there cannot silently hide the author's line.
fn too_long_message(tool: &str, tokens: &str, limit: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../engines/boubou_decision.py");
    let source = fs::read_to_string(path).unwrap();
    let (_, call) = source.split_once("super().__init__(").unwrap();
    let (call, _) = call.split_once(")\n").unwrap();
    call.lines()
        .map(|part| {
            part.trim()
                .trim_start_matches('f')
                .trim_matches(['\'', '"'])
        })
        .collect::<String>()
        .replace("{tool}", tool)
        .replace("{tokens}", tokens)
        .replace("{limit}", limit)
}

/// Fails the current reply as the runner does: an error without an ID, then the failed end.
fn fail_reply(game: &mut Game, code: &str, param: &str, message: &str) {
    let mut end = game.runner.events.pop_back().unwrap();
    end["response"]["status"] = json!("failed");
    end["response"]["status_details"] = json!({"error":{"type":code}});
    game.runner.events.extend([
        json!({"type":"error","error":{"type":"response_failed","code":code,"param":param,
            "message":message}}),
        end,
    ]);
    game.step(0);
}

#[test]
fn a_description_too_long_for_the_decision_model_is_named_to_the_author() {
    let offered = Reply {
        tools: ALL,
        ..text_reply("")
    };
    let line = "The decision model reads at most 64 tokens of a tool's name and description. \
                \"follow\" takes 66, so turns that offer it can fail. Shorten its description.";
    let message = too_long_message("follow", "66", "64");
    let fitting = Reply {
        tools: &["wait"],
        text: "",
        calls: &[("c1", "wait", "{}")],
    };
    let replies = vec![Reply { ..offered }, Reply { ..offered }, fitting];
    let mut game = Game::new(talk(), replies);
    game.status(0, false);
    notes(&mut game);
    for (id, r#gen, expected) in [("g1", 1, vec![line, LOST]), ("g2", 2, vec![LOST])] {
        game.turn(id, r#gen, "Hello.");
        fail_reply(&mut game, "invalid_value", "response.tools", &message);
        assert_eq!(notes(&mut game), expected, "the screen gets it once");
        assert_eq!(game.says().len() as u64, r#gen, "the turn still fails");
        assert!(!game.mail().iter().any(|m| m["t"] == "act"));
    }
    let log = &game.link.out.log;
    assert_eq!(log.iter().filter(|l| l.ends_with(line)).count(), 2);
    assert!(!log.iter().any(|l| l.contains("Shorten the name")));
    // The same conversation goes on with a turn that leaves the long tool out.
    game.send(json!({"t":"turn", "id":"g3", "gen":3, "input":"Wait here.", "state":{}, "offered":["wait"]}));
    game.step(0);
    let act = game.mail().into_iter().find(|m| m["t"] == "act").unwrap();
    assert_eq!(act["name"], "wait");
    assert!(notes(&mut game).is_empty());

    // The runner can also refuse the request before it creates a response.
    let mut game = Game::new(talk(), vec![offered]);
    game.status(0, false);
    notes(&mut game);
    game.turn("g1", 1, "Hello.");
    let request = game.runner.events[0]["response"]["metadata"]["boubou_request"].clone();
    game.runner.events.clear();
    game.link.runner_event(
        &json!({"type":"error","error":{"type":"invalid_request_error","event_id":request,
            "code":"invalid_value","param":"response.tools","message":message}}),
        game.now,
    );
    assert_eq!(notes(&mut game), [line, LOST]);
    assert_eq!(game.says().len(), 1);
}

#[test]
fn a_lost_reply_is_told_after_its_words_unless_the_player_moved_on() {
    for (how, words, told) in [
        ("failed", true, true),
        ("rejected", false, true),
        ("late", false, true),
        ("cancelled", false, false),
    ] {
        let reply = Reply {
            tools: ALL,
            ..text_reply("Partial.")
        };
        let mut game = Game::new(talk(), vec![reply]);
        game.status(0, false);
        game.turn("g1", 1, "Hello.");
        let mut events = std::mem::take(&mut game.runner.events);
        let request = events[0]["response"]["metadata"]["boubou_request"].clone();
        events.back_mut().unwrap()["response"]["status"] = json!("failed");
        game.link.out.shown.clear();
        match how {
            "rejected" => {
                events =
                    [json!({"type":"error","error":{"event_id":request,"code":"input_too_long"}})]
                        .into();
            }
            "late" => game.now += REPLY_LIMIT,
            "cancelled" => game.send(json!({"t":"cancel","gen":2})),
            _ => {}
        }
        for event in events {
            game.link.runner_event(&event, game.now);
        }
        let shown: Vec<_> = (game.link.out.shown.drain(..))
            .map(|shown| match shown {
                Shown::Reply(_, text) | Shown::Note(text) => text,
                Shown::ReplyDone => "[done]".into(),
                Shown::Input(text) => panic!("{how}: {text}"),
            })
            .collect();
        let mut expected = Vec::new();
        expected.extend(words.then_some(["Part", "ial."]).into_iter().flatten());
        expected.extend(told.then_some(["[done]", LOST]).into_iter().flatten());
        assert_eq!(shown, expected, "{how}");
    }
}

#[test]
fn other_runner_errors_stay_private() {
    let message = |tool, tokens, limit| too_long_message(tool, tokens, limit);
    let good = message("follow", "66", "64");
    for (code, param, message) in [
        ("invalid_value", "response", good.clone()),
        ("decision_model_unavailable", "response.tools", good.clone()),
        ("invalid_value", "response.tools", "PRIVATE".into()),
        // Not offered in this turn, and not a name an app can offer.
        (
            "invalid_value",
            "response.tools",
            message("PRIVATE", "66", "64"),
        ),
        (
            "invalid_value",
            "response.tools",
            message("follow\u{1b}[J", "66", "64"),
        ),
        (
            "invalid_value",
            "response.tools",
            message("follow", "PRIVATE", "64"),
        ),
        (
            "invalid_value",
            "response.tools",
            message("follow", "64", "64"),
        ),
        (
            "invalid_value",
            "response.tools",
            message("follow", "6.6", "64"),
        ),
        (
            "invalid_value",
            "response.tools",
            message("follow", "99999999999", "64"),
        ),
        ("invalid_value", "response.tools", good + " PRIVATE 7"),
    ] {
        let reply = Reply {
            tools: ALL,
            ..text_reply("")
        };
        let mut game = Game::new(talk(), vec![reply]);
        game.status(0, false);
        notes(&mut game);
        game.turn("g1", 1, "Hello.");
        fail_reply(&mut game, code, param, &message);
        assert_eq!(notes(&mut game), [LOST], "{message}");
        let log = &game.link.out.log;
        assert!(
            log.iter()
                .any(|l| l.ends_with("The runner reported an error."))
        );
        assert!(
            !log.iter()
                .any(|l| l.contains("PRIVATE") || l.contains("decision model"))
        );
        assert_eq!(game.says().len(), 1, "the turn still fails");
    }
}

#[test]
fn a_report_bundles_the_turns_mods_and_game_log_without_the_user_name() {
    let mut game = Game::new(
        talk(),
        vec![Reply {
            tools: ALL,
            text: "Hi.",
            calls: &[],
        }],
    );
    game.status(0, false);
    game.turn("g1", 1, "Hello.");
    game.step(100);
    let home = dirs::home_dir().unwrap();
    let user = home.file_name().unwrap().to_string_lossy();
    let note = format!(
        "She froze; {} here, my files are in {}",
        user.to_uppercase(),
        home.join("Games").display()
    );
    let folder = std::env::temp_dir().join(format!("boubou-link-report-{}", std::process::id()));
    let mailbox = folder.join("data/mailbox");
    fs::create_dir_all(&mailbox).unwrap();
    let log = format!(
        "{}\nloading ExampleMod from {}\nlast line\n",
        "early ".repeat(1_000),
        home.join("Games").display()
    );
    fs::write(folder.join("game.log"), log).unwrap();
    let mods = ["ExampleMod", "MapPack"];
    game.send(json!({"t": "report", "note": note, "turns": ["g1"], "mods": mods, "log": "../../game.log"}));
    let mut report = game.link.out.report.take().expect("a report");
    let bundle = game.link.bundle(&report, &mailbox);
    for part in [
        "She froze; <user> here, my files are in ~/Games",
        "qwen3.5-9b",
        "Mods (2): ExampleMod, MapPack",
        "Hello.",
        "Hi.",
        "loading ExampleMod from ~/Games\nlast line",
    ] {
        assert!(bundle.contains(part), "{part} in {bundle}");
    }
    assert!(!bundle.contains(&*home.to_string_lossy()));
    // Only the log's last 4,000 characters.
    assert!(!bundle.contains(&"early ".repeat(700)));
    // A missing log leaves it out.
    report.log = "../../missing.log".into();
    assert!(!game.link.bundle(&report, &mailbox).contains("Game log"));
    // Neither the input nor the answer belongs in a report, even if the app
    // accidentally selects a mailbox file as its log.
    game.runner.replies.push_back(text_reply("Private answer."));
    game.ask("a");
    game.step(0);
    fs::write(mailbox.join("to_boubou.txt"), &game.file).unwrap();
    fs::write(mailbox.join("to_game.json"), game.link.file(game.now)).unwrap();
    for log in ["to_boubou.txt", "to_game.json"] {
        report.log = log.into();
        let bundle = game.link.bundle(&report, &mailbox);
        assert!(!bundle.contains("Room 23.") && !bundle.contains("Private answer."));
    }
    fs::remove_dir_all(folder).unwrap();
}
