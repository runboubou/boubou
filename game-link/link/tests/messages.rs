use super::*;

#[test]
fn valid_messages_parse_and_write_back_the_same() {
    for value in vectors("valid.json").as_array().unwrap() {
        let line = value.to_string();
        let message = Message::parse_for(&line, 1).unwrap_or_else(|rule| panic!("{rule}: {line}"));
        let written = ascii(&message);
        assert!(written.is_ascii());
        let written: Value = serde_json::from_str(&written).unwrap();
        // A hello of a later version may carry fields this side ignores.
        let mut expected = value.clone();
        if value["t"] == "hello" {
            expected
                .as_object_mut()
                .unwrap()
                .retain(|key, _| written.get(key).is_some());
        }
        assert_eq!(written, expected);
    }
}

#[test]
fn invalid_messages_break_a_rule() {
    for case in vectors("invalid.json").as_array().unwrap() {
        let line = case["message"].to_string();
        assert!(
            Message::parse_for(&line, 1).is_err(),
            "{}: {line}",
            case["why"]
        );
    }
}

#[test]
fn valid_v2_messages_parse_and_write_back_the_same() {
    let examples = vectors("v2/valid.json");
    let examples = examples.as_array().unwrap();
    assert!(!examples.is_empty());
    for (index, value) in examples.iter().enumerate() {
        let line = value.to_string();
        let message = Message::parse_for(&line, 2)
            .unwrap_or_else(|rule| panic!("v2 example {index}: {rule}"));
        let written = ascii(&message);
        assert!(written.is_ascii());
        assert_eq!(
            serde_json::from_str::<Value>(&written).unwrap(),
            *value,
            "v2 example {index}"
        );
    }
}

#[test]
fn invalid_v2_messages_break_a_rule() {
    let examples = vectors("v2/invalid.json");
    let examples = examples.as_array().unwrap();
    assert!(!examples.is_empty());
    for case in examples {
        let line = case["message"].to_string();
        assert!(Message::parse_for(&line, 2).is_err(), "{}", case["why"]);
    }
}

#[test]
fn ready_and_ordinary_messages_use_the_agreed_version() {
    let v1 = vectors("valid.json");
    for value in v1.as_array().unwrap() {
        if matches!(value["t"].as_str(), Some("hello" | "welcome")) {
            continue;
        }
        assert!(Message::parse_for(&value.to_string(), 2).is_err());
        let mut v2 = value.clone();
        v2["v"] = json!(2);
        let line = v2.to_string();
        let message = Message::parse_for(&line, 2).unwrap_or_else(|rule| panic!("{rule}: {line}"));
        assert_eq!(serde_json::from_str::<Value>(&ascii(&message)).unwrap(), v2);
        assert!(Message::parse_for(&line, 1).is_err());
    }

    for value in v1
        .as_array()
        .unwrap()
        .iter()
        .filter(|value| value["t"] == "welcome" && value.get("error").is_some())
    {
        for version in [1, 2, 3] {
            let mut error = value.clone();
            error["v"] = json!(version);
            for reader in [1, 2] {
                assert!(Message::parse_for(&error.to_string(), reader).is_ok());
                let mut with_decision = error.clone();
                with_decision["decision_model"] = json!("disabled");
                assert!(Message::parse_for(&with_decision.to_string(), reader).is_err());
            }
        }
    }

    let mut welcome = v1[3].clone();
    let line = welcome.to_string();
    assert!(Message::parse_for(&line, 1).is_ok());
    assert!(Message::parse_for(&line, 2).is_err());
    welcome["decision_model"] = json!("disabled");
    assert!(Message::parse_for(&welcome.to_string(), 1).is_err());
    welcome["v"] = json!(2);
    for status in ["disabled", "enabled", "unavailable"] {
        welcome["decision_model"] = json!(status);
        assert!(Message::parse_for(&welcome.to_string(), 1).is_err());
    }
}

