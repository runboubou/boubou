//! Replays the protocol's vectors against BouBou's side, with a fake runner in place of the
//! speech-to-speech server.

use super::*;
use crate::link::Game as LiveGame;
use boubou_runtime::offered::AppVoices;

mod asks;
mod decisions;
mod desktop;
mod diagnostics;
mod limits;
mod mailbox;
mod messages;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod native;
mod playback;
mod rejections;
mod replies;
mod reviews;
mod scenarios;
mod sessions;
mod speech;
mod tools;
mod turns;

const ALL: &[&str] = &["follow", "wait", "go_to_marker", "rest", "give_item"];

/// The mailbox examples shared with apps.
fn vectors(name: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("link/vectors")
        .join(name);
    let text = fs::read_to_string(path).expect("the vectors are present");
    serde_json::from_str(&text).expect("the vectors are JSON")
}

fn talk() -> Ready {
    Ready::Talk {
        offer: Conversation {
            profile: "kokoro:82m-27b",
            model: "qwen3.5-9b",
            tier: Tier::T3,
            engine: "kokoro",
            voices: AppVoices {
                startup: "default".into(),
                others: ["af_heart", "af_bella"]
                    .map(|name| (name, name.into()))
                    .into(),
            },
        },
        voice: true,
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

fn decision_hello() -> Value {
    let mut hello = vectors("valid.json")[0].clone();
    hello["v"] = json!(2);
    hello["decision_turns"] = json!(true);
    hello["decision_model"] = json!("disabled");
    hello["tools"][4]["parameters"]["properties"]["item"]["enum"] = json!(["apple", "pear", "tea"]);
    hello.as_object_mut().unwrap().remove("fallback");
    hello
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

/// The line that says that a reply to the player is lost.
const LOST: &str = "The voice runner could not finish a reply for the game.";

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

fn app_status(s: u64, ack: u64, paused: bool, offered: &[&str]) -> Value {
    json!({
        "v": 1, "e": "k3h9x0qa", "s": s, "t": "status", "ack": ack,
        "gen": 0, "paused": paused, "state": {"health": 92}, "offered": offered,
    })
}

/// The guarded welcome of a desktop game, as if the writer had just delivered it.
fn welcomed(live: &mut LiveGame, now: Instant) -> Value {
    let epoch = live.link.epoch.as_mut().unwrap();
    let (mail, _) = epoch.stage_promotion(now).expect("a ready welcome");
    epoch.resolve_promotion(writer::Receipt::Delivered);
    let mail: Vec<Value> = serde_json::from_str(&mail).unwrap();
    (mail.into_iter().find(|m| m["t"] == "welcome")).expect("a welcome")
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
