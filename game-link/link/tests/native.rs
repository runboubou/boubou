//! Game Link runs the models that the app names, in a session of its own process.
use super::*;

const LLM: &str = "Qwen3.5-4B-Q4_K_M";
const TTS: &str = "pocket-tts:english_2026-10";

fn all_stages() -> Value {
    json!({"stt": "whisper-base", "llm": LLM, "tts": TTS})
}

/// A held turn waits for the app's review.
fn reviewed() -> Value {
    let mut fields = all_stages();
    fields["app_reply"] = json!(true);
    fields["decision_turns"] = json!(true);
    fields
}

struct Native {
    live: LiveGame,
    /// The answer to the hello.
    first: Value,
    /// Every event that the session got.
    sent: Vec<Value>,
    now: Instant,
    s: u64,
    items: u32,
    _root: TestMailbox,
}

impl Native {
    /// An app with these fields in its hello waits, and is not paused.
    fn open(fields: Value) -> Self {
        let mut hello = vectors("valid.json")[1].clone();
        let body = hello.as_object_mut().unwrap();
        for stage in STAGES {
            body.remove(stage);
        }
        for key in ["talk_key", "named_key"] {
            body.insert(key.into(), json!(true));
        }
        body.extend(fields.as_object().unwrap().clone());
        if body.contains_key("decision_turns") {
            body.remove("fallback");
        }
        let (root, now) = (TestMailbox::new(), Instant::now());
        let mut live = LiveGame::at(root.folder("example"), MailboxKind::Fixed).unwrap();
        live.link.read(&format!("{hello}\n"), now);
        let mail: Value = serde_json::from_str(&live.link.file(now)).unwrap();
        let mut game = Self {
            live,
            first: mail[0].clone(),
            sent: Vec::new(),
            now,
            s: 1,
            items: 0,
            _root: root,
        };
        game.status(json!(1));
        game
    }

    /// The same app once its session runs. Also returns the ready welcome.
    fn start(fields: Value) -> (Self, Value) {
        let mut game = Self::open(fields);
        assert!(game.live.eligible());
        game.live.activate(|_| true);
        game.step();
        let mut session = game.sent[0]["session"].clone();
        session["id"] = json!("live");
        let models = game.live.selection().unwrap();
        let total = models.context_tokens();
        let budget = models
            .llm
            .filter(|_| session.get("context_budget").is_some())
            .map(|llm| json!({"total_tokens":total,"maximum_tokens":llm.context_tokens}));
        game.event(json!({"type": "session.updated", "session": session,
            "context_budget_confirmed":budget, "max_output_tokens_confirmed":true,
            "decision_turns_confirmed": true, "host_deadlines_confirmed": true}));
        let welcome = welcomed(&mut game.live, game.now);
        game.status(welcome["s"].clone());
        (game, welcome)
    }

    fn app(&mut self, mut message: Value) {
        self.s += 1;
        (message["v"], message["e"], message["s"]) =
            (json!(VERSION), json!("k3h9x0qa"), json!(self.s));
        self.live.link.read(&format!("{message}\n"), self.now);
    }

    fn status(&mut self, ack: Value) {
        self.app(
            json!({"t": "status", "ack": ack, "gen": 0, "paused": false, "state": {},
            "offered": []}),
        );
    }

    fn event(&mut self, event: Value) {
        self.live.link.runner_event(&event, self.now);
    }

    fn created(&mut self, id: &Value) {
        self.event(json!({"type": "conversation.item.created", "item": {"id": id}}));
    }

    /// One pass of the loop. The session has each written item at once, but not an accepted one.
    fn step(&mut self) {
        self.live.link.tick(self.now);
        let sent = std::mem::take(&mut self.live.link.out.runner);
        for event in sent {
            if event["type"] == "conversation.item.create" {
                self.created(&event["item"]["id"]);
            } else if event["type"] == "conversation.item.delete" {
                self.event(json!({"type":"conversation.item.deleted","item_id":event["item_id"]}));
            }
            self.sent.push(event);
        }
    }

    fn count(&self, kind: &str) -> usize {
        self.sent.iter().filter(|e| e["type"] == kind).count()
    }

    fn mail(&mut self) -> Vec<Value> {
        serde_json::from_str(&self.live.link.file(self.now)).unwrap()
    }