#[test]
fn a_v2_app_can_name_stages_and_a_welcome_has_them_or_fixed_models() {
    let mut hello = vectors("valid.json")[1].clone();
    hello["stt"] = json!("whisper-base");
    let named = |hello: &Value| {
        let Body::Hello(hello) = Message::parse_for(&hello.to_string(), 2)?.body else {
            unreachable!("a hello")
        };
        Ok::<_, Fault>(hello.stt)
    };
    assert_eq!(named(&hello), Ok(None), "v1 has no stages");
    hello["v"] = json!(2);
    assert_eq!(named(&hello), Ok(Some("whisper-base".into())));
    hello["stt"] = json!(null);
    assert_eq!(named(&hello).unwrap_err().field, Some("stt"));

    let with = |base: &Value, fields: Value| {
        let mut message = base.clone();
        let fields = fields.as_object().unwrap().clone();
        message.as_object_mut().unwrap().extend(fields);
        Message::parse_for(&message.to_string(), 2).is_ok()
    };
    let mut ready = vectors("v2.json")["ready"].clone();
    for fixed in ["tier", "model"] {
        ready.as_object_mut().unwrap().remove(fixed);
    }
    assert!(!with(&ready, json!({})));
    let llm = json!({"llm": "m", "llm_backend": "b"});
    assert!(with(&ready, llm.clone()));
    ready
        .as_object_mut()
        .unwrap()
        .extend(llm.as_object().unwrap().clone());
    assert!(!with(&ready, json!({"tier": "T3", "model": "m"})));
    assert!(!with(&ready, json!({"stt": "m"})));

    let refused = &vectors("v2.json")["pending"];
    for (mut error, valid) in [
        (
            json!({"code": "unsupported_backend", "field": "llm_backend"}),
            true,
        ),
        (json!({"code": "unsupported_backend"}), false),
        (json!({"code": "unsupported_model", "field": "llm"}), true),
        (json!({"code": "update_mod", "field": "llm"}), false),
    ] {
        error["fix"] = json!("Update the mod.");
        assert_eq!(with(refused, json!({"error": error})), valid, "{error}");
    }
}

#[test]
fn greeting_extensions_depend_on_the_reader_and_wire_versions() {
    let mut base = vectors("valid.json")[1].clone();
    // A greeting crosses versions, so a mismatch cannot mask an unsupported reader.
    for reader in [0, 1, 2, 3] {
        assert_eq!(
            Message::parse_for(&base.to_string(), reader).is_ok(),
            matches!(reader, 1 | 2),
            "reader {reader}"
        );
    }
    let decode = |value: &Value, reader| {
        let message = Message::parse_for(&value.to_string(), reader).unwrap();
        serde_json::from_str::<Value>(&ascii(&message)).unwrap()
    };
    let marker = "synthetic-marker";
    for decision in [
        json!(null),
        json!(true),
        json!(false),
        json!(42),
        json!([]),
        json!({}),
        json!({"enabled": null}),
        json!("enabled"),
        json!(marker),
    ] {
        let mut hello = base.clone();
        hello["mood"] = json!("calm");
        hello["decision_model"] = decision;
        for reader in [1, 2] {
            assert_eq!(decode(&hello, reader), base);
        }
        hello["v"] = json!(2);
        let mut expected = base.clone();
        expected["v"] = json!(2);
        assert_eq!(decode(&hello, 1), expected);
        if hello["decision_model"] == "enabled" {
            expected["decision_model"] = json!("enabled");
            assert_eq!(decode(&hello, 2), expected);
        } else {
            let error = Message::parse_for(&hello.to_string(), 2).unwrap_err();
            assert!(!error.to_string().contains(marker));
        }
    }

    let mut welcome = vectors("v2/valid.json")[4].clone();
    welcome["decision_model"] = json!(marker);
    let error = Message::parse_for(&welcome.to_string(), 2).unwrap_err();
    assert!(!error.to_string().contains(marker));

    base["v"] = json!(2);
    base["decision_model"] = json!("enabled");
    for (field, value) in [
        ("fallback", json!([["Say that again?"], ["Please wait."]])),
        ("tools", json!([["wait", "Wait here.", {"type": "object"}]])),
    ] {
        let mut hello = base.clone();
        hello[field] = value;
        assert!(Message::parse_for(&hello.to_string(), 2).is_err());
    }
    let mut hello = base.clone();
    hello["fallback"]["decision_model"] = json!("enabled");
    assert!(Message::parse_for(&hello.to_string(), 2).is_err());

    base["v"] = json!(3);
    let mut hello = base.clone();
    hello["mood"] = json!("calm");
    assert_eq!(decode(&hello, 2), base);

    // A greeting too new to read keeps only its envelope and names, so any extension passes.
    hello["v"] = json!(4);
    hello["decision_model"] = json!({"future": true});
    let message = Message::parse_for(&hello.to_string(), 2).unwrap();
    let Body::Hello(read) = message.body else {
        panic!("expected a hello");
    };
    assert_eq!((message.v, message.s, read.name.as_str()), (4, 1, "Mara"));
    assert_eq!(
        (read.decision_model, read.instructions.as_str()),
        (None, "")
    );
}

