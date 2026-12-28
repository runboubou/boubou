use super::*;

#[test]
fn ambiguous_turn_authority_is_rejected() {
    let line = r#"{"v":2,"s":2,"e":"k3h9x0qa","t":"event","id":"bell","gen":0,"kind":"bell","facts":{},"offered":[],"offered":["read"]}"#;
    assert_eq!(
        Message::parse(line).unwrap_err().rule,
        "each field may appear only once"
    );
}

#[test]
fn valid_messages_parse_and_write_back_the_same() {
    for file in ["valid.json", "v2/valid.json"] {
        for (index, value) in vectors(file).as_array().unwrap().iter().enumerate() {
            let message = Message::parse(&value.to_string())
                .unwrap_or_else(|rule| panic!("{file} example {index}: {rule}"));
            let written = ascii(&message);
            assert!(written.is_ascii());
            assert_eq!(
                serde_json::from_str::<Value>(&written).unwrap(),
                *value,
                "{file} example {index}"
            );
        }
    }
}

#[test]
fn invalid_messages_break_a_rule() {
    for file in ["invalid.json", "v2/invalid.json"] {
        for case in vectors(file).as_array().unwrap() {
            let line = case["message"].to_string();
            if let Ok(message) = Message::parse(&line) {
                // Keep readable greetings intact so the app gets a named refusal.
                assert!(
                    matches!(&message.body, Body::Hello(h) if crate::link::desktop::choose(h).is_err()),
                    "{}: {line}",
                    case["why"]
                );
            }
        }
    }
}

#[test]
fn ordinary_messages_require_the_current_version() {
    for mut message in vectors("valid.json").as_array().unwrap().clone() {
        if matches!(message["t"].as_str(), Some("hello" | "welcome")) {
            continue;
        }
        for version in [1, 3] {
            message["v"] = json!(version);
            assert!(Message::parse(&message.to_string()).is_err());
        }
    }
}

#[test]
fn a_greeting_too_new_to_read_is_refused_whatever_its_shape() {
    let examples = vectors("v2/too_new.json");
    let examples = examples.as_array().unwrap();
    assert!(!examples.is_empty());
    for case in examples {
        let (hello, why) = (&case["message"], &case["why"]);
        let message = Message::parse(&hello.to_string()).unwrap();
        assert_eq!((message.e.as_str(), message.s), ("k3h9x0qa", 1), "{why}");
        assert!(matches!(message.body, Body::Hello(_)), "{why}");
        // At startup.
        let mut game = Game::with_hello(vec![], hello.clone());
        let mail = game.mail();
        let [welcome] = mail.as_slice() else {
            panic!("{why}: expected one welcome, got {mail:?}");
        };
        assert_eq!(welcome["e"], "k3h9x0qa", "{why}");
        assert_eq!(
            (&welcome["v"], &welcome["error"]["code"]),
            (&json!(2), &json!("update_boubou")),
            "{why}"
        );
        assert!(game.runner.sessions.is_empty(), "{why}");
        assert!(game.link.session().is_none(), "{why}");
        // A turn in the refused epoch reaches nobody.
        game.turn("g1", 1, "Hi");
        assert!(game.runner.inputs.is_empty(), "{why}");

        // While linked, a new load of a newer app replaces the session.
        let mut game = Game::new(vec![]);
        game.status(0, false);
        assert!(game.link.session().is_some(), "{why}");
        let mut newer = hello.clone();
        newer["e"] = json!("n4w8q2zz");
        game.file += &format!("{newer}\n");
        game.step(0);
        let mail = game.mail();
        let welcome = mail.iter().find(|m| m["t"] == "welcome").unwrap();
        assert_eq!(welcome["e"], "n4w8q2zz", "{why}");
        assert_eq!(welcome["error"]["code"], "update_boubou", "{why}");
        assert!(game.link.session().is_none(), "{why}");

        // At startup the newest greeting in the file counts, even one too new to read.
        let mut game = Game::new(vec![]);
        game.file += &format!("{newer}\n");
        let mut link = Link::new("q5n1c8vy".into());
        assert_eq!(link.read(&game.file, game.now), [1]);
        let mail: Vec<Value> = serde_json::from_str(&link.file(game.now)).unwrap();
        assert_eq!(mail[0]["e"], "n4w8q2zz", "{why}");
        assert_eq!(mail[0]["error"]["code"], "update_boubou", "{why}");
    }

    // The envelope still holds, and a version this side reads keeps every check.
    let base = &examples[0]["message"];
    for (key, value) in [("s", json!(2)), ("e", json!("K3H9")), ("v", json!(4.0))] {
        let mut hello = base.clone();
        hello[key] = value;
        assert!(Message::parse(&hello.to_string()).is_err(), "{key}");
        assert_eq!(Game::with_hello(vec![], hello).mail(), Vec::<Value>::new());
    }
    for case in examples {
        let mut hello = case["message"].clone();
        // An extra top-level field is the one change an older reader ignores.
        if hello.get("mood").is_some() {
            continue;
        }
        hello["v"] = json!(2);
        assert!(
            Message::parse(&hello.to_string()).is_err(),
            "{}",
            case["why"]
        );
    }
}