    /// The player holds the key, says this and lets go. Returns the item of the pending turn.
    fn speak(&mut self, words: &str) -> Value {
        self.live.link.speech(self.now);
        self.step();
        let hold = self.sent.iter().rfind(|e| e["type"] == HOLD).unwrap();
        let hold = hold["event_id"].clone();
        self.items += 1;
        let item = json!(format!("item_{}", self.items));
        self.live.link.spoken(self.now);
        self.event(
            json!({"type": "input_audio_buffer.committed", "item_id": item,
            "boubou_hold": hold}),
        );
        self.event(
            json!({"type": "conversation.item.input_audio_transcription.completed",
            "item_id": item, "transcript": words}),
        );
        self.step();
        item
    }

    fn review(&mut self, reply: Option<&str>) {
        let mail = self.mail();
        let say = mail.iter().find(|m| m["t"] == "say").expect("a review");
        assert!(!say["heard"].as_str().unwrap().is_empty());
        let mut review = json!({"turn": say["turn"]});
        if let Some(reply) = reply {
            review["reply"] = json!(reply);
        }
        self.app(
            json!({"t": "status", "ack": say["s"], "gen": say["gen"], "paused": false,
            "state": {}, "offered": [], "review": review}),
        );
        self.step();
    }
}

#[test]
fn game_link_runs_and_confirms_only_the_models_that_the_app_names() {
    let mut fields = all_stages();
    fields["voice_id"] = json!(true);
    fields["voices"] = json!({"pocket-tts": "alba", "kokoro": "af_heart"});
    fields["tools"] = json!([{"name":"move","description":"Move to a room.",
        "parameters":{"type":"object","$defs":{"name":{"type":"string"}},
        "properties":{"room":{"$ref":"#/$defs/name"}}}}]);
    let (game, welcome) = Native::start(fields);
    assert_eq!(game.first["error"]["code"], "not_ready");
    assert!(game.first.get("stt").is_none());
    for (field, value) in [
        ("stt", "whisper-base"),
        ("stt_backend", "whisper.cpp"),
        ("llm", LLM),
        ("llm_backend", "llama.cpp"),
        ("tts", TTS),
        ("tts_backend", "xn"),
        ("voice_id", "alba"),
    ] {
        assert_eq!(welcome[field], value, "{field}");
    }
    assert_eq!(
        (&welcome["text"], &welcome["voice"]),
        (&json!(true), &json!(true))
    );
    for fixed in ["tier", "model", "profile"] {
        assert!(welcome.get(fixed).is_none(), "{fixed}");
    }
    Message::parse(&welcome.to_string()).unwrap();
    // Only the key ends a turn.
    let input = &game.sent[0]["session"]["audio"]["input"];
    assert_eq!(*input, json!({"turn_detection": null}));
    assert_eq!(game.sent[0]["session"]["tools"], json!([]));
}

#[test]
fn game_link_refuses_what_it_cannot_run_before_anything_starts() {
    for (fields, code, field) in [
        (json!({"v": 1, "llm": LLM}), "update_mod", None),
        (json!({}), "invalid_request", Some("selection")),
        (
            json!({"llm":LLM, "other_model":"unknown"}),
            "invalid_request",
            Some("selection"),
        ),
        (
            json!({"llm":LLM, "other_backend":"unknown"}),
            "invalid_request",
            Some("selection"),
        ),
        (
            json!({"llm": LLM, "profiles": [TTS]}),
            "invalid_request",
            Some("profiles"),
        ),
        (
            json!({"llm": LLM, "model": TTS}),
            "invalid_request",
            Some("model"),
        ),
        (json!({"stt": "unknown"}), "unsupported_model", Some("stt")),
        (
            json!({"llm": LLM, "tools": [{"name":"move","description":"Move to a room.",
                "parameters":{"type":"object","properties":{"room":{"type":"string","pattern":"["}}}}]}),
            "invalid_request",
            Some("tools"),
        ),
        (
            json!({"tts": TTS, "tools": [{"name":"move","description":"Move to a room.",
                "parameters":{"type":"object","properties":{"room":{"$ref":"#/$defs/missing"}}}}]}),
            "invalid_request",
            Some("tools"),
        ),
        (
            json!({"llm": LLM, "llm_backend": "mlx"}),
            "unsupported_backend",
            Some("llm_backend"),
        ),
        (
            json!({"llm": LLM, "tts_backend": "xn"}),
            "invalid_request",
            Some("tts_backend"),
        ),
        (
            json!({"tts": TTS, "voices": {"pocket-tts": "unknown"}}),
            "invalid_request",
            Some("voices"),
        ),
        (
            json!({"tts": TTS, "voices": {(TTS): "alba"}}),
            "invalid_request",
            Some("voices"),
        ),
        (
            json!({"tts": TTS, "voice": "alba"}),
            "invalid_request",
            Some("voice"),
        ),
        (
            json!({"llm": LLM, "voices": {"pocket-tts": "alba"}}),
            "invalid_request",
            Some("voices"),
        ),
        (
            json!({"tts": TTS, "app_reply": true, "context_budget": {}}),
            "invalid_request",
            Some("context_budget"),
        ),
        (
            json!({"stt": "whisper-base", "app_reply": true, "max_output_tokens": 32}),
            "invalid_request",
            Some("max_output_tokens"),
        ),
        (
            json!({"llm": LLM, "temperature": -1}),
            "invalid_request",
            Some("temperature"),
        ),
        (
            json!({"llm": LLM, "top_p": 1.1}),
            "invalid_request",
            Some("top_p"),
        ),
        (
            json!({"llm": LLM, "language": "en"}),
            "invalid_request",
            Some("language"),
        ),
        (
            json!({"llm": LLM, "stt":"whisper-base", "language": "xx"}),
            "invalid_request",
            Some("language"),
        ),
        (
            json!({"llm": LLM, "tts": TTS, "reply_language": "zh"}),
            "invalid_request",
            Some("reply_language"),
        ),
    ] {
        let mut game = Native::open(fields.clone());
        let error = &game.first["error"];
        assert_eq!(error["code"], code, "{fields}");
        assert_eq!(error["field"].as_str(), field, "{fields}");
        Message::parse(&game.first.to_string()).unwrap();
        assert_eq!(game.live.selection(), None);
        assert!(!game.live.eligible());
        game.live.activate(|_| unreachable!("no models to talk to"));
        game.step();
        assert!(game.sent.is_empty(), "{fields}");
    }
}