#[test]
fn a_greeting_too_new_to_read_is_refused_whatever_its_shape() {
    let examples = vectors("v2/too_new.json");
    let examples = examples.as_array().unwrap();
    assert!(!examples.is_empty());
    for case in examples {
        let (hello, why) = (&case["message"], &case["why"]);
        for reader in [1, 2] {
            let message = Message::parse_for(&hello.to_string(), reader)
                .unwrap_or_else(|rule| panic!("{why}, reader {reader}: {rule}"));
            assert_eq!((message.e.as_str(), message.s), ("k3h9x0qa", 1), "{why}");
            assert!(matches!(message.body, Body::Hello(_)), "{why}");
        }
        // At startup.
        let mut game = Game::with_hello(talk(), vec![], hello.clone());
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
        assert!(
            matches!(&game.link.out.shown[..], [Shown::Note(note)] if note.starts_with("Cannot link with example 42.22.2")),
            "{why}"
        );
        // A turn in the refused epoch reaches nobody.
        game.turn("g1", 1, "Hi");
        assert!(game.runner.inputs.is_empty(), "{why}");

        // While linked, a new load of a newer app replaces the session.
        let mut game = Game::new(talk(), vec![]);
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
        let mut game = Game::new(talk(), vec![]);
        game.file += &format!("{newer}\n");
        let mut link = Link::new("q5n1c8vy".into(), talk());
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
        assert!(Message::parse_for(&hello.to_string(), 2).is_err(), "{key}");
        assert_eq!(
            Game::with_hello(talk(), vec![], hello).mail(),
            Vec::<Value>::new()
        );
    }
    for case in examples {
        let mut hello = case["message"].clone();
        // An extra top-level field is the one change an older reader ignores.
        if hello.get("mood").is_some() {
            continue;
        }
        hello["v"] = json!(3);
        assert!(
            Message::parse_for(&hello.to_string(), 2).is_err(),
            "{}",
            case["why"]
        );
        hello["v"] = json!(2);
        assert!(
            Message::parse_for(&hello.to_string(), 2).is_err(),
            "{}",
            case["why"]
        );
    }
}

#[test]
fn the_host_keeps_v1_native_and_refuses_incompatible_greetings() {
    let mut hello = vectors("valid.json")[1].clone();
    hello["decision_model"] = json!("enabled");
    hello["app_reply"] = json!(true);
    hello["event_reply"] = json!(true);
    hello["talk_key"] = json!(true);
    hello["tool_choice"] = json!(true);
    hello["context_budget"] = json!({"total_tokens": 0});
    hello["ask_timeout"] = json!(false);
    hello["turn_tool_choice"] = json!(false);
    hello["silent_failure"] = json!(true);
    hello["exact_instructions"] = json!(false);
    hello["app_reply_length"] = json!(false);
    hello["long_reply"] = json!(false);
    hello["rejections"] = json!(false);
    hello["voice_id"] = json!(false);
    hello["profiles"] = json!([]);
    hello["max_output_tokens"] = json!("60");
    let mut game = Game::with_hello(talk(), vec![], hello.clone());
    game.link.heartbeat(false, false);
    let mail = game.mail();
    let welcome = mail.iter().find(|value| value["t"] == "welcome").unwrap();
    assert_eq!(welcome["v"], 1);
    assert_eq!(welcome["model"], "qwen3.5-9b");
    assert!(welcome.get("error").is_none());
    assert!(welcome.get("decision_model").is_none());
    assert!(welcome.get("app_reply").is_none());
    assert!(welcome.get("event_reply").is_none());
    assert!(welcome.get("talk_key").is_none());
    assert!(welcome.get("tool_choice").is_none());
    assert!(welcome.get("ask_timeout").is_none());
    assert!(welcome.get("turn_tool_choice").is_none());
    assert!(welcome.get("silent_failure").is_none());
    assert!(welcome.get("exact_instructions").is_none());
    assert!(welcome.get("app_reply_length").is_none());
    assert!(welcome.get("long_reply").is_none());
    assert!(welcome.get("rejections").is_none());
    assert!(welcome.get("voice_id").is_none());
    assert!(welcome.get("profile").is_none());
    assert!(welcome.get("max_output_tokens").is_none());
    let status = mail.iter().find(|value| value["t"] == "status").unwrap();
    assert_eq!(status["v"], 1);

    let [session] = game.runner.sessions.as_slice() else {
        panic!("expected exactly one session update");
    };
    assert_eq!(session["tools"], json!([]));
    assert!(session.get("decision_model").is_none());
    assert!(session.get("decision_model_confirmed").is_none());
    assert!(session.get("context_budget").is_none());
    assert!(session.get("exact_instructions").is_none());
    assert!(session.get("app_reply_length").is_none());
    assert!(session.get("max_output_tokens").is_none());

    // Version 1 still needs its lines.
    let mut bare = hello.clone();
    bare.as_object_mut().unwrap().remove("fallback");
    assert!(Message::parse_for(&bare.to_string(), 2).is_err());

    hello["v"] = json!(4);
    hello["decision_model"] = json!({"future": true});
    let mut game = Game::with_hello(talk(), vec![], hello);
    let mail = game.mail();
    let welcome = mail.iter().find(|value| value["t"] == "welcome").unwrap();
    assert_eq!(welcome["v"], 2);
    assert_eq!(welcome["error"]["code"], "update_boubou");
    assert!(welcome.get("decision_model").is_none());
    assert!(game.runner.sessions.is_empty());
}

