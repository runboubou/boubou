//! Replays the protocol's vectors against BouBou's side, with a fake runner in place of the
//! speech-to-speech server.

use super::*;
use crate::{audio::Device, gaps::Stats, live::Speaker, talk::Panel};
use std::sync::{
    atomic::AtomicBool,
    mpsc::{Receiver, Sender, channel},
};

const ALL: &[&str] = &["follow", "wait", "go_to_marker", "rest", "give_item"];

/// The mailbox examples shared with apps.
fn vectors(name: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src/link/vectors")
        .join(name);
    let text = fs::read_to_string(path).expect("the vectors are present");
    serde_json::from_str(&text).expect("the vectors are JSON")
}

fn talk() -> Ready {
    Ready::Talk {
        profile: "kokoro:82m-27b".into(),
        model: "qwen3.5-9b".into(),
        tier: Tier::T3,
        engine: "kokoro".into(),
        voices: AppVoices {
            startup: "default".into(),
            others: ["af_heart", "af_bella"]
                .map(|name| (name, name.into()))
                .into(),
        },
        voice: true,
    }
}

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

/// One response of the model: the tools it must be offered, its text and its calls.
struct Reply {
    tools: &'static [&'static str],
    text: &'static str,
    calls: &'static [(&'static str, &'static str, &'static str)],
}

/// Stands in for the speech-to-speech server, and fails the test on what the server refuses.
#[derive(Default)]
struct Runner {
    replies: VecDeque<Reply>,
    named: VecDeque<&'static str>,
    tools: Vec<String>,
    decision_model: Option<Value>,
    detection: Option<Value>,
    /// Events the link has not received yet.
    events: VecDeque<Value>,
    active: Option<String>,
    responses: u32,
    cancels: u32,
    /// Calls the model made that have no output yet.
    pending: Vec<String>,
    outputs: Vec<(String, String)>,
    inputs: Vec<String>,
    /// The out-of-band requests, as sent.
    asides: Vec<Value>,
    /// The token limit of each requested reply.
    limits: Vec<Option<u64>>,
    /// The requests that name a function, as sent.
    chosen: Vec<Value>,
    /// Direct readings and what the link actually passed to playback.
    readings: Vec<String>,
    played: Vec<Vec<i16>>,
    sessions: Vec<Value>,
    /// Input audio items, one per held speech.
    items: u32,
    hold: Option<String>,
    /// Set by a scenario: the link gets no events until the scenario releases them.
    withheld: bool,
    /// Set by a scenario: receipts echo the decision model without confirming it.
    unconfirmed: bool,
    /// Set by a scenario: the next reply ends at its token limit.
    cut: bool,
    /// Set by a scenario: the next prompt does not fit the context budget.
    too_long: bool,
}

impl Runner {
    /// A new session: what the last one held is gone.
    fn restart(&mut self) {
        (self.tools, self.events, self.active) = Default::default();
        self.decision_model = None;
        self.hold = None;
        self.detection = None;
        self.pending.clear();
    }

    /// Takes what the link sent to the session.
    fn take(&mut self, link: &mut Link) {
        for event in std::mem::take(&mut link.out.runner) {
            if event["type"] == "conversation.item.create" {
                self.events
                    .push_back(json!({"type": "conversation.item.created", "item": event["item"]}));
            }
            match event["type"].as_str().unwrap() {
                "session.update" => {
                    self.sessions.push(event["session"].clone());
                    let mut receipt =
                        json!({"type": "session.updated", "session": event["session"]});
                    // Whether or not the app asked for ask_timeout.
                    receipt["host_deadlines_confirmed"] = json!(true);
                    // Whether or not the app asked for long_reply.
                    if !self.unconfirmed {
                        receipt["long_reply_confirmed"] = json!({"maximum_characters": 4096});
                    }
                    for flag in ["decision_turns", "exact_instructions", "app_reply_length"] {
                        if event["session"][flag] == true && !self.unconfirmed {
                            receipt[format!("{flag}_confirmed")] = json!(true);
                        }
                    }
                    if let Some(budget) = event["session"].get("context_budget")
                        && !self.unconfirmed
                    {
                        let total = budget.get("total_tokens").cloned().unwrap_or(json!(8192));
                        receipt["context_budget_confirmed"] =
                            json!({"total_tokens": total, "maximum_tokens": 262_144});
                    }
                    if let Some(limit) = event["session"].get("max_output_tokens") {
                        if limit.as_u64().unwrap() >= 8192 {
                            self.events.push_back(json!({"type": "error", "error": {
                                "code": "invalid_value", "event_id": event["event_id"],
                                "param": "session.max_output_tokens", "minimum": 1, "maximum": 8191}}));
                            continue;
                        }
                        if !self.unconfirmed {
                            receipt["max_output_tokens_confirmed"] = json!(true);
                        }
                    }
                    receipt["session"]["id"] = json!("live");
                    // The runner also reports the settings in use that nobody asked for.
                    if let Some(detection) =
                        receipt.pointer_mut("/session/audio/input/turn_detection")
                    {
                        detection["threshold"] = json!(0.6);
                        detection["prefix_padding_ms"] = json!(500);
                    }
                    if let Some(strategy) = event["session"].get("decision_model") {
                        self.decision_model = Some(strategy.clone());
                        if !self.unconfirmed {
                            receipt["decision_model_confirmed"] = json!(true);
                        }
                    }
                    if let Some(strategy) = &self.decision_model {
                        receipt["session"]["decision_model"] = strategy.clone();
                    }
                    if let Some(td) = event["session"]["audio"]["input"].get("turn_detection") {
                        self.detection = Some(td.clone());
                    }
                    if let Some(td) = &self.detection {
                        receipt["session"]["audio"]["input"]["turn_detection"] = td.clone();
                    }
                    self.events.push_back(receipt);
                    if let Some(tools) = event["session"]["tools"].as_array() {
                        let name = |tool: &Value| tool["name"].as_str().unwrap().to_owned();
                        self.tools = tools.iter().map(name).collect();
                    }
                }
                "conversation.item.create" if event["item"]["type"] == "function_call_output" => {
                    let item = &event["item"];
                    let call = item["call_id"].as_str().unwrap();
                    let waiting = self.pending.iter().position(|c| c == call);
                    let waiting = waiting.unwrap_or_else(|| panic!("{call} has its output"));
                    self.pending.remove(waiting);
                    let output = item["output"].as_str().unwrap();
                    self.outputs.push((call.into(), output.into()));
                }
                "conversation.item.delete" => self.events.push_back(json!({
                    "type":"conversation.item.deleted", "item_id":event["item_id"]
                })),
                "conversation.item.create" => {
                    let item = &event["item"];
                    assert_eq!(item["type"], "message");
                    assert_eq!(item["role"], "user");
                    assert_eq!(item["content"][0]["type"], "input_text");
                    let text = &item["content"][0]["text"];
                    self.inputs.push(text.as_str().unwrap().into());
                }
                HOLD => self.hold = Some(event["event_id"].as_str().unwrap().to_owned()),
                "response.create" => self.create(&event),
                SPEAK => {
                    assert!(self.active.is_none() && self.pending.is_empty());
                    self.readings.push(event["text"].as_str().unwrap().into());
                    let id = format!("reading_{}", self.readings.len());
                    let metadata = json!({"boubou_request":event["event_id"]});
                    self.events.extend([
                        json!({"type":"response.created","response":{"id":id,"metadata":metadata}}),
                        json!({"type":"response.output_audio.delta","response_id":id,
                            "delta":STANDARD.encode([1, 0, 254, 255])}),
                        json!({"type":"response.done","response":{"id":id,"status":"completed","metadata":metadata}}),
                    ]);
                    self.active = Some(id);
                }
                "response.cancel" => {
                    self.cancels += 1;
                    // The server ends the response at once and sends nothing more of it.
                    if let Some(id) = self.active.take() {
                        self.events.retain(|e| e["response_id"] != id.as_str());
                        self.events.retain(|e| {
                            e["type"] == "response.created" || e["response"]["id"] != id.as_str()
                        });
                        self.events.push_back(json!({"type": "response.done", "response": {"id": id, "status": "cancelled"}}));
                    }
                }
                other => panic!("the server takes no {other}"),
            }
        }
    }

    /// Simulate the short round trips for items without finishing a model request.
    fn exchange(&mut self, link: &mut Link, now: Instant) {
        self.take(link);
        if self.withheld {
            return;
        }
        while self.events.front().is_some_and(|e| {
            e["type"] == "conversation.item.created" || e["type"] == "session.updated"
        }) {
            link.runner_event(&self.events.pop_front().unwrap(), now);
            link.tick(now);
            self.take(link);
        }
    }

    fn create(&mut self, event: &Value) {
        let aside = event["response"]["conversation"] == "none";
        assert!(self.active.is_none(), "a response while another is active");
        assert!(self.pending.is_empty(), "a response while a call waits");
        let limit = event["response"].get("max_output_tokens");
        let limit = limit.map(|limit| limit.as_u64().unwrap());
        self.limits.push(limit);
        if limit.is_some_and(|limit| limit >= 8192) {
            self.events.push_back(json!({"type": "error", "error": {
                "code": "invalid_value", "event_id": event["event_id"],
                "param": "response.max_output_tokens", "minimum": 1, "maximum": 8191}}));
            return;
        }
        let reply = self.replies.pop_front().expect("a scripted reply");
        if event["type"] == "response.create" {
            let response = &event["response"];
            if reply.tools.is_empty() {
                assert_eq!(response["tools"], json!([]));
                assert_eq!(response["tool_choice"], "none");
            } else if let Some(name) = self.named.pop_front() {
                assert_eq!(
                    response["tool_choice"],
                    json!({"type":"function","name":name})
                );
                assert_eq!(reply.tools, [name]);
                assert!(response["tools"].is_array());
                self.chosen.push(response.clone());
            } else {
                assert!(response.get("tool_choice").is_none());
                assert!(response.get("tools").is_none());
            }
        }
        // Like the runner, a response's own tools replace the session's.
        let tools = match event["response"]["tools"].as_array() {
            Some(tools) => tools
                .iter()
                .map(|t| t["name"].as_str().unwrap().to_owned())
                .collect(),
            None => self.tools.clone(),
        };
        assert_eq!(tools, reply.tools, "the tools offered");
        if aside {
            self.asides.push(event["response"].clone());
        }
        self.responses += 1;
        let id = format!("resp_{}", self.responses);
        let metadata = &event["response"]["metadata"];
        assert_eq!(metadata["boubou_request"], event["event_id"]);
        let response = |status| json!({"id": id, "status": status, "metadata": metadata});
        let created = json!({"type": "response.created", "response": response("in_progress")});
        self.events.push_back(created);
        let delta = match aside {
            true => "response.output_text.delta",
            false => "response.output_audio_transcript.delta",
        };
        // Two deltas, which the link puts together.
        let text = reply.text;
        let half = text.char_indices().nth(text.chars().count() / 2);
        let (first, second) = text.split_at(half.map_or(0, |(at, _)| at));
        for delta_text in [first, second].into_iter().filter(|part| !part.is_empty()) {
            let event = json!({"type": delta, "response_id": id, "delta": delta_text});
            self.events.push_back(event);
        }
        for (call, name, arguments) in reply.calls {
            self.events.push_back(json!({
                "type": "response.function_call_arguments.done",
                "response_id": id, "call_id": call, "name": name, "arguments": arguments,
            }));
        }
        let mut done = json!({"type": "response.done", "response": response("completed")});
        if std::mem::take(&mut self.cut) {
            done["response"]["status"] = json!("incomplete");
            done["response"]["status_details"] =
                json!({"type": "incomplete", "reason": "max_output_tokens"});
        }
        if std::mem::take(&mut self.too_long) {
            done["response"]["status"] = json!("failed");
            done["response"]["status_details"] = json!({"error": {"type": "input_too_long"}});
        }
        self.events.push_back(done);
        self.active = Some(id);
    }

    /// Speech began in the held audio, which becomes this input item.
    fn speech_started(&mut self) -> String {
        self.items += 1;
        let item = format!("item_{}", self.items);
        self.events
            .push_back(json!({"type": "input_audio_buffer.speech_started", "item_id": item, "boubou_hold": self.hold.as_ref().expect("press before PCM")}));
        item
    }

    /// Transcription does not start generation until Link accepts it.
    fn hear(&mut self, item: &str, heard: &str) {
        self.events.push_back(json!({
            "type": "conversation.item.input_audio_transcription.completed",
            "item_id": item, "transcript": heard,
        }));
    }

    /// The live session loses the decision model and says so unasked, then echoes the loss.
    fn lose(&mut self) {
        let session = json!({"id": "live", "decision_model": "disabled"});
        self.decision_model = Some(session["decision_model"].clone());
        self.events
            .push_back(json!({"type": "session.updated", "session": session}));
    }

    /// Hands the link what the server sent, and takes its answers.
    fn deliver(&mut self, link: &mut Link, now: Instant) {
        if self.withheld {
            return;
        }
        while let Some(event) = self.events.pop_front() {
            match event["type"].as_str().unwrap() {
                "response.function_call_arguments.done" => {
                    // The server waits for one output per call ID.
                    let call = event["call_id"].as_str().unwrap().to_owned();
                    if !self.pending.contains(&call) {
                        self.pending.push(call);
                    }
                }
                "response.done" => self.active = None,
                _ => {}
            }
            if let Some(pcm) = link.runner_event(&event, now) {
                self.played.push(pcm);
            }
            self.take(link);
        }
    }
}

/// What the model does in each scenario, the outputs its calls must get, and the player's
/// words it must receive.
struct Script {
    replies: Vec<Reply>,
    outputs: &'static [(&'static str, &'static str)],
    inputs: &'static [&'static str],
}