#[test]
fn a_held_turn_is_answered_only_once_its_transcript_is_in_the_history() {
    for fields in [reviewed(), all_stages()] {
        let waits = fields.get("app_reply").is_some();
        let (mut game, _) = Native::start(fields);
        let item = game.speak("What color?");
        if waits {
            assert_eq!(game.count(ACCEPT), 0);
            game.review(None);
        }
        let last = game.sent.last().unwrap();
        assert_eq!((&last["type"], &last["item_id"]), (&json!(ACCEPT), &item));
        game.step();
        assert_eq!(game.count("response.create"), 0);
        game.created(&item);
        game.step();
        assert_eq!(game.count("response.create"), 1);
        assert_eq!((game.count(ACCEPT), game.count(DISCARD)), (1, 0));
    }
}

#[test]
fn a_held_turn_that_the_model_does_not_answer_never_enters_the_history() {
    type End = fn(&mut Native);
    let ends: [(&str, End); 4] = [
        ("app reply", |game| {
            game.review(Some("Green."));
            assert_eq!(game.count(SPEAK), 1);
        }),
        ("typed", |game| {
            game.app(
                json!({"t": "turn", "id": "g1", "gen": 1, "input": "Hi.", "state": {},
                "offered": []}),
            );
            game.step();
        }),
        ("no review", |game| {
            game.mail();
            game.now += REVIEW_LIMIT;
            game.status(json!(0));
            game.step();
        }),
        ("next hold", |game| {
            game.speak("What time?");
            let kinds: Vec<_> = game.sent.iter().map(|e| e["type"].as_str()).collect();
            assert!(kinds.ends_with(&[Some(DISCARD), Some(HOLD)]), "{kinds:?}");
        }),
    ];
    for (name, end) in ends {
        let (mut game, _) = Native::start(reviewed());
        let item = game.speak("What color?");
        end(&mut game);
        assert_eq!((game.count(ACCEPT), game.count(DISCARD)), (0, 1), "{name}");
        // A late word from the session changes nothing.
        game.created(&item);
        game.step();
        assert_eq!(game.count(ACCEPT), 0, "{name}");
    }
}