#[test]
fn strict_model_selection_before_any_session_starts() {
    for (field, value, code) in [
        ("llm", json!("unknown"), "unsupported_model"),
        ("tts_backend", json!("unknown"), "unsupported_backend"),
        ("llm", Value::Null, "invalid_request"),
        ("profiles", json!(["all"]), "invalid_request"),
        ("model", json!("default"), "invalid_request"),
    ] {
        let mut hello = vectors("valid.json")[0].clone();
        hello[field] = value;
        let mut game = Game::with_hello(vec![], hello);
        let refusal = &game.mail()[0]["error"];
        assert_eq!(refusal["code"], code, "{field}");
        assert_eq!(refusal["field"], field);
        assert!(game.runner.sessions.is_empty());
    }
}

#[test]
fn hello_passes_on_only_the_apps_instructions_and_selected_voice() {
    let mut hello = vectors("valid.json")[0].clone();
    let instructions = "  Answer briefly.\nKeep this line.  ";
    hello["name"] = json!("Display name");
    hello["instructions"] = json!(instructions);
    let mut game = Game::with_hello(vec![], hello.clone());
    let welcome = &game.mail()[0];
    assert_eq!(welcome["voice"], false);
    assert_eq!(welcome["llm"], "Qwen3.5-4B-Q4_K_M");
    assert_eq!(
        game.runner.sessions,
        [json!({
            "type": "realtime", "instructions": instructions, "tools": [],
            "audio": {"input": {"turn_detection": null}, "output": {"voice": "alba"}}
        })]
    );
    assert!(
        notes(&mut game)
            .iter()
            .any(|note| note.ends_with("Display name"))
    );

    hello.as_object_mut().unwrap().remove("voices");
    let game = Game::with_hello(vec![], hello);
    let selected = game.link.epoch.unwrap().choice.unwrap().tts.unwrap();
    assert_eq!(
        game.runner.sessions[0]["audio"]["output"]["voice"],
        selected.voice
    );
}

#[test]
fn ordinary_hosts_parse_but_do_not_confirm_or_use_key_reports() {
    // Other versions of the greeting treat the request as an unknown field, whatever it holds.
    for (version, offer) in [(1, true), (1, false), (3, true), (3, false)] {
        let mut hello = vectors("valid.json")[0].clone();
        hello["v"] = json!(version);
        hello["talk_key"] = json!(offer);
        let Body::Hello(hello) = Message::parse(&hello.to_string()).unwrap().body else {
            panic!("expected a hello");
        };
        assert_eq!(hello.talk_key, None);
    }
    // A clock set back between two checks is not a broken message.
    let mut key = vectors("v2/valid.json")
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["t"] == "key")
        .unwrap()
        .clone();
    key["up"] = json!(key["at"].as_u64().unwrap() + 1);
    assert!(Message::parse(&key.to_string()).is_ok());

    let mut hello = vectors("v2/valid.json")[0].clone();
    hello["talk_key"] = json!(true);
    let mut game = Game::with_hello(vec![], hello);
    let welcome = &game.mail()[0];
    assert_eq!(welcome["voice"], false);
    assert!(welcome.get("talk_key").is_none());
    game.send(key);
    game.link.heartbeat(false, false);
    let mail = game.mail();
    assert_eq!(mail.last().unwrap()["ack"], game.s);
    assert!(mail.iter().all(|message| message["t"] != "say"));
    assert!(game.runner.inputs.is_empty() && game.runner.readings.is_empty());
    assert_eq!(game.runner.responses, 0);
}