fn script(name: &str) -> Script {
    let reply = |tools, text, calls| Reply { tools, text, calls };
    let (replies, outputs, inputs): (_, &[_], &[_]) = match name {
        "ack_trimming.json"
        | "new_epoch_after_boubou_restart.json"
        | "new_epoch_after_load.json"
        | "stale_ack_after_restart.json" => (vec![], &[], &[]),
        "ask_and_answer.json" => (vec![reply(&[], "41", &[])], &[], &[]),
        // Neither answer comes in time.
        "ask_timeout_v2.json" => (vec![reply(&[], "41", &[]), reply(&[], "41", &[])], &[], &[]),
        "assistance_confirmed_v2.json"
        | "native_choice_v2.json"
        | "ready_after_setup.json"
        | "ready_after_setup_v2.json" => {
            (vec![reply(ALL, "I'm here.", &[])], &[], &["Are you there?"])
        }
        "assistance_lost_v2.json" => (
            vec![
                reply(ALL, "", &[("c1", "follow", "{}")]),
                // Without the decision model, replies offer no actions.
                reply(&[], "I'm here.", &[]),
            ],
            &[("c1", "cancelled: decision model unavailable")],
            &["Follow me.", "Are you there?"],
        ),
        "assistance_unconfirmed_v2.json" => {
            (vec![reply(&[], "I'm here.", &[])], &[], &["Are you there?"])
        }
        "long_reply_v2.json" => (vec![], &[], &[]),
        "max_output_tokens_v2.json" => (
            vec![
                reply(&[], "The ferry leaves at nine from the", &[]),
                reply(&[], "The west wing has", &[]),
                reply(&[], "Gate A.", &[]),
            ],
            &[],
            &["Tell me about the ferry.", "Which gate?"],
        ),
        "message_max_output_tokens_v2.json" => (
            vec![
                reply(&[], "Room 41 is in the west wing.", &[]),
                reply(&[], "Gate A.", &[]),
                reply(&[], "Platform 2.", &[]),
            ],
            &[],
            &["Which gate?", "Tell me everything.", "Which platform?"],
        ),
        "empty_reply_falls_back.json" => (vec![reply(ALL, "", &[])], &[], &["Are you there?"]),
        "non_ascii_round_trip.json" => (
            vec![reply(ALL, "Ça va. Café? 你好 😀", &[])],
            &[],
            &["Ça va? 你好 😀"],
        ),
        "rejections_v2.json" => (
            vec![V2_CALL, text_reply(""), text_reply("Gate A.")],
            &[("c1", "done")],
            &["Follow me.", "Here is my whole diary.", "Which gate?"],
        ),
        "rewrite_past_16kb.json" => (vec![reply(ALL, "Staying.", &[])], &[], &["Wait here."]),
        "voice_id_v2.json" => (vec![], &[], &[]),
        "silent_failure_v2.json" => (
            vec![text_reply(""), text_reply("Gate A.")],
            &[],
            &["Are you there?", "Which gate?"],
        ),
        "turn_tool_choice_v2.json" => (
            vec![V2_CALL, reply(&[], "The gate is open.", &[])],
            &[("c1", "started")],
            &["Follow me.", "Is the gate open?"],
        ),
        "two_apps_v2.json" => (
            vec![
                text_reply(""),
                text_reply("41"),
                reply(&["page"], "", &[("c1", "page", "{}")]),
                text_reply(""),
                text_reply(""),
                text_reply(""),
            ],
            &[("c1", "done")],
            &["Hm?", "Next page.", "Hm?", "Hm?", "Hm?"],
        ),
        "second_call_refused.json" => (
            vec![
                reply(
                    ALL,
                    "",
                    &[
                        ("c1", "give_item", r#"{"item":"bandage"}"#),
                        ("c2", "follow", "{}"),
                    ],
                ),
                reply(&[], "Here. Now lead the way.", &[]),
            ],
            &[("c2", "refused: one action at a time"), ("c1", "done")],
            &["Give me a bandage, then follow me."],
        ),
        "stale_act_cancelled.json" => (
            vec![reply(
                ALL,
                "Heading to the marker.",
                &[("c1", "go_to_marker", "{}")],
            )],
            &[("c1", "cancelled: The player gave a new order.")],
            &["Go to the marker."],
        ),
        "started_then_action_done.json" => (
            vec![
                reply(ALL, "See you there.", &[("c1", "go_to_marker", "{}")]),
                // An event's reply offers no actions.
                reply(&[], "I'm at the marker.", &[]),
            ],
            &[("c1", "started")],
            &["Meet me at the marker."],
        ),
        _ => panic!("{name} has no script"),
    };
    Script {
        replies,
        outputs,
        inputs,
    }
}

/// BouBou's messages in a step that shows `to_game.json`.
fn shown(step: &Value) -> Vec<Value> {
    match step["raw"].as_str() {
        Some(raw) => serde_json::from_str(raw).unwrap(),
        None => step["replace"].as_array().cloned().unwrap_or_default(),
    }
}

#[test]
fn scenarios_replay() {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/link/vectors/scenarios");
    let mut names: Vec<String> = fs::read_dir(folder)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(names.len(), 26);
    for name in names {
        replay(&name, &vectors(&format!("scenarios/{name}")));
    }
}

/// Plays the game's steps as input and checks BouBou's. BouBou's heartbeat goes out where a
/// step shows a new status of BouBou's.
fn replay(name: &str, scenario: &Value) {
    let steps = scenario["steps"].as_array().unwrap();
    // BouBou starts, with the b its messages show, at its last read before a new b appears.
    let mut starts: Vec<(usize, String)> = Vec::new();
    let mut last_read = 0;
    for (index, step) in steps.iter().enumerate() {
        if step["side"] == "boubou" && step["file"] == "to_boubou.txt" {
            last_read = index;
        }
        if step["side"] == "game" || step["file"] == "to_boubou.txt" {
            continue;
        }
        for message in shown(step) {
            if let Some(b) = message["b"].as_str()
                && starts.last().is_none_or(|(_, last)| last != b)
            {
                starts.push((last_read, b.into()));
            }
        }
    }
    // BouBou answers not_ready until the step marked ready.
    let ready_at = steps.iter().position(|step| step["ready"] == true);
    assert!(
        ready_at.is_none_or(|at| steps[at]["side"] == "boubou"),
        "{name}: only a BouBou step can be marked ready"
    );
    assert!(
        steps
            .iter()
            .all(|step| step.get("runner").is_none() || step["side"] == "boubou"),
        "{name}: only a BouBou step can set the runner"
    );
    let script = script(name);
    let mut runner = Runner {
        replies: script.replies.into(),
        ..Runner::default()
    };
    if name == "turn_tool_choice_v2.json" {
        runner.named.push_back("follow");
    }
    if name == "two_apps_v2.json" {
        runner.named.push_back("page");
    }
    let start = Instant::now();
    let mut link = None;
    let mut session = None;
    let mut to_boubou = String::new();
    let mut written: Vec<Value> = Vec::new();
    for (index, step) in steps.iter().enumerate() {
        let now = start + Duration::from_millis(step["ms"].as_u64().unwrap());
        let why = format!("{name} at {} ms: {}", step["ms"], step["why"]);
        match (
            step["side"].as_str().unwrap(),
            step["file"].as_str().unwrap(),
        ) {
            ("game", "to_boubou.txt") => {
                if let Some(lines) = step["rewrite"].as_array() {
                    to_boubou = lines.iter().map(|line| ascii(line) + "\n").collect();
                }
                for line in step["append"].as_array().into_iter().flatten() {
                    to_boubou += &(ascii(line) + "\n");
                }
                to_boubou += step["raw"].as_str().unwrap_or_default();
                if name == "rewrite_past_16kb.json" && step["ms"] == 1500 {
                    assert_eq!(
                        to_boubou.len(),
                        if step["rewrite"].is_array() {
                            260
                        } else {
                            16_512
                        }
                    );
                }
            }
            ("game", _) => {}
            (_, file) => {
                if let Some((_, b)) = starts.iter().find(|(at, _)| *at == index) {
                    let ready = if ready_at.is_some_and(|at| index < at) {
                        Ready::waiting()
                    } else {
                        talk()
                    };
                    link = Some(Link::new(b.clone(), ready));
                    session = None;
                    // A new boot numbers its messages from 1 again, so it has written none yet.
                    written.clear();
                    runner.restart();
                }
                let link = link.as_mut().expect("BouBou has started");
                if ready_at == Some(index) {
                    // Promote the waiting epoch as the host's `Game::activate` does.
                    link.ready = talk();
                    let epoch = link.epoch.as_mut().expect("an epoch waits");
                    epoch.promote(&link.ready, &mut link.out, now);
                }
                if let Some(answer) = step.get("runner") {
                    match answer.as_str().unwrap_or_default() {
                        "hold" => runner.withheld = true,
                        "release" => runner.withheld = false,
                        "unconfirmed" => (runner.withheld, runner.unconfirmed) = (false, true),
                        "lose" => runner.lose(),
                        "cut" => runner.cut = true,
                        "too_long" => runner.too_long = true,
                        _ => panic!("{why}: unknown runner {answer}"),
                    }
                }
                runner.deliver(link, now);
                if file == "to_boubou.txt" {
                    let acted = link.read(&to_boubou, now);
                    assert_eq!(json!(acted), step["handle"], "{why}");
                }
                link.tick(now);
                if link.session() != session.as_deref() {
                    session = link.session().map(str::to_owned);
                    runner.restart();
                }
                runner.exchange(link, now);
                if file == "to_game.json" {
                    let expected = shown(step);
                    let statuses = |messages: &[Value]| {
                        let status = |m: &&Value| m["t"] == "status";
                        messages
                            .iter()
                            .filter(status)
                            .map(|m| m["s"].clone())
                            .collect::<Vec<_>>()
                    };
                    if statuses(&expected)
                        .iter()
                        .any(|s| !statuses(&written).contains(s))
                    {
                        link.heartbeat(false, false);
                    }
                    let contents = link.file(now);
                    assert!(contents.is_ascii(), "{why}");
                    if let Some(raw) = step["raw"].as_str() {
                        assert_eq!(contents, raw, "{why}");
                    }
                    let mut actual: Vec<Value> = serde_json::from_str(&contents).unwrap();
                    for (actual, expected) in actual.iter_mut().zip(&expected) {
                        if actual["t"] == "welcome" {
                            actual["boubou"] = expected["boubou"].clone();
                        }
                    }
                    assert_eq!(actual, expected, "{why}");
                    written = actual;
                }
            }
        }
    }
    assert!(
        runner.replies.is_empty(),
        "{name}: a scripted reply was never asked for"
    );
    assert!(runner.pending.is_empty(), "{name}: a call got no output");
    if name == "message_max_output_tokens_v2.json" {
        let limits = [Some(1500), None, Some(100_000), Some(100_000), Some(200)];
        assert_eq!(runner.limits, limits);
    } else if name == "two_apps_v2.json" {
        assert_eq!(runner.limits, [None, None, Some(1500), None, None, None]);
        let [guide, _, again, classic] = &runner.sessions[..] else {
            panic!("{name}: each app opens one session");
        };
        assert_eq!(again, guide, "{name}");
        let oldest = json!({"type": "realtime", "instructions": "Speak briefly.", "tools": [],
            "audio": {"input": {"turn_detection": reviewed_detection()}}});
        assert_eq!(*classic, oldest, "{name}");
    } else {
        assert!(runner.limits.iter().all(Option::is_none), "{name}");
    }
    let outputs: Vec<(&str, &str)> = runner.outputs.iter().map(|(c, o)| (&**c, &**o)).collect();
    assert_eq!(outputs, script.outputs, "{name}");
    let marked = |input: &&String| input.starts_with(STATE_MARK) || input.starts_with(EVENT_MARK);
    let said: Vec<&String> = runner
        .inputs
        .iter()
        .filter(|input| !marked(input))
        .collect();
    assert_eq!(said, script.inputs, "{name}");
    // Scenario-wide: BouBou may send the runner a decision_model only if some hello in the
    // scenario requested "enabled".
    let requested = steps.iter().any(|step| {
        ["rewrite", "append"]
            .into_iter()
            .flat_map(|key| step[key].as_array().into_iter().flatten())
            .any(|line| line["decision_model"] == "enabled")
    });
    let asked = runner
        .sessions
        .iter()
        .any(|s| s.get("decision_model").is_some());
    assert!(
        requested || !asked,
        "{name}: BouBou asked the runner for a decision model the app did not request"
    );
}

#[test]
fn the_first_status_and_session_ack_get_their_full_window_after_handoff() {
    let mut link = Link::new("m2p7r4tz".into(), talk());
    let now = Instant::now();
    link.read(&format!("{}\n", vectors("valid.json")[0]), now);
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

/// A game linked with BouBou, for the rules the scenarios do not show.
struct Game {
    link: Link,
    runner: Runner,
    file: String,
    s: u64,
    now: Instant,
}

impl Game {
    fn new(ready: Ready, replies: Vec<Reply>) -> Self {
        Self::with_hello(ready, replies, vectors("valid.json")[0].clone())
    }

    fn with_hello(ready: Ready, replies: Vec<Reply>, hello: Value) -> Self {
        let mut game = Self {
            link: Link::new("m2p7r4tz".into(), ready),
            runner: Runner {
                replies: replies.into(),
                ..Runner::default()
            },
            file: format!("{hello}\n"),
            s: 1,
            now: Instant::now(),
        };
        game.step(0);
        game
    }

    /// Appends a message of the game's and lets BouBou handle it.
    fn send(&mut self, message: Value) {
        self.append(message);
        self.step(0);
    }

    fn append(&mut self, mut message: Value) {
        self.s += 1;
        let version = self.link.epoch.as_ref().map_or(1, |epoch| epoch.version);
        (message["v"], message["e"], message["s"]) =
            (json!(version), json!("k3h9x0qa"), json!(self.s));
        self.file += &format!("{message}\n");
    }

    fn status(&mut self, r#gen: u64, paused: bool) {
        let offered = ALL;
        self.send(json!({"t": "status", "ack": 0, "gen": r#gen, "paused": paused, "state": {}, "offered": offered}));
    }

    fn ask(&mut self, id: &str) {
        self.send(ask(id));
    }

    /// Handle a mailbox write before reading the runner, as the live loop does.
    fn before_events(&mut self, message: Value) {
        self.append(message);
        self.link.read(&self.file, self.now);
        self.link.tick(self.now);
        self.runner.exchange(&mut self.link, self.now);
    }

    fn answers(&mut self) -> Vec<Value> {
        self.mail()
            .into_iter()
            .filter(|m| m["t"] == "answer")
            .map(|mut answer| {
                let body = answer.as_object_mut().unwrap();
                for key in ["t", "s", "v", "e"] {
                    body.remove(key);
                }
                answer
            })
            .collect()
    }

    fn turn(&mut self, id: &str, r#gen: u64, input: &str) {
        self.send(json!({"t": "turn", "id": id, "gen": r#gen, "input": input, "state": {"health": 100}, "offered": ALL}));
    }

    /// The player holds the key, says `heard`, if anything, and lets go.
    fn speak(&mut self, heard: Option<&str>) {
        self.link.speech(self.now);
        self.runner.take(&mut self.link);
        let item = heard.map(|_| self.runner.speech_started());
        self.runner.deliver(&mut self.link, self.now);
        self.link.spoken(self.now);
        if let (Some(item), Some(heard)) = (item, heard) {
            self.runner.hear(&item, heard);
            self.step(0);
        }
        self.step(0);
    }

    /// Lets `ms` pass, then runs one round of BouBou's loop.
    fn step(&mut self, ms: u64) {
        self.now += Duration::from_millis(ms);
        self.runner.deliver(&mut self.link, self.now);
        self.link.read(&self.file, self.now);
        self.link.tick(self.now);
        self.runner.exchange(&mut self.link, self.now);
        self.link.file(self.now);
    }

    /// The messages in `to_game.json`.
    fn mail(&mut self) -> Vec<Value> {
        serde_json::from_str(&self.link.file(self.now)).unwrap()
    }

    fn says(&mut self) -> Vec<String> {
        let mail = self.mail();
        let say = |m: &Value| {
            (m["t"] == "say" && m["final"] == true).then(|| m["text"].as_str().unwrap().to_owned())
        };
        mail.iter().filter_map(say).collect()
    }
}

fn ask(id: &str) -> Value {
    json!({"t":"ask", "id":id, "instructions":"  Return a number.\n", "input":"Room 23.\n"})
}

const FOLLOW_CALL: Reply = Reply {
    tools: ALL,
    text: "",
    calls: &[("c1", "follow", "{}")],
};

fn text_reply(text: &'static str) -> Reply {
    Reply {
        tools: &[],
        text,
        calls: &[],
    }
}

fn v2_pending(examples: &Value, replies: Vec<Reply>) -> Game {
    let mut game = Game {
        link: Link::new("m2p7r4tz".into(), talk()),
        runner: Runner {
            replies: replies.into(),
            ..Runner::default()
        },
        file: format!("{}\n", examples["hello"]),
        s: 1,
        now: Instant::now(),
    };
    game.link.read(&game.file, game.now);
    assert_welcome(&mut game, &examples["pending"]);
    game.append(examples["empty"].clone());
    game.link.read(&game.file, game.now);
    game.runner.take(&mut game.link);
    assert_eq!(game.runner.sessions[0]["tools"], json!([]));
    let initial = game.runner.events.pop_front().unwrap();
    game.link.runner_event(&initial, game.now);
    game.runner.take(&mut game.link);
    assert_eq!(
        game.runner.sessions[1],
        json!({
            "type":"realtime","tools":[],"tool_choice":"auto","decision_model":"enabled"
        })
    );
    game
}

fn assert_welcome(game: &mut Game, expected: &Value) {
    let mut messages = game.mail();
    assert_eq!(messages.len(), 1);
    messages[0]["boubou"] = expected["boubou"].clone();
    assert_eq!(&messages[0], expected);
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

const V2_CALL: Reply = Reply {
    tools: &["follow"],
    ..FOLLOW_CALL
};

fn reviewed_game(replies: Vec<Reply>) -> Game {
    let mut hello = vectors("v2.json")["hello"].clone();
    hello["app_reply"] = json!(true);
    let mut game = Game::with_hello(talk(), replies, hello);
    assert_eq!(game.mail()[0]["app_reply"], true);
    game.status(1, false);
    game
}

fn review(game: &mut Game) -> Value {
    let say = game.mail().into_iter().find(|m| m["t"] == "say").unwrap();
    assert_eq!(say["final"], false);
    assert_eq!(say["text"], "");
    assert!(!say["heard"].as_str().unwrap().is_empty());
    json!({"t":"status","ack":say["s"],"gen":say["gen"],"paused":false,
           "state":{},"offered":[],"review":{"turn":say["turn"]}})
}

fn choosing_game(replies: Vec<Reply>, named: &[&'static str]) -> Game {
    let mut hello = vectors("v2.json")["hello"].clone();
    hello["tools"] = vectors("valid.json")[0]["tools"].clone();
    hello["app_reply"] = json!(true);
    hello["tool_choice"] = json!(true);
    let mut game = Game::with_hello(talk(), replies, hello);
    let welcome = &game.mail()[0];
    assert_eq!(welcome["decision_model"], "enabled");
    assert_eq!(welcome["app_reply"], true);
    assert_eq!(welcome["tool_choice"], true);
    game.runner.named.extend(named);
    game
}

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
    assert!(Message::parse_for(&legacy.to_string(), 1).is_err());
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
    game.send(turn.clone());
    game.link.runner_event(
        &json!({"type":"session.updated","session":{"id":"live","decision_model":"disabled",
                 "audio":{"input":{"turn_detection":game.runner.detection}}}}),
        game.now,
    );
    let loss = game.mail().pop().unwrap();
    assert_eq!(loss["decision_model"], "unavailable");
    assert!(loss.get("tool_choice").is_none());
    turn["gen"] = json!(3);
    game.send(turn);
    assert_eq!(game.runner.responses, 1);
    assert_eq!(game.runner.cancels, 1);
    assert!(game.mail().iter().all(|m| m["t"] != "act"));
}

#[test]
fn a_turn_can_choose_a_tool_without_the_decision_model() {
    for model in [None, Some("disabled"), Some("enabled")] {
        let mut hello = vectors("valid.json")[0].clone();
        hello["v"] = json!(2);
        hello["turn_tool_choice"] = json!(true);
        if let Some(model) = model {
            hello["decision_model"] = json!(model);
        }
        let item = Reply {
            tools: &["give_item"],
            text: "",
            calls: &[("c9", "give_item", r#"{"item":"water"}"#)],
        };
        let mut game =
            Game::with_hello(talk(), vec![item, text_reply("Good."), FOLLOW_CALL], hello);
        game.runner.named.push_back("give_item");
        let welcome = &game.mail()[0];
        assert_eq!(welcome["decision_model"], model.unwrap_or("disabled"));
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
}

#[test]
fn a_turn_cannot_choose_a_tool_while_the_decision_model_is_unavailable() {
    let mut examples = vectors("v2.json");
    examples["hello"]["turn_tool_choice"] = json!(true);
    for lost in [false, true] {
        let mut game = v2_pending(&examples, vec![]);
        let confirmed = game.runner.events.pop_front().unwrap();
        if lost {
            game.link.runner_event(&confirmed, game.now);
            assert_eq!(game.mail()[0]["turn_tool_choice"], true);
        }
        game.link.runner_event(
            &json!({"type":"session.updated","session":{"id":"live","decision_model":"disabled"}}),
            game.now,
        );
        let welcome = game.mail().pop().unwrap();
        assert_eq!(welcome["decision_model"], "unavailable");
        assert!(welcome.get("turn_tool_choice").is_none());
        for (r#gen, choice) in [
            (1, json!("none")),
            (2, json!({"type":"function","name":"follow"})),
        ] {
            game.send(
                json!({"t":"turn","id":format!("g{}", r#gen),"gen":r#gen,"input":"Hi.",
                "state":{},"offered":["follow"],"tool_choice":choice}),
            );
        }
        assert!(game.runner.inputs.is_empty());
        assert_eq!(game.runner.responses, 0);
    }
}

/// A turn that chooses one of its offers: typed, held, or held and then narrowed.
fn chosen_item(kind: &str, replies: Vec<Reply>, menu: Value, choice: &str) -> Game {
    let mut hello = decision_hello();
    hello["turn_tool_choice"] = json!(true);
    if kind != "typed" {
        hello["app_reply"] = json!(true);
    }
    if kind == "narrowed" {
        hello["review_offers"] = json!(true);
    }
    let mut game = Game::with_hello(talk(), replies, hello);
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
fn a_turn_that_does_not_raise_the_generation_is_ignored() {
    let lost =
        json!({"type":"session.updated","session":{"id":"live","decision_model":"disabled"}});
    for session in ["v1", "tool choice", "lost tool choice"] {
        let replies = vec![FOLLOW_CALL, FOLLOW_CALL, FOLLOW_CALL];
        let mut game = match session {
            "v1" => Game::new(talk(), replies),
            _ => choosing_game(replies, &[]),
        };
        game.turn("g1", 1, "Follow me.");
        game.step(0);
        game.send(json!({"t":"result","call":"c1","status":"started"}));
        game.step(0);
        if session == "lost tool choice" {
            let mut lost = lost.clone();
            lost["session"]["audio"]["input"]["turn_detection"] = json!(game.runner.detection);
            game.link.runner_event(&lost, game.now);
            game.step(0);
            let welcome = game
                .mail()
                .into_iter()
                .find(|m| m["t"] == "welcome")
                .unwrap();
            assert!(welcome.get("tool_choice").is_none());
        }
        let inputs = game.runner.inputs.clone();
        // Another line, then the first one again.
        for (id, input) in [("g2", "Wait."), ("g1", "Follow me.")] {
            game.turn(id, 1, input);
            game.step(0);
        }
        assert_eq!(game.runner.responses, 1, "{session}");
        assert_eq!(game.runner.inputs, inputs, "{session}");
        assert_eq!(game.runner.cancels, 0, "{session}");
    }

    // Nor does it take the words of a hold.
    let mut game = Game::new(talk(), vec![text_reply("Hello.")]);
    game.send(json!({"t":"status","ack":0,"gen":1,"paused":false,"state":{},"offered":[]}));
    game.link.speech(game.now);
    game.runner.take(&mut game.link);
    let item = game.runner.speech_started();
    game.runner.deliver(&mut game.link, game.now);
    game.turn("g1", 1, "Hi");
    game.link.spoken(game.now);
    game.runner.hear(&item, "Hello?");
    game.step(0);
    game.step(0);
    assert_eq!(game.says(), ["Hello."]);
    let say = game.mail().into_iter().find(|m| m["t"] == "say").unwrap();
    assert_eq!(say["heard"], "Hello?");
}

fn decision_hello() -> Value {
    let mut hello = vectors("valid.json")[0].clone();
    hello["v"] = json!(2);
    hello["decision_turns"] = json!(true);
    hello["decision_model"] = json!("disabled");
    hello["tools"][4]["parameters"]["properties"]["item"]["enum"] = json!(["apple", "pear", "tea"]);
    hello.as_object_mut().unwrap().remove("fallback");
    hello
}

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

#[test]
fn v2_promotes_on_the_live_receipt_and_withdraws_outstanding_proposals_on_loss() {
    let examples = vectors("v2.json");
    let mut game = v2_pending(&examples, vec![V2_CALL, text_reply("Hi.")]);
    let mut stale = game.runner.events[0].clone();
    stale["session"]["id"] = json!("old");
    game.link.runner_event(&stale, game.now);
    assert!(game.mail().is_empty());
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
    game.link.runner_event(
        &json!({"type":"session.updated","session":{"id":"live","decision_model":"disabled"}}),
        game.now,
    );
    assert_welcome(&mut game, &examples["loss"]);
    game.send(examples["delayed"].clone());
    assert!(game.runner.tools.is_empty());
    assert_eq!(game.runner.outputs.len(), 1);
    assert!(game.runner.outputs[0].1.starts_with("cancelled"));
    assert_eq!(game.runner.responses, 1);
    game.speak(Some("Hello."));
    assert_eq!(game.says(), ["Hi."]);
}

#[test]
fn a_tool_update_that_loses_assistance_cannot_start_a_native_retry() {
    let examples = vectors("v2.json");
    let mut game = v2_pending(&examples, vec![text_reply("Hi.")]);
    game.step(0);
    game.append(examples["turn"].clone());
    game.link.read(&game.file, game.now);
    game.runner.take(&mut game.link);
    game.runner.deliver(&mut game.link, game.now);
    game.link.tick(game.now);
    game.runner.take(&mut game.link);
    let mut missing = game.runner.events.pop_front().unwrap();
    assert_eq!(missing["type"], "session.updated");
    missing["session"]
        .as_object_mut()
        .unwrap()
        .remove("decision_model");
    game.link.runner_event(&missing, game.now);
    game.step(0);
    assert_eq!(game.runner.responses, 0);
    assert_eq!(game.mail()[0]["decision_model"], "unavailable");
    game.turn("g2", 2, "Hello.");
    game.step(0);
    assert_eq!(game.says(), ["Hi."]);
}

#[test]
fn pending_offers_and_interrupted_scoring_never_publish_calls() {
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
fn a_new_epoch_never_inherits_assistance_or_tools() {
    let examples = vectors("v2.json");
    for version in [1, 2] {
        let mut game = v2_pending(&examples, vec![V2_CALL]);
        game.step(0);
        game.send(examples["offer"].clone());
        game.send(examples["turn"].clone());
        game.step(0);
        let mut hello = examples["hello"].clone();
        hello["v"] = json!(version);
        hello["e"] = json!("p8d2w6mf");
        hello["decision_model"] = json!("disabled");
        game.file = format!("{hello}\n");
        if version == 1 {
            game.runner.restart();
        }
        game.step(0);
        let mail = game.mail();
        assert_eq!(mail.len(), 1);
        assert_eq!(mail[0]["v"], version);
        assert!(game.runner.tools.is_empty());
        if version == 1 {
            assert!(mail[0].get("decision_model").is_none());
            assert!(game.runner.decision_model.is_none());
        } else {
            assert_eq!(mail[0]["decision_model"], "disabled");
            assert_eq!(game.runner.decision_model, Some(json!("disabled")));
        }
    }
}

#[test]
fn a_restarted_host_advertises_only_its_boot_for_a_used_v2_epoch() {
    let examples = vectors("v2.json");
    let mut game = v2_pending(&examples, vec![]);
    let old = game.runner.events.pop_front().unwrap();
    game.link = Link::new("q5n1c8vy".into(), talk());
    game.link.read(&game.file, game.now);
    game.link.runner_event(&old, game.now);
    game.send(examples["offer"].clone());
    assert!(game.link.session().is_none());
    assert_welcome(&mut game, &examples["restart"]);
}

#[test]
fn an_ask_is_one_isolated_request_and_never_plays_or_displays_its_text() {
    let text = "  {\"room\":23}\n";
    let mut game = Game::new(
        talk(),
        vec![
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
        ],
    );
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
    assert_eq!(game.runner.sessions.len(), 2);
    assert!(game.runner.sessions[1].get("tool_choice").is_none());
}

#[test]
fn an_ask_waits_for_a_reply_the_tool_result_its_receipt_and_the_follow_up() {
    let mut game = Game::new(
        talk(),
        vec![FOLLOW_CALL, text_reply("On my way."), text_reply("23")],
    );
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
        let mut game = Game::new(talk(), vec![FOLLOW_CALL, text_reply("23")]);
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
fn rejected_inputs_settings_and_results_never_prompt_a_reply() {
    for rejected in ["input", "tools", "event", "result"] {
        let mut game = Game::new(
            talk(),
            vec![Reply {
                tools: ALL,
                text: "",
                calls: &[("c1", "wait", "{}")],
            }],
        );
        match rejected {
            "event" => game.append(json!({"t":"event","id":"g1","gen":1,"kind":"bell","facts":{}})),
            "result" => {
                game.turn("g1", 1, "Wait.");
                game.step(0);
                game.append(json!({"t":"result","call":"c1","status":"done"}));
            }
            _ => game.append(
                json!({"t":"turn","id":"g1","gen":1,"input":"Wait.","state":{},"offered":ALL}),
            ),
        }
        game.append(ask("a"));
        game.link.read(&game.file, game.now);
        game.link.tick(game.now);
        if rejected == "tools" {
            game.runner.take(&mut game.link);
            game.runner.deliver(&mut game.link, game.now);
            game.link.tick(game.now);
            assert_eq!(game.link.out.runner[0]["type"], "session.update");
        }
        let write = game.link.out.runner.pop().unwrap();
        game.runner.exchange(&mut game.link, game.now);
        assert!(game.runner.events.is_empty());
        let error = json!({"type":"error","error":{"type":"invalid_conversation_item",
            "event_id":write["event_id"],"message":"Private input."}});
        game.link.runner_event(&error, game.now);
        game.step(0);
        assert!(
            game.link.session().is_none() && game.mail().is_empty(),
            "{rejected}"
        );
        assert_eq!(game.runner.responses, u32::from(rejected == "result"));
        assert!(
            game.link
                .out
                .log
                .iter()
                .all(|line| !line.contains("Private input."))
        );
    }
}

#[test]
fn held_speech_waits_for_its_tool_selection_before_requesting_a_reply() {
    let mut game = Game::new(
        talk(),
        vec![Reply {
            tools: ALL,
            text: "Stale.",
            calls: &[("c1", "wait", "{}")],
        }],
    );
    game.status(0, false);
    game.link.speech(game.now);
    game.runner.take(&mut game.link);
    let missing = game.runner.events.pop_back().unwrap();
    assert_eq!(missing["type"], "session.updated");
    let item = game.runner.speech_started();
    game.runner.deliver(&mut game.link, game.now);
    game.link.spoken(game.now);
    game.runner.hear(&item, "Wait.");
    game.step(0);
    assert_eq!(game.runner.responses, 0);
    assert!(game.says().is_empty());
    assert!(game.mail().iter().all(|message| message["t"] != "act"));
    game.runner.events.push_back(missing);
    game.step(0);
    assert_eq!(game.runner.responses, 1);
}

#[test]
fn newer_receipts_and_heartbeats_do_not_extend_an_unacknowledged_input() {
    let mut game = Game::new(talk(), vec![]);
    game.append(json!({"t":"turn","id":"g1","gen":1,"input":"Hi.","state":{},"offered":[]}));
    game.link.read(&game.file, game.now);
    game.runner.take(&mut game.link);
    let missing = game.runner.events.pop_back().unwrap();
    for i in 1..=10 {
        game.status(if i > 5 { 2 } else { 1 }, false);
        if i == 5 {
            game.turn("g2", 2, "Hello?");
        }
        assert!(game.link.session().is_some());
        game.step(1_000);
    }
    game.link.runner_event(&missing, game.now);
    assert!(game.link.session().is_none() && game.mail().is_empty());
    assert_eq!(game.runner.responses, 0);
}

#[test]
fn an_ask_arriving_during_a_hold_waits_for_the_spoken_reply() {
    let mut game = Game::new(talk(), vec![text_reply("Hi."), text_reply("23")]);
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
        let mut game = Game::new(
            talk(),
            vec![
                Reply {
                    tools: if waiting { ALL } else { &[] },
                    ..text_reply("Discard.")
                },
                Reply {
                    tools: ALL,
                    ..text_reply("Hi.")
                },
            ],
        );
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
    let mut game = Game::new(talk(), vec![text_reply("Stopping."), FOLLOW_CALL]);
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
fn a_typed_request_stays_after_the_result_for_the_previous_turn() {
    for delivered in [true, false] {
        let reply = Reply {
            tools: ALL,
            text: "Here.",
            calls: &[],
        };
        let mut game = choosing_game(vec![FOLLOW_CALL, reply], &[]);
        game.turn("g1", 1, "Follow.");
        if delivered {
            game.step(0);
        } else {
            // The runner finished the call but Link hasn't read its events.
            game.runner.active = None;
        }
        let sent = game.runner.inputs.len();
        game.before_events(
            json!({"t":"turn","id":"g2","gen":2,"input":"Rest.","state":{},"offered":ALL}),
        );
        game.before_events(json!({"t":"turn","id":"g3","gen":3,"input":"Wait.","state":{"health":100},"offered":ALL}));
        assert_eq!(game.runner.inputs.len(), sent);
        if delivered {
            game.before_events(
                json!({"t":"result","call":"c1","status":"cancelled","reason":"New turn."}),
            );
        } else {
            game.step(0);
        }
        assert_eq!(game.runner.outputs.len(), 1);
        assert!(game.runner.outputs[0].1.starts_with("cancelled:"));
        assert_eq!(
            &game.runner.inputs[sent..],
            [
                format!(r#"{STATE_MARK} {{"health":100}}"#),
                "Wait.".to_owned()
            ]
        );
        game.step(0);
        assert_eq!(game.says(), ["Here."]);
    }
}

#[test]
fn a_result_after_key_down_settles_the_call_without_retrying_it() {
    let mut game = Game::new(
        talk(),
        vec![FOLLOW_CALL, text_reply("Stopping."), text_reply("23")],
    );
    game.turn("g1", 1, "Follow.");
    game.step(0);
    game.link.speech(game.now);
    game.send(json!({"t":"result","call":"c1","status":"refused","reason":"Busy."}));
    game.ask("a");
    let item = game.runner.speech_started();
    game.runner.deliver(&mut game.link, game.now);
    game.link.spoken(game.now);
    game.runner.hear(&item, "Stop.");
    game.step(0); // Request the spoken reply.
    game.step(0);
    game.step(0);
    assert_eq!(
        game.runner.outputs,
        [("c1".into(), "refused: Busy.".into())]
    );
    assert_eq!(game.says(), ["Stopping."]);
    assert_eq!(
        game.answers(),
        [json!({"id":"a","status":"done","text":"23"})]
    );
}

#[test]
fn a_new_turn_can_race_response_created_without_losing_its_reply() {
    for already_created in [false, true] {
        let mut game = Game::new(talk(), vec![text_reply("Discard."), text_reply("Hi.")]);
        game.ask("a");
        let old = game.runner.events.clone();
        if already_created {
            for _ in 0..2 {
                game.link
                    .runner_event(&game.runner.events.pop_front().unwrap(), game.now);
            }
        }
        game.before_events(
            json!({"t":"turn","id":"g1","gen":1,"input":"Hello.","state":{},"offered":[]}),
        );
        assert_eq!(game.runner.responses, 1);
        assert_eq!(game.answers(), [json!({"id":"a","status":"cancelled"})]);
        game.step(1);
        assert_eq!(game.runner.responses, 2);
        // Even a duplicate create, delayed text and a successful terminal for the old
        // request must not bind to the new create or send a second cancellation.
        for event in old {
            assert!(game.link.runner_event(&event, game.now).is_none());
        }
        game.step(1);
        assert_eq!(game.says(), ["Hi."]);
        assert_eq!(game.answers().len(), 1);
        assert_eq!(game.runner.cancels, 1);
    }
}

#[test]
fn an_ask_passes_the_complete_input_to_the_model() {
    let input = "雪".repeat(1000);
    let mut game = Game::new(talk(), vec![text_reply("Result.")]);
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
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("packaging/qwen/boubou_decision.py");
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

fn notes(game: &mut Game) -> Vec<String> {
    let shown = game.link.out.shown.drain(..);
    shown
        .filter_map(|shown| match shown {
            Shown::Note(note) => Some(note),
            _ => None,
        })
        .collect()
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

/// The line that says that a reply to the player is lost.
const LOST: &str = "The voice runner could not finish a reply for the game.";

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

/// The game sends one message of this kind with its own token limit. A held turn sends it in
/// the review.
fn send_limited(game: &mut Game, kind: &str, r#gen: u64, offered: Value, limit: u64) {
    let mut message = match kind {
        "typed" => json!({"t":"turn","id":"g1","gen":r#gen + 1,"input":"Follow me.","state":{}}),
        "event" => json!({"t":"event","id":"g1","gen":r#gen,"kind":"arrival","facts":{}}),
        "ask" => ask("a"),
        _ => {
            game.speak(Some("Follow me."));
            let mut decision = review(game);
            decision["review"]["max_output_tokens"] = json!(limit);
            return game.send(decision);
        }
    };
    if kind != "ask" && !(kind == "event" && offered == json!([])) {
        message["offered"] = offered;
    }
    message["max_output_tokens"] = json!(limit);
    game.send(message);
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
        let mut game = Game::new(talk(), vec![text_reply("Discard."), text_reply("Fresh.")]);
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
                end["response"]["status_details"] = json!({"error":{"type":"input_too_long"}});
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
            "cancelled" => assert!(diagnostic.ends_with("The runner reported an error.")),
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
            Game::new(talk(), replies)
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
    let mut game = Game::with_hello(talk(), replies, hello);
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
    Message::parse_for(&answer.to_string(), 2).unwrap();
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
        let mut game = Game::new(talk(), vec![text_reply("Discard."), text_reply("Hello.")]);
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
fn a_disconnect_discards_work_and_late_events_cannot_claim_a_new_epoch() {
    for silent in [false, true] {
        let mut game = Game::new(talk(), vec![text_reply("Discard."), text_reply("Fresh.")]);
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
        let new = json!({"v":1,"s":2,"e":"p8d2w6mf","t":"ask","id":"a","instructions":"Count.","input":"Two."});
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

#[test]
fn the_live_link_reports_runner_loss_once_even_while_an_ask_waits() {
    let folder = std::env::temp_dir().join(format!("boubou-link-loss-{}", std::process::id()));
    fs::create_dir_all(&folder).unwrap();
    for waiting in [false, true] {
        let mut game = Game::new(talk(), vec![text_reply("Discard.")]);
        if waiting {
            game.link.speech(game.now);
        }
        game.ask("a");
        if !waiting {
            for _ in 0..2 {
                game.link
                    .runner_event(&game.runner.events.pop_front().unwrap(), game.now);
            }
        }
        let mut live = super::Game::new(vec![folder.clone()], talk()).unwrap();
        live.mailbox = Some((folder.clone(), None));
        live.link = game.link;
        live.runner_failed(game.now);
        let file = fs::read_to_string(folder.join("to_game.json")).unwrap();
        let mail: Vec<Value> = serde_json::from_str(&file).unwrap();
        assert_eq!(mail.len(), 2);
        assert_eq!(
            mail[1],
            json!({"v":1,"e":"k3h9x0qa","s":2,"t":"answer","id":"a","status":"failed","reason":"error"})
        );
        // A restart reads the old file but never runs its earlier ask again.
        let mut link = Link::new("nextboot".into(), talk());
        assert_eq!(link.read(&game.file, game.now), [1]);
        link.tick(game.now);
        assert!(link.out.runner.is_empty());
        assert!(link.session().is_none());
        let mail: Vec<Value> = serde_json::from_str(&link.file(game.now)).unwrap();
        assert_eq!(mail.len(), 1);
        assert_eq!(mail[0]["t"], "welcome");
        assert_eq!(mail[0]["b"], "nextboot");
    }
    fs::remove_dir_all(folder).unwrap();
}

#[test]
fn losing_the_runner_while_sending_a_reading_still_writes_the_subtitle() {
    let folder = std::env::temp_dir().join(format!("boubou-link-say-{}", std::process::id()));
    fs::create_dir_all(&folder).unwrap();
    let game = failed_turn();
    let mut live = super::Game::new(vec![folder.clone()], talk()).unwrap();
    live.mailbox = Some((folder.clone(), None));
    live.link = game.link;
    live.runner_failed(game.now);
    let file = fs::read_to_string(folder.join("to_game.json")).unwrap();
    fs::remove_dir_all(folder).unwrap();
    let mail: Vec<Value> = serde_json::from_str(&file).unwrap();
    assert_eq!(mail[1]["text"], "Say that again?");
    assert_eq!(mail[1]["final"], true);
    assert!(!file.contains(&live.runner_key));
}

#[test]
fn losing_the_runner_right_after_assistance_also_writes_the_newest_welcome() {
    let examples = vectors("v2.json");
    let mut game = v2_pending(&examples, vec![text_reply("Unfinished.")]);
    game.step(0);
    game.send(examples["offer"].clone());
    game.ask("a");
    game.runner.events.clear();
    game.runner.lose();
    game.runner.deliver(&mut game.link, game.now);

    let root = TestMailbox::new();
    let folder = root.folder("mod_storage/someone");
    let path = folder.join("to_game.json");
    let mut live = watching(vec![folder.clone()]);
    live.mailbox = Some((folder, None));
    live.link = game.link;
    live.runner_failed(game.now);
    let mail = read_host_mail(&path).unwrap();
    let mut welcome = examples["loss"].clone();
    (welcome["s"], welcome["boubou"]) = (json!(3), mail[0]["boubou"].clone());
    let answer = json!({"v":2,"e":"k3h9x0qa","s":4,"t":"answer","id":"a","status":"failed","reason":"error"});
    assert_eq!(mail, json!([welcome, answer]));
}

struct TestMailbox(PathBuf);

impl TestMailbox {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "boubou-link-writer-{}-{}",
            std::process::id(),
            token::<6>().unwrap()
        ));
        fs::create_dir(&root).unwrap();
        Self(root)
    }

    fn folder(&self, layout: &str) -> PathBuf {
        let folder = self.0.join(layout);
        fs::create_dir_all(&folder).unwrap();
        folder
    }
}

impl Drop for TestMailbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Quiet {
    fail_clear: bool,
}

impl Device for Quiet {
    fn enqueue(&mut self, _: &[i16]) -> Result<()> {
        panic!("unexpected playback");
    }

    fn finish(&mut self) -> Result<()> {
        Ok(())
    }

    fn take_stats(&mut self) -> Option<Stats> {
        None
    }

    fn clear(&mut self) -> Result<usize> {
        anyhow::ensure!(!self.fail_clear, "test audio clear failed");
        Ok(0)
    }

    fn check_error(&self) -> Result<()> {
        Ok(())
    }

    fn pending_samples(&self) -> usize {
        0
    }
}

fn live_tick(live: &mut super::Game, fail_clear: bool) -> Result<bool> {
    live.tick(
        None,
        false,
        false,
        &mut Speaker::new(),
        &mut Quiet { fail_clear },
        &mut Panel::new(false),
        &AtomicBool::new(false),
    )
}

fn watching(folders: Vec<PathBuf>) -> super::Game {
    let mut live = super::Game::new(folders, talk()).unwrap();
    live.beat = Instant::now() + Duration::from_secs(60);
    live
}

const WATCHDOG: Duration = Duration::from_secs(5);

fn wait_for(mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + WATCHDOG;
    loop {
        if condition() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn greet(folder: &Path) {
    fs::write(
        folder.join("to_boubou.txt"),
        format!("{}\n", vectors("valid.json")[0]),
    )
    .unwrap();
}

fn welcome_at(path: &Path) -> bool {
    fs::read_to_string(path)
        .ok()
        .and_then(|line| serde_json::from_str::<Value>(&line).ok())
        .is_some_and(|mail| mail[0]["t"] == "welcome" && mail[0]["s"] == 1)
}

fn app_status(s: u64, ack: u64, paused: bool, offered: &[&str]) -> Value {
    json!({
        "v": 1, "e": "k3h9x0qa", "s": s, "t": "status", "ack": ack,
        "gen": 0, "paused": paused, "state": {"health": 92}, "offered": offered,
    })
}

fn append_app_mail(folder: &Path, batch: &[Value]) {
    use std::io::Write as _;

    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(folder.join("to_boubou.txt"))
        .unwrap();
    for message in batch {
        writeln!(file, "{message}").unwrap();
    }
}

fn read_host_mail(path: &Path) -> Option<Value> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

fn guarded_promotion() -> Game {
    let mut game = Game::new(talk(), vec![]);
    let epoch = game.link.epoch.as_mut().unwrap();
    let Body::Welcome(mut pending) = Message::parse_for(&vectors("valid.json")[6].to_string(), 1)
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
fn the_first_usable_status_is_acknowledged_on_the_reading_tick() {
    let root = TestMailbox::new();
    let folder = root.folder("mod_storage/someone");
    let path = folder.join("to_game.json");
    let mut live = watching(vec![folder.clone()]);
    greet(&folder);
    live.beat = Instant::now();
    live_tick(&mut live, false).unwrap();
    assert!(wait_for(|| welcome_at(&path)));
    let initial = read_host_mail(&path).unwrap();
    let boot = &initial[0]["b"];
    assert_eq!(
        initial[1],
        json!({"v":1,"e":"k3h9x0qa","s":2,"t":"status","b":boot,"mode":"idle","ack":1}),
    );

    let distant = Instant::now() + Duration::from_secs(60);
    live.beat = distant;
    append_app_mail(
        &folder,
        &[
            app_status(2, 2, false, &[]),
            json!({"v":1,"e":"k3h9x0qa","s":4,"t":"status","ack":2}),
        ],
    );
    live.tick(
        None,
        false,
        true,
        &mut Speaker::new(),
        &mut Quiet { fail_clear: false },
        &mut Panel::new(false),
        &AtomicBool::new(false),
    )
    .unwrap();
    let epoch = live.link.epoch.as_ref().unwrap();
    let expected =
        json!([{"v":1,"e":"k3h9x0qa","s":3,"t":"status","b":boot,"mode":"listening","ack":4}]);
    assert_eq!(serde_json::to_value(&epoch.sent).unwrap(), expected);
    let next_s = epoch.next_s;
    assert_eq!(next_s, 4);
    let state = epoch.game.as_ref().unwrap();
    assert!(state.offered.is_empty());
    assert_eq!(live.beat, state.at + HEARTBEAT);
    assert!(wait_for(
        || read_host_mail(&path).as_ref() == Some(&expected)
    ));

    live.beat = distant;
    live_tick(&mut live, false).unwrap();
    assert_eq!(live.link.epoch.as_ref().unwrap().next_s, next_s);
    assert_eq!(live.beat, distant);
    append_app_mail(&folder, &[app_status(5, 3, false, &["follow"])]);
    live_tick(&mut live, false).unwrap();
    assert_eq!(live.link.epoch.as_ref().unwrap().next_s, next_s);
    assert_eq!(live.beat, distant);

    live.beat = Instant::now();
    live_tick(&mut live, false).unwrap();
    let epoch = live.link.epoch.as_ref().unwrap();
    assert_eq!(epoch.next_s, 5);
    assert_eq!(
        serde_json::to_value(&epoch.sent).unwrap(),
        json!([{"v":1,"e":"k3h9x0qa","s":4,"t":"status","b":boot,"mode":"idle","ack":5}]),
    );
}

#[test]
fn each_successful_welcome_waits_for_its_own_unpaused_status() {
    let root = TestMailbox::new();
    let folder = root.folder("Lua/Someone");
    let path = folder.join("to_game.json");
    let mut live = watching(vec![folder.clone()]);
    let distant = live.beat;
    greet(&folder);
    live_tick(&mut live, false).unwrap();
    assert!(wait_for(|| welcome_at(&path)));
    let epoch = live.link.epoch.as_ref().unwrap();
    let Body::Welcome(welcome) = epoch.sent[0].body.clone() else {
        panic!("expected the initial welcome");
    };
    assert!(welcome.error.is_none());
    let boot = &welcome.b;

    let tick_with = |live: &mut super::Game, batch: &[Value], next_s| {
        if !batch.is_empty() {
            append_app_mail(&folder, batch);
        }
        live_tick(live, false).unwrap();
        assert_eq!(
            live.link.epoch.as_ref().unwrap().next_s,
            next_s,
            "after app batch {batch:?}",
        );
    };
    tick_with(&mut live, &[app_status(2, 0, false, &[])], 2);
    tick_with(
        &mut live,
        &[app_status(3, 1, false, &[]), app_status(4, 1, true, &[])],
        2,
    );
    live.beat = Instant::now();
    tick_with(&mut live, &[app_status(5, 1, false, &["follow"])], 3);
    let epoch = live.link.epoch.as_ref().unwrap();
    assert_eq!(
        serde_json::to_value(&epoch.sent).unwrap(),
        json!([{"v":1,"e":"k3h9x0qa","s":2,"t":"status","b":boot,"mode":"idle","ack":5}]),
    );
    assert_eq!(live.beat, epoch.game.as_ref().unwrap().at + HEARTBEAT);

    live.beat = distant;
    tick_with(&mut live, &[app_status(6, 2, false, &[])], 3);
    tick_with(&mut live, &[app_status(7, 3, false, &[])], 3);
    let mut text_only = welcome.clone();
    text_only.voice = Some(false);
    text_only.text = Some(true);
    live.link
        .epoch
        .as_mut()
        .unwrap()
        .queue(Body::Welcome(text_only));
    tick_with(&mut live, &[], 4);
    tick_with(&mut live, &[], 4);
    tick_with(&mut live, &[app_status(8, 4, false, &[])], 4);
    tick_with(
        &mut live,
        &[app_status(9, 3, false, &[]), app_status(10, 2, false, &[])],
        4,
    );
    tick_with(&mut live, &[app_status(11, 3, true, &[])], 4);
    tick_with(&mut live, &[app_status(12, 3, false, &[])], 5);
    let expected =
        json!([{"v":1,"e":"k3h9x0qa","s":4,"t":"status","b":boot,"mode":"idle","ack":12}]);
    let epoch = live.link.epoch.as_ref().unwrap();
    assert_eq!(serde_json::to_value(&epoch.sent).unwrap(), expected);
    assert!(wait_for(
        || read_host_mail(&path).as_ref() == Some(&expected)
    ));

    live.beat = distant;
    live.link
        .epoch
        .as_mut()
        .unwrap()
        .queue(Body::Welcome(welcome.clone()));
    tick_with(&mut live, &[app_status(13, 4, false, &[])], 6);
    let [message] = live.link.epoch.as_ref().unwrap().sent.as_slice() else {
        panic!("expected only the replacement welcome");
    };
    assert_eq!(message.s, 5);
    assert!(matches!(&message.body, Body::Welcome(body) if body == &welcome));
    let expected = json!([message]);
    assert!(wait_for(
        || read_host_mail(&path).as_ref() == Some(&expected)
    ));

    let Body::Welcome(mut pending) = Message::parse_for(&vectors("valid.json")[6].to_string(), 1)
        .unwrap()
        .body
    else {
        panic!("expected the pending welcome fixture");
    };
    pending.b.clone_from(boot);
    live.link
        .epoch
        .as_mut()
        .unwrap()
        .queue(Body::Welcome(pending.clone()));
    tick_with(&mut live, &[app_status(14, 5, false, &[])], 7);
    let [message] = live.link.epoch.as_ref().unwrap().sent.as_slice() else {
        panic!("expected only the pending welcome");
    };
    assert_eq!(message.s, 6);
    assert!(matches!(&message.body, Body::Welcome(body) if body == &pending));
    assert_eq!(live.beat, distant);
    tick_with(&mut live, &[app_status(15, 6, false, &[])], 7);
    assert_eq!(live.beat, distant);
}

fn write_notices(live: &super::Game) -> usize {
    live.link
        .out
        .log
        .iter()
        .filter(|line| line.contains(" Could not write to_game.json"))
        .count()
}

#[test]
fn failed_mailbox_replacements_recover_without_a_heartbeat() {
    let mut unrecovered = Vec::new();
    for (layout, name) in [
        ("mod_storage/someone", "to_game.json.tmp"),
        ("Lua/Someone", "to_game.json"),
    ] {
        let root = TestMailbox::new();
        let folder = root.folder(layout);
        let path = folder.join("to_game.json");
        let temporary = folder.join("to_game.json.tmp");
        let obstruction = folder.join(name);
        let mut live = watching(vec![folder.clone()]);
        greet(&folder);
        live_tick(&mut live, false).unwrap();
        assert!(wait_for(|| welcome_at(&path)));
        assert!(live.link.session().is_some());
        let greeting = fs::read_to_string(&path).unwrap();

        live.link.close("test disconnect");
        if obstruction == path {
            fs::remove_file(&path).unwrap();
        }
        fs::create_dir(&obstruction).unwrap();
        live_tick(&mut live, false).unwrap();
        assert!(wait_for(|| {
            live_tick(&mut live, false).unwrap();
            write_notices(&live) > 0
        }));
        for _ in 0..3 {
            live_tick(&mut live, false).unwrap();
        }
        assert_eq!(write_notices(&live), 1);
        assert!(live.link.session().is_none());
        if obstruction == temporary {
            assert_eq!(fs::read_to_string(&path).unwrap(), greeting);
        } else {
            assert!(path.is_dir());
        }
        fs::remove_dir(&obstruction).unwrap();
        if !wait_for(|| fs::read_to_string(&path).as_deref().ok() == Some("[]\n")) {
            unrecovered.push(name);
            continue;
        }
        assert!(!temporary.exists());
        assert!(live.link.session().is_none());
        // Deleting the delivered file witnesses whether an identical tick writes again.
        fs::remove_file(&path).unwrap();
        live_tick(&mut live, false).unwrap();
        drop(live);
        assert!(!path.exists());
    }
    assert!(
        unrecovered.is_empty(),
        "empty snapshot never replaced {unrecovered:?}"
    );
}

struct StageGate {
    reached: Receiver<()>,
    resume: Sender<()>,
    completed: Receiver<(PathBuf, String, bool)>,
}

fn gated_writer(pause_at: usize, admitted: bool) -> (Writer, StageGate) {
    let (signal, reached) = channel();
    let (resume, permit) = channel();
    let (completed, results) = channel();
    let mut attempts = 0;
    let worker = Writer::start(move |folder, contents, current| {
        attempts += 1;
        let result = writer::attempt(folder, contents, &|| {
            let admission = admitted && current();
            if attempts == pause_at {
                signal.send(()).unwrap();
                permit.recv_timeout(WATCHDOG).unwrap();
            }
            if admitted { admission } else { current() }
        });
        if let Ok(replaced) = result {
            let _ = completed.send((folder.to_owned(), contents.to_owned(), replaced));
        }
        result
    })
    .unwrap();
    (
        worker,
        StageGate {
            reached,
            resume,
            completed: results,
        },
    )
}

#[test]
fn a_blocked_mailbox_stage_yields_to_the_latest_epoch_or_folder() {
    for move_folder in [false, true] {
        let root = TestMailbox::new();
        let old = root.folder("mod_storage/someone");
        let other = root.folder("Lua/Someone");
        let (worker, gate) = gated_writer(1, false);
        let mut live = watching(vec![old.clone(), other.clone()]);
        live.writer = worker;
        greet(&old);
        live_tick(&mut live, false).unwrap();
        gate.reached.recv_timeout(WATCHDOG).unwrap();

        live.beat = Instant::now();
        live_tick(&mut live, false).unwrap();
        let epoch = live.link.epoch.as_ref().unwrap();
        assert!(matches!(epoch.sent[1].body, Body::Status(_)));
        assert_eq!(epoch.sent[1].s, 2);
        let mut hello = vectors("valid.json")[0].clone();
        let folder = if move_folder {
            fs::remove_file(old.join("to_boubou.txt")).unwrap();
            &other
        } else {
            hello["e"] = json!("p8d2w6mf");
            hello["name"] = json!("Another player");
            &old
        };
        fs::write(folder.join("to_boubou.txt"), format!("{hello}\n")).unwrap();
        live_tick(&mut live, false).unwrap();
        assert_eq!(live.link.session(), hello["e"].as_str());
        assert!(!old.join("to_game.json").exists());
        gate.resume.send(()).unwrap();

        let (first_folder, _, replaced) = gate.completed.recv_timeout(WATCHDOG).unwrap();
        assert_eq!(first_folder, old);
        assert!(!replaced);
        let (target, line, replaced) = gate.completed.recv_timeout(WATCHDOG).unwrap();
        assert_eq!(target, *folder);
        assert!(replaced);
        let mail: Vec<Value> = serde_json::from_str(&line).unwrap();
        assert_eq!(mail.len(), 1);
        assert_eq!(mail[0]["t"], "welcome");
        assert_eq!(mail[0]["s"], 1);
        assert_eq!(mail[0]["e"], hello["e"]);
        assert_eq!(
            fs::read_to_string(folder.join("to_game.json")).unwrap(),
            line
        );
        if move_folder {
            assert!(!old.join("to_game.json").exists());
        }
        drop(live);
        assert!(gate.completed.try_recv().is_err());
        assert!(!old.join("to_game.json.tmp").exists());
        assert!(!folder.join("to_game.json.tmp").exists());
    }
}

#[test]
fn the_latest_snapshot_replaces_a_rename_already_admitted() {
    let root = TestMailbox::new();
    let folder = root.folder("mod_storage/someone");
    let (mut worker, gate) = gated_writer(2, true);
    worker.select(&folder);
    let a = "[]\n";
    let b = "[1]\n";
    worker.submit(a.into());
    assert_eq!(
        gate.completed.recv_timeout(WATCHDOG).unwrap(),
        (folder.clone(), a.into(), true)
    );
    worker.submit(b.into());
    gate.reached.recv_timeout(WATCHDOG).unwrap();
    for i in 2..2002 {
        worker.submit(format!("[{i}]\n"));
    }
    worker.submit(a.into());
    gate.resume.send(()).unwrap();
    for line in [b, a] {
        assert_eq!(
            gate.completed.recv_timeout(WATCHDOG).unwrap(),
            (folder.clone(), line.into(), true)
        );
    }
    assert_eq!(fs::read_to_string(folder.join("to_game.json")).unwrap(), a);
    worker.submit(a.into());
    assert!(worker.finish().is_none());
    assert!(gate.completed.try_recv().is_err());
}

#[test]
fn retrying_a_mailbox_greeting_preserves_the_numbered_line() {
    let root = TestMailbox::new();
    let folder = root.folder("mod_storage/someone");
    let path = folder.join("to_game.json");
    let temporary = folder.join("to_game.json.tmp");
    fs::create_dir(&temporary).unwrap();
    let mut live = watching(vec![folder.clone()]);
    greet(&folder);
    assert!(wait_for(|| {
        live_tick(&mut live, false).unwrap();
        write_notices(&live) == 1
    }));
    let epoch = live.link.epoch.as_ref().unwrap();
    let greeting = ascii(&epoch.sent) + "\n";
    let heard = epoch.heard;
    assert!(!path.exists());
    fs::remove_dir(&temporary).unwrap();
    assert!(wait_for(|| welcome_at(&path)));
    assert_eq!(fs::read_to_string(&path).unwrap(), greeting);
    let epoch = live.link.epoch.as_ref().unwrap();
    assert_eq!(epoch.heard, heard);
    assert_eq!(epoch.handled, 1);
    assert_eq!(epoch.next_s, 2);
}

#[test]
fn a_mailbox_failure_burst_keeps_the_latest_line_and_one_notice() {
    let root = TestMailbox::new();
    let folder = root.folder("mod_storage/someone");
    let path = folder.join("to_game.json");
    let temporary = folder.join("to_game.json.tmp");
    let mut live = watching(vec![folder.clone()]);
    let (failed, failures) = channel();
    live.writer = Writer::start(move |folder, contents, current| {
        let result = writer::attempt(folder, contents, current);
        if result.is_err() {
            let _ = failed.send(());
        }
        result
    })
    .unwrap();
    greet(&folder);
    live_tick(&mut live, false).unwrap();
    assert!(wait_for(|| welcome_at(&path)));
    let greeting = fs::read_to_string(&path).unwrap();
    fs::create_dir(&temporary).unwrap();
    live.beat = Instant::now();
    assert!(wait_for(|| {
        live_tick(&mut live, false).unwrap();
        write_notices(&live) == 1
    }));
    for i in 0..2000 {
        publish(&live.writer, &mut live.link, format!("[{i}]\n"));
    }
    live.link.close("test disconnect");
    live_tick(&mut live, false).unwrap();
    for _ in 0..3 {
        failures.recv_timeout(WATCHDOG).unwrap();
        live_tick(&mut live, false).unwrap();
        assert_eq!(write_notices(&live), 1);
    }
    assert_eq!(fs::read_to_string(&path).unwrap(), greeting);
    fs::remove_dir(&temporary).unwrap();
    assert!(wait_for(
        || fs::read_to_string(&path).as_deref().ok() == Some("[]\n")
    ));
    assert_eq!(write_notices(&live), 1);
    assert!(!temporary.exists());
}

#[test]
fn a_mailbox_close_survives_an_early_error() {
    for (close, runner_failed) in [
        ("deadline", false),
        ("deadline", true),
        ("receipt", true),
        ("new epoch", true),
    ] {
        let root = TestMailbox::new();
        let folder = root.folder("mod_storage/someone");
        let path = folder.join("to_game.json");
        let mut live = watching(vec![folder.clone()]);
        greet(&folder);
        live_tick(&mut live, false).unwrap();
        assert!(wait_for(|| welcome_at(&path)));
        live.linked = live.link.session().map(str::to_owned);
        let first = &mut live.link.epoch.as_mut().unwrap().receipts[0];
        if close == "receipt" {
            let event = json!({"type":"error","error":{"event_id":first.id,"type":"test"}});
            assert!(
                super::Game::runner_output(&live.writer, &mut live.link, &event, Instant::now())
                    .is_none()
            );
        } else {
            if close == "new epoch" {
                let mut hello = vectors("valid.json")[0].clone();
                hello["e"] = json!("p8d2w6mf");
                hello["name"] = json!("Another player");
                fs::write(folder.join("to_boubou.txt"), format!("{hello}\n")).unwrap();
            } else {
                first.deadline = Instant::now();
            }
            let error = live_tick(&mut live, true).unwrap_err();
            assert_eq!(error.to_string(), "test audio clear failed");
        }
        assert_eq!(
            live.link.session(),
            (close == "new epoch").then_some("p8d2w6mf")
        );
        if runner_failed {
            live.runner_failed(Instant::now());
            assert_eq!(fs::read_to_string(&path).unwrap(), "[]\n");
        }
        drop(live);
        assert_eq!(fs::read_to_string(&path).unwrap(), "[]\n");
    }
}

// Allow initial attempts through the real filesystem, then hold any staged line until it retires.
fn retiring_writer(initial_attempts: usize) -> (Writer, Receiver<()>) {
    let (staged, reached) = channel();
    let mut attempts = 0;
    let worker = Writer::start(move |folder, contents, current| {
        attempts += 1;
        writer::attempt(folder, contents, &|| {
            if attempts <= initial_attempts {
                return current();
            }
            let _ = staged.send(());
            assert!(wait_for(|| !current()), "stage was never retired");
            false
        })
    })
    .unwrap();
    (worker, reached)
}

#[test]
fn runner_loss_delivers_numbered_terminal_mail_after_a_write_failure() {
    let mut answer = Game::new(talk(), vec![text_reply("41")]);
    answer.ask("a");
    answer.step(0);
    for (mut game, kind, voice) in [
        (failed_turn(), "say", true),
        (answer, "answer", true),
        (failed_turn(), "say", false),
    ] {
        let contents = game.link.file(game.now);
        let epoch = game.link.epoch.as_ref().unwrap();
        assert!(!epoch.waiting.iter().any(terminal));
        let original = epoch.sent.iter().find(|msg| terminal(&msg.body)).unwrap();
        let original = serde_json::to_value(original).unwrap();
        assert_eq!(original["t"], kind);

        let root = TestMailbox::new();
        let folder = root.folder("mod_storage/someone");
        let path = folder.join("to_game.json");
        let temporary = folder.join("to_game.json.tmp");
        let mut live = watching(vec![folder.clone()]);
        live.writer = retiring_writer(1).0;
        live.writer.select(&folder);
        live.mailbox = Some((folder, None));
        live.link = game.link;
        fs::create_dir(&temporary).unwrap();
        publish(&live.writer, &mut live.link, contents.clone());
        assert!(wait_for(|| {
            publish(&live.writer, &mut live.link, contents.clone());
            write_notices(&live) == 1
        }));
        fs::remove_dir(&temporary).unwrap();
        if !voice {
            // The newer welcome has no number yet when the runner fails.
            live.voice_lost();
        }
        live.runner_failed(game.now);
        let file = fs::read_to_string(&path).unwrap();
        let mail: Vec<Value> = serde_json::from_str(&file).unwrap();
        assert_eq!(mail.len(), 2, "{file}");
        let welcome = mail.iter().find(|m| m["t"] == "welcome").unwrap();
        assert_eq!(welcome["voice"], voice);
        assert!(mail.contains(&original));
        assert!(!file.contains(&live.runner_key));
        drop(live);
        assert_eq!(fs::read_to_string(&path).unwrap(), file);
        assert!(!temporary.exists());
    }
}

#[test]
fn a_live_mailbox_finishes_without_sending_an_action_proposal() {
    let examples = vectors("valid.json");
    let body = |kind, s| {
        let value = examples
            .as_array()
            .unwrap()
            .iter()
            .find(|value| value["t"] == kind && value["s"] == s)
            .unwrap();
        Message::parse_for(&value.to_string(), 1).unwrap().body
    };
    for (loss, paused, numbered, answer) in [
        (true, false, true, true),
        (false, false, true, true),
        (true, true, true, true),
        (false, true, true, true),
        (true, false, false, true),
        (true, true, false, true),
        (false, true, false, true),
        (true, false, false, false),
        (false, false, false, false),
    ] {
        let root = TestMailbox::new();
        let folder = root.folder("Lua/Someone");
        let path = folder.join("to_game.json");
        let (worker, staged) = retiring_writer(1);
        let mut live = watching(vec![folder.clone()]);
        live.writer = worker;
        greet(&folder);
        live_tick(&mut live, false).unwrap();
        assert!(wait_for(|| welcome_at(&path)));
        let greeting = fs::read_to_string(&path).unwrap();
        let now = Instant::now();
        live.link.heartbeat(false, false);
        let epoch = live.link.epoch.as_mut().unwrap();
        epoch.queue(body("act", 4));
        epoch.queue(body("say", 2)); // Partial subtitle.
        if numbered {
            epoch.queue(body("answer", 3));
        }
        let contents = epoch.file(now);
        epoch.game = Some(GameStatus {
            at: now,
            ack: 0,
            paused,
            state: Flat::default(),
            offered: Vec::new(),
            talk_key: None,
        });
        if answer && !numbered {
            epoch.queue(body("answer", 3));
        }
        publish(&live.writer, &mut live.link, contents);
        staged.recv_timeout(WATCHDOG).unwrap();

        let expect_answer = numbered || (loss && answer && !paused);
        let check_file = || {
            let file = fs::read_to_string(&path).unwrap();
            if expect_answer {
                let mail: Vec<Value> = serde_json::from_str(&file).unwrap();
                assert_eq!(
                    mail,
                    [
                        serde_json::from_str::<Value>(&greeting).unwrap()[0].clone(),
                        json!({"v":1,"e":"k3h9x0qa","s":5,"t":"answer","id":"a1","status":"done","text":"41"}),
                    ]
                );
            } else {
                assert_eq!(file, greeting);
            }
            assert!(!folder.join("to_game.json.tmp").exists());
        };
        if loss {
            live.runner_failed(now);
            check_file();
            fs::write(&path, "sentinel").unwrap();
            drop(live);
            assert_eq!(fs::read_to_string(&path).unwrap(), "sentinel");
        } else {
            drop(live);
            check_file();
        }
    }
}

#[test]
fn dropping_a_live_mailbox_joins_the_worker_and_delivers_a_safe_pending_snapshot() {
    let root = TestMailbox::new();
    let folder = root.folder("mod_storage/someone");
    let path = folder.join("to_game.json");
    let (worker, staged) = retiring_writer(0);
    let mut live = watching(vec![folder.clone()]);
    live.writer = worker;
    greet(&folder);
    live_tick(&mut live, false).unwrap();
    staged.recv_timeout(WATCHDOG).unwrap();
    let expected = ascii(&live.link.epoch.as_ref().unwrap().sent) + "\n";
    assert!(!path.exists());
    drop(live);
    assert_eq!(fs::read_to_string(path).unwrap(), expected);
    assert!(!folder.join("to_game.json.tmp").exists());
}

#[test]
fn live_stop_joins_the_writer_before_clearing_audio() {
    use crate::live;
    use std::sync::{atomic::Ordering, mpsc::TryRecvError};

    #[derive(Default)]
    struct Stop {
        calls: usize,
    }

    impl live::Controls for Stop {
        fn next(&mut self, _: &mut Panel) -> Result<Option<live::Intent>> {
            self.calls += 1;
            Ok(Some(live::Intent::Stop))
        }
    }

    struct CheckClear<'a> {
        staged: &'a Receiver<()>,
        clears: usize,
        fail_check: bool,
        quiet: Quiet,
    }

    impl Device for CheckClear<'_> {
        fn enqueue(&mut self, pcm: &[i16]) -> Result<()> {
            self.quiet.enqueue(pcm)
        }

        fn finish(&mut self) -> Result<()> {
            self.quiet.finish()
        }

        fn take_stats(&mut self) -> Option<Stats> {
            self.quiet.take_stats()
        }

        fn clear(&mut self) -> Result<usize> {
            self.clears += 1;
            assert_eq!(
                self.staged.try_recv(),
                Err(TryRecvError::Disconnected),
                "writer still running at final audio clear"
            );
            self.quiet.clear()
        }

        fn check_error(&self) -> Result<()> {
            anyhow::ensure!(!self.fail_check, "test audio check failed");
            self.quiet.check_error()
        }

        fn pending_samples(&self) -> usize {
            self.quiet.pending_samples()
        }
    }

    enum Failure {
        Check,
        Clear,
    }

    let examples = vectors("valid.json");
    let act = examples
        .as_array()
        .unwrap()
        .iter()
        .find(|value| value["t"] == "act")
        .unwrap();
    for (external, failure, answer) in [
        (false, None, true),
        (false, Some(Failure::Clear), true),
        (true, None, true),
        (true, Some(Failure::Clear), true),
        (false, Some(Failure::Clear), false),
        (false, Some(Failure::Check), true),
    ] {
        let fail_check = matches!(&failure, Some(Failure::Check));
        let fail_clear = matches!(&failure, Some(Failure::Clear));
        let mut game = Game::new(talk(), vec![text_reply("41")]);
        if answer {
            game.ask("a");
            game.step(0);
        }
        let epoch = game.link.epoch.as_mut().unwrap();
        epoch.queue(Message::parse_for(&act.to_string(), 1).unwrap().body);
        let contents = game.link.file(game.now);
        let pending: Vec<Value> = serde_json::from_str(&contents).unwrap();
        assert!(pending.iter().any(|message| message["t"] == "act"));
        let original = pending.iter().find(|message| message["t"] == "answer");
        assert_eq!(original.is_some(), answer);

        let root = TestMailbox::new();
        let folder = root.folder("mod_storage/someone");
        let path = folder.join("to_game.json");
        let sentinel = "unpublished";
        fs::write(&path, sentinel).unwrap();
        let (worker, staged) = retiring_writer(0);
        let mut live = watching(vec![folder.clone()]);
        live.writer = worker;
        live.writer.select(&folder);
        live.mailbox = Some((folder.clone(), None));
        live.link = game.link;
        live.link.out.silence = false;
        publish(&live.writer, &mut live.link, contents);
        staged.recv_timeout(WATCHDOG).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), sentinel);

        let mut chat = crate::tests::ScriptedChat::default();
        let (_capture, captured) = channel();
        let stopped = AtomicBool::new(external);
        let mut controls = Stop::default();
        let mut audio = CheckClear {
            staged: &staged,
            clears: 0,
            fail_check,
            quiet: Quiet { fail_clear },
        };
        let result = live::drive(
            live::Model::liquid(&mut chat),
            &mut audio,
            &captured,
            &stopped,
            false,
            Some(&mut live),
            &mut controls,
        );
        assert_eq!(
            staged.try_recv(),
            Err(TryRecvError::Disconnected),
            "writer still running after drive returned"
        );
        assert_eq!(stopped.load(Ordering::SeqCst), !fail_check);
        assert_eq!(controls.calls, usize::from(!external && !fail_check));
        assert_eq!(audio.clears, 1);
        if let Some(failure) = failure {
            let expected = match failure {
                Failure::Check => "test audio check failed",
                Failure::Clear => "test audio clear failed",
            };
            assert_eq!(result.unwrap_err().to_string(), expected);
            assert_eq!(fs::read_to_string(&path).unwrap(), sentinel);
            assert!(!folder.join("to_game.json.tmp").exists());
            live.runner_failed(Instant::now());
        } else {
            result.unwrap();
        }

        let file = fs::read_to_string(&path).unwrap();
        if let Some(original) = original {
            let mail: Vec<Value> = serde_json::from_str(&file).unwrap();
            assert_eq!(
                mail.iter().find(|message| message["t"] == "answer"),
                Some(original)
            );
            assert!(mail.iter().all(|message| message["t"] != "act"));
        } else {
            assert_eq!(file, sentinel);
        }
        assert!(!folder.join("to_game.json.tmp").exists());
        fs::write(&path, "after drive").unwrap();
        drop(live);
        assert_eq!(fs::read_to_string(&path).unwrap(), "after drive");
    }
}

#[test]
fn a_missing_cancel_acknowledgement_ends_the_link_without_another_request() {
    let mut game = Game::new(talk(), vec![text_reply("Discard.")]);
    game.ask("a");
    game.before_events(json!({"t":"cancel","gen":1}));
    game.runner.events.clear();
    game.ask("b");
    for _ in 0..10 {
        game.status(1, false);
        assert!(game.link.session().is_some());
        game.step(1_000);
    }
    assert!(game.link.session().is_none());
    assert!(game.mail().is_empty());
    assert_eq!(game.runner.cancels, 1);
    assert_eq!(game.runner.responses, 1);
}

#[test]
fn a_call_completed_during_cancellation_is_settled_before_an_ask() {
    for (status, rolled_back) in [
        ("completed", false),
        ("cancelled", false),
        ("cancelled", true),
    ] {
        let mut game = Game::new(talk(), vec![FOLLOW_CALL, text_reply("23")]);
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

#[test]
fn a_paused_game_gets_each_answer_once_when_it_resumes() {
    let mut game = Game::new(talk(), vec![text_reply("23")]);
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
fn an_app_can_choose_the_same_pocket_voices_on_every_computer() {
    let windows = || Ready::t1(false);
    #[cfg(unix)]
    let modular = || {
        let (id, voices) = (desktop::PROFILE, crate::modular::Voices::default());
        Ready::modular(id, id, voices.for_apps(id, false, &[]))
    };
    let runners: &[fn() -> Ready] = &[
        windows,
        #[cfg(unix)]
        modular,
    ];
    for ready in runners {
        for voice in pocket_voices() {
            assert_eq!(speaker(ready(), json!({"pocket-tts": voice})).1, voice);
        }
        for (voices, sent, speaks) in [
            (json!({"pocket-tts": "eve"}), Some("eve"), "eve"),
            (
                json!({"kokoro": "af_heart", "pocket-tts": "Eve"}),
                Some("eve"),
                "eve",
            ),
            (json!({"pocket-tts": "alba"}), None, "alba"),
            // An app cannot choose a voice for noncommercial use only.
            (json!({"pocket-tts": "cosette"}), None, "alba"),
            (json!({"kokoro": "eve"}), None, "alba"),
            (json!({}), None, "alba"),
        ] {
            let output = sent.map(|voice| json!({"voice": voice}));
            assert_eq!(speaker(ready(), voices), (output, speaks.into()));
        }
    }
}

/// The speech output that the runner gets for these `voices`, and who speaks by the welcome.
fn speaker(ready: Ready, voices: Value) -> (Option<Value>, String) {
    let mut hello = vectors("valid.json")[1].clone();
    (hello["v"], hello["voice_id"]) = (json!(2), json!(true));
    hello["voices"] = voices;
    let mut game = Game::with_hello(ready, vec![], hello);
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
        talk(),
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
    assert_eq!(game.runner.tools, names);
}

/// The final subtitles of turn `g1` and whether any act went out.
fn ending(game: &mut Game) -> (Vec<Value>, bool) {
    let mail = game.mail();
    let says = mail
        .iter()
        .filter(|m| m["t"] == "say" && m["final"] == true && m["turn"] == "g1")
        .cloned()
        .collect();
    (says, mail.iter().any(|m| m["t"] == "act"))
}

#[test]
fn a_player_turn_nothing_answered_ends_with_a_no_answer_line() {
    let refused = "refused: tool was not offered".to_owned();
    let cases: [(&str, Vec<Reply>, u32); 4] = [
        (
            "an empty reply",
            vec![Reply {
                tools: ALL,
                text: "",
                calls: &[],
            }],
            1,
        ),
        (
            "two proposals under one call ID",
            vec![Reply {
                tools: ALL,
                text: "",
                calls: &[("c1", "follow", "{}"), ("c1", "wait", "{}")],
            }],
            1,
        ),
        (
            "an empty call ID",
            vec![Reply {
                tools: ALL,
                text: "",
                calls: &[("", "follow", "{}")],
            }],
            1,
        ),
        (
            "an empty retry after a refusal",
            vec![
                Reply {
                    tools: ALL,
                    text: "",
                    calls: &[("c1", "follow", "[]")],
                },
                Reply {
                    tools: ALL,
                    text: "",
                    calls: &[],
                },
            ],
            2,
        ),
    ];
    for (case, replies, responses) in cases {
        let mut game = Game::new(talk(), replies);
        game.turn("g1", 1, "Hi");
        game.step(0);
        game.step(0);
        let (says, _) = ending(&mut game);
        assert_eq!(says.len(), 1, "{case}");
        assert_eq!(says[0]["text"], "Say that again?", "{case}");
        assert_eq!(game.runner.readings, ["Say that again?"], "{case}");
        assert_eq!(game.runner.responses, responses, "{case}");
        assert!(game.mail().iter().all(|m| m["t"] != "act"), "{case}");
    }

    // A turn the app reviewed down to no tools.
    let only_call = Reply {
        tools: &[],
        text: "",
        calls: &[("c1", "follow", "{}")],
    };
    let mut game = choosing_game(vec![only_call], &[]);
    game.status(0, false);
    game.send(
        json!({"t":"turn","id":"g1","gen":1,"input":"Stay quiet.","state":{},
        "offered":ALL,"tool_choice":"none"}),
    );
    game.step(0);
    game.step(0);
    let (says, acted) = ending(&mut game);
    assert_eq!(
        (says.len(), &says[0]["text"], acted),
        (
            1,
            &vectors("v2.json")["hello"]["fallback"]["no_answer"][0],
            false
        )
    );
    assert_eq!(game.runner.outputs, [("c1".to_owned(), refused)]);

    // Held speech keeps what was heard.
    let mut game = Game::new(
        talk(),
        vec![Reply {
            tools: &[],
            text: "",
            calls: &[],
        }],
    );
    game.speak(Some("Hello?"));
    game.step(0);
    let say = game
        .mail()
        .into_iter()
        .find(|m| m["t"] == "say" && m["final"] == true)
        .unwrap();
    assert_eq!(
        (&say["text"], &say["heard"]),
        (&json!("Say that again?"), &json!("Hello?"))
    );
}

fn silent_hello(lines: bool) -> Value {
    let mut hello = vectors("valid.json")[0].clone();
    hello["v"] = json!(2);
    hello["silent_failure"] = json!(true);
    hello["app_reply"] = json!(true);
    hello["event_reply"] = json!(true);
    hello["max_output_tokens"] = json!(60);
    if !lines {
        hello.as_object_mut().unwrap().remove("fallback");
    }
    hello
}

#[test]
fn a_silent_failure_ends_a_player_turn_with_one_empty_line() {
    const REFUSED: Reply = Reply {
        calls: &[("c1", "missing", "{}")],
        ..FOLLOW_CALL
    };
    for lines in [true, false] {
        for case in [
            "empty",
            "failed",
            "too long",
            "stalled",
            "refused twice",
            "impossible limit",
            "held",
        ] {
            let first = |text| Reply {
                tools: ALL,
                ..text_reply(text)
            };
            let replies = match case {
                "impossible limit" => vec![],
                "empty" => vec![first("")],
                "held" => vec![text_reply("")],
                "refused twice" => vec![
                    REFUSED,
                    Reply {
                        calls: &[("c2", "missing", "{}")],
                        ..FOLLOW_CALL
                    },
                ],
                _ => vec![first("Partial.")],
            };
            let mut game = Game::with_hello(talk(), replies, silent_hello(lines));
            assert_eq!(game.mail()[0]["silent_failure"], true);
            match case {
                "impossible limit" => send_limited(&mut game, "typed", 0, json!([]), 100_000),
                "held" => {
                    game.speak(Some("Hello?"));
                    let decision = review(&mut game);
                    game.send(decision);
                }
                _ => game.turn("g1", 1, "Hello?"),
            }
            match case {
                "failed" | "too long" => {
                    let response = &mut game.runner.events.back_mut().unwrap()["response"];
                    response["status"] = json!("failed");
                    if case == "too long" {
                        response["status_details"] = json!({"error":{"type":"input_too_long"}});
                    }
                }
                "stalled" => {
                    game.runner.events.truncate(1);
                    for _ in 0..31 {
                        game.status(1, false);
                        game.step(1_000);
                    }
                    assert_eq!(game.runner.cancels, 1);
                }
                _ => {}
            }
            for _ in 0..3 {
                game.step(0);
            }
            assert_eq!(game.says(), [""], "{case}, lines: {lines}");
            let mail = game.mail();
            assert!(mail.iter().all(|m| m["t"] != "delivery"), "{case}");
            assert_eq!(mail.last().unwrap()["incomplete"], json!(null), "{case}");
            assert!(game.runner.readings.is_empty(), "{case}");
            // The link still answers.
            game.runner.replies.push_back(first("Hello."));
            game.turn("g2", 2, "Again?");
            game.step(0);
            assert_eq!(game.says().last().unwrap(), "Hello.", "{case}");
        }
    }
}

#[test]
fn a_silent_failure_keeps_a_refused_proposals_line_and_the_apps_own_lines() {
    let first = Reply {
        calls: &[("c1", "missing", "{}")],
        ..FOLLOW_CALL
    };
    let second = Reply {
        text: "Let me try.",
        ..FOLLOW_CALL
    };
    let replies = vec![first, second, FOLLOW_CALL];
    let mut game = Game::with_hello(talk(), replies, silent_hello(true));
    game.turn("g1", 1, "Follow me.");
    game.step(0);
    game.send(json!({"t":"result","call":"c1","status":"refused","reason":"Busy."}));
    game.step(0);
    assert_eq!(game.says(), ["Let me try."]);
    assert!(game.runner.readings.is_empty());

    game.send(
        json!({"t":"turn","id":"g2","gen":2,"input":"Hi.","state":{},"offered":[],
                     "reply":"Welcome."}),
    );
    game.step(0);
    game.send(
        json!({"t":"event","id":"g3","gen":2,"kind":"bell","facts":{},
                     "reply":"All aboard."}),
    );
    game.step(0);
    game.step(0);
    game.turn("g4", 3, "Follow me.");
    game.step(0);
    game.send(json!({"t":"result","call":"c1","status":"done","reply":"Following."}));
    game.step(0);
    let own = ["Welcome.", "All aboard.", "Following."];
    assert_eq!(game.runner.readings, own);
    assert_eq!(game.says()[1..], own);
}

#[test]
fn a_silent_failure_replaces_the_line_of_the_first_refused_proposal() {
    for calls in [&[("c2", "missing", "{}")][..], &[]] {
        let first = Reply {
            text: "Let me try.",
            calls: &[("c1", "missing", "{}")],
            ..FOLLOW_CALL
        };
        let second = Reply {
            calls,
            ..FOLLOW_CALL
        };
        let replies = vec![first, second];
        let mut game = Game::with_hello(talk(), replies, silent_hello(true));
        game.turn("g1", 1, "Follow me.");
        game.step(0);
        assert_eq!(game.says(), ["Let me try."]);
        game.step(0);
        assert_eq!(game.says(), [""]);
        assert_eq!(game.runner.responses, 2);
        assert!(game.runner.readings.is_empty());
    }
}

#[test]
fn after_an_action_the_turn_keeps_its_last_line() {
    let only_call = Reply {
        tools: &[],
        text: "",
        calls: &[("c2", "wait", "{}")],
    };
    const FOLLOWING: Reply = Reply {
        tools: ALL,
        text: "Following.",
        calls: &[("c1", "follow", "{}")],
    };
    for (case, first, follow_up) in [
        ("a call-only follow-up", FOLLOW_CALL, only_call),
        ("an empty follow-up after a line", FOLLOWING, text_reply("")),
        (
            "a failed follow-up after a line",
            FOLLOWING,
            text_reply("Partial."),
        ),
    ] {
        let mut game = Game::new(talk(), vec![first, follow_up]);
        game.turn("g1", 1, "Follow me.");
        game.step(0);
        let before = game.says();
        game.send(json!({"t":"result","call":"c1","status":"done"}));
        if case.contains("failed") {
            game.runner.events.back_mut().unwrap()["response"]["status"] = json!("failed");
        }
        game.step(0);
        game.step(0);
        // Asking again could have the player repeat an order that already ran. A failed
        // follow-up clears what it streamed with an empty final line.
        let after = if case.contains("failed") {
            vec![String::new()]
        } else {
            before
        };
        assert_eq!(game.says(), after, "{case}");
        assert!(game.runner.readings.is_empty(), "{case}");
        assert_eq!(game.runner.responses, 2, "{case}");
        let acts = game.mail().iter().filter(|m| m["t"] == "act").count();
        assert!(acts <= 1, "{case}");
    }
}

#[test]
fn event_replies_need_their_own_confirmation_and_wait_for_the_event_receipt() {
    let line = "The ferry is at the east dock.";
    let event = json!({"t":"event","id":"g1","gen":0,"kind":"ferry_arrived",
                       "facts":{"dock":"east"},"call":"c1","reply":line});
    for mut plain in [Game::new(talk(), vec![]), reviewed_game(vec![])] {
        assert!(plain.mail().iter().all(|m| m.get("event_reply").is_none()));
        plain.send(event.clone());
        assert!(plain.runner.inputs.is_empty() && plain.runner.readings.is_empty());
    }

    let mut hello = vectors("v2/valid.json")[0].clone();
    hello["event_reply"] = json!(true);
    let mut game = Game::with_hello(talk(), vec![text_reply("All aboard.")], hello);
    let welcome = &game.mail()[0];
    assert_eq!(welcome["decision_model"], "disabled");
    assert_eq!(welcome["event_reply"], true);
    assert!(welcome.get("app_reply").is_none());
    game.append(event);
    game.link.read(&game.file, game.now);
    game.link.tick(game.now);
    game.runner.take(&mut game.link);
    assert_eq!(
        game.runner.inputs,
        [r#"[event, not said by the user] ferry_arrived {"dock":"east"} (call c1)"#]
    );
    assert!(game.runner.readings.is_empty() && game.says().is_empty());
    game.step(0);
    game.step(0);
    assert_eq!(game.says(), [line]);
    assert_eq!(game.runner.readings, [line]);
    assert_eq!(game.runner.played, [vec![1, -2]]);
    assert_eq!(game.runner.responses, 0);
    game.send(json!({"t":"event","id":"g2","gen":0,"kind":"boarding","facts":{}}));
    game.step(0);
    assert_eq!(game.says(), [line, "All aboard."]);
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
fn an_interrupted_event_receipt_cannot_start_a_reading() {
    let mut hello = vectors("v2.json")["hello"].clone();
    hello["event_reply"] = json!(true);
    for hold in [false, true] {
        let mut game = Game::with_hello(talk(), vec![text_reply("Hi.")], hello.clone());
        // One event awaits its receipt and another waits behind it.
        for id in ["g1", "g2"] {
            game.append(json!({"t":"event","id":id,"gen":0,"kind":"bell","facts":{},
                               "reply":"Boarding now."}));
        }
        game.link.read(&game.file, game.now);
        game.link.tick(game.now);
        game.runner.take(&mut game.link);
        assert_eq!(game.runner.inputs.len(), 1);
        if hold {
            game.speak(Some("Hello."));
        } else {
            game.before_events(json!({"t":"cancel","gen":1}));
        }
        game.step(0);
        assert_eq!(game.says().len(), usize::from(hold));
        assert!(game.runner.readings.is_empty());
    }
}

#[test]
fn an_event_reply_with_nothing_to_say_ends_without_a_line() {
    for case in ["empty", "only a call", "failed", "stalled"] {
        let reply = match case {
            "only a call" => Reply {
                tools: &[],
                text: "",
                calls: &[("c1", "follow", "{}")],
            },
            "empty" => text_reply(""),
            _ => text_reply("Partial."),
        };
        let mut game = Game::new(talk(), vec![reply, text_reply("23")]);
        game.send(json!({"t":"event","id":"g1","gen":1,"kind":"bell","facts":{}}));
        match case {
            "failed" => {
                game.runner.events.back_mut().unwrap()["response"]["status"] = json!("failed");
            }
            "stalled" => {
                let created = game.runner.events.pop_front().unwrap();
                game.link.runner_event(&created, game.now);
                game.runner.events.clear();
                for _ in 0..31 {
                    game.status(1, false);
                    game.step(1_000);
                }
                assert_eq!(game.runner.cancels, 1);
            }
            _ => {}
        }
        game.step(0);
        game.step(0);
        let (says, acted) = ending(&mut game);
        assert_eq!(says.len(), 1, "{case}");
        assert_eq!(says[0]["text"], "", "{case}");
        assert!(says[0].get("heard").is_none() && !acted, "{case}");
        assert!(game.runner.readings.is_empty(), "{case}");
        assert!(game.runner.played.is_empty(), "{case}");
        assert_eq!(game.runner.responses, 1, "{case}");
        // The next request is not held up.
        game.ask("a");
        game.step(0);
        assert_eq!(
            game.answers(),
            [json!({"id":"a","status":"done","text":"23"})],
            "{case}"
        );
    }
}

#[test]
fn an_event_cannot_act_even_if_the_model_asks() {
    let mut game = Game::new(
        talk(),
        vec![Reply {
            tools: &[],
            text: "Hello.",
            calls: &[("c1", "follow", "{}")],
        }],
    );
    game.send(json!({"t":"event", "id":"g1", "gen":0, "kind":"arrival", "facts":{}}));
    game.step(0);
    assert_eq!(game.says(), ["Hello."]);
    assert!(game.mail().iter().all(|message| message["t"] != "act"));
    assert_eq!(
        game.runner.outputs,
        [("c1".to_owned(), "refused: tool was not offered".to_owned())]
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
    let mut game = Game::new(talk(), replies);
    game.send(
        json!({"t":"status", "ack":1, "gen":0, "paused":false, "state":{}, "offered":["wait"]}),
    );
    game.send(json!({"t":"turn", "id":"g1", "gen":1, "input":"One?", "state":{}, "offered":["give_item","unknown","follow"]}));
    let mut tool = vectors("valid.json")[0]["tools"][4].clone();
    tool["type"] = json!("function");
    assert_eq!(game.runner.sessions[1]["tools"][0], tool);
    game.step(0);
    game.speak(Some("Two?"));
    game.send(json!({"t":"turn", "id":"g2", "gen":2, "input":"Three?", "state":{}, "offered":[]}));
    game.step(0);
    assert_eq!(game.says(), ["One.", "Two.", "Three."]);
}

#[test]
fn failed_results_and_unknown_offers_disable_tools_for_one_reply() {
    let mut game = Game::new(
        talk(),
        vec![
            FOLLOW_CALL,
            text_reply("Blocked."),
            text_reply("Hello."),
            Reply {
                tools: ALL,
                ..text_reply("Ready.")
            },
        ],
    );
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
    assert_eq!(game.runner.sessions.len(), 2);
    assert!(game.runner.replies.is_empty());
}

#[test]
fn events_are_marked_and_leave_tools_available_for_the_next_turn() {
    let reply = |tools, text, calls| Reply { tools, text, calls };
    let replies = vec![
        reply(ALL, "On my way.", &[("c1", "go_to_marker", "{}")]),
        reply(&[], "I'm here.", &[]),
        reply(&[], "Welcome home.", &[]),
        reply(ALL, "Sure.", &[]),
    ];
    let mut game = Game::new(talk(), replies);
    game.status(0, false);
    game.turn("g1", 1, "Go to the marker.");
    game.send(json!({"t": "result", "call": "c1", "status": "started"}));
    game.send(json!({
        "t": "event", "id": "g2", "gen": 1, "kind": "arrived_4",
        "call": "c1", "facts": {"safe": true}
    }));
    game.send(json!({
        "t": "event", "id": "g3", "gen": 1, "kind": "gate_open",
        "facts": {"hours": 3, "place": "home"}
    }));
    game.turn("g4", 2, "Follow me.");
    assert_eq!(
        game.runner.inputs,
        [
            r#"[context, not said by the user] {"health":100}"#,
            "Go to the marker.",
            r#"[event, not said by the user] arrived_4 {"safe":true} (call c1)"#,
            r#"[event, not said by the user] gate_open {"hours":3,"place":"home"}"#,
            r#"[context, not said by the user] {"health":100}"#,
            "Follow me.",
        ]
    );
    assert!(game.runner.replies.is_empty());
    assert_eq!(
        game.runner.sessions.len(),
        2,
        "events keep the session tools"
    );
}

#[test]
fn liquid_models_and_newer_games_are_refused() {
    let mut game = Game::new(Ready::liquid(), vec![]);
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

#[test]
fn a_runner_error_fails_one_turn_not_the_link() {
    let replies = vec![
        Reply {
            tools: ALL,
            text: "Hello.",
            calls: &[],
        },
        Reply {
            tools: ALL,
            text: "Hi, Sam.",
            calls: &[],
        },
    ];
    let mut game = Game::new(talk(), replies);
    game.status(0, false);
    game.turn("g1", 1, "Hi");
    // The runner refuses that response.create instead of answering it.
    let request = &game.runner.events[0]["response"]["metadata"]["boubou_request"];
    let error = json!({"type": "error", "error": {"message": "busy", "event_id": request}});
    (game.runner.events, game.runner.active) = Default::default();
    game.link.runner_event(&error, game.now);
    assert!(
        game.link
            .out
            .log
            .back()
            .unwrap()
            .contains("rejected response.create for the player reply")
    );
    assert_eq!(game.says(), ["Say that again?"]);
    game.step(0);
    game.step(0);
    assert_eq!(game.runner.readings, ["Say that again?"]);
    assert_eq!(game.runner.played, [vec![1, -2]]);
    assert!(game.link.session().is_some());
    game.turn("g2", 2, "Hello?");
    game.step(100);
    assert_eq!(game.says(), ["Say that again?", "Hi, Sam."]);
}

#[test]
fn a_runner_error_for_a_cancelled_reply_says_nothing() {
    let reply = Reply {
        tools: ALL,
        text: "Hello.",
        calls: &[],
    };
    let mut game = Game::new(talk(), vec![reply]);
    game.status(0, false);
    game.turn("g1", 1, "Hi");
    // The player holds the key, which cancels the reply, before the runner refuses it.
    let request = &game.runner.events[0]["response"]["metadata"]["boubou_request"];
    let error = json!({"type": "error", "error": {"message": "busy", "event_id": request}});
    (game.runner.events, game.runner.active) = Default::default();
    game.link.speech(game.now);
    game.runner.take(&mut game.link);
    game.link.runner_event(&error, game.now);
    assert_eq!(game.says(), Vec::<String>::new());
    game.step(0);
    assert!(game.runner.readings.is_empty());
}

#[test]
fn a_reply_cancelled_before_the_runner_reports_it_is_cancelled_once() {
    let reply = |text| Reply {
        tools: ALL,
        text,
        calls: &[],
    };
    let mut game = Game::new(talk(), vec![reply("Once upon a time."), reply("Coming.")]);
    game.status(0, false);
    game.turn("g1", 1, "Tell me a story.");
    // The next turn comes before the runner's response.created for the first reply.
    game.append(json!({"t": "turn", "id": "g2", "gen": 2, "input": "Follow me.", "state": {}, "offered": ALL}));
    game.link.read(&game.file, game.now);
    game.link.tick(game.now);
    game.runner.take(&mut game.link);
    assert_eq!(game.runner.responses, 1, "wait for response.done");
    game.step(0);
    game.step(0);
    assert_eq!(game.says(), ["Coming."]);
}

fn second_refusal_awaiting_receipt() -> Game {
    let give = &[("c1", "give_item", r#"{"item":"axe"}"#)];
    let again = &[("c2", "give_item", r#"{"item":"axe"}"#)];
    let replies = vec![
        Reply {
            tools: ALL,
            text: "",
            calls: give,
        },
        Reply {
            tools: ALL,
            text: "",
            calls: again,
        },
    ];
    let mut game = Game::new(talk(), replies);
    game.status(0, false);
    game.turn("g1", 1, "Give me the axe.");
    assert!(
        game.runner.events[0]["response"]["metadata"]
            .get("boubou_correction")
            .is_none()
    );
    game.step(100);
    game.send(
        json!({"t": "result", "call": "c1", "status": "refused", "reason": "She has no axe."}),
    );
    assert_eq!(
        game.runner.events[0]["response"]["metadata"]["boubou_correction"],
        "1"
    );
    game.step(100);
    game.append(
        json!({"t": "result", "call": "c2", "status": "refused", "reason": "She has no axe."}),
    );
    game.link.read(&game.file, game.now);
    game.link.tick(game.now);
    game.runner.take(&mut game.link);
    assert_eq!(game.says(), ["I can't do that right now."]);
    assert!(
        game.runner.readings.is_empty(),
        "wait for the result receipt"
    );
    game
}

#[test]
fn a_second_refusal_ends_the_turn_with_a_refused_line() {
    let mut game = second_refusal_awaiting_receipt();
    game.step(0);
    game.step(0);
    assert_eq!(game.runner.readings, ["I can't do that right now."]);
    assert_eq!(game.runner.played, [vec![1, -2]]);
    assert_eq!(game.runner.responses, 2);
    let outputs = [
        ("c1", "refused: She has no axe."),
        ("c2", "refused: She has no axe."),
    ];
    assert_eq!(
        game.runner.outputs,
        outputs.map(|(c, o)| (c.to_owned(), o.to_owned()))
    );
}

#[test]
fn a_reading_waiting_for_a_result_receipt_can_be_interrupted_or_abandoned() {
    for stop in ["hold", "generation", "missing"] {
        let mut game = second_refusal_awaiting_receipt();
        match stop {
            "hold" => {
                game.link.speech(game.now);
                game.link.spoken(game.now);
                game.step(2_001);
            }
            "generation" => game.before_events(json!({"t":"cancel","gen":2})),
            _ => {
                game.runner.events.clear();
                game.ask("a");
                for _ in 0..10 {
                    game.status(1, false);
                    game.step(1_000);
                }
                assert!(game.link.session().is_none());
            }
        }
        game.step(0);
        assert_eq!(game.runner.responses, 2);
        assert!(game.runner.readings.is_empty() && game.runner.played.is_empty());
    }
}

#[test]
fn each_fallback_rotates_once_and_only_its_audio_reaches_the_player() {
    let mut hello = vectors("valid.json")[0].clone();
    let lines = [
        "  Again? Ça va.\n",
        "No.",
        "What?",
        "Can't.",
        "  Again? Ça va.\n",
    ];
    hello["fallback"] = json!({"no_answer": [lines[0], lines[2]], "refused": [lines[1], lines[3]]});
    let mut game = Game::with_hello(talk(), vec![], hello);
    for (i, line) in lines.iter().enumerate() {
        let turn = format!("g{}", i + 1);
        let generation = (i + 1) as u64;
        if i % 2 == 0 {
            game.runner.replies.push_back(Reply {
                tools: ALL,
                ..text_reply("Partial.")
            });
            game.turn(&turn, generation, "Hello?");
            game.runner.events.back_mut().unwrap()["response"]["status"] = json!("failed");
        } else {
            for calls in [&[("a", "missing", "{}")], &[("b", "missing", "{}")]] {
                game.runner.replies.push_back(Reply {
                    tools: ALL,
                    text: "",
                    calls,
                });
            }
            game.turn(&turn, generation, "Try it.");
            game.step(0);
        }
        game.step(0);
        let say = game.mail().pop().unwrap();
        assert_eq!(say["turn"], turn);
        assert_eq!(say["gen"], generation);
        assert_eq!(say["text"], *line);
        assert_eq!(say["final"], true);
        let stale = game.runner.events.clone();
        game.link
            .runner_event(&game.runner.events.pop_front().unwrap(), game.now);
        let id = game.runner.active.as_ref().unwrap();
        for kind in [
            "response.output_audio_transcript.delta",
            "response.output_text.delta",
            "response.function_call_arguments.done",
        ] {
            let extra = json!({"type":kind,"response_id":id,"delta":"Discard.",
                "call_id":"c","name":"follow","arguments":"{}"});
            game.link.runner_event(&extra, game.now);
        }
        game.step(0);
        for event in stale {
            assert!(game.link.runner_event(&event, game.now).is_none());
        }
        assert_eq!(game.mail().pop().unwrap(), say);
    }
    assert_eq!(game.runner.readings, lines);
    assert_eq!(game.runner.played, vec![vec![1, -2]; lines.len()]);
    assert_eq!(game.runner.responses, 7);
    assert_eq!(game.runner.outputs.len(), 4);
    assert!(game.runner.asides.is_empty());
}

/// The link has chosen the final subtitle, just before sending it to the voice.
fn failed_turn() -> Game {
    let mut game = Game::new(talk(), vec![text_reply("Partial.")]);
    game.send(json!({"t":"turn","id":"g1","gen":1,"input":"Hi","state":{},"offered":[]}));
    game.runner.events.back_mut().unwrap()["response"]["status"] = json!("failed");
    game.runner.deliver(&mut game.link, game.now);
    game.link.tick(game.now);
    assert_eq!(game.link.out.runner.last().unwrap()["type"], SPEAK);
    game
}

fn reading() -> Game {
    let mut game = failed_turn();
    game.runner.take(&mut game.link);
    assert_eq!(game.runner.readings, ["Say that again?"]);
    game
}

#[test]
fn a_later_failure_without_audio_does_not_cut_off_the_previous_reading() {
    let mut game = reading();
    game.link.out.silence = false;
    game.step(0);
    assert_eq!(game.runner.played, [vec![1, -2]]);
    // The device is still playing the first line when another reply fails.
    game.runner.replies.push_back(text_reply(""));
    game.send(json!({"t":"turn","id":"g2","gen":2,"input":"Hi","state":{},"offered":[]}));
    // The turn itself stops playback; the failure must not do so again.
    assert!(std::mem::take(&mut game.link.out.silence));
    game.runner.events.back_mut().unwrap()["response"]["status"] = json!("failed");
    game.step(0);
    assert!(!game.link.out.silence);
    assert_eq!(game.runner.readings.len(), 2);
    notes(&mut game);
    // The second synthesis fails before its first sample.
    game.runner.events.remove(1);
    game.runner.events.back_mut().unwrap()["response"]["status"] = json!("failed");
    game.step(0);
    assert!(!game.link.out.silence);
    assert_eq!(game.runner.played, [vec![1, -2]]);
    assert_eq!(game.says().len(), 2);
    assert_eq!(notes(&mut game), [LOST]);
}

#[test]
fn a_cancel_terminal_can_confirm_a_stalled_reply_before_its_create_receipt() {
    let mut game = Game::new(talk(), vec![FOLLOW_CALL, text_reply("23")]);
    game.turn("g1", 1, "Follow me.");
    let late = game.runner.events.clone();
    game.runner.events.clear();
    for _ in 0..30 {
        game.status(1, false);
        game.step(1_000);
    }
    assert_eq!(game.runner.cancels, 1);
    let mut end = game.runner.events.pop_front().unwrap();
    let request = &late[0]["response"]["metadata"];
    end["response"]["metadata"] = json!({"boubou_request":"other"});
    game.link.runner_event(&end, game.now);
    game.ask("a");
    assert!(game.runner.readings.is_empty() && game.runner.asides.is_empty());
    end["response"]["metadata"] = request.clone();
    game.link.runner_event(&end, game.now);
    game.step(0);
    assert_eq!(game.runner.readings, ["Say that again?"]);
    for event in late {
        assert!(game.link.runner_event(&event, game.now).is_none());
    }
    game.step(0);
    game.step(0);
    assert_eq!(game.runner.played, [vec![1, -2]]);
    assert_eq!(game.says(), game.runner.readings);
    assert!(game.mail().iter().all(|message| message["t"] != "act"));
    assert_eq!(
        game.answers(),
        [json!({"id":"a","status":"done","text":"23"})]
    );
}

#[test]
fn matching_terminal_failures_without_create_receipts_release_a_waiting_ask() {
    let mut game = Game::new(talk(), vec![text_reply("Discard."), text_reply("23")]);
    game.send(json!({"t":"turn","id":"g1","gen":1,"input":"Hi","state":{},"offered":[]}));
    game.before_events(ask("a"));
    // Drop response.created for both the failed reply and the failed reading.
    for _ in 0..2 {
        let mut end = game.runner.events.pop_back().unwrap();
        game.runner.events.clear();
        end["response"]["status"] = json!("failed");
        game.runner.events.push_back(end);
        game.step(0);
    }
    game.step(0);
    assert_eq!(game.runner.readings, ["Say that again?"]);
    assert!(game.runner.played.is_empty());
    assert_eq!(game.says(), game.runner.readings);
    assert_eq!(
        game.answers(),
        [json!({"id":"a","status":"done","text":"23"})]
    );
}

#[test]
fn a_failed_reading_keeps_the_subtitle_and_releases_waiting_work_once() {
    for status in ["failed", "cancelled", "rejected", "timeout"] {
        let mut game = reading();
        let say = game.mail().pop().unwrap();
        let created = game.runner.events.pop_front().unwrap();
        let audio = game.runner.events.pop_front().unwrap();
        let mut end = game.runner.events.pop_front().unwrap();
        game.runner
            .replies
            .extend([text_reply("Welcome."), text_reply("23")]);
        if status != "rejected" {
            game.link.runner_event(&created, game.now);
            assert_eq!(game.link.runner_event(&audio, game.now), Some(vec![1, -2]));
        }
        if status == "timeout" {
            for _ in 0..29 {
                game.status(1, false);
                game.step(1_000);
            }
            // Neither empty nor truncated PCM can keep a stalled reading alive.
            for delta in ["", "AA==", "AAAB"] {
                let mut invalid = audio.clone();
                invalid["delta"] = json!(delta);
                assert!(game.link.runner_event(&invalid, game.now).is_none());
            }
        }
        game.before_events(ask("a"));
        game.before_events(json!({"t":"event","id":"g2","gen":1,"kind":"arrival","facts":{}}));
        assert_eq!(game.runner.responses, 1);
        game.link.out.silence = false;
        if status == "timeout" {
            game.now += Duration::from_secs(1);
            assert!(game.link.runner_event(&audio, game.now).is_none());
            game.runner.take(&mut game.link);
            assert_eq!(game.runner.cancels, 1);
            game.link.tick(game.now);
            assert!(game.link.out.runner.is_empty(), "wait for cancellation");
        } else {
            game.runner.active = None;
            end["response"]["status"] = json!(status);
            if status == "rejected" {
                end = json!({"type":"error","error":{"message":"Private failure.",
                    "event_id":created["response"]["metadata"]["boubou_request"]}});
            }
            game.link.runner_event(&end, game.now);
        }
        assert_eq!(game.link.out.silence, status != "rejected");
        for _ in 0..3 {
            game.step(0);
            assert!(game.link.runner_event(&audio, game.now).is_none());
        }
        assert!(game.mail().contains(&say));
        assert_eq!(game.says(), ["Say that again?", "Welcome."]);
        assert_eq!(
            game.answers(),
            [json!({"id":"a","status":"done","text":"23"})]
        );
        assert_eq!(game.runner.readings.len(), 1);
        assert_eq!(game.runner.responses, 3);
        assert!(game.runner.played.is_empty());
        assert!(
            game.link
                .out
                .log
                .iter()
                .all(|l| !l.contains("Private failure."))
        );
    }
}

#[test]
fn a_new_hold_generation_or_epoch_stops_a_reading_and_drops_late_pcm() {
    for stop in ["hold", "cancel", "epoch"] {
        let mut game = reading();
        let stale = game.runner.events.clone();
        if stop != "cancel" {
            game.link.runner_event(&stale[0], game.now);
            assert_eq!(
                game.link.runner_event(&stale[1], game.now),
                Some(vec![1, -2])
            );
        }
        game.before_events(ask("a"));
        game.link.out.silence = false;
        match stop {
            "hold" => game.link.speech(game.now),
            "cancel" => game.before_events(json!({"t":"cancel","gen":2})),
            _ => {
                game.runner.restart();
                let mut hello = vectors("valid.json")[0].clone();
                hello["e"] = json!("p8d2w6mf");
                game.file = format!("{hello}\n");
                game.step(0);
            }
        }
        assert!(game.link.out.silence);
        game.runner.take(&mut game.link);
        game.step(0);
        for event in stale {
            assert!(game.link.runner_event(&event, game.now).is_none());
        }
        assert_eq!(game.runner.cancels, u32::from(stop != "epoch"));
        if stop != "epoch" {
            assert_eq!(game.answers(), [json!({"id":"a","status":"cancelled"})]);
        }
        assert_eq!(game.runner.readings.len(), 1);
        assert!(game.runner.played.is_empty());
    }
}

#[test]
fn held_speech_keeps_its_transcript_when_the_reply_stalls() {
    let mut game = Game::new(talk(), vec![text_reply("Unsent"), text_reply("23")]);
    game.link.speech(game.now);
    game.runner.take(&mut game.link);
    let item = game.runner.speech_started();
    game.link.spoken(game.now);
    game.runner.hear(&item, "Hello?");
    game.step(0);
    let created = game.runner.events.pop_front().unwrap();
    assert_eq!(created["type"], "response.created");
    game.link.runner_event(&created, game.now);
    game.runner.events.clear();
    for _ in 0..31 {
        game.status(0, false);
        game.step(1_000);
    }
    assert_eq!(game.runner.cancels, 1);
    assert_eq!(game.runner.readings, ["Say that again?"]);
    game.before_events(ask("a"));
    game.step(0);
    game.step(0);
    let say = game.mail().into_iter().find(|m| m["t"] == "say").unwrap();
    assert_eq!(
        (say["turn"].as_str(), say["gen"].as_u64()),
        (Some("b1"), Some(0))
    );
    assert_eq!(say["heard"], "Hello?");
    assert_eq!(say["text"], game.runner.readings[0]);
    assert_eq!(game.runner.played, [vec![1, -2]]);
    assert_eq!(game.runner.responses, 2);
    assert_eq!(
        game.answers(),
        [json!({"id":"a","status":"done","text":"23"})]
    );
}

#[test]
fn a_voice_detection_without_a_transcript_or_reply_stays_silent() {
    let mut game = Game::new(talk(), vec![text_reply("23")]);
    game.link.speech(game.now);
    game.runner.take(&mut game.link);
    // Both runners can discard a segment after just this one event.
    game.runner.speech_started();
    game.runner.deliver(&mut game.link, game.now);
    game.link.spoken(game.now);
    for _ in 0..32 {
        game.status(0, false);
        game.step(1_000);
    }
    assert!(game.runner.readings.is_empty() && game.runner.played.is_empty());
    assert!(game.says().is_empty());
    game.ask("a");
    game.step(0);
    assert_eq!(
        game.answers(),
        [json!({"id":"a","status":"done","text":"23"})]
    );
}

#[test]
fn a_turn_waits_for_the_result_of_an_action() {
    let replies = vec![
        Reply {
            tools: ALL,
            text: "Coming.",
            calls: &[("c1", "follow", "{}")],
        },
        Reply {
            tools: ALL,
            text: "Fine, I'll stay.",
            calls: &[],
        },
    ];
    let mut game = Game::new(talk(), replies);
    game.status(0, false);
    game.turn("g1", 1, "Follow me.");
    game.step(100);
    game.turn("g2", 2, "No, wait here.");
    assert_eq!(
        game.runner.replies.len(),
        1,
        "no response while c1 waits for its result"
    );
    game.send(json!({"t": "result", "call": "c1", "status": "cancelled", "reason": "The player gave a new order."}));
    game.step(100);
    assert_eq!(game.says(), ["Coming.", "Fine, I'll stay."]);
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
    let mut game = Game::new(talk(), replies);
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
    let mut game = Game::new(talk(), vec![]);
    game.status(0, false);
    game.step(5_000);
    assert!(game.link.session().is_some());
    game.step(1);
    assert!(game.link.session().is_none() && game.link.out.silence);
    assert_eq!(game.link.file(game.now), "[]\n");
}

#[test]
fn a_closed_epoch_does_not_open_again_from_its_hello() {
    let mut game = Game::new(talk(), vec![]);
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
    let mut game = Game::new(talk(), vec![]);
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
fn a_reply_that_stops_or_never_comes_fails_its_turn() {
    let reply = |text| Reply {
        tools: ALL,
        text,
        calls: &[],
    };
    let mut game = Game::new(talk(), vec![reply("Hi."), reply("Hello.")]);
    let wait = |game: &mut Game| {
        for _ in 0..8 {
            game.status(1, false);
            game.step(4_000);
        }
        game.status(1, false);
    };
    game.status(0, false);
    game.turn("g1", 1, "Hello?");
    // The runner starts the first reply and stops after its first words.
    game.runner.events.truncate(2);
    wait(&mut game);
    assert_eq!(game.runner.readings, ["Say that again?"]);
    game.turn("g2", 2, "Still there?");
    // It never starts the second.
    game.runner.events.clear();
    wait(&mut game);
    assert_eq!(game.says(), ["Say that again?", "Say that again?"]);
    // The second response never acquired an ID. Do not speak over unconfirmed work.
    assert_eq!(game.runner.readings.len(), 1);
    assert_eq!(game.runner.played, [vec![1, -2]]);
}

#[test]
fn quiet_time_never_starts_a_request() {
    let mut game = Game::new(
        talk(),
        vec![Reply {
            tools: ALL,
            text: "Hi.",
            calls: &[],
        }],
    );
    game.turn("g1", 1, "Hi.");
    for _ in 0..21 {
        game.status(1, false);
        game.step(1_000);
    }
    assert_eq!(game.runner.responses, 1);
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

#[test]
fn a_new_load_keeps_no_turn_of_the_last() {
    let reply = Reply {
        tools: ALL,
        text: "Hi.",
        calls: &[],
    };
    let mut game = Game::new(talk(), vec![reply]);
    game.status(0, false);
    game.turn("g1", 1, "I like tea.");
    game.step(100);
    // The player loads a save: a new epoch empties the file and starts with its hello.
    let mut hello = vectors("valid.json")[0].clone();
    hello["e"] = json!("p8d2w6mf");
    let report = json!({"v": 1, "e": "p8d2w6mf", "s": 2, "t": "report", "note": "Odd.", "turns": [], "mods": [], "log": "game.log"});
    game.file = format!("{hello}\n{report}\n");
    game.step(0);
    let report = game.link.out.report.take().expect("a report");
    let bundle = game.link.bundle(&report, &std::env::temp_dir());
    assert!(!bundle.contains("I like tea."), "{bundle}");
}

#[test]
fn a_restart_counts_the_lines_already_read_as_handled() {
    let mut game = Game::new(talk(), vec![]);
    let turn = json!({"v": 1, "e": "k3h9x0qa", "s": 2, "t": "turn", "id": "g1", "gen": 1, "input": "Hi", "state": {}, "offered": []});
    game.file += &format!("{turn}\n");
    // BouBou starts again: it answers the hello and leaves the turn, which it may have answered.
    game.link = Link::new("q5n1c8vy".into(), talk());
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
        link: Link::new("q5n1c8vy".into(), talk()),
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
            json!({"v":1,"e":"k3h9x0qa","s":1,"t":"welcome","b":"q5n1c8vy",
                "boubou":env!("CARGO_PKG_VERSION"),"voice":true,"text":true,"tier":"T3","model":"qwen3.5-9b"}),
            json!({"v":1,"e":"k3h9x0qa","s":2,"t":"status","b":"q5n1c8vy","ack":2,"mode":"idle"}),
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
        assert!(Message::parse_for(game.file.lines().last().unwrap(), 1).is_ok());
    }
    let malformed = r#"{"e":"k3h9x0qa","s":20,"v":1,"t":"report","note":"Old diagnostic"}"#;
    assert!(Message::parse_for(malformed, 1).is_err());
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
    assert!(epoch.tools.is_empty() && epoch.next.is_empty() && epoch.calls.is_empty());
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
            json!({"v":1,"e":"k3h9x0qa","s":3,"t":"status","b":"q5n1c8vy","ack":20,"mode":"idle"}),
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
        (old_ask["v"], old_ask["e"], old_ask["s"]) = (json!(1), hello["e"].clone(), json!(2));
        let snapshot = format!("{hello}\n{old_ask}\n");
        let mut link = Link::new("q5n1c8vy".into(), talk());
        assert_eq!(link.read(&snapshot, start), [1]);
        assert!(link.session().is_none());
        link.heartbeat(false, false);
        let initial = link.file(published);
        let mut now = published;
        if expire {
            let last_status = json!({"v":1,"e":"k3h9x0qa","s":3,"t":"status","ack":2,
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
                 "audio":{"input":{"turn_detection":{"type":"server_vad","interrupt_response":false,
                 "create_response":false,"silence_duration_ms":30000}}}})
            ]
        );
        let mut fresh_ask = ask("fresh");
        (fresh_ask["v"], fresh_ask["e"], fresh_ask["s"]) = (json!(1), hello["e"].clone(), json!(2));
        assert_eq!(link.read(&format!("{fresh_ask}\n"), now), [2]);
        link.tick(now);
        runner.exchange(&mut link, now);
        runner.deliver(&mut link, now);
        let answered = link.file(now);
        let mail: Vec<Value> = serde_json::from_str(&answered).unwrap();
        assert_eq!(mail.len(), 2);
        assert_eq!(
            mail[1],
            json!({"v":1,"e":"p8d2w6mf","s":2,"t":"answer","id":"fresh",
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
    let status = json!({"v":1,"e":"k3h9x0qa","s":2,"t":"status","ack":0,"gen":0,
        "paused":false,"state":{},"offered":[]});
    let mut link = Link::new("q5n1c8vy".into(), talk());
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

    let mut link = Link::new("q5n1c8vy".into(), talk());
    let malformed = json!({"v":1,"e":"k3h9x0qa","s":7,"t":"turn"});
    assert!(Message::parse_for(&malformed.to_string(), 1).is_err());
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
    let status = json!({"v":1,"e":"k3h9x0qa","s":2,"t":"status","ack":0,"gen":0,
        "paused":false,"state":{},"offered":[]});
    let private = "synthetic private report note";
    let report = json!({"v":1,"e":"k3h9x0qa","s":7,"t":"report","note":private,"turns":true});
    assert!(Message::parse_for(&report.to_string(), 1).is_err());

    for invalid in [
        r#"{"t":"hello","e":"k3h9x0qa","v":1,"s":1,"tools":true}"#,
        r#"{"e":"k3h9x0qa","v":1,"s":1,"t":"hello","fallback":"bad"}"#,
        "bad wire",
    ] {
        let mut link = Link::new("q5n1c8vy".into(), talk());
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
    let other = json!({"v":1,"e":"p8d2w6mf","s":20,"t":"cancel","gen":1});
    let unreadable = json!({"v":1,"e":"k3h9x0qa","s":"21","t":"cancel","gen":1});
    let snapshot = format!("{other}\n{unreadable}\n{hello}\n{hello}\n");
    let mut link = Link::new("q5n1c8vy".into(), talk());
    assert!(link.read("bad wire\n", now).is_empty());
    assert!(link.read(&format!("{snapshot}{{"), now).is_empty());
    assert_eq!(link.read(&snapshot, now), [1]);
    assert!(link.read(&snapshot, now).is_empty());
    let mut runner = Runner::default();
    runner.exchange(&mut link, now);
    assert_eq!(link.session(), Some("k3h9x0qa"));
    assert_eq!(runner.sessions.len(), 1);
    assert_eq!(runner.sessions[0]["instructions"], hello["instructions"]);
    assert_eq!(runner.sessions[0]["audio"]["output"]["voice"], "af_heart");
}

#[test]
fn the_shipped_mailboxes_are_under_home_and_given_game_folders_follow() {
    let home = dirs::home_dir().unwrap();
    assert_eq!(
        folders(vec!["one".into(), "two".into()]),
        [
            home.join("Zomboid/mod_storage/someone"),
            home.join("Zomboid/Lua/Someone"),
            "one/mod_storage/someone".into(),
            "one/Lua/Someone".into(),
            "one".into(),
            "two/mod_storage/someone".into(),
            "two/Lua/Someone".into(),
            "two".into(),
        ]
    );
}

#[test]
fn a_folder_given_in_several_ways_is_listed_once() {
    let home = dirs::home_dir().unwrap();
    let given = ["one", "one", "one/Lua/Someone"].map(PathBuf::from);
    let given = given.into_iter().chain([home.join("Zomboid/Lua/Someone")]);
    assert_eq!(
        folders(given.collect()),
        [
            home.join("Zomboid/mod_storage/someone"),
            home.join("Zomboid/Lua/Someone"),
            "one/mod_storage/someone".into(),
            "one/Lua/Someone".into(),
            "one".into(),
            "one/Lua/Someone/mod_storage/someone".into(),
            "one/Lua/Someone/Lua/Someone".into(),
            home.join("Zomboid/Lua/Someone/mod_storage/someone"),
            home.join("Zomboid/Lua/Someone/Lua/Someone"),
        ]
    );
}

#[test]
fn a_shipped_folder_has_its_own_mailboxes_and_a_given_one_has_them_all() {
    let shipped = r#"[
        {"folder": "~/Orchard", "mailboxes": ["shared", "basket"]},
        {"folder": "~/Harbor", "mailboxes": ["anchor", "shared"]}
    ]"#;
    let places = |home| places(shipped, home, vec!["given".into()]);
    let given = ["given/shared", "given/basket", "given/anchor", "given"].map(PathBuf::from);
    let all = places(Some("/home".into()));
    assert_eq!(
        all[..4],
        [
            "/home/Orchard/shared",
            "/home/Orchard/basket",
            "/home/Harbor/anchor",
            "/home/Harbor/shared",
        ]
        .map(PathBuf::from)
    );
    assert_eq!(all[4..], given);
    // Without a home folder, the given ones still have every path.
    assert_eq!(places(None), given);
}

#[test]
fn a_speech_turn_cancels_the_reply_and_answers_with_what_was_heard() {
    let reply = |tools, text, calls| Reply { tools, text, calls };
    let replies = vec![
        reply(ALL, "Let me think about that one.", &[]),
        reply(
            ALL,
            "Here.",
            &[("c1", "give_item", r#"{"item":"bandage"}"#)],
        ),
        reply(&[], "Take care with it.", &[]),
    ];
    let mut game = Game::new(talk(), replies);
    game.send(json!({"t": "status", "ack": 0, "gen": 0, "paused": false, "state": {"bag": "bandage"}, "offered": ALL}));
    game.turn("g1", 1, "Tell me a story.");
    game.link.heartbeat(false, true);
    assert_eq!(game.mail().last().unwrap()["mode"], "listening");
    game.speak(Some("Give me a bandage."));
    assert_eq!(
        game.runner.inputs.last().unwrap(),
        r#"[context, not said by the user] {"bag":"bandage"}"#
    );
    let mail = game.mail();
    let act = mail.iter().find(|m| m["t"] == "act").expect("an act");
    assert_eq!(
        (&act["turn"], &act["name"]),
        (&json!("b1"), &json!("give_item"))
    );
    game.send(json!({"t": "result", "call": "c1", "status": "done"}));
    game.step(0);
    let mail = game.mail();
    let says: Vec<_> = mail.iter().filter(|m| m["t"] == "say").collect();
    assert!(says.iter().all(|say| say["turn"] == "b1"), "{says:?}");
    assert!(says.iter().all(|say| say["heard"] == "Give me a bandage."));
    assert_eq!(game.says(), ["Take care with it."]);
}

#[test]
fn a_hold_with_nothing_heard_leaves_the_next_turns_their_replies() {
    let reply = |text| Reply {
        tools: ALL,
        text,
        calls: &[],
    };
    let mut game = Game::new(talk(), vec![reply("Coming."), reply("Hi.")]);
    game.status(0, false);
    // A tap, then speech, then a typed line: each answer goes to its own turn.
    game.speak(None);
    game.speak(Some("Follow me."));
    game.step(2_100);
    game.status(0, false);
    game.turn("g1", 1, "Hello.");
    game.step(0);
    let mail = game.mail();
    let says: Vec<_> = mail.iter().filter(|m| m["t"] == "say").collect();
    let last = |turn: &str| says.iter().rev().find(|say| say["turn"] == turn).cloned();
    assert!(last("b1").is_none(), "{says:?}");
    let b2 = last("b2").expect("b2 answered");
    assert_eq!(
        (&b2["text"], &b2["heard"]),
        (&json!("Coming."), &json!("Follow me."))
    );
    assert_eq!(last("g1").expect("g1 answered")["text"], "Hi.");
    assert!(game.runner.readings.is_empty() && game.runner.played.is_empty());
}

#[test]
fn a_spoken_answer_the_player_moved_on_from_is_cancelled() {
    let reply = |text| Reply {
        tools: ALL,
        text,
        calls: &[],
    };
    for stale in [FOLLOW_CALL, reply("Following.")] {
        let mut game = Game::new(talk(), vec![stale, reply("Stopping.")]);
        game.status(0, false);
        game.link.speech(game.now);
        game.runner.take(&mut game.link);
        let item = game.runner.speech_started();
        game.runner.deliver(&mut game.link, game.now);
        game.link.spoken(game.now);
        game.runner.hear(&item, "Follow me.");
        game.step(0);
        // The player types before the runner's pending answer is delivered.
        game.before_events(
            json!({"t":"turn","id":"g1","gen":1,"input":"Stop.","state":{},"offered":ALL}),
        );
        game.step(0);
        game.step(0);
        let mail = game.mail();
        assert!(
            mail.iter()
                .all(|m| m["t"] != "act" && (m["t"] != "say" || m["turn"] == "g1")),
            "{mail:?}"
        );
        assert_eq!(game.says(), ["Stopping."]);
    }
}

#[test]
fn rereading_an_older_hello_repeats_nothing() {
    let mut game = Game::new(talk(), vec![]);
    game.link = Link::new("q5n1c8vy".into(), talk());
    // The game starts again with a new epoch.
    let mut hello = vectors("valid.json")[0].clone();
    hello["e"] = json!("p8d2w6mf");
    game.file += &format!("{hello}\n");
    game.step(0);
    assert_eq!(game.link.session(), Some("p8d2w6mf"));
    // Rereading the old hello must not restart this epoch or repeat its request.
    let mut ask = ask("a");
    (ask["v"], ask["s"], ask["e"]) = (json!(1), json!(2), hello["e"].clone());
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
fn a_rejected_private_hold_cannot_become_an_automatic_reply() {
    let mut game = Game::new(talk(), vec![]);
    game.link.speech(game.now);
    game.runner.exchange(&mut game.link, game.now);
    let id = game.runner.hold.as_deref().unwrap();
    let rejected = json!({"type":"error","error":{"event_id":id}});
    game.link.runner_event(&rejected, game.now);
    assert!(game.link.session().is_none());
    assert!(game.mail().is_empty());
    assert_eq!(game.runner.responses, 0);
}

#[test]
fn late_audio_cannot_borrow_a_new_hold_or_its_actions() {
    for version in [1, 2] {
        let example = vectors("v2.json");
        let mut game = if version == 2 {
            let mut game = v2_pending(&example, vec![V2_CALL]);
            game.step(0);
            game
        } else {
            Game::new(talk(), vec![FOLLOW_CALL])
        };
        let mut status = example["offer"].clone();
        status["gen"] = json!(3);
        status["offered"] = json!([]);
        game.send(status.clone());
        game.link.speech(game.now);
        game.runner.exchange(&mut game.link, game.now);
        let first = game.runner.hold.clone().unwrap();
        game.link.spoken(game.now);

        // VAD is still draining the first recording when a silent tap gets new permissions.
        status["offered"] = if version == 2 {
            json!(["follow"])
        } else {
            json!(ALL)
        };
        game.send(status);
        game.link.speech(game.now);
        game.runner.exchange(&mut game.link, game.now);
        assert_ne!(game.runner.hold.as_ref(), Some(&first));
        game.link.spoken(game.now);
        for (id, marker) in [("first", json!(first)), ("unknown", Value::Null)] {
            game.runner
                .events
                .push_back(json!({"type":"input_audio_buffer.speech_started",
                "item_id":id, "boubou_hold":marker}));
            game.runner.hear(id, "Follow me.");
        }
        game.step(0);
        assert_eq!(game.runner.responses, 0);
        // Even an automatic response from the old session has no matching request.
        for e in [
            json!({"type":"response.created","response":{"id":"old"}}),
            json!({"type":"response.function_call_arguments.done","response_id":"old","call_id":"old","name":"follow","arguments":"{}"}),
            json!({"type":"response.done","response":{"id":"old","status":"completed"}}),
        ] {
            assert!(game.link.runner_event(&e, game.now).is_none());
        }
        game.step(0);
        assert!(
            game.mail()
                .iter()
                .all(|m| m["t"] != "say" && m["t"] != "act")
        );

        // The next valid hold can still use its own offers, but only once released.
        game.link.speech(game.now);
        game.runner.exchange(&mut game.link, game.now);
        let live = game.runner.speech_started();
        game.runner.hear(&live, "Follow me.");
        game.step(0);
        assert_eq!(game.runner.responses, 0);
        game.link.spoken(game.now);
        game.step(0);
        game.step(0);
        let mail = game.mail();
        let calls: Vec<_> = mail.iter().filter(|m| m["t"] == "act").collect();
        assert_eq!(calls.len(), 1, "{mail:?}");
        assert_eq!(calls[0]["turn"], "b3");
        assert_eq!(calls[0]["name"], "follow");
        assert_eq!(calls[0]["gen"], 3);
        assert!(
            mail.iter()
                .any(|m| m["t"] == "say" && m["turn"] == "b3" && m["heard"] == "Follow me.")
        );
    }
}

#[test]
fn a_tap_after_speech_cancels_the_answer_still_coming() {
    let reply = |text| Reply {
        tools: ALL,
        text,
        calls: &[],
    };
    let mut game = Game::new(talk(), vec![reply("Following you.")]);
    game.status(0, false);
    game.link.speech(game.now);
    game.runner.take(&mut game.link);
    let item = game.runner.speech_started();
    game.runner.deliver(&mut game.link, game.now);
    game.link.spoken(game.now);
    game.runner.hear(&item, "Follow me.");
    game.step(500);
    // A tap before the runner's answer to b1 starts.
    game.link.speech(game.now);
    let cancels = game
        .link
        .out
        .runner
        .iter()
        .filter(|e| e["type"] == "response.cancel")
        .count();
    assert_eq!(cancels, 1);
    game.runner.take(&mut game.link);
    game.link.spoken(game.now);
    game.step(500);
    game.step(0);
    assert!(
        game.mail().iter().all(|m| m["t"] != "say"),
        "{:?}",
        game.mail()
    );
}

#[test]
fn speech_with_no_words_leaves_the_next_turn_its_reply() {
    let reply = |text| Reply {
        tools: ALL,
        text,
        calls: &[],
    };
    let mut game = Game::new(talk(), vec![reply("Hi there.")]);
    game.status(0, false);
    game.link.speech(game.now);
    game.runner.take(&mut game.link);
    let item = game.runner.speech_started();
    game.runner.deliver(&mut game.link, game.now);
    game.link.spoken(game.now);
    // A cough: the runner transcribes nothing and answers nothing.
    game.runner.hear(&item, "");
    game.step(0);
    game.turn("g1", 1, "Hello.");
    game.step(0);
    assert_eq!(game.says(), ["Hi there."]);
    assert!(game.runner.readings.is_empty() && game.runner.played.is_empty());
}

#[cfg(target_os = "macos")]
fn desktop_request() -> (super::Game, Runner, Instant) {
    let root = TestMailbox::new();
    let mut live = super::Game::new(vec![root.folder("example")], Ready::waiting()).unwrap();
    let now = Instant::now();
    let examples = vectors("v2.json");
    let message = |name: &str| format!("{}\n", examples[name]);
    live.link.read(&message("hello"), now);
    live.link.file(now);
    live.link.read(&message("empty"), now);
    live.activate_text();
    let mut runner = Runner::default();
    runner.exchange(&mut live.link, now);
    assert!(runner.decision_model.is_none());
    let mail: Value = serde_json::from_str(&live.link.file(now)).unwrap();
    assert_eq!(mail[0]["decision_model"], "unavailable");
    live.linked = Some("k3h9x0qa".into());
    assert_eq!(live.assistance(), None, "no acknowledgement yet");
    live.link.read(&message("offer"), now);
    assert!(live.link.epoch.as_mut().unwrap().take_ready_status(now));
    assert_eq!(live.assistance(), Some(false));
    (live, runner, now)
}

#[cfg(target_os = "macos")]
#[test]
fn desktop_requires_a_fresh_acknowledgement_after_preparation() {
    let (mut live, mut runner, now) = desktop_request();
    let examples = vectors("v2.json");
    let boot = live.link.b.clone();
    live.link.read(&format!("{}\n", examples["turn"]), now);
    assert!(!live.configure_assistance(true));
    runner.replies.push_back(text_reply("Hello."));
    runner.exchange(&mut live.link, now);
    runner.deliver(&mut live.link, now);
    assert!(live.configure_assistance(true));
    assert!(!live.configure_assistance(true));
    runner.exchange(&mut live.link, now);
    let upgraded: Value = serde_json::from_str(&live.link.file(now)).unwrap();
    let welcome = &upgraded[0];
    assert_eq!(welcome["decision_model"], "enabled");
    assert_eq!(welcome["e"], examples["hello"]["e"]);
    assert_eq!(welcome["b"], boot);
    assert!(welcome["s"].as_u64().unwrap() > 2);
    assert!(runner.tools.is_empty());
    let mut status = examples["offer"].clone();
    status["s"] = json!(5);
    status["gen"] = json!(1);
    live.link.read(&format!("{status}\n"), now);
    let game = live.link.epoch.as_ref().unwrap().game.as_ref().unwrap();
    assert!(game.offered.is_empty(), "old status exposed tools");

    status["s"] = json!(6);
    status["ack"] = welcome["s"].clone();
    let mut turn = examples["turn"].clone();
    turn["s"] = json!(7);
    turn["gen"] = json!(2);
    turn["id"] = json!("g2");
    live.link.read(&format!("{status}\n{turn}\n"), now);
    assert!(live.link.epoch.as_mut().unwrap().take_ready_status(now));
    assert_eq!(live.assistance(), Some(true));
    runner.replies.push_back(V2_CALL);
    runner.exchange(&mut live.link, now);
    runner.deliver(&mut live.link, now);
    let mail: Value = serde_json::from_str(&live.link.file(now)).unwrap();
    assert!(
        mail.as_array()
            .unwrap()
            .iter()
            .any(|m| m["t"] == "act" && m["turn"] == "g2")
    );
}

#[cfg(target_os = "macos")]
#[test]
fn withdrawing_before_the_socket_write_skips_loading_entirely() {
    let (mut live, mut runner, now) = desktop_request();
    assert!(live.configure_assistance(true));
    live.withdraw_assistance();
    runner.exchange(&mut live.link, now);
    assert!(!live.assistance_pending());
    assert!(runner.decision_model.is_none());
}

#[cfg(target_os = "macos")]
#[test]
fn desktop_can_withdraw_a_pending_load_even_while_paused() {
    let (mut live, mut runner, now) = desktop_request();
    assert!(live.configure_assistance(true));
    runner.take(&mut live.link);
    let mut pause = vectors("v2.json")["offer"].clone();
    pause["s"] = json!(4);
    pause["paused"] = json!(true);
    live.link.read(&format!("{pause}\n"), now);
    live.withdraw_assistance();
    runner.exchange(&mut live.link, now);
    let mail: Value = serde_json::from_str(&live.link.file(now)).unwrap();
    assert!(
        mail.as_array()
            .unwrap()
            .iter()
            .all(|m| m["decision_model"] != "enabled")
    );
    assert!(live.configure_assistance(false));
    runner.exchange(&mut live.link, now);
    assert_eq!(runner.decision_model, Some(json!("disabled")));
}

#[cfg(target_os = "macos")]
#[test]
fn a_slow_optional_load_cannot_expire_the_chat_queued_behind_it() {
    let (mut live, mut runner, now) = desktop_request();
    assert!(live.configure_assistance(true));
    let id = live.link.out.runner[0]["event_id"].clone();
    let examples = vectors("v2.json");
    live.link.read(&format!("{}\n", examples["turn"]), now);
    runner.take(&mut live.link);
    runner.events.pop_front();
    runner.decision_model = None;
    let late = Instant::now() + ACK_LIMIT;
    let mut beat = examples["offer"].clone();
    beat["s"] = json!(5);
    live.link.read(&format!("{beat}\n"), late);
    live.link.runner_event(
        &json!({"type":"error","error":{"event_id":id,"code":"decision_model_unavailable"}}),
        late,
    );
    runner.replies.push_back(text_reply("Hello."));
    runner.exchange(&mut live.link, late);
    runner.deliver(&mut live.link, late);
    let answer = live.link.file(late);
    assert!(answer.contains("Hello."), "{answer}");
}

#[cfg(target_os = "macos")]
#[test]
fn desktop_promotes_only_live_text_sessions_after_the_runner_receipt() {
    for version in [1, 2] {
        let root = TestMailbox::new();
        let mut live = super::Game::new(vec![root.folder("example")], Ready::waiting()).unwrap();
        let now = Instant::now();
        let mut hello = vectors("valid.json")[0].clone();
        hello["v"] = json!(version);
        hello["tools"] = json!([]);
        live.link.read(&format!("{hello}\n"), now);
        let pending: Value = serde_json::from_str(&live.link.file(now)).unwrap();
        assert_eq!(pending[0]["error"]["code"], "not_ready");
        assert!(!live.eligible());
        let status = |s, ack, paused| {
            let mut status = app_status(s, ack, paused, &[]);
            status["v"] = json!(version);
            format!("{status}\n")
        };
        live.link.read(&status(2, 1, true), now);
        assert!(!live.eligible());
        live.link.read(&status(3, 1, false), now);
        assert!(live.eligible());
        live.activate_text();
        assert!(live.configuring());
        assert_eq!(live.link.file(now).trim(), "[]");
        let mut turn = vectors("valid.json")[8].clone();
        turn["s"] = json!(4);
        turn["v"] = json!(version);
        turn["offered"] = json!([]);
        assert_eq!(live.link.read(&format!("{turn}\n"), now), [4]);
        live.link.runner_event(
            &json!({"type":"session.updated","session":{"id":"fresh"}}),
            now,
        );
        live.link.read(&status(5, 1, true), now);
        assert_eq!(live.link.file(now).trim(), "[]");
        assert!(live.configuring());
        live.link.read(&status(6, 1, false), now);
        let ready: Value = serde_json::from_str(&live.link.file(now)).unwrap();
        assert_eq!(ready[0]["e"], pending[0]["e"]);
        assert_eq!(ready[0]["b"], pending[0]["b"]);
        assert_eq!(ready[0]["s"], 2);
        assert_eq!(ready[0]["text"], true);
        assert_eq!(ready[0]["voice"], false);
        assert_eq!(ready[0].get("decision_model").is_some(), version == 2);
        assert!(live.link.epoch.as_ref().unwrap().next.is_empty());
        live.linked = Some("k3h9x0qa".into());
        assert!(live.connected_app().is_none());
        live.link.read(&status(7, 2, false), now);
        assert!(live.link.epoch.as_mut().unwrap().take_ready_status(now));
        assert_eq!(live.connected_app(), Some("example"));
        assert_eq!(live.assistance(), None);
        assert!(!live.configure_assistance(true));
        // A later tool list change also gets a session.updated. It must not repeat the welcome.
        live.link.epoch.as_mut().unwrap().write(
            Write::Session,
            json!({"tools":[]}),
            &mut live.link.out,
            now,
        );
        live.link.runner_event(
            &json!({"type":"session.updated","session":{"id":"fresh"}}),
            now,
        );
        assert_eq!(live.link.file(now).trim(), "[]");
        live.link.tick(now + SILENT + HEARTBEAT);
        assert!(live.reserved().is_none());
        assert!(live.connected_app().is_none());
    }
}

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
    let mut game = Game::with_hello(talk(), replies, hello);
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
            Message::parse_for(&message.to_string(), 2).unwrap();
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
        let mut game = Game::with_hello(talk(), vec![], hello.clone());
        game.send(message);
        assert_eq!(game.rejected(), [json!({"message": 2, "field": field})]);
    }
}

#[test]
fn an_event_that_cannot_offer_tools_now_is_rejected() {
    let mut hello = decision_hello();
    hello["rejections"] = json!(true);
    let mut game = Game::with_hello(talk(), vec![], hello);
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