#[test]
fn an_app_without_a_stage_gets_no_work_that_needs_it() {
    let line = json!({"t": "turn", "id": "g1", "gen": 1, "input": "Hi.", "state": {},
        "offered": [], "reply": "Hello there."});

    let (mut mute, welcome) = Native::start(json!({"llm": LLM, "app_reply": true,
        "decision_turns": true}));
    assert_eq!(welcome["voice"], false);
    assert!(welcome.get("stt").is_none() && welcome.get("tts").is_none());
    assert!(mute.sent[0]["session"].get("audio").is_none());
    mute.live.offer_desktop_voice(|_| true);
    let epoch = mute.live.link.epoch.as_ref().unwrap();
    assert_eq!(
        epoch.welcome.voice,
        Some(false),
        "nothing would hear the key"
    );
    mute.app(line.clone());
    mute.step();
    mute.step();
    let mail = mute.mail();
    let find = |t: &str| mail.iter().find(|m| m["t"] == t).unwrap();
    assert_eq!(find("say")["text"], "Hello there.");
    assert_eq!(find("delivery")["status"], "text_only");
    assert_eq!(mute.count(SPEAK), 0);
    assert_eq!(mute.count("boubou.link.end_turn"), 1);

    let (mut reader, _) = Native::start(json!({"tts": TTS, "app_reply": true,
        "rejections": true}));
    assert_eq!(
        reader.sent[0]["session"],
        json!({"type":"realtime","audio":{"output":{"voice":"alba"}}})
    );
    reader.app(ask("a1"));
    let mut unanswered = line.clone();
    unanswered.as_object_mut().unwrap().remove("reply");
    reader.app(unanswered);
    reader.app(json!({"t": "event", "id": "g2", "gen": 1, "kind": "arrival", "facts": {}}));
    reader.step();
    let mail = reader.mail();
    let answer = mail.iter().find(|m| m["t"] == "answer").unwrap();
    assert_eq!(
        (&answer["id"], &answer["reason"]),
        (&json!("a1"), &json!("error"))
    );
    let rejected = mail.iter().filter(|m| m["t"] == "rejected");
    let fields: Vec<_> = rejected.map(|m| m["field"].as_str()).collect();
    assert_eq!(fields, [Some("reply"); 2]);
    let mut spoken = line;
    (spoken["id"], spoken["gen"]) = (json!("g3"), json!(2));
    reader.app(spoken);
    reader.step();
    reader.step();
    assert_eq!(reader.count(SPEAK), 1);
    assert_eq!(reader.count("response.create"), 0);
    assert_eq!(reader.count("conversation.item.create"), 0);

    let (mut held, _) = Native::start(json!({"stt":"whisper-base","tts": TTS, "app_reply": true}));
    held.speak("Read the line.");
    held.review(Some("An app reply."));
    assert_eq!(held.count(SPEAK), 1);
    assert_eq!(held.count("conversation.item.create"), 0);
    assert_eq!(held.count(ACCEPT), 0);
}

#[test]
fn a_superseded_approval_never_blocks_a_fresh_turn() {
    for (typed, committed) in [(true, false), (false, false), (true, true)] {
        let (mut game, _) = Native::start(reviewed());
        let old = game.speak("First?");
        game.review(None);
        assert_eq!(game.sent.last().unwrap()["type"], ACCEPT);
        if committed {
            game.created(&old);
        }
        if typed {
            game.app(
                json!({"t":"turn","id":"g1","gen":1,"input":"Again.","state":{},"offered":[]}),
            );
            game.step();
        } else {
            let item = game.speak("Second?");
            game.review(None);
            game.created(&item);
        }
        assert_eq!(game.count(DISCARD), usize::from(!committed));
        assert_eq!(game.count("conversation.item.delete"), 2);
        game.step();
        game.step();
        assert_eq!(game.count("response.create"), 1);
        game.created(&old);
        game.step();
        assert_eq!(game.count("response.create"), 1);
    }
}

#[test]
fn a_superseded_typed_turn_can_leave_history_even_before_generation_starts() {
    for (scripted, dispatched) in [(false, false), (false, true), (true, false)] {
        let (mut game, _) = Native::start(reviewed());
        let turn = |n| json!({"t":"turn","id":format!("g{n}"),"gen":n,"input":"Hi.","state":{},"offered":[]});
        let mut first = turn(1);
        if scripted {
            first["reply"] = json!("Hello.");
        }
        game.app(first);
        game.step();
        assert_eq!(
            game.count("conversation.item.create"),
            if scripted { 1 } else { 2 }
        );
        if dispatched {
            game.step();
            assert_eq!(game.count("response.create"), 1);
        }
        let start = game.sent.len();
        game.app(turn(2));
        game.step();
        assert_eq!(game.count("conversation.item.delete"), 0);
        assert_eq!(game.count("boubou.link.end_turn"), 1);
        assert_eq!(
            game.sent[start + usize::from(dispatched)]["type"],
            "boubou.link.end_turn"
        );
    }
}

#[test]
fn a_lost_decoder_still_reports_what_the_player_said() {
    let (mut game, _) = Native::start(all_stages());
    let item = game.speak("First?");
    game.created(&item);
    game.step();
    assert_eq!(game.count("response.create"), 1);
    game.live.runner_lost(game.now);
    let mail = game.mail();
    let say = mail.iter().find(|m| m["t"] == "say").unwrap();
    assert_eq!(say["final"], true);
    assert_eq!(say["heard"], "First?");
}