#[test]
fn the_runner_and_the_welcome_get_only_a_voice_that_this_run_offers() {
    for (asked, sent) in [
        ("AF_Bella", Some("af_bella")),
        ("af_heart", Some("af_heart")),
        ("default", None),
        ("/home/mara/voice.safetensors", None),
        ("../af_bella", None),
        ("af_bella,af_heart", None),
        ("mara's clone", None),
        // Lowercase only in Unicode, with a Kelvin sign.
        ("af_\u{212a}ore", None),
    ] {
        for (waits, version, wants) in [
            (false, 1, true),
            (false, 2, false),
            (false, 2, true),
            (true, 2, true),
        ] {
            let mut hello = vectors("valid.json")[1].clone();
            hello["v"] = json!(version);
            if wants {
                hello["voice_id"] = json!(true);
                // The person chose this run's models, so the app only learns which they are.
                hello["profiles"] = json!(["future:1b"]);
            }
            hello["voices"] = json!({"kokoro": asked, "pocket-tts": "af_heart"});
            let ready = if waits { Ready::waiting() } else { talk() };
            let mut game = Game::with_hello(ready, vec![], hello);
            if waits {
                game.link.ready = talk();
                let epoch = game.link.epoch.as_mut().unwrap();
                epoch.promote(&game.link.ready, &mut game.link.out, Instant::now());
                game.step(0);
            }
            let [session] = game.runner.sessions.as_slice() else {
                panic!("expected exactly one session update");
            };
            let voice = session["audio"].get("output");
            let expected = sent.map(|sent| json!({"voice": sent}));
            assert_eq!(voice, expected.as_ref(), "{asked}");
            let mail = game.mail();
            let ready = |m: &&Value| m["t"] == "welcome" && m["text"] == true;
            let welcome = mail.iter().find(ready).expect("a successful welcome");
            let id = (version == 2 && wants).then(|| json!(sent.unwrap_or("default")));
            assert_eq!(welcome.get("voice_id"), id.as_ref(), "{asked}");
            let profile = id.map(|_| json!("kokoro:82m-27b"));
            assert_eq!(welcome.get("profile"), profile.as_ref());
            // The log has one line about a declined voice, without the app's text.
            let log = game.link.out.log.iter();
            let declined = log.filter(|line| line.contains("does not offer")).count();
            let offered = sent.is_some() || asked == "default";
            assert_eq!(declined, usize::from(!offered), "{asked}");
            if !offered {
                let written = json!([game.runner.sessions, game.link.out.log, game.mail()]);
                assert!(!written.to_string().contains(asked), "{asked}");
            }
        }
    }
}