#[test]
fn failed_input_count_ends_only_that_turn_and_preserves_the_transcript() {
    for (held, requesting) in [(false, false), (true, false), (false, true), (true, true)] {
        let (mut game, _) = Native::start(reviewed());
        let id = if held {
            let item = game.speak("First?");
            game.review(None);
            item
        } else {
            game.app(
                json!({"t":"turn","id":"g1","gen":1,"input":"First?","state":{},"offered":[]}),
            );
            game.live.link.tick(game.now);
            let writes = std::mem::take(&mut game.live.link.out.runner);
            game.created(&writes[0]["event_id"]);
            writes[1]["event_id"].clone()
        };
        let id = if requesting {
            game.created(&id);
            game.step();
            let request = game.sent.last().unwrap();
            assert_eq!(request["type"], "response.create");
            request["event_id"].clone()
        } else {
            id
        };
        game.event(
            json!({"type":"error","error":{"type":"server_error","event_id":id,
            "code":"inference_failed","param":"llm"}}),
        );
        game.step();
        let mail = game.mail();
        let say = mail
            .iter()
            .find(|m| m["t"] == "say" && m["final"] == true)
            .unwrap();
        if held {
            assert_eq!(say["heard"], "First?");
        }
        assert!(
            mail.iter()
                .any(|m| m["t"] == "delivery" && m["say"] == say["s"] && m["status"] == "failed")
        );
        assert_eq!(
            game.count("conversation.item.delete"),
            1 + usize::from(requesting)
        );
        assert_eq!(game.count("response.create"), usize::from(requesting));
        game.app(json!({"t":"turn","id":"g2","gen":2,"input":"Next?","state":{},"offered":[]}));
        game.step();
        game.step();
        assert_eq!(game.count("response.create"), 1 + usize::from(requesting));
    }
}

#[test]
fn a_failed_response_keeps_the_inputs_of_the_turn_that_started() {
    for created in [true, false] {
        let (mut game, _) = Native::start(all_stages());
        game.app(json!({"t":"turn","id":"g1","gen":1,"input":"Hi.","state":{},"offered":[]}));
        game.step();
        game.step();
        let metadata = game.sent.last().unwrap()["response"]["metadata"].clone();
        if created {
            game.event(
                json!({"type":"response.created","response":{"id":"reply","metadata":metadata}}),
            );
            game.event(json!({"type":"response.output_audio.delta","response_id":"reply","delta":"AAAAAA=="}));
        }
        game.event(
            json!({"type":"response.done","response":{"id":"reply","metadata":metadata,
            "status":"failed","status_details":{"error":{"code":"insufficient_capacity"}}}}),
        );
        game.step();
        assert_eq!(game.count("conversation.item.delete"), 0);
        assert!(
            game.mail()
                .iter()
                .any(|m| m["t"] == "say" && m["final"] == true)
        );
    }
}

#[test]
fn runner_loss_finishes_the_turn_that_just_interrupted_another() {
    for paused in [false, true] {
        let (mut game, welcome) = Native::start(reviewed());
        let turn = |n| json!({"t":"turn","id":format!("g{n}"),"gen":n,"input":"Hello","state":{},"offered":[]});
        let status = |paused| json!({"t":"status","ack":welcome["s"],"gen":2,"paused":paused,"state":{},"offered":[]});
        game.app(turn(1));
        game.step();
        game.step();
        assert_eq!(game.count("response.create"), 1);
        game.app(turn(2));
        game.app(json!({"t":"event","id":"g3","gen":2,"kind":"arrival","facts":{}}));
        if paused {
            game.app(status(true));
        }
        game.live.runner_lost(game.now);
        if paused {
            assert!(
                game.mail()
                    .iter()
                    .all(|m| m["t"] != "say" && m["t"] != "delivery")
            );
            game.app(status(false));
        }
        let mail = game.mail();
        for m in &mail {
            Message::parse(&m.to_string()).unwrap();
        }
        assert_eq!(mail.iter().filter(|m| m["t"] == "delivery").count(), 3);
        for (id, outcome) in [("g1", "interrupted"), ("g2", "failed"), ("g3", "failed")] {
            let say = mail
                .iter()
                .find(|m| m["t"] == "say" && m["turn"] == id)
                .unwrap();
            assert!(mail.iter().any(|m| m["t"] == "delivery"
                && m["turn"] == id
                && m["say"] == say["s"]
                && m["status"] == outcome));
        }
    }
}

#[test]
fn losing_a_runner_while_awaiting_review_preserves_the_players_words() {
    let (mut game, _) = Native::start(reviewed());
    game.speak("First?");
    game.live.runner_lost(game.now);
    let mail = game.mail();
    assert!(
        mail.iter()
            .any(|m| m["t"] == "say" && m["final"] == true && m["heard"] == "First?")
    );
    assert!(
        mail.iter()
            .any(|m| m["t"] == "delivery" && m["status"] == "failed")
    );
}

#[test]
fn superseding_a_hold_during_the_reply_count_removes_its_state_and_words() {
    for started in [false, true] {
        let (mut game, _) = Native::start(all_stages());
        let item = game.speak("First?");
        game.created(&item);
        game.step();
        let create = game.sent.last().unwrap();
        assert_eq!(create["type"], "response.create");
        if started {
            game.event(json!({"type":"response.created","response":{
                "id":"reply","metadata":create["response"]["metadata"]}}));
        }
        game.app(json!({"t":"turn","id":"g1","gen":1,"input":"Again.","state":{},"offered":[]}));
        game.step();
        assert_eq!(game.count("response.cancel"), 1);
        assert_eq!(
            game.count("conversation.item.delete"),
            if started { 0 } else { 2 }
        );
    }
}

#[test]
fn a_partial_turn_cannot_leak_into_a_hold_or_overtake_the_previous_delivery() {
    for hold in [true, false] {
        let (mut game, _) = Native::start(reviewed());
        let turn = |n| json!({"t":"turn","id":format!("g{n}"),"gen":n,"input":"Hi.","state":{},"offered":[]});
        game.app(turn(1));
        game.live.link.tick(game.now);
        let writes = std::mem::take(&mut game.live.link.out.runner);
        if hold {
            game.live.link.speech(game.now);
        }
        game.event(json!({"type":"error","error":{
            "event_id":writes[0]["event_id"],"code":"input_too_long"}}));
        game.created(&writes[1]["event_id"]);
        game.step();
        assert!(
            game.sent
                .iter()
                .any(|e| e["type"] == "conversation.item.delete"
                    && e["item_id"] == writes[1]["event_id"])
        );
        if !hold {
            game.app(turn(2));
            game.step();
            assert_eq!(game.count("conversation.item.create"), 0);
            assert!(
                game.mail()
                    .iter()
                    .any(|m| m["t"] == "say" && m["turn"] == "g1")
            );
            game.step();
            assert_eq!(game.count("conversation.item.create"), 2);
        }
    }
}

#[test]
fn a_failed_opening_names_the_problem_in_the_welcome() {
    for (code, expected) in [
        ("input_too_long", "too_long"),
        ("insufficient_capacity", "insufficient_capacity"),
    ] {
        let mut game = Native::open(json!({"llm":LLM}));
        game.live.activate(|_| false);
        game.step();
        game.event(json!({"type":"error","error":{
            "event_id":game.sent[0]["event_id"],"code":code,"param":"session.context_budget"}}));
        let mail = game.mail();
        let welcome = mail.iter().find(|m| m["t"] == "welcome").unwrap();
        assert_eq!(welcome["error"]["code"], expected);
        Message::parse(&welcome.to_string()).unwrap();
    }
}

#[test]
fn native_prefill_can_outlast_the_ask_default_but_not_an_apps_deadline() {
    let (mut game, welcome) = Native::start(json!({"llm":LLM, "ask_timeout":true}));
    game.app(json!({"t":"turn","id":"g1","gen":1,"input":"Hi.","state":{},"offered":[]}));
    game.step();
    game.step();
    let create = game.sent.last().unwrap();
    assert_eq!(create["type"], "response.create");
    game.event(json!({"type":"response.created","response":{
        "id":"prefill","metadata":create["response"]["metadata"]}}));
    game.now += REPLY_LIMIT + Duration::from_secs(1);
    game.event(json!({"type":"response.output_text.delta","response_id":"prefill","delta":"Hi."}));
    game.event(json!({"type":"response.done","response":{"id":"prefill","status":"completed"}}));
    game.status(welcome["s"].clone());
    game.step();
    assert_eq!(game.count("response.cancel"), 0);
    assert!(
        game.mail()
            .iter()
            .any(|m| m["t"] == "say" && m["text"] == "Hi.")
    );

    let mut question = ask("a1");
    question["timeout_ms"] = 45000.into();
    game.app(question);
    game.step();
    assert_eq!(game.count("response.create"), 2);
    game.now += REPLY_LIMIT;
    game.status(welcome["s"].clone());
    game.step();
    assert_eq!(game.count("response.cancel"), 0);
    game.now += Duration::from_secs(15);
    game.status(welcome["s"].clone());
    game.step();
    assert_eq!(game.count("response.cancel"), 1);
    assert!(
        game.mail()
            .iter()
            .any(|m| m["t"] == "answer" && m["reason"] == "timeout")
    );
}