#[test]
fn version_pairs_keep_their_negotiated_version_and_native_default() {
    let examples = vectors("v2.json");
    for pair in examples["versions"].as_array().unwrap() {
        let mut hello = examples["hello"].clone();
        hello["v"] = pair["app"].clone();
        let version = pair["wire"].as_u64().unwrap();
        let welcome = if pair["host"] == 1 {
            // A v1 host ignores hello extensions and sends the original welcome.
            examples["native"].clone()
        } else {
            let mut game = Game::with_hello(talk(), vec![], hello);
            game.link.heartbeat(false, false);
            let mail = game.mail();
            assert!(mail.iter().all(|m| m["v"] == version));
            assert_eq!(game.runner.decision_model.is_some(), version == 2);
            mail[0].clone()
        };
        assert!(Message::parse_for(&welcome.to_string(), version).is_ok());
        let offer = pair["app"] == 1 || welcome["decision_model"] == "enabled";
        assert_eq!(pair["offer"], offer);
    }
    let mut hello = examples["hello"].clone();
    hello.as_object_mut().unwrap().remove("decision_model");
    let mut game = Game::with_hello(talk(), vec![], hello);
    assert_eq!(game.mail()[0]["decision_model"], "disabled");
    assert_eq!(
        game.runner.sessions.len(),
        1,
        "native works with an old runner"
    );
    let mut mismatched = examples["turn"].clone();
    mismatched["v"] = json!(1);
    assert!(
        game.link
            .read(&format!("{mismatched}\n"), game.now)
            .is_empty()
    );
    assert!(game.link.out.runner.is_empty());
}

#[test]
fn a_v1_epoch_does_not_hide_the_next_v2_request() {
    let mut game = Game::new(talk(), vec![]);
    let mut hello = vectors("v2/valid.json")[2].clone();
    hello["e"] = json!("p8d2w6mf");
    game.file = format!("{hello}\n");
    game.runner.restart();
    game.step(0);
    let mail = game.mail();
    assert_eq!(mail[0]["v"], 2);
    assert_eq!(mail[0]["decision_model"], "enabled");
}

#[test]
fn a_fast_v2_setup_still_welcomes_before_the_first_heartbeat() {
    let now = Instant::now();
    let mut link = Link::new("m2p7r4tz".into(), talk());
    link.read(&format!("{}\n", vectors("v2.json")["hello"]), now);
    link.heartbeat(false, false);
    Runner::default().exchange(&mut link, now);
    let mail: Vec<Value> = serde_json::from_str(&link.file(now)).unwrap();
    assert_eq!(mail[0]["t"], "welcome");
    assert_eq!(mail[0]["decision_model"], "enabled");
    assert_eq!(mail[1]["t"], "status");
}

#[test]
fn missing_or_rejected_confirmation_keeps_text_and_speech_tool_free() {
    let examples = vectors("v2.json");
    for receipt in examples["unconfirmed"].as_array().unwrap() {
        let mut game = v2_pending(&examples, vec![text_reply("Hello."), text_reply("Again.")]);
        let confirmed = game.runner.events.pop_front().unwrap();
        game.link.runner_event(receipt, game.now);
        game.link.runner_event(&confirmed, game.now);
        assert_eq!(game.mail()[0]["decision_model"], "unavailable", "{receipt}");
        game.status(0, false);
        game.turn("g1", 1, "Hi.");
        game.step(0);
        game.speak(Some("Again?"));
        assert_eq!(game.says(), ["Hello.", "Again."]);
        assert_eq!(game.runner.sessions.len(), 2);
    }
}

#[test]
fn an_app_on_windows_can_choose_any_voice_in_the_runner() {
    for (voice, _) in Conversation::windows().voices.others {
        assert_eq!(windows_voice(json!({"pocket-tts": voice})).1, voice);
    }
    for (voices, sent, speaks) in [
        (json!({"pocket-tts": "eve"}), Some("eve"), "eve"),
        (
            json!({"kokoro": "af_heart", "pocket-tts": "Eve"}),
            Some("eve"),
            "eve",
        ),
        (json!({"pocket-tts": "alba"}), None, "alba"),
        (json!({"pocket-tts": "missing"}), None, "alba"),
        (json!({"kokoro": "eve"}), None, "alba"),
        (json!({}), None, "alba"),
    ] {
        let output = sent.map(|voice| json!({"voice": voice}));
        assert_eq!(windows_voice(voices), (output, speaks.into()));
    }
}