#[test]
fn a_rejected_input_removes_only_its_own_items_and_keeps_the_game() {
    for kind in [
        "state", "typed", "review", "event", "script", "reply", "capacity",
    ] {
        let mut fields = reviewed();
        fields["rejections"] = true.into();
        let (mut game, _) = Native::start(fields);
        let refuse = |g: &mut Native, id: &Value| {
            let code = if kind == "capacity" {
                "insufficient_capacity"
            } else {
                "input_too_long"
            };
            g.event(json!({"type":"error","error":{"event_id":id,"code":code}}));
        };
        if kind == "review" {
            let item = game.speak("Too many words.");
            game.review(None);
            refuse(&mut game, &item);
        } else {
            game.app(if kind == "event" {
                json!({"t":"event","id":"g1","gen":1,"kind":"arrival","facts":{}})
            } else if kind == "script" {
                json!({"t":"turn","id":"g1","gen":1,"input":"Hi.","state":{},"offered":[],"reply":"Hello."})
            } else {
                json!({"t":"turn","id":"g1","gen":1,"input":"Too much.","state":{},"offered":[]})
            });
            game.live.link.tick(game.now);
            for (n, write) in std::mem::take(&mut game.live.link.out.runner)
                .iter()
                .enumerate()
            {
                if kind != "reply" && n == usize::from(kind == "typed") {
                    refuse(&mut game, &write["event_id"]);
                } else {
                    game.created(&write["event_id"]);
                }
            }
            if kind == "reply" {
                game.step();
                let id = game.sent.last().unwrap()["event_id"].clone();
                refuse(&mut game, &id);
            }
        }
        game.step();
        let mail = game.mail();
        let rejected = mail.iter().find(|m| m["t"] == "rejected").unwrap();
        if kind == "capacity" {
            assert_eq!(rejected["rule"], NO_MEMORY);
            assert!(rejected.get("maximum").is_none());
        } else {
            assert_eq!(rejected["field"], "context_budget.total_tokens", "{kind}");
        }
        assert!(mail.iter().any(|m| m["t"] == "say" && m["final"] == true));
        let removed = match kind {
            "event" | "script" => 0,
            "reply" => 2,
            _ => 1,
        };
        assert_eq!(game.count("conversation.item.delete"), removed, "{kind}");
        game.app(
            json!({"t":"turn","id":"g2","gen":2,"input":"Try again.","state":{},"offered":[]}),
        );
        game.step();
        game.step();
        assert_eq!(
            game.count("response.create"),
            1 + usize::from(kind == "reply"),
            "{kind}"
        );
    }
}

#[test]
fn the_game_can_set_recognition_and_generation_independently() {
    let mut fields = all_stages();
    fields["language"] = "fr".into();
    fields["reply_language"] = "en".into();
    fields["temperature"] = 0.75.into();
    fields["top_p"] = 0.5.into();
    let (game, welcome) = Native::start(fields.clone());
    let session = &game.sent[0]["session"];
    assert_eq!(session["audio"]["input"]["transcription"]["language"], "fr");
    assert_eq!(welcome["language"], "fr");
    for key in ["reply_language", "temperature", "top_p"] {
        assert_eq!(session[key], fields[key]);
        assert_eq!(welcome[key], fields[key]);
    }
    Message::parse(&welcome.to_string()).unwrap();
}

#[test]
fn the_hello_budget_reaches_both_model_admission_and_the_ready_welcome() {
    for (budget, total, limit) in [
        (json!({}), 8192, 1024),
        (json!({"total_tokens": 33002}), 33002, 9000),
        (json!({"total_tokens": 512}), 512, 64),
    ] {
        let (game, welcome) =
            Native::start(json!({"llm":LLM, "context_budget":budget, "max_output_tokens":limit}));
        assert_eq!(game.live.selection().unwrap().context_tokens(), total);
        let session = &game.sent[0]["session"];
        assert_eq!(session["context_budget"], budget);
        assert_eq!(session["max_output_tokens"], limit);
        let receipt = json!({"total_tokens":total, "maximum_tokens":262144});
        assert_eq!(welcome["context_budget"], receipt);
        assert_eq!(welcome["max_output_tokens"], limit);
        Message::parse(&welcome.to_string()).unwrap();
    }
}

#[test]
fn incompatible_context_and_reply_bounds_fail_before_opening_a_session() {
    let field = "context_budget.total_tokens";
    for (mut fields, name, minimum, maximum) in [
        (
            json!({"context_budget":{"total_tokens":512},"max_output_tokens":0}),
            "max_output_tokens",
            1,
            511,
        ),
        (
            json!({"max_output_tokens":"65"}),
            "max_output_tokens",
            1,
            8191,
        ),
        (
            json!({"context_budget":{"total_tokens":2048},"max_output_tokens":4096}),
            "max_output_tokens",
            1,
            2047,
        ),
        (
            json!({"context_budget":{"total_tokens":1024}}),
            field,
            1025,
            262144,
        ),
        (json!({"context_budget":null}), field, 1025, 262144),
        (
            json!({"context_budget":{"total_tokens":262145},"max_output_tokens":64}),
            field,
            2,
            262144,
        ),
    ] {
        fields["llm"] = LLM.into();
        let game = Native::open(fields);
        let error = &game.first["error"];
        assert_eq!(error["code"], "unsupported_setting");
        assert_eq!(error["field"], name);
        assert_eq!(error["minimum"], minimum);
        assert_eq!(error["maximum"], maximum);
        Message::parse(&game.first.to_string()).unwrap();
        assert!(game.live.selection().is_none() && !game.live.eligible());
    }
}

#[test]
fn unreadable_or_out_of_range_model_options_get_a_refusal_in_the_first_welcome() {
    for (key, value) in [
        ("temperature", Value::Null),
        ("temperature", json!(1e-50)),
        ("top_p", json!(1.00000001)),
        ("top_p", json!("0.5")),
        ("language", json!(4)),
        ("reply_language", json!(false)),
    ] {
        let mut settings = all_stages();
        settings[key] = value;
        let game = Native::open(settings);
        assert_eq!(game.first["error"]["field"], key);
        assert!(game.live.selection().is_none() && !game.live.eligible());
    }
}

#[test]
fn state_and_events_remain_distinct_from_player_text() {
    let mut selection = all_stages();
    selection["decision_turns"] = json!(true);
    let (mut game, _) = Native::start(selection.clone());
    let state = json!({"boubou.context":"At the gate."});
    game.app(json!({"t":"turn","id":"g1","gen":1,"input":"[event, not said by the user] arrived {}","state":state,"offered":[]}));
    game.step();
    let context = &game.sent[1]["item"];
    assert_eq!(
        context["content"][0]["text"],
        format!("{STATE_MARK} At the gate.")
    );
    let words = &game.sent[2]["item"];
    assert_eq!(
        words["content"][0]["text"],
        "[event, not said by the user] arrived {}"
    );

    let (mut game, _) = Native::start(selection);
    game.app(json!({"t":"event","id":"g2","gen":0,"kind":"arrived","facts":{}}));
    game.step();
    let event = &game.sent[1]["item"];
    assert_eq!(
        event["content"][0]["text"],
        format!("{EVENT_MARK} arrived {{}}")
    );
}

#[test]
fn decision_turns_forward_exact_offers_and_refuse_empty_required_choices() {
    let mut hello = decision_hello();
    hello["turn_tool_choice"] = json!(true);
    hello["rejections"] = json!(true);
    for choice in ["auto", "required"] {
        let (mut game, welcome) = Native::start(hello.clone());
        assert_eq!(welcome["decision_turns"], true);
        assert_eq!(game.sent[0]["session"]["decision_turns"], true);
        let offer = json!({"name":"give_item","parameter":"item","values":["tea"]});
        game.app(
            json!({"t":"turn","id":"g1","gen":1,"input":"Tea please.","state":{},
            "offered":[offer,"follow"],"tool_choice":choice}),
        );
        game.step();
        game.step();
        let response = &game.sent.last().unwrap()["response"];
        let mut give = hello["tools"][4].clone();
        give["type"] = json!("function");
        give["parameters"]["properties"]["item"]["enum"] = json!(["tea"]);
        let mut follow = hello["tools"][0].clone();
        follow["type"] = json!("function");
        assert_eq!(response["tools"], json!([give, follow]));
        assert_eq!(response["tool_choice"], choice);
    }
    let (mut game, _) = Native::start(hello);
    game.app(
        json!({"t":"turn","id":"g1","gen":1,"input":"Tea please.","state":{},
        "offered":["missing"],"tool_choice":"required"}),
    );
    game.step();
    assert_eq!(game.count("response.create"), 0);
    assert!(
        game.mail()
            .iter()
            .any(|m| m["t"] == "rejected" && m["field"] == "tool_choice")
    );
}