/// The speech output that the Windows runner gets for these `voices`, and who speaks by the welcome.
fn windows_voice(voices: Value) -> (Option<Value>, String) {
    let mut hello = vectors("valid.json")[1].clone();
    (hello["v"], hello["voice_id"]) = (json!(2), json!(true));
    hello["voices"] = voices;
    let mut game = Game::with_hello(Ready::windows(false), vec![], hello);
    let output = game.runner.sessions[0]["audio"].get("output").cloned();
    let mail = game.mail();
    let welcome = mail.iter().find(|m| m["t"] == "welcome").unwrap();
    (output, welcome["voice_id"].as_str().unwrap().into())
}

#[test]
fn hello_passes_on_only_the_apps_instructions_and_selected_voice() {
    let mut hello = vectors("valid.json")[0].clone();
    let instructions = "  Answer briefly.\nKeep this line.  ";
    hello["name"] = json!("Display name");
    hello["instructions"] = json!(instructions);
    let mut game = Game::with_hello(talk(), vec![], hello.clone());
    let welcome = &game.mail()[0];
    let ready = (&welcome["tier"], &welcome["model"], &welcome["voice"]);
    assert_eq!(ready, (&json!("T3"), &json!("qwen3.5-9b"), &json!(true)));
    assert_eq!(
        game.runner.sessions,
        [json!({
            "type": "realtime", "instructions": instructions, "tools": [],
            "audio": {"input": {"turn_detection": {"type":"server_vad","interrupt_response":false,
                      "create_response":false,"silence_duration_ms":30000}}, "output": {"voice": "af_heart"}}
        })]
    );
    assert!(
        matches!(&game.link.out.shown[..], [Shown::Note(text)] if text.ends_with("Display name"))
    );

    hello["voices"] = json!({});
    let game = Game::with_hello(talk(), vec![], hello);
    assert!(game.runner.sessions[0]["audio"].get("output").is_none());
}

#[test]
fn ordinary_hosts_parse_but_do_not_confirm_or_use_key_reports() {
    // Other versions of the greeting treat the request as an unknown field, whatever it holds.
    for (version, offer) in [(1, true), (1, false), (3, true), (3, false)] {
        let mut hello = vectors("valid.json")[0].clone();
        hello["v"] = json!(version);
        hello["talk_key"] = json!(offer);
        let Body::Hello(hello) = Message::parse_for(&hello.to_string(), 2).unwrap().body else {
            panic!("expected a hello");
        };
        assert_eq!(hello.talk_key, None);
    }
    // A clock set back between two checks is not a broken message.
    let mut key = vectors("v2/valid.json")[28].clone();
    key["up"] = json!(key["at"].as_u64().unwrap() + 1);
    assert!(Message::parse_for(&key.to_string(), 2).is_ok());

    let mut hello = vectors("v2/valid.json")[0].clone();
    hello["talk_key"] = json!(true);
    let mut game = Game::with_hello(talk(), vec![], hello);
    let welcome = &game.mail()[0];
    assert_eq!(welcome["voice"], true);
    assert!(welcome.get("talk_key").is_none());
    game.send(key);
    game.link.heartbeat(false, false);
    let mail = game.mail();
    assert_eq!(mail.last().unwrap()["ack"], game.s);
    assert!(mail.iter().all(|message| message["t"] != "say"));
    assert!(game.runner.inputs.is_empty() && game.runner.readings.is_empty());
    assert_eq!(game.runner.responses, 0);
}

#[test]
fn unsupported_models_and_newer_games_are_refused() {
    let refusal = Refusal::new(Code::UnsupportedModel, "Choose another model in BouBou.");
    let mut game = Game::new(Ready::Refuse(refusal), vec![]);
    assert_eq!(game.mail()[0]["error"]["code"], "unsupported_model");
    assert!(game.link.session().is_none());
    assert!(
        matches!(&game.link.out.shown[..], [Shown::Note(note)] if note.starts_with("Cannot link"))
    );
    game.turn("g1", 1, "Hi");
    assert!(game.runner.inputs.is_empty());

    let mut hello = vectors("valid.json")[0].clone();
    hello["v"] = json!(3);
    let mut game = Game::with_hello(talk(), vec![], hello.clone());
    let welcome = &game.mail()[0];
    assert_eq!(
        (&welcome["v"], &welcome["voice"]),
        (&json!(2), &json!(true))
    );
    hello["v"] = json!(4);
    let mut game = Game::with_hello(talk(), vec![], hello);
    let welcome = &game.mail()[0];
    assert_eq!(
        (&welcome["v"], &welcome["error"]["code"]),
        (&json!(2), &json!("update_boubou"))
    );
}
