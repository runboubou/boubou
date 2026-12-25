//! One mailbox conversation on a scripted host, on every platform.
mod shared_folder;
#[cfg(unix)]
mod startup;

use super::*;
use crate::trace::Refusal;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc::{Receiver, Sender, channel},
};

/// Confirms each session, and answers each request with one line of speech.
#[derive(Default)]
struct Scripted {
    /// There is no conversation yet.
    loading: bool,
    /// Takes requests without answering them.
    hangs: bool,
    /// Gives the link no events yet.
    withheld: bool,
    /// Has a decision model to enable.
    decides: bool,
    /// The largest context budget. Like an older runner, one without it only echoes that and a token limit.
    maximum: Option<u64>,
    /// Leaves the deadlines to the host. An older runner does not.
    patient: bool,
    /// Confirms the settings that change the prompt. An older runner only echoes them.
    prompts: bool,
    /// Reads exact lines of up to 4,096 characters. An older runner does not say so.
    reads: bool,
    /// Each reply ends at its token limit.
    cuts: bool,
    /// Each reply fails without a word.
    fails: bool,
    playing: bool,
    no_speaker: bool,
    restarts: Vec<bool>,
    sent: Vec<Value>,
    events: VecDeque<Value>,
    played: Vec<i16>,
    /// How much had played when each reply ended.
    finished: Vec<usize>,
    silenced: usize,
    asked: usize,
    /// What the next stop tells of the reply.
    heard: Vec<Value>,
    shown: Vec<String>,
}

impl Host for Scripted {
    fn talking(&self) -> bool {
        !self.loading
    }

    fn restart(&mut self, linked: bool) -> Result<()> {
        self.restarts.push(linked);
        self.events.clear();
        Ok(())
    }

    fn send_event(&mut self, event: Value) -> Result<()> {
        match event["type"].as_str().unwrap() {
            "session.update" => {
                let mut session = event["session"].clone();
                session["id"] = json!("session");
                let mut receipt = json!({"type": "session.updated", "session": session});
                if let (Some(maximum), Some(budget)) = (self.maximum, session.get("context_budget"))
                {
                    let total = match budget.get("total_tokens") {
                        None if budget.is_object() => Some(8192),
                        total => total.and_then(Value::as_u64),
                    };
                    if let Some(total) = total.filter(|t| (257..=maximum).contains(t)) {
                        receipt["context_budget_confirmed"] =
                            json!({"total_tokens": total, "maximum_tokens": maximum});
                    } else {
                        receipt = json!({"type": "error", "error": {"type": "invalid_request_error",
                            "code": "invalid_value", "event_id": event["event_id"],
                            "param": "session.context_budget.total_tokens",
                            "minimum": 257, "maximum": maximum}});
                    }
                }
                if let (Some(maximum), Some(limit)) =
                    (self.maximum, session.get("max_output_tokens"))
                {
                    let budget = &receipt["context_budget_confirmed"]["total_tokens"];
                    let total = budget.as_u64().unwrap_or(maximum.min(8192));
                    if receipt["type"] == "session.updated" && limit.as_u64().unwrap() < total {
                        receipt["max_output_tokens_confirmed"] = json!(true);
                    } else if receipt["type"] == "session.updated" {
                        receipt = json!({"type": "error", "error": {"type": "invalid_request_error",
                            "code": "invalid_value", "event_id": event["event_id"],
                            "param": "session.max_output_tokens",
                            "minimum": 1, "maximum": total - 1}});
                    }
                }
                if self.patient {
                    receipt["host_deadlines_confirmed"] = json!(true);
                }
                if self.reads {
                    receipt["long_reply_confirmed"] = json!({"maximum_characters": 4096});
                }
                for flag in ["exact_instructions", "app_reply_length"] {
                    if self.prompts && session[flag] == true {
                        receipt[format!("{flag}_confirmed")] = json!(true);
                    }
                }
                if session["decision_turns"] == true {
                    receipt["decision_turns_confirmed"] = json!(true);
                }
                if self.decides && session.get("decision_model").is_some() {
                    receipt["decision_model_confirmed"] = json!(true);
                }
                self.events.push_back(receipt);
            }
            "conversation.item.create" => self
                .events
                .push_back(json!({"type": "conversation.item.created", "item": event["item"]})),
            "response.create" if !self.hangs => {
                let response = |status| {
                    json!({"id": "reply", "status": status, "metadata": event["response"]["metadata"],
                    "status_details": {"reason": "max_output_tokens"}})
                };
                let part = |kind, delta| json!({"type": kind, "response_id": "reply", "item_id": "said", "output_index": 0, "content_index": 0, "delta": delta});
                self.events.push_back(
                    json!({"type": "response.created", "response": response("in_progress")}),
                );
                if self.fails {
                    let failed = json!({"type": "response.done", "response": response("failed")});
                    self.events.push_back(failed);
                    self.sent.push(event);
                    return Ok(());
                }
                self.events.extend([
                    part("response.output_audio_transcript.delta", "Hello."),
                    part(
                        "response.output_audio.delta",
                        &STANDARD.encode([1i16, -2].map(i16::to_le_bytes).concat()),
                    ),
                    json!({"type":"response.output_audio.done","response_id":"reply"}),
                    json!({"type": "response.done", "response": response(if self.cuts { "incomplete" } else { "completed" })}),
                ]);
            }
            _ => {}
        }
        self.sent.push(event);
        Ok(())
    }

    fn read(&mut self) -> Result<Option<Value>> {
        if self.withheld {
            return Ok(None);
        }
        Ok(self.events.pop_front())
    }

    fn playing(&self) -> bool {
        self.playing
    }

    fn playback_outcome(&mut self) -> DeliveryStatus {
        if self.no_speaker {
            DeliveryStatus::TextOnly
        } else {
            DeliveryStatus::Completed
        }
    }

    fn play(&mut self, pcm: Vec<i16>, item: Option<&str>) {
        assert_eq!(item, Some("said"));
        self.played.extend(pcm);
    }

    fn finish(&mut self) {
        self.finished.push(self.played.len());
    }

    fn silence(&mut self) -> Result<Vec<Value>> {
        self.silenced += 1;
        Ok(std::mem::take(&mut self.heard))
    }

    fn asked(&mut self) {
        self.asked += 1;
    }

    fn show(&mut self, shown: Shown) {
        match shown {
            Shown::Reply(who, text) => self.shown.push(format!("{who}: {text}")),
            Shown::Note(text) => self.shown.push(text),
            Shown::ReplyDone => self.shown.push("[done]".into()),
            Shown::Input(_) => {}
        }
    }
}

struct Mailbox(PathBuf);

impl Mailbox {
    fn new() -> Self {
        let name = format!("boubou-link-host-{}", token::<6>().unwrap());
        let folder = std::env::temp_dir().join(name);
        fs::create_dir(&folder).unwrap();
        Self(folder)
    }

    fn app(&self, lines: &[Value]) {
        use std::io::Write;

        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.0.join("to_boubou.txt"))
            .unwrap();
        for line in lines {
            writeln!(file, "{line}").unwrap();
        }
    }

    /// Dates the game's last write this many milliseconds from now.
    fn date(&self, ms: i64) {
        let (now, offset) = (SystemTime::now(), Duration::from_millis(ms.unsigned_abs()));
        let time = if ms < 0 { now - offset } else { now + offset };
        let path = self.0.join("to_boubou.txt");
        let file = fs::File::options().write(true).open(path).unwrap();
        file.set_modified(time).unwrap();
    }

    fn host(&self) -> Vec<Value> {
        let file = fs::read(self.0.join("to_game.json")).unwrap_or_default();
        serde_json::from_slice(&file).unwrap_or_default()
    }
}

impl Drop for Mailbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Windows refuses to move a folder while a file in it is open, as the writer's may be.
fn move_folder(from: &Path, to: &Path) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while let Err(error) = fs::rename(from, to) {
        assert!(Instant::now() < deadline, "{error}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn hello(epoch: &str) -> Value {
    json!({"v": 1, "e": epoch, "s": 1, "t": "hello", "game": "example", "game_version": "1",
        "mod_version": "1", "save": "save-1", "name": "Mara", "instructions": "Speak briefly.",
        "tools": [], "voices": {}, "fallback": {"no_answer": ["What?"], "refused": ["No."]}})
}

fn status(epoch: &str, s: u64, ack: u64) -> Value {
    json!({"v": 1, "e": epoch, "s": s, "t": "status", "ack": ack, "gen": 0, "paused": false,
        "state": {}, "offered": []})
}

/// Runs the loop until the game can read a message that `wanted` accepts.
fn until(
    game: &mut Game,
    host: &mut Scripted,
    mailbox: &Mailbox,
    wanted: impl Fn(&Value) -> bool,
) -> Value {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        game.tick_with(host, false).unwrap();
        if let Some(found) = mailbox.host().into_iter().find(&wanted) {
            return found;
        }
        assert!(Instant::now() < deadline, "{:?}", mailbox.host());
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn an_embedded_host_serves_only_its_requested_text_session() {
    use crate::{GameLink, owner::MailboxWriter};

    #[cfg(unix)]
    if crate::test_support::passed_alone() {
        return;
    }
    let (mailbox, data) = (Mailbox::new(), Mailbox::new());
    let claim = || MailboxWriter::claim_in(&data.0).unwrap();
    let mut link = GameLink::with_owner(&mailbox.0, "example", claim().unwrap()).unwrap();
    assert!(claim().is_none());
    let mut host = Scripted::default();
    let epoch = "k3h9x0qa";
    let mut greeting = hello(epoch);
    greeting["talk_key"] = json!(true);
    greeting["profiles"] = json!([boubou_runtime::offered::default_profile()]);
    app(&mailbox, 2, [greeting]);
    assert_eq!(link.poll(None).unwrap(), None);
    app(&mailbox, 2, [status(epoch, 2, 0)]);
    let profile = link.poll(None).unwrap().unwrap();
    assert_eq!(profile, boubou_runtime::offered::default_profile());
    assert_eq!(
        link.poll(Some(("unrelated", &mut host))).unwrap(),
        Some(profile)
    );
    assert!(host.sent.is_empty());

    let mut wait = |wanted: fn(&Value) -> bool| {
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            link.poll(Some((profile, &mut host))).unwrap();
            if let Some(m) = mailbox.host().into_iter().find(wanted) {
                break m;
            }
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let ready = wait(|m| m["t"] == "welcome" && m["text"] == true);
    assert_eq!(ready["voice"], false);
    let ack = ready["s"].as_u64().unwrap();
    app(&mailbox, 2, [status(epoch, 3, ack), turn(4)]);
    let say = wait(|m| m["t"] == "say" && m["final"] == true);
    assert_eq!(say["text"], "Hello.");
    assert_eq!(host.restarts, [true]);
    assert!(host.sent.iter().all(|e| e.get("key").is_none()));
    drop(link);
    assert!(claim().is_some());
}

#[test]
fn a_rejected_session_returns_the_embedded_host_before_choosing_another_model() {
    let (mailbox, data) = (Mailbox::new(), Mailbox::new());
    let owner = crate::owner::MailboxWriter::claim_in(&data.0)
        .unwrap()
        .unwrap();
    let mut link = crate::GameLink::with_owner(&mailbox.0, "example", owner).unwrap();
    let mut host = Scripted {
        withheld: true,
        ..Scripted::default()
    };
    let epoch = "k3h9x0qa";
    let mut greeting = hello(epoch);
    greeting["profiles"] = json!(["kokoro:82m", boubou_runtime::offered::default_profile()]);
    app(&mailbox, 2, [greeting]);
    link.poll(None).unwrap();
    app(&mailbox, 2, [status(epoch, 2, 0)]);
    let profile = link.poll(None).unwrap().unwrap();
    link.poll(Some((profile, &mut host))).unwrap();
    let rejected = &host.sent[0]["event_id"];
    assert!(rejected.is_string());
    host.events.clear();
    host.events
        .push_back(json!({"type":"error","error":{"event_id": rejected}}));
    host.withheld = false;
    assert_eq!(link.poll(Some((profile, &mut host))).unwrap(), None);
    assert_eq!(host.restarts, [true, false]);
    assert_eq!(link.poll(None).unwrap(), None);
}

#[test]
fn a_game_talks_and_a_new_epoch_gets_a_fresh_conversation() {
    let mailbox = Mailbox::new();
    let mut host = Scripted::default();
    let mut game = Game::new(vec![mailbox.0.clone()], Ready::windows(false)).unwrap();
    let welcomed = |epoch: &'static str| {
        move |m: &Value| m["t"] == "welcome" && m["e"] == epoch && m["text"] == true
    };

    mailbox.app(&[hello("k3h9x0qa")]);
    let welcome = until(&mut game, &mut host, &mailbox, welcomed("k3h9x0qa"));
    assert_eq!(welcome["model"], "Qwen3.5-4B");
    assert_eq!(welcome["tier"], "T1");
    assert_eq!(welcome["voice"], false);
    assert_eq!(host.restarts, [true]);
    assert!(game.linked());

    mailbox.app(&[
        status("k3h9x0qa", 2, 1),
        json!({"v": 1, "e": "k3h9x0qa", "s": 3, "t": "turn", "id": "g1", "gen": 1, "input": "Hi.",
            "state": {}, "offered": []}),
    ]);
    let say = until(&mut game, &mut host, &mailbox, |m| {
        m["t"] == "say" && m["final"] == true
    });
    assert_eq!(
        (&say["turn"], &say["text"]),
        (&json!("g1"), &json!("Hello."))
    );
    assert_eq!(host.played, [1, -2]);
    assert_eq!(host.finished, [2], "the end follows the speech");
    // The speaker also learns of an end that the link itself has no use for.
    for status in ["incomplete", "cancelled", "failed"] {
        host.events.push_back(
            json!({"type": "response.done", "response": {"id": "old", "status": status}}),
        );
    }
    game.tick_with(&mut host, false).unwrap();
    assert_eq!(host.finished, [2; 4]);
    assert_eq!(host.shown.concat().matches("Hello.").count(), 1);
    // Without voice there is no key to press.
    assert!(!host.shown.concat().contains("to talk to the game"));

    let silenced = host.silenced;
    mailbox.app(&[hello("m4j0y1rb")]);
    until(&mut game, &mut host, &mailbox, welcomed("m4j0y1rb"));
    assert_eq!(host.restarts, [true, true]);
    assert!(host.silenced > silenced);

    // Neither the launcher secret nor an old message reaches the next game.
    let file = fs::read_to_string(mailbox.0.join("to_game.json")).unwrap();
    assert!(!file.contains(&game.runner_key) && !file.contains("Hello."));
}

#[test]
fn an_app_in_a_given_folder_itself_is_welcomed_and_answered() {
    let mailbox = Mailbox::new();
    let mut host = Scripted::default();
    // Without a home folder, the test stays out of the real mailboxes.
    let folders = Mailboxes::configured(
        include_str!("mailboxes.json"),
        None,
        vec![mailbox.0.clone()],
    );
    let mut game = Game::new(folders, Ready::windows(false)).unwrap();
    mailbox.app(&[hello("k3h9x0qa")]);
    until(&mut game, &mut host, &mailbox, |m| {
        m["t"] == "welcome" && m["text"] == true
    });
    app(&mailbox, 1, [status("k3h9x0qa", 2, 1), turn(3)]);
    let say = until(&mut game, &mut host, &mailbox, |m| {
        m["t"] == "say" && m["final"] == true
    });
    assert_eq!(say["text"], "Hello.");
}

#[test]
fn decision_turns_report_only_the_matched_line_after_playback_drains_or_is_cut() {
    for expected in ["completed", "interrupted", "text_only"] {
        let mailbox = Mailbox::new();
        let mut host = Scripted {
            playing: true,
            no_speaker: expected == "text_only",
            ..Scripted::default()
        };
        let mut game = Game::new(vec![mailbox.0.clone()], Ready::windows(false)).unwrap();
        let epoch = "k3h9x0qa";
        let mut greeting = hello(epoch);
        greeting.as_object_mut().unwrap().remove("fallback");
        greeting["decision_turns"] = json!(true);
        app(&mailbox, 2, [greeting]);
        let welcome = until(&mut game, &mut host, &mailbox, |m| {
            m["decision_turns"] == true
        });
        assert_eq!(welcome["decision_model"], "disabled");
        app(
            &mailbox,
            2,
            [status(epoch, 2, welcome["s"].as_u64().unwrap()), turn(3)],
        );
        let say = until(&mut game, &mut host, &mailbox, |m| {
            m["t"] == "say" && m["final"] == true
        });
        assert_eq!(host.played, [1, -2]);
        let mut ack = status(epoch, 4, say["s"].as_u64().unwrap());
        ack["gen"] = json!(1);
        app(&mailbox, 2, [ack]);
        game.beat = Instant::now();
        until(&mut game, &mut host, &mailbox, |m| {
            m["t"] == "status" && m["ack"] == 4
        });
        assert!(mailbox.host().iter().all(|m| m["t"] != "delivery"));
        if expected == "interrupted" {
            app(&mailbox, 2, [json!({"e":epoch,"s":5,"t":"cancel","gen":2})]);
        } else {
            host.playing = false;
        }
        let delivery = until(&mut game, &mut host, &mailbox, |m| m["t"] == "delivery");
        assert_eq!(delivery["status"], expected);
        assert_eq!(delivery["b"], welcome["b"]);
        assert_eq!(delivery["say"], say["s"]);
        for key in ["turn", "e", "gen"] {
            assert_eq!(delivery[key], say[key]);
        }
    }
}

fn v2(mut line: Value) -> Value {
    line["v"] = json!(2);
    line
}

fn budget_hello(epoch: &str, budget: Value) -> Value {
    let mut hello = v2(hello(epoch));
    hello["context_budget"] = budget;
    hello
}

fn first_turn(epoch: &str) -> Value {
    json!({"v": 2, "e": epoch, "s": 3, "t": "turn", "id": "g1", "gen": 1, "input": "Hi.",
        "state": {}, "offered": []})
}

#[test]
fn each_epoch_gets_its_own_context_budget_or_the_range() {
    let mailbox = Mailbox::new();
    let mut host = Scripted {
        maximum: Some(32768),
        ..Scripted::default()
    };
    let mut game = Game::new(vec![mailbox.0.clone()], Ready::windows(false)).unwrap();
    for (epoch, asked, total) in [
        ("k3h9x0q1", Some(json!({"total_tokens": 33002})), None),
        (
            "k3h9x0q2",
            Some(json!({"total_tokens": 32768})),
            Some(32768),
        ),
        ("k3h9x0q3", Some(json!({"total_tokens": 2000})), Some(2000)),
        ("k3h9x0q4", Some(json!({})), Some(8192)),
        ("k3h9x0q5", None, None),
    ] {
        mailbox.app(&[match &asked {
            Some(asked) => budget_hello(epoch, asked.clone()),
            None => v2(hello(epoch)),
        }]);
        let welcome = until(&mut game, &mut host, &mailbox, |m| {
            m["t"] == "welcome" && m["e"] == epoch && m["error"]["code"] != "not_ready"
        });
        let settings = &host.sent.last().unwrap()["session"];
        assert_eq!(settings.get("context_budget"), asked.as_ref());
        let refused = asked.is_some() && total.is_none();
        if refused {
            let error = &welcome["error"];
            assert_eq!(
                *error,
                json!({"code": "unsupported_setting", "fix": error["fix"],
                    "field": "context_budget.total_tokens", "minimum": 257, "maximum": 32768})
            );
            Message::parse_for(&welcome.to_string(), 2).unwrap();
        } else {
            let confirmed =
                total.map(|total| json!({"total_tokens": total, "maximum_tokens": 32768}));
            assert_eq!(welcome.get("context_budget"), confirmed.as_ref());
        }
        mailbox.app(&[
            v2(status(epoch, 2, welcome["s"].as_u64().unwrap())),
            first_turn(epoch),
        ]);
        until(&mut game, &mut host, &mailbox, |m| {
            m["e"] == epoch
                && if refused {
                    m["t"] == "status" && m["ack"] == 3
                } else {
                    m["t"] == "say" && m["final"] == true
                }
        });
        assert_eq!(game.linked(), !refused);
    }
    // The refused epoch gave the runner back.
    assert_eq!(host.restarts, [true, false, true, true, true, true]);
}

#[test]
fn a_bad_context_budget_is_refused_once_even_after_not_ready() {
    for budget in [
        json!({"total_tokens": 0}),
        json!({"total_tokens": -1}),
        json!({"total_tokens": 1.5}),
        json!({"total_tokens": "4000"}),
        json!({"total_tokens": null}),
        json!({"total_tokens": 256}),
        json!(null),
        json!(4000),
    ] {
        for late in [false, true] {
            let mailbox = Mailbox::new();
            let mut host = Scripted {
                loading: late,
                maximum: Some(32768),
                ..Scripted::default()
            };
            let ready = if late {
                Ready::waiting()
            } else {
                Ready::windows(false)
            };
            let mut game = Game::new(vec![mailbox.0.clone()], ready).unwrap();
            mailbox.app(&[budget_hello("k3h9x0qa", budget.clone())]);
            if late {
                let wait = until(&mut game, &mut host, &mailbox, |m| m["t"] == "welcome");
                assert_eq!(wait["error"]["code"], "not_ready");
                mailbox.app(&[v2(status("k3h9x0qa", 2, 1))]);
                host.loading = false;
                game.activate(Ready::windows(false));
            }
            let refused = until(&mut game, &mut host, &mailbox, |m| {
                m["error"]["code"] == "unsupported_setting"
            });
            assert_eq!(refused["error"]["minimum"], 257);
            assert_eq!(host.sent[0]["session"]["context_budget"], budget);
            // Only heartbeats follow, whatever becomes ready later.
            mailbox.app(&[v2(status("k3h9x0qa", 3, refused["s"].as_u64().unwrap()))]);
            game.activate(Ready::windows(false));
            game.offer_voice(|_| true);
            until(&mut game, &mut host, &mailbox, |m| m["ack"] == 3);
            for _ in 0..3 {
                game.tick_with(&mut host, false).unwrap();
            }
            assert!(mailbox.host().iter().all(|m| m["t"] == "status"));
            assert!(!game.linked() && !game.configuring());
            assert_eq!(
                (host.sent.len(), &host.restarts[..]),
                (1, &[true, false][..])
            );
        }
    }
}

#[test]
fn an_older_runner_that_echoes_a_context_budget_confirms_nothing() {
    let mailbox = Mailbox::new();
    let mut host = Scripted::default();
    let mut game = Game::new(vec![mailbox.0.clone()], Ready::windows(false)).unwrap();
    mailbox.app(&[budget_hello("k3h9x0qa", json!({"total_tokens": 4000}))]);
    let welcome = until(&mut game, &mut host, &mailbox, |m| m["text"] == true);
    assert!(welcome.get("context_budget").is_none());
    mailbox.app(&[
        v2(status("k3h9x0qa", 2, welcome["s"].as_u64().unwrap())),
        first_turn("k3h9x0qa"),
    ]);
    let say = until(&mut game, &mut host, &mailbox, |m| m["final"] == true);
    assert_eq!(say["text"], "Hello.");
}

#[test]
fn a_desktop_game_can_ask_again_after_its_context_budget_is_refused() {
    let mailbox = Mailbox::new();
    let mut group = desktop::DesktopGroup::new(vec![mailbox.0.clone()], |_| true);
    let mut host = Scripted {
        maximum: Some(8192),
        ..Scripted::default()
    };
    let mut answer = |epoch: &str, total: u64| {
        mailbox.app(&[budget_hello(epoch, json!({"total_tokens": total}))]);
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut s = 1;
        let welcome = loop {
            group_tick(&mut group, &mut host, false).unwrap();
            let mail = mailbox.host();
            if let Some(found) = mail.iter().find(|m| {
                m["t"] == "welcome" && m["e"] == epoch && m["error"]["code"] != "not_ready"
            }) {
                break found.clone();
            }
            assert!(Instant::now() < deadline, "{mail:?}");
            s += 1;
            mailbox.app(&[v2(status(epoch, s, 0))]);
            std::thread::sleep(Duration::from_millis(5));
        };
        for _ in 0..3 {
            group_tick(&mut group, &mut host, false).unwrap();
        }
        (welcome, group.selected_lease().is_some())
    };
    let (refused, leased) = answer("k3h9x0qa", 33002);
    assert_eq!(refused["error"]["maximum"], 8192);
    assert!(!leased);
    let (welcome, leased) = answer("k3h9x0qb", 8192);
    assert_eq!(welcome["context_budget"]["total_tokens"], 8192);
    assert!(leased);
}

#[test]
fn each_epoch_gets_its_own_reply_limit_or_the_range() {
    let mailbox = Mailbox::new();
    let mut host = Scripted {
        maximum: Some(32768),
        ..Scripted::default()
    };
    let mut game = Game::new(vec![mailbox.0.clone()], Ready::windows(false)).unwrap();
    for (epoch, limit, budget, most) in [
        ("k3h9x0q1", Some(60), None, None),
        ("k3h9x0q2", Some(8192), None, Some(8191)),
        ("k3h9x0q3", Some(2000), None, None),
        ("k3h9x0q4", None, None, None),
        ("k3h9x0q5", Some(2000), Some(2000), Some(1999)),
        ("k3h9x0q6", Some(8192), Some(10_000), None),
    ] {
        let mut greeting = v2(hello(epoch));
        if let Some(limit) = limit {
            greeting["max_output_tokens"] = json!(limit);
        }
        if let Some(total) = budget {
            greeting["context_budget"] = json!({"total_tokens": total});
        }
        mailbox.app(&[greeting]);
        let welcome = until(&mut game, &mut host, &mailbox, |m| {
            m["t"] == "welcome" && m["e"] == epoch && m["error"]["code"] != "not_ready"
        });
        let asked = limit.map(|limit| json!(limit));
        let settings = &host.sent.last().unwrap()["session"];
        assert_eq!(settings.get("max_output_tokens"), asked.as_ref());
        Message::parse_for(&welcome.to_string(), 2).unwrap();
        if let Some(most) = most {
            let error = &welcome["error"];
            assert_eq!(
                *error,
                json!({"code": "unsupported_setting", "fix": error["fix"],
                    "field": "max_output_tokens", "minimum": 1, "maximum": most})
            );
            let fix = error["fix"].as_str().unwrap();
            assert!(fix.contains(&format!("max_output_tokens of 1 to {most} tokens")));
            assert!(welcome.get("max_output_tokens").is_none());
        } else {
            assert_eq!(welcome.get("max_output_tokens"), asked.as_ref());
        }
        mailbox.app(&[
            v2(status(epoch, 2, welcome["s"].as_u64().unwrap())),
            first_turn(epoch),
        ]);
        until(&mut game, &mut host, &mailbox, |m| {
            m["e"] == epoch
                && if most.is_some() {
                    m["t"] == "status" && m["ack"] == 3
                } else {
                    m["t"] == "say" && m["final"] == true
                }
        });
        assert_eq!(game.linked(), most.is_none());
    }
}

#[test]
fn a_reply_cut_at_its_limit_plays_to_its_end() {
    for confirmed in [true, false] {
        let mailbox = Mailbox::new();
        let mut host = Scripted {
            maximum: confirmed.then_some(8192),
            cuts: true,
            ..Scripted::default()
        };
        let mut game = Game::new(vec![mailbox.0.clone()], Ready::windows(false)).unwrap();
        let mut greeting = v2(hello("k3h9x0qa"));
        greeting.as_object_mut().unwrap().remove("fallback");
        greeting["decision_turns"] = json!(true);
        greeting["max_output_tokens"] = json!(60);
        mailbox.app(&[greeting]);
        let welcome = until(&mut game, &mut host, &mailbox, |m| m["text"] == true);
        assert_eq!(welcome.get("max_output_tokens").is_some(), confirmed);
        let silenced = host.silenced;
        mailbox.app(&[
            v2(status("k3h9x0qa", 2, welcome["s"].as_u64().unwrap())),
            first_turn("k3h9x0qa"),
        ]);
        let delivery = until(&mut game, &mut host, &mailbox, |m| m["t"] == "delivery");
        let mail = mailbox.host();
        let say = mail.iter().find(|m| m["final"] == true).unwrap();
        assert_eq!(host.played, [1, -2]);
        assert_eq!(delivery["status"], "completed");
        assert_eq!(say["text"], "Hello.");
        let incomplete = confirmed.then_some(&Value::Bool(true));
        assert_eq!(say.get("incomplete"), incomplete);
        // The turn itself silences what played before it.
        assert_eq!(host.silenced, silenced + 1);
    }
}

#[test]
fn a_stopped_reply_is_cut_to_what_was_heard_before_the_next_request() {
    let mailbox = Mailbox::new();
    let mut host = Scripted::default();
    let mut game = Game::new(vec![mailbox.0.clone()], Ready::windows(false)).unwrap();
    let cut = |item: &str| {
        json!({"type": "conversation.item.truncate", "event_id": HEARD, "item_id": item,
            "content_index": 0, "audio_end_ms": 40})
    };
    let turn = |s: u64, round: u64| {
        json!({"v": 1, "e": "k3h9x0qa", "s": s, "t": "turn", "id": format!("g{round}"), "gen": round,
            "input": "Hi.", "state": {}, "offered": []})
    };
    // The kinds that the runner got since the last look. The state is a message of its own.
    let mut looked = 0;
    let mut sent = |host: &Scripted| {
        let kinds: Vec<_> = host.sent[looked..]
            .iter()
            .map(|event| event["type"].as_str().unwrap().to_owned())
            .filter(|kind| kind != "session.update")
            .collect();
        looked = host.sent.len();
        kinds
    };
    let truncate = "conversation.item.truncate";
    let input = "conversation.item.create";

    mailbox.app(&[hello("k3h9x0qa")]);
    until(&mut game, &mut host, &mailbox, |m| m["text"] == true);
    mailbox.app(&[status("k3h9x0qa", 2, 1), turn(3, 1)]);
    until(&mut game, &mut host, &mailbox, |m| m["final"] == true);
    assert!(!sent(&host).contains(&truncate.to_owned()));

    // The reply is complete but still plays. The next turn must not see what was not heard.
    (host.playing, host.hangs) = (true, true);
    host.heard = vec![cut("said")];
    mailbox.app(&[turn(4, 2)]);
    game.tick_with(&mut host, false).unwrap();
    let mut kinds = sent(&host);
    assert_eq!(kinds[..2], [truncate, input], "{kinds:?}");
    let deadline = Instant::now() + Duration::from_secs(5);
    while kinds.last().unwrap() != "response.create" {
        assert!(Instant::now() < deadline, "{kinds:?}");
        game.tick_with(&mut host, false).unwrap();
        kinds.extend(sent(&host));
    }

    // This one is not complete, so it is cancelled first.
    host.heard = vec![cut("said"), cut("then")];
    mailbox.app(&[turn(5, 3)]);
    game.tick_with(&mut host, false).unwrap();
    let kinds = sent(&host);
    assert_eq!(
        kinds[..3],
        ["response.cancel", truncate, truncate],
        "{kinds:?}"
    );

    // A runner that refuses it changes nothing.
    let noted = game.link.out.log.len();
    host.events
        .push_back(json!({"type": "error", "error": {"event_id": HEARD, "message": "No."}}));
    game.tick_with(&mut host, false).unwrap();
    assert!(host.events.is_empty());
    assert_eq!(game.link.out.log.len(), noted, "{:?}", game.link.out.log);

    // The items of the last session mean nothing to the next one.
    let before = host.sent.len();
    host.heard = vec![cut("said")];
    mailbox.app(&[hello("m4j0y1rb")]);
    until(&mut game, &mut host, &mailbox, |m| m["e"] == "m4j0y1rb");
    assert_eq!(host.restarts, [true, true]);
    assert!(host.heard.is_empty());
    assert!(host.sent[before..].iter().all(|e| e["type"] != truncate));

    // This session ends while the runner's events are read, and the next one opens on the next tick.
    host.withheld = true;
    let mut first = turn(3, 1);
    first["e"] = json!("m4j0y1rb");
    mailbox.app(&[status("m4j0y1rb", 2, 1), first]);
    let before = host.sent.len();
    let deadline = Instant::now() + Duration::from_secs(5);
    let refused = loop {
        game.tick_with(&mut host, false).unwrap();
        if let Some(sent) = (host.sent[before..].iter()).find(|event| event["type"] == input) {
            break sent["event_id"].clone();
        }
        assert!(Instant::now() < deadline);
    };
    let before = host.sent.len();
    host.events = [json!({"type": "error", "error": {"event_id": refused}})].into();
    (host.withheld, host.heard) = (false, vec![cut("said")]);
    game.tick_with(&mut host, false).unwrap();
    assert!(game.link.session().is_none() && host.heard.is_empty());
    mailbox.app(&[hello("p7w2c5td")]);
    until(&mut game, &mut host, &mailbox, |m| m["e"] == "p7w2c5td");
    assert_eq!(host.restarts, [true, true, true]);
    assert!(host.sent[before..].iter().all(|e| e["type"] != truncate));
}

#[test]
fn a_reply_that_fails_while_it_plays_is_cut_on_the_next_tick() {
    let mailbox = Mailbox::new();
    let mut host = Scripted {
        hangs: true,
        ..Scripted::default()
    };
    let mut game = Game::new(vec![mailbox.0.clone()], Ready::windows(false)).unwrap();
    mailbox.app(&[hello("k3h9x0qa")]);
    until(&mut game, &mut host, &mailbox, |m| m["text"] == true);
    let mut turn = first_turn("k3h9x0qa");
    turn["v"] = json!(1);
    mailbox.app(&[status("k3h9x0qa", 2, 1), turn]);
    let deadline = Instant::now() + Duration::from_secs(5);
    let request = loop {
        game.tick_with(&mut host, false).unwrap();
        if let Some(sent) = (host.sent.iter()).find(|event| event["type"] == "response.create") {
            break sent["response"]["metadata"].clone();
        }
        assert!(Instant::now() < deadline);
    };
    let response = |status| json!({"id": "reply", "status": status, "metadata": request});
    host.events.extend([
        json!({"type": "response.created", "response": response("in_progress")}),
        json!({"type": "response.output_audio.delta", "response_id": "reply", "item_id": "said",
            "delta": STANDARD.encode([1, 0])}),
        json!({"type": "response.done", "response": response("failed")}),
    ]);
    let heard = json!({"type": "conversation.item.truncate", "item_id": "said"});
    host.heard = vec![heard.clone()];
    game.tick_with(&mut host, false).unwrap();
    assert!(host.heard.is_empty() && !host.sent.contains(&heard));
    game.tick_with(&mut host, false).unwrap();
    assert!(host.sent.contains(&heard));
}

fn timeout_hello(epoch: &str) -> Value {
    let mut hello = v2(hello(epoch));
    hello["ask_timeout"] = json!(true);
    hello
}

#[test]
fn each_epoch_learns_from_its_own_runner_whether_it_can_set_an_ask_timeout() {
    for late in [false, true] {
        let mailbox = Mailbox::new();
        let (mut game, mut host) = if late {
            waiting(&mailbox)
        } else {
            let game = Game::new(vec![mailbox.0.clone()], Ready::windows(false)).unwrap();
            (game, Scripted::default())
        };
        for (epoch, asked, patient) in [
            ("k3h9x0q1", true, true),
            ("k3h9x0q2", false, true),
            ("k3h9x0q3", true, false),
            ("k3h9x0q4", true, true),
        ] {
            host.patient = patient;
            mailbox.app(&[if asked {
                timeout_hello(epoch)
            } else {
                v2(hello(epoch))
            }]);
            if host.loading {
                let wait = until(&mut game, &mut host, &mailbox, |m| m["t"] == "welcome");
                assert_eq!(wait["error"]["code"], "not_ready");
                assert!(wait.get("ask_timeout").is_none());
                mailbox.app(&[v2(status(epoch, 2, 1))]);
                host.loading = false;
                game.activate(Ready::windows(false));
            }
            let welcome = until(&mut game, &mut host, &mailbox, |m| {
                m["e"] == epoch && m["text"] == true
            });
            let confirmed = asked && patient;
            assert_eq!(welcome.get("ask_timeout").is_some(), confirmed, "{epoch}");
            let request = |s: u64, timeout: Option<u64>| {
                let mut ask = json!({"v": 2, "e": epoch, "s": s, "t": "ask", "id": s.to_string(),
                    "instructions": "Count.", "input": "Two."});
                if let Some(timeout) = timeout {
                    ask["timeout_ms"] = json!(timeout);
                }
                ask
            };
            mailbox.app(&[
                v2(status(epoch, 3, welcome["s"].as_u64().unwrap())),
                request(4, Some(60_000)),
            ]);
            until(&mut game, &mut host, &mailbox, |m| {
                m["e"] == epoch && m["t"] == "status" && m["ack"] == 4
            });
            // Without the confirmation the host drops the request, as an older one does.
            mailbox.app(&[request(5, None)]);
            until(&mut game, &mut host, &mailbox, |m| m["id"] == "5");
            let answers: Vec<_> = (mailbox.host().iter())
                .filter(|m| m["t"] == "answer")
                .map(|m| (m["id"].clone(), m["status"].clone()))
                .collect();
            let done = |id: &str| (json!(id), json!("done"));
            if confirmed {
                assert_eq!(answers, [done("4"), done("5")]);
            } else {
                assert_eq!(answers, [done("5")]);
            }
        }
        assert!(!json!(host.sent).to_string().contains("timeout"));
    }
}

#[test]
fn each_epoch_learns_from_its_own_runner_whether_it_changes_the_prompt() {
    for (flag, late) in [
        ("exact_instructions", false),
        ("exact_instructions", true),
        ("app_reply_length", false),
        ("app_reply_length", true),
    ] {
        let mailbox = Mailbox::new();
        let (mut game, mut host) = if late {
            waiting(&mailbox)
        } else {
            let game = Game::new(vec![mailbox.0.clone()], Ready::windows(false)).unwrap();
            (game, Scripted::default())
        };
        for (epoch, asked, confirms) in [
            ("k3h9x0q1", true, true),
            ("k3h9x0q2", false, true),
            ("k3h9x0q3", true, false),
            ("k3h9x0q4", true, true),
        ] {
            host.prompts = confirms;
            host.sent.clear();
            let mut greeting = v2(hello(epoch));
            if asked {
                greeting[flag] = json!(true);
            }
            mailbox.app(&[greeting]);
            if host.loading {
                let wait = until(&mut game, &mut host, &mailbox, |m| m["t"] == "welcome");
                assert_eq!(wait["error"]["code"], "not_ready");
                assert!(wait.get(flag).is_none());
                mailbox.app(&[v2(status(epoch, 2, 1))]);
                host.loading = false;
                game.activate(Ready::windows(false));
            }
            let welcome = until(&mut game, &mut host, &mailbox, |m| {
                m["e"] == epoch && m["text"] == true
            });
            let expected = |yes: bool| yes.then_some(json!(true));
            assert_eq!(host.sent[0]["session"].get(flag).cloned(), expected(asked));
            assert_eq!(
                welcome.get(flag).cloned(),
                expected(asked && confirms),
                "{flag} {epoch}"
            );
            let instructions = "  Réponds en français, texte brut.\n";
            mailbox.app(&[
                v2(status(epoch, 3, welcome["s"].as_u64().unwrap())),
                json!({"v": 2, "e": epoch, "s": 4, "t": "ask", "id": "a",
                    "instructions": instructions, "input": "Two."}),
            ]);
            until(&mut game, &mut host, &mailbox, |m| m["id"] == "a");
            let ask = &host.sent.last().unwrap()["response"];
            assert_eq!(ask["instructions"], instructions);
            assert!(ask.get(flag).is_none());
        }
    }
}

#[test]
fn a_desktop_app_that_joins_later_can_set_an_ask_timeout() {
    let (a, b) = (Mailbox::new(), Mailbox::new());
    // The program of the first app still runs, so its runner stays loaded.
    let mut group = desktop::DesktopGroup::new(vec![a.0.clone(), b.0.clone()], |_| true);
    let mut host = Scripted {
        patient: true,
        ..Scripted::default()
    };
    let mut s = 1;
    let mut welcomed = |mailbox: &Mailbox, epoch: &str, hello: Value, expire: bool| {
        if expire {
            // The first app's last status may be left unread until its welcome is recorded. Read
            // later, it would make the silent app live again.
            shared_folder::written(&mut group);
            group_tick(&mut group, &mut host, false).unwrap();
        }
        mailbox.app(&[hello]);
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut leave = expire;
        loop {
            group_tick(&mut group, &mut host, leave).unwrap();
            leave = false;
            let mail = mailbox.host();
            if let Some(found) = mail.iter().find(|m| m["text"] == true) {
                assert_eq!(found["e"], epoch);
                return found.clone();
            }
            for early in mail.iter().filter(|m| m["t"] == "welcome") {
                assert!(early.get("ask_timeout").is_none(), "{early}");
            }
            assert!(Instant::now() < deadline, "{mail:?}");
            s += 1;
            mailbox.app(&[v2(status(epoch, s, 0))]);
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let first = welcomed(&a, "k3h9x0qa", v2(hello("k3h9x0qa")), false);
    assert!(first.get("ask_timeout").is_none());
    let second = welcomed(&b, "m4j0y1rb", timeout_hello("m4j0y1rb"), true);
    assert_eq!(second["ask_timeout"]["maximum_ms"], 2_147_483_647);
}

fn waiting(mailbox: &Mailbox) -> (Game, Scripted) {
    let game = Game::new(vec![mailbox.0.clone()], Ready::waiting()).unwrap();
    let host = Scripted {
        loading: true,
        ..Scripted::default()
    };
    (game, host)
}

fn group_tick(group: &mut desktop::DesktopGroup, host: &mut Scripted, expire: bool) -> Result<()> {
    group.poll(|game, selected| {
        if let Some(epoch) = selected {
            if !game.linked() {
                let mut waiting = Scripted {
                    loading: true,
                    ..Scripted::default()
                };
                game.tick_with(&mut waiting, false)?;
                game.activate_desktop(epoch, "test-runner-key", |_| false);
            }
            if expire && let Some(epoch) = &mut game.link.epoch {
                epoch.heard = Instant::now() - SILENT - Duration::from_secs(1);
            }
            game.tick_with(host, false)?;
        } else {
            let mut waiting = Scripted {
                loading: true,
                ..Scripted::default()
            };
            game.tick_with(&mut waiting, false)?;
        }
        Ok(None::<()>)
    })?;
    Ok(())
}

#[test]
fn desktop_guarded_promotion_retires_paused_stage_and_delivers_fresh_welcome() {
    use std::sync::mpsc::channel;

    for version in [1, 2] {
        let mailbox = Mailbox::new();
        let mut group = desktop::DesktopGroup::new(vec![mailbox.0.clone()], |_| false);
        let mut host = Scripted::default();
        let mut waiting = Scripted {
            loading: true,
            ..Scripted::default()
        };
        let (staged, reached) = channel();
        let (release, blocked) = channel();
        let (completed, results) = channel();
        let mut ready_attempts = 0;
        let mut writer = Some(
            Writer::start(move |folder, contents, current| {
                let ready =
                    contents.contains("\"t\":\"welcome\"") && contents.contains("\"text\":true");
                let gated = ready && ready_attempts < 2;
                ready_attempts += usize::from(gated);
                let result = writer::attempt(folder, contents, &|| {
                    if gated {
                        staged.send(contents.to_owned()).unwrap();
                        blocked.recv_timeout(Duration::from_secs(5)).unwrap();
                    }
                    current()
                });
                completed
                    .send((ready, result.as_ref().is_ok_and(|value| *value)))
                    .unwrap();
                result
            })
            .unwrap(),
        );
        let mut greeting = hello("k3h9x0qa");
        greeting["v"] = json!(version);
        mailbox.app(&[greeting]);
        group
            .poll(|game, _| {
                game.writer = writer.take().unwrap();
                game.tick_with(&mut waiting, false)?;
                Ok(None::<()>)
            })
            .unwrap();
        assert_eq!(
            results.recv_timeout(Duration::from_secs(5)).unwrap(),
            (false, true)
        );
        let not_ready = mailbox
            .host()
            .into_iter()
            .find(|m| m["error"]["code"] == "not_ready")
            .unwrap();
        let boot = not_ready["b"].clone();

        let mut fresh = status("k3h9x0qa", 2, 0);
        fresh["v"] = json!(version);
        mailbox.app(&[fresh.clone()]);
        group
            .poll(|game, _| {
                game.tick_with(&mut waiting, false)?;
                Ok(None::<()>)
            })
            .unwrap();
        group_tick(&mut group, &mut host, false).unwrap();
        let first = reached.recv_timeout(Duration::from_secs(5)).unwrap();
        let first: Vec<Value> = serde_json::from_str(&first).unwrap();
        let first_s = first.iter().find(|m| m["t"] == "welcome").unwrap()["s"]
            .as_u64()
            .unwrap();
        assert!(
            mailbox
                .host()
                .iter()
                .any(|m| m["error"]["code"] == "not_ready")
        );

        let mut paused = fresh.clone();
        paused["s"] = json!(3);
        paused["paused"] = json!(true);
        let early = json!({"v":version,"e":"k3h9x0qa","s":4,"t":"turn","id":"g1",
            "gen":1,"input":"Before ready","state":{"health":40},"offered":[]});
        mailbox.app(&[paused, early]);
        group_tick(&mut group, &mut host, false).unwrap();
        release.send(()).unwrap();
        loop {
            let result = results.recv_timeout(Duration::from_secs(5)).unwrap();
            if result.0 {
                assert!(!result.1);
                break;
            }
        }
        assert!(
            mailbox
                .host()
                .iter()
                .any(|m| m["error"]["code"] == "not_ready")
        );

        fresh["s"] = json!(5);
        mailbox.app(&[fresh]);
        group_tick(&mut group, &mut host, false).unwrap();
        let second = reached.recv_timeout(Duration::from_secs(5)).unwrap();
        let second: Vec<Value> = serde_json::from_str(&second).unwrap();
        let welcome = second.iter().find(|m| m["t"] == "welcome").unwrap();
        let ready_s = welcome["s"].as_u64().unwrap();
        assert!(ready_s > first_s);
        assert_eq!(welcome["e"], "k3h9x0qa");
        assert_eq!(welcome["b"], boot);
        release.send(()).unwrap();
        loop {
            let result = results.recv_timeout(Duration::from_secs(5)).unwrap();
            if result.0 {
                assert!(result.1);
                break;
            }
        }
        group_tick(&mut group, &mut host, false).unwrap();
        let before_ack = mailbox.host();
        let mut ack = status("k3h9x0qa", 6, ready_s);
        ack["v"] = json!(version);
        mailbox.app(&[ack]);
        group_tick(&mut group, &mut host, false).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !mailbox
            .host()
            .iter()
            .any(|m| m["t"] == "status" && m["ack"] == 6)
        {
            group_tick(&mut group, &mut host, false).unwrap();
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        let after_ack = mailbox.host();
        assert_ne!(before_ack, after_ack);
        assert!(
            after_ack
                .iter()
                .any(|m| m["t"] == "status" && m["ack"] == 6)
        );
        group
            .poll(|game, _| {
                let epoch = game.link.epoch.as_ref().unwrap();
                assert_eq!(epoch.e, "k3h9x0qa");
                assert!(!epoch.promoting);
                assert!(epoch.game.as_ref().unwrap().ack >= ready_s);
                Ok(None::<()>)
            })
            .unwrap();
        assert!(
            host.sent
                .iter()
                .all(|event| event["type"] != "response.create")
        );
        let turn = json!({"v":version,"e":"k3h9x0qa","s":7,"t":"turn","id":"g2",
            "gen":2,"input":"After ready","state":{"health":92},"offered":[]});
        mailbox.app(&[turn]);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !host
            .sent
            .iter()
            .any(|event| event["type"] == "response.create")
        {
            group_tick(&mut group, &mut host, false).unwrap();
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        assert_eq!(
            host.sent
                .iter()
                .filter(|event| event["type"] == "response.create")
                .count(),
            1
        );
        let sent = serde_json::to_string(&host.sent).unwrap();
        assert!(sent.contains("After ready"));
        assert!(!sent.contains("Before ready"));
    }
}

/// Stops the writer at the first ready welcome, before it replaces the file and again before it
/// records the outcome.
struct Stage {
    step: Sender<()>,
    replaced: Receiver<bool>,
}

impl Stage {
    /// Lets the writer try. Returns whether the game can read the welcome now.
    fn replace(&self) -> bool {
        self.step.send(()).unwrap();
        self.replaced.recv_timeout(Duration::from_secs(5)).unwrap()
    }

    fn record(&self) {
        self.step.send(()).unwrap();
    }
}

/// A desktop game whose ready welcome, which offers voice, is staged.
fn staged(mailbox: &Mailbox, version: u64) -> (Game, Scripted, Stage) {
    let mut greeting = hello("k3h9x0qa");
    if version == 2 {
        greeting["talk_key"] = json!(true);
    }
    staged_by(mailbox, version, greeting, |game, _| {
        game.activate_desktop("k3h9x0qa", "test-runner-key", |_| true);
    })
}

/// The same after `activate` has opened the conversation for this hello.
fn staged_by(
    mailbox: &Mailbox,
    version: u64,
    hello: Value,
    activate: impl FnOnce(&mut Game, &mut Scripted),
) -> (Game, Scripted, Stage) {
    let (mut game, mut host) = waiting(mailbox);
    let (step, steps) = channel::<()>();
    let (tried, replaced) = channel();
    let (holding, held) = channel();
    let mut first = true;
    game.writer = Writer::start(move |folder, contents, current| {
        if !first || !contents.contains("\"text\":true") {
            return writer::attempt(folder, contents, current);
        }
        first = false;
        holding.send(()).unwrap();
        let wait = || steps.recv_timeout(Duration::from_secs(5)).unwrap();
        let result = writer::attempt(folder, contents, &|| {
            wait();
            current()
        });
        tried.send(matches!(result, Ok(true))).unwrap();
        wait();
        result
    })
    .unwrap();
    app(mailbox, version, [hello]);
    until(&mut game, &mut host, mailbox, |m| m["t"] == "welcome");
    app(mailbox, version, [status("k3h9x0qa", 2, 1)]);
    game.tick_with(&mut host, false).unwrap();
    host.loading = false;
    activate(&mut game, &mut host);
    game.tick_with(&mut host, false).unwrap();
    let epoch = game.link.epoch.as_ref().unwrap();
    assert!(epoch.provisional_welcome.is_some());
    // Earlier writes are over now, so the file stays as it is until the first step.
    held.recv_timeout(Duration::from_secs(5)).unwrap();
    (game, host, Stage { step, replaced })
}

fn app<const N: usize>(mailbox: &Mailbox, version: u64, mut lines: [Value; N]) {
    for line in &mut lines {
        line["v"] = json!(version);
    }
    mailbox.app(&lines);
}

/// The `s` of the ready welcome the game can read.
fn ready(mailbox: &Mailbox) -> Option<u64> {
    let mail = mailbox.host();
    mail.iter().find(|m| m["text"] == true)?["s"].as_u64()
}

/// The first turn, with its own state.
fn turn(s: u64) -> Value {
    json!({"e": "k3h9x0qa", "s": s, "t": "turn", "id": "g1", "gen": 1, "input": "Hi.",
        "state": {"health": 92}, "offered": []})
}

/// Runs the loop until the game's `s` is acknowledged. The runner must get the turn and its state
/// once, and the game one reply.
fn answered_once(game: &mut Game, host: &mut Scripted, mailbox: &Mailbox, s: u64) {
    let say = until(game, host, mailbox, |m| {
        m["t"] == "say" && m["final"] == true
    });
    assert_eq!(
        (&say["turn"], &say["text"]),
        (&json!("g1"), &json!("Hello."))
    );
    until(game, host, mailbox, |m| m["t"] == "status" && m["ack"] == s);
    for _ in 0..5 {
        game.tick_with(host, false).unwrap();
    }
    let sent = |kind: &'static str| host.sent.iter().filter(move |event| event["type"] == kind);
    let inputs: Vec<_> = sent("conversation.item.create")
        .map(|event| event["item"]["content"][0]["text"].as_str().unwrap())
        .collect();
    let state = format!("{STATE_MARK} {{\"health\":92}}");
    assert_eq!(inputs, [state.as_str(), "Hi."]);
    assert_eq!(sent("response.create").count(), 1);
    assert_eq!(host.played, [1, -2]);
    assert_eq!(ready(mailbox), None);
}

#[test]
fn the_first_turn_is_answered_once_before_or_after_the_ready_welcome_is_recorded() {
    for version in [1, 2] {
        for (recorded, turn_first) in [(false, false), (false, true), (true, false), (true, true)] {
            let mailbox = Mailbox::new();
            let (mut game, mut host, stage) = staged(&mailbox, version);
            assert!(stage.replace());
            let ack = ready(&mailbox).unwrap();
            if recorded {
                stage.record();
                let deadline = Instant::now() + Duration::from_secs(5);
                while game.configuring() {
                    game.tick_with(&mut host, false).unwrap();
                    assert!(Instant::now() < deadline);
                }
            }
            let lines = if turn_first {
                // A turn goes before any status with the generation it raises.
                let mut after = status("k3h9x0qa", 4, ack);
                after["gen"] = json!(1);
                [turn(3), after]
            } else {
                [status("k3h9x0qa", 3, ack), turn(4)]
            };
            app(&mailbox, version, lines);
            game.tick_with(&mut host, false).unwrap();
            if !recorded {
                stage.record();
            }
            answered_once(&mut game, &mut host, &mailbox, 4);
        }
    }
}

/// The welcome can also land, and be answered, while BouBou reads the game's file. A pipe in the
/// file's place keeps that read open.
#[cfg(unix)]
#[test]
fn the_first_turn_is_answered_once_if_the_ready_welcome_lands_during_the_read() {
    use std::{
        io::Write,
        os::unix::{ffi::OsStrExt, fs::OpenOptionsExt},
    };

    for version in [1, 2] {
        for recorded in [false, true] {
            let mailbox = Mailbox::new();
            let (mut game, mut host, stage) = staged(&mailbox, version);
            let path = mailbox.0.join("to_boubou.txt");
            let before = fs::read(&path).unwrap();
            fs::remove_file(&path).unwrap();
            let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
            // SAFETY: the path is terminated and outlives the call.
            assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
            let stage = std::thread::scope(|scope| {
                let answer = scope.spawn(|| {
                    // Without waiting, the pipe opens only once BouBou is reading it.
                    let mut options = fs::OpenOptions::new();
                    options.write(true).custom_flags(libc::O_NONBLOCK);
                    let deadline = Instant::now() + Duration::from_secs(5);
                    let mut pipe = loop {
                        match options.open(&path) {
                            Ok(pipe) => break pipe,
                            Err(error) => assert!(Instant::now() < deadline, "{error}"),
                        }
                        std::thread::yield_now();
                    };
                    assert!(stage.replace());
                    let ack = ready(&mailbox).unwrap();
                    if recorded {
                        stage.record();
                        // Usually enough for the receipt. The turn counts once either way.
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    // The next read finds an ordinary file with the same lines.
                    fs::remove_file(&path).unwrap();
                    fs::write(&path, &before).unwrap();
                    app(&mailbox, version, [status("k3h9x0qa", 3, ack), turn(4)]);
                    pipe.write_all(&fs::read(&path).unwrap()).unwrap();
                    stage
                });
                game.tick_with(&mut host, false).unwrap();
                answer.join().unwrap()
            });
            if !recorded {
                stage.record();
            }
            answered_once(&mut game, &mut host, &mailbox, 4);
        }
    }
}

#[test]
fn a_ready_welcome_that_is_never_recorded_does_not_hold_the_game() {
    for version in [1, 2] {
        let mailbox = Mailbox::new();
        let (mut game, mut host, stage) = staged(&mailbox, version);
        assert!(stage.replace());
        let ack = ready(&mailbox).unwrap();
        app(&mailbox, version, [status("k3h9x0qa", 3, ack), turn(4)]);
        game.tick_with(&mut host, false).unwrap();
        game.link.epoch.as_mut().unwrap().heard = Instant::now() - SILENT - HEARTBEAT;
        game.tick_with(&mut host, false).unwrap();
        assert!(game.link.epoch.is_none() && !game.linked());
        // The game heard nothing either, so it starts over while the writer is still stuck.
        app(&mailbox, version, [hello("m4j0y1rb")]);
        game.tick_with(&mut host, false).unwrap();
        assert_eq!(game.link.epoch.as_ref().unwrap().e, "m4j0y1rb");
        stage.record();
        let welcome = until(&mut game, &mut host, &mailbox, |m| m["e"] == "m4j0y1rb");
        assert_eq!(welcome["error"]["code"], "not_ready");
        assert!(!json!(host.sent).to_string().contains("Hi."));
    }
}

#[test]
fn a_turn_sent_before_a_ready_welcome_that_failed_to_land_is_still_too_early() {
    for version in [1, 2] {
        let mailbox = Mailbox::new();
        let (mut game, mut host, stage) = staged(&mailbox, version);
        // A folder in the file's place makes the replacement fail.
        let path = mailbox.0.join("to_game.json");
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(!stage.replace());
        let mut early = turn(3);
        early["input"] = json!("Too early.");
        app(&mailbox, version, [early]);
        game.tick_with(&mut host, false).unwrap();
        stage.record();
        let deadline = Instant::now() + Duration::from_secs(1);
        while game.link.epoch.as_ref().unwrap().handled < 3 {
            game.tick_with(&mut host, false).unwrap();
            assert!(Instant::now() < deadline);
        }
        // The writer keeps trying the same line.
        fs::remove_dir(&path).unwrap();
        until(&mut game, &mut host, &mailbox, |m| m["text"] == true);
        let ack = ready(&mailbox).unwrap();
        app(&mailbox, version, [status("k3h9x0qa", 4, ack), turn(5)]);
        answered_once(&mut game, &mut host, &mailbox, 5);
    }
}

#[test]
fn a_microphone_lost_before_the_session_opens_brings_no_early_welcome() {
    for version in [1, 2] {
        let mailbox = Mailbox::new();
        let (mut game, mut host) = waiting(&mailbox);
        app(&mailbox, version, [hello("k3h9x0qa")]);
        game.tick_with(&mut host, false).unwrap();
        app(&mailbox, version, [status("k3h9x0qa", 2, 1)]);
        game.tick_with(&mut host, false).unwrap();
        host.loading = false;
        game.activate_desktop("k3h9x0qa", "test-runner-key", |_| true);
        game.voice_lost();
        // The runner has not confirmed the session yet.
        assert!(game.link.epoch.as_ref().unwrap().waiting.is_empty());
        // Fresh, so that a slow machine does not hold the welcome back.
        app(&mailbox, version, [status("k3h9x0qa", 3, 1)]);
        let welcome = until(&mut game, &mut host, &mailbox, |m| m["text"] == true);
        assert_eq!(welcome["voice"], false);
    }
}

#[test]
fn a_lost_microphone_takes_back_a_ready_welcome_that_has_not_landed() {
    for version in [1, 2] {
        let mailbox = Mailbox::new();
        let (mut game, mut host, stage) = staged(&mailbox, version);
        game.voice_lost();
        game.tick_with(&mut host, false).unwrap();
        assert_eq!(stage.replace(), version == 1);
        stage.record();
        // Fresh, so that a slow machine does not hold the next welcome back.
        app(&mailbox, version, [status("k3h9x0qa", 3, 1)]);
        let welcome = until(&mut game, &mut host, &mailbox, |m| m["text"] == true);
        assert_eq!(welcome["voice"], false);
    }
}

#[test]
fn the_first_turn_is_answered_once_if_the_microphone_stops_while_the_welcome_lands() {
    for version in [1, 2] {
        let mailbox = Mailbox::new();
        let (mut game, mut host, stage) = staged(&mailbox, version);
        assert!(stage.replace());
        let first = ready(&mailbox).unwrap();
        // The game answers the welcome that offers voice before BouBou can correct it.
        game.voice_lost();
        app(&mailbox, version, [status("k3h9x0qa", 3, first), turn(4)]);
        game.tick_with(&mut host, false).unwrap();
        stage.record();
        // Version 1 was never offered voice, so no newer welcome follows.
        let ack = if version == 1 {
            first
        } else {
            let newer = until(&mut game, &mut host, &mailbox, |m| m["voice"] == false);
            newer["s"].as_u64().unwrap()
        };
        let mut answer = status("k3h9x0qa", 5, ack);
        answer["gen"] = json!(1);
        app(&mailbox, version, [answer]);
        answered_once(&mut game, &mut host, &mailbox, 5);
    }
}

#[test]
fn a_decision_model_withdrawn_while_the_ready_welcome_lands_is_reported() {
    for (landed, recorded) in [(false, false), (true, false), (true, true)] {
        let mailbox = Mailbox::new();
        let mut asking = hello("k3h9x0qa");
        asking["decision_model"] = json!("enabled");
        let (mut game, mut host, stage) = staged_by(&mailbox, 2, asking, |game, host| {
            host.decides = true;
            game.activate(Ready::windows(true));
            game.link.epoch.as_mut().unwrap().guarded_promotion = true;
            // The model is asked for once the session is open.
            game.tick_with(host, false).unwrap();
        });
        if landed {
            assert!(stage.replace());
            let mail = mailbox.host();
            assert!(mail.iter().any(|m| m["decision_model"] == "enabled"));
        }
        if recorded {
            stage.record();
            let deadline = Instant::now() + Duration::from_secs(5);
            while game.configuring() {
                game.tick_with(&mut host, false).unwrap();
                assert!(Instant::now() < deadline);
            }
        }
        host.events.push_back(json!({"type": "session.updated",
            "session": {"id": "session", "decision_model": "disabled"}}));
        game.tick_with(&mut host, false).unwrap();
        if !landed {
            assert!(!stage.replace());
        }
        if !recorded {
            stage.record();
        }
        // Fresh, so that a slow machine does not hold the next welcome back.
        app(&mailbox, 2, [status("k3h9x0qa", 3, 1)]);
        let newest = until(&mut game, &mut host, &mailbox, |m| {
            m["decision_model"] == "unavailable"
        });
        // The chat goes on.
        let ack = newest["s"].as_u64().unwrap();
        app(&mailbox, 2, [status("k3h9x0qa", 4, ack), turn(5)]);
        answered_once(&mut game, &mut host, &mailbox, 5);
    }
}

#[test]
fn desktop_lease_tracks_same_folder_epochs_and_waits_for_retirement() {
    for version in [1, 2] {
        let a = Mailbox::new();
        let b = Mailbox::new();
        let canonical_a = a.0.canonicalize().unwrap();
        let canonical_b = b.0.canonicalize().unwrap();
        let mut group = desktop::DesktopGroup::new(vec![a.0.join("."), b.0.clone()], |_| false);
        let mut waiting = Scripted {
            loading: true,
            ..Scripted::default()
        };
        let send = |mailbox: &Mailbox, mut value: Value| {
            value["v"] = json!(version);
            mailbox.app(&[value]);
        };
        let poll = |group: &mut desktop::DesktopGroup, host: &mut Scripted| {
            group
                .poll(|game, _| {
                    game.tick_with(host, false)?;
                    Ok(None::<()>)
                })
                .unwrap();
        };

        send(&a, hello("k3h9x0qa"));
        poll(&mut group, &mut waiting);
        assert_eq!(group.selected_lease(), None);
        send(&a, status("k3h9x0qa", 2, 0));
        poll(&mut group, &mut waiting);
        assert_eq!(group.selected_lease(), Some((canonical_a.as_path(), true)));

        send(&a, hello("k3h9x0qb"));
        poll(&mut group, &mut waiting);
        assert_eq!(group.selected_lease(), Some((canonical_a.as_path(), false)));
        let mut paused = status("k3h9x0qb", 2, 0);
        paused["paused"] = json!(true);
        send(&a, paused);
        poll(&mut group, &mut waiting);
        assert_eq!(group.selected_lease(), Some((canonical_a.as_path(), false)));
        send(&a, status("k3h9x0qb", 3, 0));
        poll(&mut group, &mut waiting);
        assert_eq!(group.selected_lease(), Some((canonical_a.as_path(), true)));

        send(&b, hello("k3h9x0qc"));
        poll(&mut group, &mut waiting);
        send(&b, status("k3h9x0qc", 2, 0));
        poll(&mut group, &mut waiting);
        assert_eq!(group.selected_lease(), Some((canonical_a.as_path(), true)));
        group
            .poll(|game, selected| {
                if selected.is_some() {
                    game.link.epoch.as_mut().unwrap().heard =
                        Instant::now() - SILENT - Duration::from_secs(1);
                }
                game.tick_with(&mut waiting, false)?;
                Ok(None::<()>)
            })
            .unwrap();
        assert_eq!(group.selected_lease(), None);
        poll(&mut group, &mut waiting);
        assert_eq!(group.selected_lease(), Some((canonical_b.as_path(), true)));
    }
}

#[test]
fn desktop_lease_rejects_a_new_refused_epoch() {
    let a = Mailbox::new();
    let mut group = desktop::DesktopGroup::new(vec![a.0.clone()], |_| false);
    let mut waiting = Scripted {
        loading: true,
        ..Scripted::default()
    };
    let poll = |group: &mut desktop::DesktopGroup, host: &mut Scripted| {
        group
            .poll(|game, _| {
                game.tick_with(host, false)?;
                Ok(None::<()>)
            })
            .unwrap();
    };
    a.app(&[hello("k3h9x0qa")]);
    poll(&mut group, &mut waiting);
    a.app(&[status("k3h9x0qa", 2, 0)]);
    poll(&mut group, &mut waiting);
    assert!(group.selected_lease().is_some());
    let mut refused = hello("k3h9x0qb");
    refused["v"] = json!(VERSION + 2);
    a.app(&[refused]);
    poll(&mut group, &mut waiting);
    assert_eq!(group.selected_lease(), None);
}

/// Setup must leave such a game alone, although no runner has started for it.
#[test]
fn a_game_that_pauses_before_it_gets_the_runner_holds_the_desktop() {
    let mailbox = Mailbox::new();
    let mut group = desktop::DesktopGroup::new(vec![mailbox.0.clone()], |_| false);
    let mut host = Scripted::default();
    mailbox.app(&[hello("k3h9x0qa")]);
    group_tick(&mut group, &mut host, false).unwrap();
    assert!(!group.holds());
    let mut paused = status("k3h9x0qa", 2, 0);
    paused["paused"] = json!(true);
    mailbox.app(&[paused]);
    group_tick(&mut group, &mut host, false).unwrap();
    assert_eq!(group.selected_lease(), None);
    assert!(group.holds());
    group
        .poll(|game, _| {
            game.link.epoch.as_mut().unwrap().heard = Instant::now() - SILENT * 2;
            Ok(None::<()>)
        })
        .unwrap();
    group_tick(&mut group, &mut host, false).unwrap();
    assert!(!group.holds());
}

/// Going through the main menu to load a save takes longer than `SILENT`.
#[test]
fn a_quiet_game_that_still_runs_keeps_the_runner_for_its_next_save() {
    for version in [1, 2] {
        let mailbox = Mailbox::new();
        let folder = mailbox.0.canonicalize().unwrap();
        let mut group =
            desktop::DesktopGroup::new(vec![mailbox.0.clone()], |app| app == App::Named("example"));
        let mut host = Scripted::default();
        app(&mailbox, version, [hello("k3h9x0qa")]);
        group_tick(&mut group, &mut host, false).unwrap();
        app(&mailbox, version, [status("k3h9x0qa", 2, 0)]);
        for _ in 0..2 {
            group_tick(&mut group, &mut host, false).unwrap();
        }
        assert_eq!(host.restarts, [true]);

        let mut tick = |group: &mut desktop::DesktopGroup, expire| {
            group_tick(group, &mut host, expire).unwrap();
            let (kept, eligible) = group.selected_lease().expect("the runner stays");
            assert_eq!(kept, folder);
            eligible
        };
        assert!(!tick(&mut group, true), "its session ends");
        assert!(!tick(&mut group, false));
        // The save starts with a long pause.
        let mut paused = status("k3h9x0qb", 2, 0);
        paused["paused"] = json!(true);
        for line in [hello("k3h9x0qb"), paused] {
            app(&mailbox, version, [line]);
            assert!(!tick(&mut group, false));
            group.kept.as_mut().unwrap().1 = Instant::now();
        }
        assert!(!tick(&mut group, false));
        app(&mailbox, version, [status("k3h9x0qb", 3, 0)]);
        assert!(tick(&mut group, false));
        tick(&mut group, false);
        assert_eq!(host.restarts, [true, false, true]);
    }
}

#[test]
fn a_kept_runner_is_released_when_nobody_can_come_back_for_it() {
    for reason in ["ended", "late", "other", "refused", "stuck"] {
        let (a, b) = (Mailbox::new(), Mailbox::new());
        let runs = Arc::new(AtomicBool::new(true));
        let still = Arc::clone(&runs);
        let folders = vec![a.0.clone(), b.0.clone()];
        let mut group = desktop::DesktopGroup::new(folders, move |_| still.load(Ordering::Relaxed));
        let mut host = Scripted::default();
        let mut look = |group: &mut _, expire| group_tick(group, &mut host, expire).unwrap();
        a.app(&[hello("k3h9x0qa")]);
        look(&mut group, false);
        a.app(&[status("k3h9x0qa", 2, 0)]);
        look(&mut group, false);
        if reason == "stuck" {
            // The game is there, but the runner no longer answers. The next one may.
            group
                .poll(|game, _| {
                    game.link.close("the runner did not acknowledge a request");
                    Ok(None::<()>)
                })
                .unwrap();
            assert_eq!(group.selected_lease(), None, "{reason}");
            continue;
        }
        look(&mut group, true);
        assert!(group.selected_lease().is_some(), "{reason}");
        let mut next = None;
        match reason {
            "ended" => runs.store(false, Ordering::Relaxed),
            "late" => group.kept.as_mut().unwrap().1 = Instant::now(),
            "refused" => {
                let mut refused = hello("k3h9x0qb");
                refused["v"] = json!(VERSION + 2);
                a.app(&[refused]);
            }
            _ => {
                b.app(&[hello("k3h9x0qc")]);
                look(&mut group, false);
                b.app(&[status("k3h9x0qc", 2, 0)]);
                next = Some(b.0.canonicalize().unwrap());
            }
        }
        look(&mut group, false);
        let lease = group.selected_lease().map(|(folder, _)| folder);
        assert_eq!(lease, next.as_deref(), "{reason}");
    }
}

#[test]
fn a_quiet_game_is_let_go_sooner_once_its_program_has_ended() {
    // Whether its program was seen and still runs, for how long it was quiet, and if the link closes.
    for (seen, runs, quiet, closes) in [
        (true, false, 2_500, true),
        (true, false, 1_000, false),
        (true, true, 2_500, false),
        (true, true, 5_500, true),
        // BouBou cannot recognize this program.
        (false, false, 2_500, false),
        (false, false, 5_500, true),
    ] {
        let mailbox = Mailbox::new();
        let running = Arc::new(AtomicBool::new(seen));
        let still = Arc::clone(&running);
        let mut group = desktop::DesktopGroup::new(vec![mailbox.0.clone()], move |_| {
            still.load(Ordering::Relaxed)
        });
        let mut host = Scripted::default();
        for line in [hello("k3h9x0qa"), status("k3h9x0qa", 2, 0)] {
            mailbox.app(&[line]);
            group_tick(&mut group, &mut host, false).unwrap();
        }
        group_tick(&mut group, &mut host, false).unwrap();
        running.store(runs, Ordering::Relaxed);
        group
            .poll(|game, _| {
                game.link.epoch.as_mut().unwrap().heard -= Duration::from_millis(quiet);
                Ok(None::<()>)
            })
            .unwrap();
        group_tick(&mut group, &mut host, false).unwrap();
        let mut open = None;
        group
            .poll(|game, _| {
                open = Some(game.link.epoch.is_some());
                Ok(None::<()>)
            })
            .unwrap();
        assert_eq!(open, Some(!closes), "{seen} {runs} {quiet}");
        // Only a game that still runs keeps the runner for its next save.
        assert_eq!(
            group.selected_lease().is_some(),
            !closes || runs,
            "{seen} {runs} {quiet}"
        );
    }
}

/// As if BouBou had last looked at this mailbox so much earlier.
fn away(game: &mut Game, ms: u64) {
    let time = Duration::from_millis(ms);
    game.beat -= time;
    if let Some(epoch) = &mut game.link.epoch {
        epoch.heard -= time;
        if let Some(status) = &mut epoch.game {
            status.at -= time;
        }
    }
}

#[test]
fn a_waiting_game_that_went_quiet_during_the_handoff_does_not_start_the_runner() {
    for version in [1, 2] {
        // In milliseconds: how long BouBou does not look, and the time on the status that B
        // writes meanwhile.
        for (gap, unread, starts) in [
            (5_400, Some(-5_300), false),
            (2_600, Some(-2_500), false),
            (2_600, None, false),
            (5_400, Some(0), true),
            // The clock was set back. Nothing shows how old the status is.
            (5_400, Some(3_600_000), false),
        ] {
            let (a, b) = (Mailbox::new(), Mailbox::new());
            let mut group = desktop::DesktopGroup::new(vec![a.0.clone(), b.0.clone()], |_| false);
            let mut host = Scripted::default();
            let mut look = |group: &mut _, expire| group_tick(group, &mut host, expire).unwrap();
            for (mailbox, epoch) in [(&a, "k3h9x0qa"), (&b, "k3h9x0qb")] {
                app(mailbox, version, [hello(epoch)]);
                look(&mut group, false);
                app(mailbox, version, [status(epoch, 2, 0)]);
                look(&mut group, false);
            }
            // A leaves. BouBou stops its runner and looks at no mailbox meanwhile.
            look(&mut group, true);
            assert_eq!(group.selected_lease(), None);
            group
                .poll(|game, _| {
                    away(game, gap);
                    Ok(None::<()>)
                })
                .unwrap();
            if let Some(ms) = unread {
                app(&b, version, [status("k3h9x0qb", 3, 0)]);
                b.date(ms);
            }

            look(&mut group, false);
            let folder = b.0.canonicalize().unwrap();
            let lease = Some((folder.as_path(), true));
            let case = format!("v{version}, unread {unread:?}");
            assert_eq!(group.selected_lease(), lease.filter(|_| starts), "{case}");
            if starts {
                continue;
            }
            // B was only slow.
            for (s, paused) in [(4, true), (5, false)] {
                let mut fresh = status("k3h9x0qb", s, 0);
                fresh["paused"] = json!(paused);
                app(&b, version, [fresh]);
                look(&mut group, false);
                assert_eq!(group.selected_lease(), lease.filter(|_| !paused), "{case}");
            }
        }
    }
}

/// The clock of a network folder can be wrong.
#[test]
fn a_waiting_game_whose_file_time_is_always_wrong_still_gets_the_runner() {
    for version in [1, 2] {
        for ms in [-3_600_000, 3_600_000] {
            let mailbox = Mailbox::new();
            let (mut game, mut host) = waiting(&mailbox);
            app(&mailbox, version, [hello("k3h9x0qa")]);
            game.tick_with(&mut host, false).unwrap();
            app(&mailbox, version, [status("k3h9x0qa", 2, 0)]);
            mailbox.date(ms);
            game.tick_with(&mut host, false).unwrap();
            assert!(game.eligible(), "v{version}, {ms}");

            // Reading the file again does not make an old status fresh.
            away(&mut game, 3_000);
            game.tick_with(&mut host, false).unwrap();
            mailbox.date(ms / 2);
            game.tick_with(&mut host, false).unwrap();
            assert!(!game.eligible(), "v{version}, {ms}");
        }
    }
}

#[test]
fn a_linked_game_is_answered_after_a_gap_even_if_its_file_looks_old() {
    for version in [1, 2] {
        let mailbox = Mailbox::new();
        let mut host = Scripted::default();
        let mut game = Game::new(vec![mailbox.0.clone()], Ready::windows(false)).unwrap();
        app(&mailbox, version, [hello("k3h9x0qa")]);
        let welcome = until(&mut game, &mut host, &mailbox, |m| m["text"] == true);
        let ack = welcome["s"].as_u64().unwrap();
        // BouBou does not look for ten seconds, as when the computer sleeps.
        app(&mailbox, version, [status("k3h9x0qa", 2, ack), turn(3)]);
        mailbox.date(-3_600_000);
        away(&mut game, 10_000);
        answered_once(&mut game, &mut host, &mailbox, 3);
        assert_eq!(host.restarts, [true]);
    }
}

#[test]
fn desktop_group_keeps_owner_and_hands_over_after_it_leaves() {
    for version in [1, 2] {
        let a = Mailbox::new();
        let b = Mailbox::new();
        let mut group =
            desktop::DesktopGroup::new(vec![a.0.clone(), a.0.join("."), b.0.clone()], |_| false);
        let mut host = Scripted::default();
        let send = |mailbox: &Mailbox, mut value: Value| {
            value["v"] = json!(version);
            mailbox.app(&[value]);
        };
        let wait_for = |group: &mut desktop::DesktopGroup,
                        host: &mut Scripted,
                        mailbox: &Mailbox,
                        wanted: &dyn Fn(&Value) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                group_tick(group, host, false).unwrap();
                if let Some(found) = mailbox.host().into_iter().find(|m| wanted(m)) {
                    break found;
                }
                assert!(Instant::now() < deadline, "{:?}", mailbox.host());
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        send(&a, hello("k3h9x0qa"));
        let pending = wait_for(&mut group, &mut host, &a, &|m| m["t"] == "welcome");
        assert_eq!(pending["error"]["code"], "not_ready");
        for _ in 0..5 {
            group_tick(&mut group, &mut host, false).unwrap();
        }
        assert!(host.restarts.is_empty());
        let mut paused = status("k3h9x0qa", 2, 1);
        paused["paused"] = json!(true);
        send(&a, paused);
        wait_for(&mut group, &mut host, &a, &|m| {
            m["t"] == "status" && m["ack"] == 2
        });
        assert!(host.restarts.is_empty());
        send(&a, status("k3h9x0qa", 3, 1));
        let welcome = wait_for(&mut group, &mut host, &a, &|m| {
            m["t"] == "welcome" && m["text"] == true
        });
        assert!(welcome["s"].as_u64() > pending["s"].as_u64());
        assert_eq!(host.restarts, [true]);

        fs::write(b.0.join("to_boubou.txt"), "{").unwrap();
        group_tick(&mut group, &mut host, false).unwrap();
        assert_eq!(host.restarts, [true]);
        fs::write(b.0.join("to_boubou.txt"), "").unwrap();
        send(&b, hello("k3h9x0qa"));
        let busy = wait_for(&mut group, &mut host, &b, &|m| {
            m["t"] == "welcome" && m["error"]["fix"] == "BouBou is in use."
        });
        assert_eq!(busy["error"]["code"], "not_ready");
        send(&b, status("k3h9x0qa", 2, 1));
        wait_for(&mut group, &mut host, &b, &|m| {
            m["t"] == "status" && m["ack"] == 2
        });
        send(
            &a,
            json!({"e":"k3h9x0qa","s":4,"t":"turn","id":"g1","gen":1,"input":"Hi.","state":{},"offered":[]}),
        );
        let reply = wait_for(&mut group, &mut host, &a, &|m| {
            m["t"] == "say" && m["final"] == true
        });
        assert_eq!(
            (&reply["turn"], &reply["text"]),
            (&json!("g1"), &json!("Hello."))
        );
        assert!(!b.host().iter().any(|message| message["t"] == "say"));
        assert_eq!(host.restarts, [true]);
        group_tick(&mut group, &mut host, true).unwrap();
        assert_eq!(host.restarts, [true, false]);
        host.events.push_back(json!({
            "type": "response.output_audio_transcript.delta", "response_id": "reply",
            "item_id": "said", "output_index": 0, "content_index": 0, "delta": "Old reply."
        }));
        let next = wait_for(&mut group, &mut host, &b, &|m| {
            m["t"] == "welcome" && m["text"] == true
        });
        assert_eq!(next["e"], "k3h9x0qa");
        assert_eq!(host.restarts, [true, false, true]);
        assert!(!b.host().iter().any(|message| message["t"] == "say"));
        assert!(!host.shown.concat().contains("Old reply."));
    }
}

/// Quits the desktop app while `attempt` still has to write an action and the final reply. Its
/// first argument is whether the player has quit. The game must have the reply by the time the
/// runner may stop, and never the action, even if BouBou has `dropped` it since the last write.
fn quit_with_a_reply(
    version: u64,
    dropped: bool,
    patience: Duration,
    mut attempt: impl FnMut(bool, &Path, &str, &dyn Fn() -> bool) -> std::io::Result<bool>
    + Send
    + 'static,
) {
    let mailbox = Mailbox::new();
    let (mut game, mut host, stage) = staged(&mailbox, version);
    assert!(stage.replace());
    stage.record();
    let quit = Arc::new(AtomicBool::new(false));
    let quitting = quit.clone();
    game.writer = Writer::start(move |folder, contents, current| {
        attempt(quitting.load(Ordering::Acquire), folder, contents, current)
    })
    .unwrap();
    game.writer.select(&mailbox.0);
    let ack = ready(&mailbox).unwrap();
    app(&mailbox, version, [status("k3h9x0qa", 3, ack), turn(4)]);
    let deadline = Instant::now() + Duration::from_secs(5);
    let act = Act {
        call: "c1".into(),
        turn: "g1".into(),
        r#gen: 1,
        name: "wait".into(),
        args: serde_json::Map::new(),
    };
    let epoch = game.link.epoch.as_mut().unwrap();
    epoch.queue(Body::Act(act));
    let number = |game: &Game, wanted: fn(&Body) -> bool| {
        let sent = &game.link.epoch.as_ref().unwrap().sent;
        Some(sent.iter().find(|message| wanted(&message.body))?.s)
    };
    while number(&game, terminal).is_none() {
        assert!(Instant::now() < deadline);
        game.tick_with(&mut host, false).unwrap();
        std::thread::sleep(Duration::from_millis(5));
    }
    let reply = number(&game, terminal).unwrap();
    assert!(number(&game, |body| matches!(body, Body::Act(_))).unwrap() < reply);
    assert!(mailbox.host().iter().all(|m| m["t"] != "act"));
    if dropped {
        let sent = &mut game.link.epoch.as_mut().unwrap().sent;
        sent.retain(|message| !matches!(message.body, Body::Act(_)));
    }
    // The second folder has no game, so there is nothing to wait for.
    let folders = vec![mailbox.0.clone(), mailbox.0.join("unused")];
    let mut group = desktop::DesktopGroup::new(folders, |_| false);
    let mut game = Some(game);
    group
        .poll(|slot, _| {
            if let Some(game) = game.take() {
                *slot = game;
            }
            Ok(None::<()>)
        })
        .unwrap();

    let (done, finished) = channel();
    quit.store(true, Ordering::Release);
    std::thread::spawn(move || {
        group.finish(patience);
        done.send(()).unwrap();
    });
    finished.recv_timeout(Duration::from_secs(5)).unwrap();
    let mail = mailbox.host();
    assert!(
        mail.iter()
            .any(|m| m["final"] == true && m["text"] == "Hello." && m["s"] == reply),
        "version {version}: {mail:?}"
    );
    assert!(
        mail.iter().all(|m| m["t"] != "act"),
        "version {version}: {mail:?}"
    );
}

#[test]
fn quitting_waits_until_a_blocked_file_takes_the_reply() {
    for (version, dropped) in [(1, false), (2, false), (1, true), (2, true)] {
        let mut tries = 0;
        let patience = Duration::from_secs(60);
        quit_with_a_reply(
            version,
            dropped,
            patience,
            move |quit, folder, contents, current| {
                // A folder in the staging file's place blocks every try until the third after Quit.
                tries += usize::from(quit);
                let block = folder.join("to_game.json.tmp");
                let _ = if tries < 3 {
                    fs::create_dir(block)
                } else {
                    fs::remove_dir(block)
                };
                writer::attempt(folder, contents, current)
            },
        );
    }
}

#[test]
fn quitting_ends_a_try_that_never_finishes_and_writes_the_reply() {
    for version in [1, 2] {
        let patience = Duration::from_millis(50);
        quit_with_a_reply(version, false, patience, |_, folder, contents, current| {
            writer::attempt(folder, contents, &|| {
                while current() {
                    std::thread::sleep(Duration::from_millis(1));
                }
                false
            })
        });
    }
}

/// A retry in the desktop app drops the failed group and starts another on the same files.
#[test]
fn a_desktop_retry_repeats_nothing_from_before_the_failure() {
    let mailbox = Mailbox::new();
    let turn = |epoch: &str, s: u64, input: &str| {
        json!({"v": 1, "e": epoch, "s": s, "t": "turn", "id": format!("g{s}"), "gen": s,
            "input": input, "state": {}, "offered": []})
    };
    let boot = |mail: &[Value]| mail.iter().find_map(|m| m["b"].as_str().map(str::to_owned));
    let tick_until = |group: &mut desktop::DesktopGroup,
                      host: &mut Scripted,
                      done: &dyn Fn(&Scripted, &[Value]) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done(host, &mailbox.host()) {
            assert!(Instant::now() < deadline, "{:?}", mailbox.host());
            group_tick(group, host, false).unwrap();
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let link = |group: &mut desktop::DesktopGroup, host: &mut Scripted, epoch: &str| {
        for (line, key) in [(hello(epoch), "error"), (status(epoch, 2, 0), "text")] {
            mailbox.app(&[line]);
            tick_until(group, host, &|_, mail| {
                mail.iter()
                    .any(|m| m["t"] == "welcome" && m["e"] == epoch && !m[key].is_null())
            });
        }
    };

    // The runner stops in the middle of a reply.
    let mut group = desktop::DesktopGroup::new(vec![mailbox.0.clone()], |_| false);
    let mut host = Scripted {
        hangs: true,
        ..Scripted::default()
    };
    link(&mut group, &mut host, "k3h9x0qa");
    mailbox.app(&[turn("k3h9x0qa", 3, "Before.")]);
    tick_until(&mut group, &mut host, &|host, _| {
        host.sent.iter().any(|m| m["type"] == "response.create")
    });
    group
        .poll(|game, _| {
            game.runner_failed(Instant::now());
            Ok(None::<()>)
        })
        .unwrap();
    drop(group);
    let old = boot(&mailbox.host());
    assert!(old.is_some());
    // The game cannot know yet, so it keeps going.
    mailbox.app(&[status("k3h9x0qa", 4, 1), turn("k3h9x0qa", 5, "Between.")]);

    // All that the next attempt does with that epoch is to show the game a new boot.
    let mut group = desktop::DesktopGroup::new(vec![mailbox.0.clone()], |_| false);
    let mut host = Scripted::default();
    tick_until(&mut group, &mut host, &|_, mail| boot(mail) != old);
    mailbox.app(&[status("k3h9x0qa", 6, 1), turn("k3h9x0qa", 7, "Between.")]);
    for _ in 0..5 {
        group_tick(&mut group, &mut host, false).unwrap();
    }
    assert!(
        mailbox
            .host()
            .iter()
            .all(|m| m["t"] == "welcome" || m["t"] == "status")
    );
    assert_eq!(group.selected_lease(), None);
    assert!(host.restarts.is_empty() && host.sent.is_empty());

    // So the game starts over, and only its new turn is answered.
    fs::write(mailbox.0.join("to_boubou.txt"), "").unwrap();
    link(&mut group, &mut host, "m4j0y1rb");
    mailbox.app(&[turn("m4j0y1rb", 3, "After.")]);
    tick_until(&mut group, &mut host, &|_, mail| {
        mail.iter().any(|m| m["final"] == true)
    });
    assert_eq!(host.restarts, [true]);
    let sent = json!(host.sent).to_string();
    assert!(sent.contains("After.") && !sent.contains("Before.") && !sent.contains("Between."));
    assert_eq!(sent.matches("response.create").count(), 1);
}

#[test]
fn a_game_that_waited_for_the_runner_talks_on_the_same_epoch() {
    for (version, request, confirmed) in [
        (1, Some("enabled"), None),
        (2, None, Some("disabled")),
        (2, Some("enabled"), Some("unavailable")),
    ] {
        let mailbox = Mailbox::new();
        let (mut game, mut host) = waiting(&mailbox);
        let app = |mut line: Value| {
            line["v"] = json!(version);
            mailbox.app(&[line]);
        };
        let turn = |s: u64, id: &str, input: &str| {
            json!({"e": "k3h9x0qa", "s": s, "t": "turn", "id": id, "gen": 1, "input": input,
                "state": {}, "offered": []})
        };
        let mut first = hello("k3h9x0qa");
        if let Some(request) = request {
            first["decision_model"] = json!(request);
        }
        app(first);
        let wait = until(&mut game, &mut host, &mailbox, |m| m["t"] == "welcome");
        assert_eq!(wait["error"]["code"], "not_ready");
        let notes = host.shown.concat();
        assert!(notes.contains("is waiting.") && !notes.contains("Cannot link"));
        app(turn(2, "g1", "Too early."));
        let mut paused = status("k3h9x0qa", 3, 1);
        paused["paused"] = json!(true);
        app(paused);
        // Heartbeats go on.
        until(&mut game, &mut host, &mailbox, |m| {
            m["t"] == "status" && m["ack"] == 3
        });
        assert!(host.restarts.is_empty() && host.sent.is_empty() && !game.linked());

        host.loading = false;
        game.activate(Ready::windows(false));
        // The session opens, but a paused game is welcomed only once it resumes.
        for _ in 0..5 {
            game.tick_with(&mut host, false).unwrap();
        }
        assert!(game.linked() && game.configuring());
        app(status("k3h9x0qa", 4, 1));
        let ready = until(&mut game, &mut host, &mailbox, |m| {
            m["t"] == "welcome" && m["text"] == true
        });
        assert_eq!((&ready["e"], &ready["b"]), (&wait["e"], &wait["b"]));
        assert!(ready["s"].as_u64() > wait["s"].as_u64());
        assert_eq!(ready["voice"], false);
        assert_eq!(ready["decision_model"], json!(confirmed));

        app(turn(5, "g2", "Hi."));
        let say = until(&mut game, &mut host, &mailbox, |m| {
            m["t"] == "say" && m["final"] == true
        });
        assert_eq!(say["turn"], "g2");
        assert_eq!(host.restarts, [true]);
        assert!(!json!(host.sent).to_string().contains("Too early."));
        assert_eq!(host.shown.concat().matches("Linked with").count(), 1);
    }
}

/// The Mac app keeps the epoch while it waits for the person.
#[test]
fn a_waiting_app_hears_what_the_person_can_do_until_a_retry() {
    use desktop::Waiting;
    for (why, fix) in [
        (
            Waiting::Paused,
            "Open BouBou and choose Resume to finish the setup.",
        ),
        (
            Waiting::Failed,
            "Open BouBou to see what went wrong, then choose Retry.",
        ),
    ] {
        let mailbox = Mailbox::new();
        let (mut game, mut host) = waiting(&mailbox);
        let told = |fix: &'static str| {
            move |m: &Value| m["error"]["code"] == "not_ready" && m["error"]["fix"] == fix
        };
        app(&mailbox, 2, [hello("k3h9x0qa")]);
        let first = until(&mut game, &mut host, &mailbox, told(GETTING_READY));
        app(&mailbox, 2, [status("k3h9x0qa", 2, 1)]);
        game.waits(why);
        let halted = until(&mut game, &mut host, &mailbox, told(fix));
        // Saying it again brings no new message.
        game.waits(why);
        let same = until(&mut game, &mut host, &mailbox, told(fix));
        assert_eq!(same["s"], halted["s"]);
        game.waits(Waiting::Loading);
        let retried = until(&mut game, &mut host, &mailbox, told(GETTING_READY));
        app(&mailbox, 2, [status("k3h9x0qa", 3, 1)]);
        game.tick_with(&mut host, false).unwrap();
        host.loading = false;
        game.activate(Ready::windows(false));
        let ready = until(&mut game, &mut host, &mailbox, |m| m["text"] == true);
        for (old, new) in [(&first, &halted), (&halted, &retried), (&retried, &ready)] {
            assert_eq!((&old["e"], &old["b"]), (&new["e"], &new["b"]));
            assert!(old["s"].as_u64() < new["s"].as_u64());
        }

        // An app that comes later hears it at once.
        let mailbox = Mailbox::new();
        let (mut game, mut host) = waiting(&mailbox);
        game.waits(why);
        app(&mailbox, 2, [hello("k3h9x0qa")]);
        let first = until(&mut game, &mut host, &mailbox, |m| m["t"] == "welcome");
        assert!(told(fix)(&first) && first["s"] == 1);
    }
}

/// The Mac app goes on with the epoch when its runner stops.
#[test]
fn a_lost_runner_ends_the_turn_and_another_one_continues_on_the_same_epoch() {
    for (case, version) in [
        ("reply", 1),
        ("reply", 2),
        ("decision", 2),
        ("action", 2),
        ("ask", 2),
        // The runner has not even confirmed the input.
        ("queued", 2),
        ("event", 2),
        ("line", 2),
        ("idle", 2),
    ] {
        let mailbox = Mailbox::new();
        let mut host = Scripted {
            hangs: true,
            ..Scripted::default()
        };
        let mut game = Game::new(vec![mailbox.0.clone()], Ready::windows(false)).unwrap();
        let mut greeting = hello("k3h9x0qa");
        greeting["tools"] = json!([{"name": "follow", "description": "Follow the user.",
            "parameters": {"type": "object", "properties": {}}}]);
        if case == "decision" {
            greeting.as_object_mut().unwrap().remove("fallback");
            greeting["decision_turns"] = json!(true);
        }
        if case == "line" {
            greeting["app_reply"] = json!(true);
        }
        app(&mailbox, version, [greeting]);
        let first = until(&mut game, &mut host, &mailbox, |m| m["text"] == true);
        let ack = first["s"].as_u64().unwrap();
        app(&mailbox, version, [status("k3h9x0qa", 2, ack)]);
        let mut asked = turn(3);
        host.withheld = matches!(case, "queued" | "event" | "line");
        if case == "line" {
            asked["reply"] = json!("Exactly this.");
        } else {
            asked["offered"] = json!(["follow"]);
        }
        match case {
            "ask" => app(
                &mailbox,
                version,
                [
                    json!({"e": "k3h9x0qa", "s": 3, "t": "ask", "id": "a", "instructions": "Count.",
                    "input": "Two."}),
                ],
            ),
            "event" => app(
                &mailbox,
                version,
                [
                    json!({"e": "k3h9x0qa", "s": 3, "t": "event", "id": "g1", "gen": 0,
                    "kind": "bell", "facts": {}}),
                ],
            ),
            "idle" => {}
            _ => app(&mailbox, version, [asked]),
        }
        if case != "idle" {
            let wanted = if host.withheld {
                "conversation.item.create"
            } else {
                "response.create"
            };
            let deadline = Instant::now() + Duration::from_secs(5);
            while host.sent.last().unwrap()["type"] != wanted {
                assert!(Instant::now() < deadline);
                game.tick_with(&mut host, false).unwrap();
            }
        }
        if case == "action" {
            let request = &host.sent.last().unwrap()["response"]["metadata"];
            let response = |status| json!({"id": "r", "status": status, "metadata": request});
            host.events.extend([
                json!({"type": "response.created", "response": response("in_progress")}),
                json!({"type": "response.function_call_arguments.done", "response_id": "r",
                    "call_id": "c", "name": "follow", "arguments": "{}"}),
                json!({"type": "response.done", "response": response("completed")}),
            ]);
            until(&mut game, &mut host, &mailbox, |m| m["t"] == "act");
        }

        game.runner_lost(Instant::now());
        let mut gone = Scripted {
            loading: true,
            ..Scripted::default()
        };
        let lost = until(&mut game, &mut gone, &mailbox, |m| {
            m["error"]["code"] == "not_ready"
        });
        assert_eq!(
            lost["error"]["fix"],
            "Open BouBou to see what went wrong, then choose Retry."
        );
        assert_eq!((&lost["e"], &lost["b"]), (&first["e"], &first["b"]));
        let mail = mailbox.host();
        let find = |kind: &str| mail.iter().find(|m| m["t"] == kind);
        assert!(find("act").is_none(), "{mail:?}");
        let end = match case {
            "ask" => {
                let answer = find("answer").unwrap();
                assert_eq!(
                    (&answer["id"], &answer["reason"]),
                    (&json!("a"), &json!("error"))
                );
                Some(answer)
            }
            "idle" => None,
            _ => {
                let say = find("say").unwrap();
                assert_eq!((&say["turn"], &say["final"]), (&json!("g1"), &json!(true)));
                // Only a plain reply asks the player again.
                let line = match case {
                    "reply" | "queued" => "What?",
                    "line" => "Exactly this.",
                    _ => "",
                };
                assert_eq!(say["text"], line);
                Some(say)
            }
        };
        assert_eq!(
            mail.iter().filter(|m| m["t"] == "say").count(),
            usize::from(find("say").is_some())
        );
        assert!(end.is_none_or(|end| end["s"].as_u64() < lost["s"].as_u64()));
        assert_eq!(find("delivery").is_some(), case == "decision");
        if let Some(delivery) = find("delivery") {
            assert_eq!(
                (&delivery["say"], &delivery["status"]),
                (&end.unwrap()["s"], &json!("failed"))
            );
        }

        // BouBou keeps answering, and drops work that no runner can do.
        let ack = mail.iter().filter_map(|m| m["s"].as_u64()).max().unwrap();
        let mut early = turn(5);
        (early["gen"], early["input"]) = (json!(2), json!("Too early."));
        app(&mailbox, version, [status("k3h9x0qa", 4, ack), early]);
        until(&mut game, &mut gone, &mailbox, |m| {
            m["t"] == "status" && m["ack"] == 5
        });
        assert!(!game.linked() && game.eligible());

        // Another runner starts without the old conversation.
        let mut host = Scripted::default();
        game.activate(Ready::windows(false));
        let ready = until(&mut game, &mut host, &mailbox, |m| m["text"] == true);
        assert_eq!((&ready["e"], &ready["b"]), (&first["e"], &first["b"]));
        let ack = ready["s"].as_u64().unwrap();
        assert!(ack > lost["s"].as_u64().unwrap());
        let mut next = turn(7);
        (next["id"], next["gen"], next["input"]) = (json!("g3"), json!(3), json!("Later."));
        app(&mailbox, version, [status("k3h9x0qa", 6, ack), next]);
        let say = until(&mut game, &mut host, &mailbox, |m| {
            m["t"] == "say" && m["turn"] == "g3" && m["final"] == true
        });
        assert_eq!(say["text"], "Hello.");
        assert_eq!(host.restarts, [true]);
        let sent = json!(host.sent).to_string();
        assert!(!sent.contains("Hi.") && !sent.contains("Too early."));
    }
}

/// The models have already loaded, so only the v2 session is left to set up. The welcome that ends
/// this setup does not wait for a game that is paused or late with its status.
#[test]
fn session_setup_ends_during_a_pause_and_resuming_repeats_nothing() {
    for paused in [true, false] {
        let mailbox = Mailbox::new();
        let mut host = Scripted {
            withheld: true,
            ..Scripted::default()
        };
        let mut game = Game::new(vec![mailbox.0.clone()], Ready::windows(false)).unwrap();
        app(&mailbox, 2, [hello("k3h9x0qa")]);
        let wait = until(&mut game, &mut host, &mailbox, |m| m["t"] == "welcome");
        assert_eq!(wait["error"]["code"], "not_ready");
        // No heartbeat from here on, so any status from BouBou is its immediate one.
        game.beat += Duration::from_secs(60);

        let mut latest = status("k3h9x0qa", 2, 1);
        latest["paused"] = json!(paused);
        app(&mailbox, 2, [latest]);
        game.tick_with(&mut host, false).unwrap();
        if !paused {
            // The next status is overdue, but the link is still open.
            let epoch = game.link.epoch.as_mut().unwrap();
            epoch.game.as_mut().unwrap().at = Instant::now() - STALE - Duration::from_millis(1);
        }
        assert!(game.configuring() && game.reserved().is_some() && !game.eligible());
        // The runner confirms the session only now.
        host.withheld = false;
        let ready = until(&mut game, &mut host, &mailbox, |m| m["text"] == true);
        assert_eq!((&ready["e"], &ready["b"]), (&wait["e"], &wait["b"]));
        assert!(ready["s"].as_u64() > wait["s"].as_u64());
        assert_eq!(ready["decision_model"], "disabled");

        // The game, now paused in both cases, acknowledges it and sends its first turn.
        let ack = ready["s"].as_u64().unwrap();
        let mut seen = status("k3h9x0qa", 3, ack);
        seen["paused"] = json!(true);
        app(&mailbox, 2, [seen, turn(4)]);
        for _ in 0..3 {
            game.tick_with(&mut host, false).unwrap();
        }
        assert!(game.link.epoch.as_ref().unwrap().sent.is_empty());

        // BouBou's immediate status and the reply wait until it resumes.
        let mut resumed = status("k3h9x0qa", 5, ack);
        resumed["gen"] = json!(1);
        app(&mailbox, 2, [resumed]);
        game.tick_with(&mut host, false).unwrap();
        // Keep it fresh, so that a slow machine does not hold the reply back.
        game.link.epoch.as_mut().unwrap().game.as_mut().unwrap().at += SILENT;
        answered_once(&mut game, &mut host, &mailbox, 5);
        assert_eq!(host.restarts, [true]);
        let updates = host.sent.iter().filter(|e| e["type"] == "session.update");
        assert_eq!(updates.count(), 1);
    }
}

/// Two mailboxes in one `Game`, with an app in the first that has the conversation, or was told to
/// wait for the runner.
fn owned(loading: bool) -> (Mailbox, Mailbox, Game, Scripted) {
    let (a, b) = (Mailbox::new(), Mailbox::new());
    let ready = if loading {
        Ready::waiting()
    } else {
        Ready::windows(false)
    };
    let mut game = Game::new(vec![a.0.clone(), b.0.clone()], ready).unwrap();
    let mut host = Scripted {
        loading,
        ..Scripted::default()
    };
    a.app(&[hello("k3h9x0qa")]);
    let welcome = until(&mut game, &mut host, &a, |m| m["t"] == "welcome");
    a.app(&[status("k3h9x0qa", 2, welcome["s"].as_u64().unwrap())]);
    game.tick_with(&mut host, false).unwrap();
    assert_eq!(game.reserved(), Some("k3h9x0qa"));
    (a, b, game, host)
}

/// Writes B's hello again, so that its file is the newest.
fn knock(b: &Mailbox) {
    b.app(&[hello("m4j0y1rb")]);
    b.date(1_000);
}

#[test]
fn a_live_game_keeps_the_conversation_while_another_says_hello() {
    for loading in [false, true] {
        let (a, b, mut game, mut host) = owned(loading);
        let restarts = host.restarts.clone();
        let mut look = |game: &mut Game, ms| {
            away(game, ms);
            knock(&b);
            game.tick_with(&mut host, false).unwrap();
            assert_eq!(game.reserved(), Some("k3h9x0qa"), "loading: {loading}");
            assert_eq!(host.restarts, restarts);
            assert!(!a.host().is_empty() && b.host().is_empty());
        };
        // Both write every second, and the game is paused for a minute.
        for s in 3..63 {
            let mut paused = status("k3h9x0qa", s, 1);
            paused["paused"] = json!(true);
            a.app(&[paused]);
            look(&mut game, 1_000);
        }
        // It stalls, and its file is missing for a moment.
        look(&mut game, 3_000);
        let file = a.0.join("to_boubou.txt");
        fs::rename(&file, a.0.join("moved")).unwrap();
        look(&mut game, 0);
        fs::rename(a.0.join("moved"), &file).unwrap();
        a.app(&[status("k3h9x0qa", 63, 1)]);
        look(&mut game, 0);
        assert!(game.eligible());
    }
}

#[test]
fn another_game_links_once_the_epoch_of_the_first_ends() {
    for folder_gone in [false, true] {
        let (a, b, mut game, mut host) = owned(false);
        if folder_gone {
            // The writer may still be busy in it, so it is moved and not removed.
            move_folder(&a.0, &b.0.join("gone"));
        }
        knock(&b);
        game.tick_with(&mut host, false).unwrap();
        assert_eq!(game.link.session(), Some("k3h9x0qa"));
        away(&mut game, SILENT.as_millis() as u64);
        until(&mut game, &mut host, &b, |m| {
            m["t"] == "welcome" && m["e"] == "m4j0y1rb"
        });
        assert_eq!(game.link.session(), Some("m4j0y1rb"));
        assert_eq!(host.restarts, [true, false, true]);
    }
}

#[test]
fn a_new_epoch_of_the_live_game_restarts_at_once_while_another_says_hello() {
    let (a, b, mut game, mut host) = owned(false);
    knock(&b);
    a.app(&[hello("p8d2w6mf")]);
    game.tick_with(&mut host, false).unwrap();
    assert_eq!(game.link.session(), Some("p8d2w6mf"));
    assert_eq!(host.restarts, [true, true]);
}

#[test]
fn a_refused_game_does_not_keep_another_waiting() {
    let (a, b) = (Mailbox::new(), Mailbox::new());
    let mut host = Scripted::default();
    let mut game = Game::new(vec![a.0.clone(), b.0.clone()], Ready::windows(false)).unwrap();
    app(&a, VERSION + 2, [hello("k3h9x0qa")]);
    let welcome = until(&mut game, &mut host, &a, |m| m["t"] == "welcome");
    assert_eq!(welcome["error"]["code"], "update_boubou");
    app(&a, VERSION, [status("k3h9x0qa", 2, 1)]);
    game.tick_with(&mut host, false).unwrap();
    assert!(game.link.epoch.as_ref().unwrap().game.is_some());
    knock(&b);
    until(&mut game, &mut host, &b, |m| m["text"] == true);
    assert_eq!(game.link.session(), Some("m4j0y1rb"));
}

#[test]
fn a_welcomed_game_that_sends_no_status_soon_yields_to_another() {
    for loading in [false, true] {
        let (a, b) = (Mailbox::new(), Mailbox::new());
        let ready = if loading {
            Ready::waiting()
        } else {
            Ready::windows(false)
        };
        let mut host = Scripted {
            loading,
            ..Scripted::default()
        };
        let mut game = Game::new(vec![a.0.clone(), b.0.clone()], ready).unwrap();
        a.app(&[hello("k3h9x0qa")]);
        until(&mut game, &mut host, &a, |m| m["t"] == "welcome");
        // Even a game that polls once a second has had time to answer by then.
        for (ms, epoch) in [(1_000, "k3h9x0qa"), (1_000, "m4j0y1rb")] {
            away(&mut game, ms);
            knock(&b);
            game.tick_with(&mut host, false).unwrap();
            assert_eq!(game.link.epoch.as_ref().unwrap().e, epoch, "{loading}");
        }
        until(&mut game, &mut host, &b, |m| m["t"] == "welcome");
    }
}

/// Both talked with an earlier BouBou, so each first sees the new boot and starts over.
#[test]
fn one_of_two_games_live_at_startup_becomes_the_lasting_owner() {
    let (a, b) = (Mailbox::new(), Mailbox::new());
    let mut host = Scripted::default();
    let mut game = Game::new(vec![a.0.clone(), b.0.clone()], Ready::windows(false)).unwrap();
    for (n, (mailbox, epoch)) in [(&a, "k3h9x0qa"), (&b, "k3h9x0qb")].into_iter().enumerate() {
        mailbox.app(&[hello(epoch), status(epoch, 7, 5)]);
        mailbox.date(1_000 * n as i64);
        until(&mut game, &mut host, mailbox, |m| m["b"].is_string());
        assert_eq!(game.reserved(), None);
    }
    a.app(&[hello("p8d2w6mf")]);
    a.date(2_000);
    until(&mut game, &mut host, &a, |m| m["text"] == true);
    // B writes before A has read its welcome.
    b.app(&[status("k3h9x0qb", 8, 5)]);
    b.date(3_000);
    game.tick_with(&mut host, false).unwrap();
    a.app(&[status("p8d2w6mf", 2, 1)]);
    a.date(2_000);
    game.tick_with(&mut host, false).unwrap();
    assert_eq!(game.reserved(), Some("p8d2w6mf"));
    for s in 4..9 {
        b.app(&[status("k3h9x0qb", 5 + s, 5), hello("m4j0y1rb")]);
        b.date(3_000);
        game.tick_with(&mut host, false).unwrap();
        a.app(&[status("p8d2w6mf", s, 1)]);
        game.tick_with(&mut host, false).unwrap();
        assert_eq!(game.reserved(), Some("p8d2w6mf"));
    }
    assert_eq!(host.restarts, [true]);
}

/// One left by a game that quit stays closed. One that only stood still goes on.
#[test]
fn an_old_file_opens_nothing_until_a_game_writes_to_it() {
    for (left, next) in [
        (
            vec![hello("k3h9x0qa"), status("k3h9x0qa", 2, 1)],
            "m4j0y1rb",
        ),
        // BouBou never answered this hello, so the game repeats it.
        (vec![hello("k3h9x0qa")], "k3h9x0qa"),
    ] {
        let mailbox = Mailbox::new();
        mailbox.app(&left);
        fs::OpenOptions::new()
            .append(true)
            .open(mailbox.0.join("to_boubou.txt"))
            .and_then(|file| file.set_modified(SystemTime::now() - 2 * SILENT))
            .unwrap();
        let left_for_game = mailbox.0.join("to_game.json");
        fs::write(&left_for_game, "[{}]\n").unwrap();
        let (mut game, mut host) = waiting(&mailbox);
        for _ in 0..3 {
            game.tick_with(&mut host, false).unwrap();
            assert!(game.link.epoch.is_none());
        }
        // What an earlier BouBou left for the game is cleared.
        let deadline = Instant::now() + Duration::from_secs(5);
        while fs::read(&left_for_game).unwrap() != b"[]\n" {
            assert!(Instant::now() < deadline);
            game.tick_with(&mut host, false).unwrap();
            assert!(game.link.epoch.is_none());
            std::thread::sleep(Duration::from_millis(5));
        }
        mailbox.app(&[hello(next)]);
        until(&mut game, &mut host, &mailbox, |m| {
            m["t"] == "welcome" && m["e"] == next
        });
    }
}

/// A game linked by an earlier BouBou stood still, and now writes on in its old epoch.
#[test]
fn a_game_that_stood_still_and_writes_on_sees_only_a_new_boot() {
    let mailbox = Mailbox::new();
    let turn = |s: u64| {
        json!({"v": 1, "e": "k3h9x0qa", "s": s, "t": "turn", "id": format!("g{s}"), "gen": s,
            "input": "Old.", "state": {}, "offered": []})
    };
    mailbox.app(&[hello("k3h9x0qa"), status("k3h9x0qa", 2, 1), turn(3)]);
    mailbox.date(-2 * SILENT.as_millis() as i64);
    let (mut game, mut host) = waiting(&mailbox);
    for _ in 0..3 {
        game.tick_with(&mut host, false).unwrap();
    }
    assert!(mailbox.host().iter().all(|m| m["b"].is_null()));
    mailbox.app(&[status("k3h9x0qa", 4, 1), turn(5)]);
    until(&mut game, &mut host, &mailbox, |m| m["b"].is_string());
    for _ in 0..5 {
        game.tick_with(&mut host, false).unwrap();
    }
    assert!(game.link.session().is_none());
    assert!(mailbox.host().iter().all(|m| m["t"] != "say"));
    assert!(host.sent.is_empty() && host.played.is_empty());
    // Only a new epoch opens a session.
    mailbox.app(&[hello("m4j0y1rb")]);
    until(&mut game, &mut host, &mailbox, |m| {
        m["t"] == "welcome" && m["e"] == "m4j0y1rb"
    });
}

#[test]
fn only_the_latest_epoch_of_this_boot_stops_waiting() {
    let welcomed = |epoch: &'static str| {
        move |m: &Value| m["t"] == "welcome" && m["e"] == epoch && m["text"] == true
    };
    // The game loads another save while the runner loads.
    let mailbox = Mailbox::new();
    let (mut game, mut host) = waiting(&mailbox);
    for epoch in ["k3h9x0qa", "m4j0y1rb"] {
        mailbox.app(&[hello(epoch)]);
        until(&mut game, &mut host, &mailbox, |m| {
            m["t"] == "welcome" && m["e"] == epoch
        });
    }
    host.loading = false;
    game.activate(Ready::windows(false));
    until(&mut game, &mut host, &mailbox, welcomed("m4j0y1rb"));
    assert_eq!(host.restarts, [true]);

    // An epoch that talked with an earlier BouBou, and one refused for another reason.
    let mut newer = hello("k3h9x0qa");
    newer["v"] = json!(VERSION + 2);
    for lines in [
        vec![hello("k3h9x0qa"), status("k3h9x0qa", 7, 3)],
        vec![newer],
    ] {
        let mailbox = Mailbox::new();
        let (mut game, mut host) = waiting(&mailbox);
        mailbox.app(&lines);
        until(&mut game, &mut host, &mailbox, |m| m["t"] == "welcome");
        host.loading = false;
        game.activate(Ready::windows(false));
        game.tick_with(&mut host, false).unwrap();
        assert!(!game.linked() && host.restarts.is_empty());
        // Its next epoch needs no wait.
        mailbox.app(&[hello("m4j0y1rb")]);
        until(&mut game, &mut host, &mailbox, welcomed("m4j0y1rb"));
    }
}

#[test]
fn held_speech_is_answered_after_its_release_and_a_tap_leaves_nothing_to_wait_for() {
    let mailbox = Mailbox::new();
    let mut host = Scripted::default();
    let mut game = Game::new(vec![mailbox.0.clone()], Ready::windows(true)).unwrap();
    mailbox.app(&[hello("k3h9x0qa")]);
    let welcome = until(&mut game, &mut host, &mailbox, |m| {
        m["t"] == "welcome" && m["text"] == true
    });
    assert_eq!(welcome["voice"], true);
    let key = if cfg!(windows) {
        "Hold Right Ctrl"
    } else {
        "Press Enter"
    };
    assert!(host.shown.concat().contains(key));
    mailbox.app(&[status("k3h9x0qa", 2, 1)]);

    // A press can silence its reply before the next tick, and only once.
    let silenced = host.silenced;
    game.silence(&mut host).unwrap();
    assert_eq!(host.silenced, silenced);

    // Each press marks its hold with the launcher secret.
    let press = |game: &mut Game, host: &mut Scripted| {
        game.speech_with(Instant::now(), |event| host.send_event(event))
            .unwrap();
        let hold = host.sent.last().unwrap().clone();
        let id = hold["event_id"].clone();
        assert!(id.is_string());
        assert_eq!(
            hold,
            json!({"type": HOLD, "event_id": id, "key": game.runner_key})
        );
        id
    };
    press(&mut game, &mut host);
    game.silence(&mut host).unwrap();
    assert_eq!(host.silenced, silenced + 1);
    game.tick_with(&mut host, true).unwrap();
    assert_eq!(host.silenced, silenced + 1);
    game.unspoken();
    assert!(game.link.epoch.as_ref().unwrap().speaking.is_none());

    let hold = press(&mut game, &mut host);
    host.events.extend([
        json!({"type": "input_audio_buffer.speech_started", "item_id": "take",
            "boubou_hold": hold}),
        json!({"type": "conversation.item.input_audio_transcription.completed",
            "item_id": "take", "transcript": "Hi."}),
    ]);
    // The first pass reads the transcript. The later ones could ask for the reply.
    for _ in 0..3 {
        game.tick_with(&mut host, true).unwrap();
    }
    assert!(
        host.sent
            .iter()
            .all(|event| event["type"] != "response.create")
    );
    // A press closes the line of the reply it cuts off, which reports no end.
    assert!(host.shown.iter().any(|line| line == "[done]"));
    game.spoken(Instant::now());
    // The end of the press does not take back a delivered recording.
    game.unspoken();
    let say = until(&mut game, &mut host, &mailbox, |m| {
        m["t"] == "say" && m["final"] == true
    });
    assert_eq!((&say["turn"], &say["heard"]), (&json!("b2"), &json!("Hi.")));

    // The host learns which replies answer something else than held speech.
    assert_eq!(host.asked, 0);
    for (asked, message) in [
        json!({"v": 1, "e": "k3h9x0qa", "s": 3, "t": "event", "id": "g1", "gen": 0,
            "kind": "door", "facts": {}}),
        json!({"v": 1, "e": "k3h9x0qa", "s": 4, "t": "turn", "id": "g2", "gen": 1, "input": "Hi.",
            "state": {}, "offered": []}),
    ]
    .into_iter()
    .enumerate()
    {
        let turn = message["id"].clone();
        mailbox.app(&[message]);
        until(&mut game, &mut host, &mailbox, |m| {
            m["t"] == "say" && m["final"] == true && m["turn"] == turn
        });
        assert_eq!(host.asked, asked + 1);
    }
}

#[cfg(windows)]
#[test]
fn a_report_hides_the_short_name_of_the_home_folder() {
    // This account's own names. Windows may keep no short one, which then equals the long one.
    let home = dirs::home_dir().unwrap();
    let short = short(&home).unwrap();
    assert_eq!(short.canonicalize().unwrap(), home.canonicalize().unwrap());
    let user = short.file_name().unwrap().to_string_lossy();
    let text = format!(
        "{} {} {user}, {}",
        home.join("Zomboid").display(),
        short.join("Zomboid").display(),
        user.to_lowercase()
    );
    assert_eq!(
        anonymous(&text),
        "~\\Zomboid ~\\Zomboid <user>, <user>",
        "{text}"
    );

    // Names that do not depend on this account.
    let text = r"C:\Users\JOHNSM~1\Zomboid c:\\users\\johnsm~1\\mods JOHNSM~10";
    assert_eq!(
        without(text, Path::new(r"C:\Users\JOHNSM~1")),
        r"~\Zomboid c:\\users\\<user>\\mods JOHNSM~10"
    );
}

#[test]
fn a_lost_microphone_is_withdrawn_on_the_same_epoch_and_from_later_ones() {
    let mailbox = Mailbox::new();
    let mut host = Scripted::default();
    let mut game = Game::new(vec![mailbox.0.clone()], Ready::windows(true)).unwrap();
    mailbox.app(&[hello("k3h9x0qa")]);
    let first = until(&mut game, &mut host, &mailbox, |m| {
        m["t"] == "welcome" && m["voice"] == true
    });
    mailbox.app(&[status("k3h9x0qa", 2, 1)]);
    game.voice_lost();
    let later = until(&mut game, &mut host, &mailbox, |m| {
        m["t"] == "welcome" && m["voice"] == false
    });
    assert_eq!((&later["e"], &later["b"]), (&first["e"], &first["b"]));
    assert!(later["s"].as_u64() > first["s"].as_u64());
    assert_eq!(
        (&later["text"], &later["model"]),
        (&json!(true), &first["model"])
    );
    // The session carries on.
    assert_eq!(host.restarts, [true]);
    assert!(game.linked());

    mailbox.app(&[hello("m4j0y1rb")]);
    let next = until(&mut game, &mut host, &mailbox, |m| {
        m["t"] == "welcome" && m["e"] == "m4j0y1rb" && m["text"] == true
    });
    assert_eq!(next["voice"], false);
}

#[test]
fn a_lost_microphone_is_withdrawn_from_a_welcome_that_waits_for_a_paused_game() {
    for version in [1, 2] {
        let mailbox = Mailbox::new();
        let (mut game, mut host) = waiting(&mailbox);
        let app = |mut line: Value| {
            line["v"] = json!(version);
            mailbox.app(&[line]);
        };
        app(hello("k3h9x0qa"));
        until(&mut game, &mut host, &mailbox, |m| m["t"] == "welcome");
        let mut paused = status("k3h9x0qa", 2, 1);
        paused["paused"] = json!(true);
        app(paused);
        until(&mut game, &mut host, &mailbox, |m| {
            m["t"] == "status" && m["ack"] == 2
        });
        host.loading = false;
        game.activate(Ready::windows(true));
        // The session opens, and the welcome waits for the game to resume.
        for _ in 0..5 {
            game.tick_with(&mut host, false).unwrap();
        }
        assert!(game.linked() && game.configuring());
        game.voice_lost();
        app(status("k3h9x0qa", 3, 1));
        let ready = until(&mut game, &mut host, &mailbox, |m| {
            m["t"] == "welcome" && m["text"] == true
        });
        assert_eq!(ready["voice"], false, "version {version}");
        assert!(!host.shown.concat().contains("to talk to the game"));
    }
}

/// A desktop game that has answered its ready welcome. Also returns the welcome's `s`. The
/// game's next message is its fourth.
fn connected(mailbox: &Mailbox, voice: bool) -> (Game, Scripted, u64) {
    connected_game(mailbox, voice, "example")
}

fn connected_game(mailbox: &Mailbox, voice: bool, name: &str) -> (Game, Scripted, u64) {
    let mut greeting = hello("k3h9x0qa");
    greeting["game"] = json!(name);
    connected_by(mailbox, voice, greeting)
}

fn connected_by(mailbox: &Mailbox, voice: bool, mut greeting: Value) -> (Game, Scripted, u64) {
    let (mut game, mut host) = waiting(mailbox);
    greeting["talk_key"] = json!(true);
    app(mailbox, 2, [greeting]);
    game.tick_with(&mut host, false).unwrap();
    app(mailbox, 2, [status("k3h9x0qa", 2, 1)]);
    game.tick_with(&mut host, false).unwrap();
    host.loading = false;
    game.activate_desktop("k3h9x0qa", "test-runner-key", |_| voice);
    let ready = until(&mut game, &mut host, mailbox, |m| m["text"] == true);
    let s = ready["s"].as_u64().unwrap();
    app(mailbox, 2, [status("k3h9x0qa", 3, s)]);
    let deadline = Instant::now() + Duration::from_secs(5);
    while game.connected_app().is_none() {
        game.tick_with(&mut host, false).unwrap();
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    (game, host, s)
}

fn past_key_sample() -> desktop::key::Sample {
    let mut sample = desktop::key::Sample::now().unwrap();
    let past = Duration::from_millis(850);
    sample.before -= past;
    sample.after -= past;
    sample.wall -= past;
    sample
}

fn key_times(sample: desktop::key::Sample) -> (u64, Instant, Instant, u64) {
    let stamp = |ms| (sample.wall + Duration::from_millis(ms)).as_millis() as u64;
    (
        stamp(100),
        sample.before + Duration::from_millis(200),
        sample.before + Duration::from_millis(250),
        stamp(400),
    )
}

/// A negotiated desktop connection with a typed reply waiting to be interrupted.
pub(crate) struct DesktopKeyFixture {
    pub(crate) game: Game,
    host: Scripted,
    mailbox: Mailbox,
    sample: desktop::key::Sample,
    next_s: u64,
}

impl DesktopKeyFixture {
    pub(crate) fn new() -> Self {
        Self::asking(true)
    }

    fn asking(mic_state: bool) -> Self {
        let mailbox = Mailbox::new();
        let mut greeting = hello("k3h9x0qa");
        greeting["game"] = json!("projectzomboid");
        if mic_state {
            greeting["mic_state"] = json!(true);
        }
        let (mut game, mut host, _) = connected_by(&mailbox, true, greeting);
        host.hangs = true;
        app(&mailbox, 2, [turn(4)]);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !host
            .sent
            .iter()
            .any(|event| event["type"] == "response.create")
        {
            game.tick_with(&mut host, false).unwrap();
            assert!(Instant::now() < deadline);
        }

        let sample = past_key_sample();
        assert!(game.link.epoch.as_mut().unwrap().key_matcher.arm(sample));
        game.take_key_reset();
        Self {
            game,
            host,
            mailbox,
            sample,
            next_s: 5,
        }
    }

    pub(crate) fn base(&self) -> Instant {
        self.sample.before
    }

    pub(crate) fn key(&mut self, up_ms: u64, at_ms: u64) {
        let stamp = |offset| (self.sample.wall + Duration::from_millis(offset)).as_millis() as u64;
        app(
            &self.mailbox,
            2,
            [json!({"e": "k3h9x0qa", "s": self.next_s, "t": "key",
                "up": stamp(up_ms), "at": stamp(at_ms)})],
        );
        self.next_s += 1;
        self.game.tick_with(&mut self.host, false).unwrap();
    }

    /// Waits until the app reads this in BouBou's status, without another tick.
    pub(crate) fn reads_mic(&self, wanted: Value) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let mail = self.mailbox.host();
            if let Some(status) = mail.iter().find(|m| m["t"] == "status")
                && status["mic"] == wanted
            {
                return;
            }
            assert!(Instant::now() < deadline, "{wanted}: {mail:?}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Ticks once, with the next heartbeat still far away.
    fn tick(&mut self) {
        self.game.beat = Instant::now() + Duration::from_secs(60);
        self.game.tick_with(&mut self.host, false).unwrap();
    }

    /// The app reports a press, and it is accepted.
    fn held(&mut self) -> u64 {
        let (_, earliest, press, _) = key_times(self.sample);
        let s = self.next_s;
        self.key(100, 400);
        let claim = self.game.claim_talk_key(Some(earliest), press, None);
        assert!(claim.is_some());
        self.game.key_accepted();
        s
    }
}

#[test]
fn an_app_reads_when_the_microphone_is_ready() {
    let mut f = DesktopKeyFixture::new();
    let key = f.held();
    // The open can block for long, so this one does not wait for a tick.
    f.game.mic_opening();
    f.reads_mic(json!({"key": key, "state": "preparing"}));
    for (steady, state) in [(true, "ready"), (false, "preparing"), (true, "ready")] {
        f.game.show_mic(Some(steady));
        f.tick();
        f.reads_mic(json!({"key": key, "state": state}));
    }
    // A newer report changes nothing until its press is accepted.
    let (_, earliest, press, _) = key_times(f.sample);
    let newer = f.next_s;
    f.key(100, 400);
    assert!(f.game.claim_talk_key(Some(earliest), press, None).is_some());
    f.game.show_mic(Some(false));
    f.tick();
    f.reads_mic(json!({"key": key, "state": "preparing"}));
    f.game.key_accepted();
    f.game.show_mic(Some(true));
    f.tick();
    f.reads_mic(json!({"key": newer, "state": "ready"}));
    // Once over, a press never returns.
    f.game.show_mic(None);
    f.tick();
    f.reads_mic(Value::Null);
    f.game.show_mic(Some(true));
    assert_eq!(f.game.link.epoch.as_ref().unwrap().mic, None);
}

#[test]
fn a_pause_or_a_new_welcome_ends_the_microphone_state() {
    for pause in [true, false] {
        let mut f = DesktopKeyFixture::new();
        let key = f.held();
        f.game.show_mic(Some(true));
        f.tick();
        f.reads_mic(json!({"key": key, "state": "ready"}));
        if pause {
            let welcome = f.game.link.epoch.as_ref().unwrap().key_welcome.unwrap();
            let mut paused = status("k3h9x0qa", f.next_s, welcome);
            paused["paused"] = json!(true);
            app(&f.mailbox, 2, [paused]);
        } else {
            f.game.offer_desktop_voice(|_| false);
        }
        f.tick();
        f.reads_mic(Value::Null);
        // The hold ends only after this tick.
        assert!(f.game.take_key_reset());
        f.game.show_mic(Some(true));
        f.tick();
        f.reads_mic(Value::Null);
    }
}

#[test]
fn only_an_app_that_asks_gets_the_microphone_state() {
    for asks in [true, false] {
        let mut f = DesktopKeyFixture::asking(asks);
        let confirmed = |f: &DesktopKeyFixture| {
            let welcome = &f.game.link.epoch.as_ref().unwrap().welcome;
            (welcome.talk_key, welcome.mic_state)
        };
        assert_eq!(confirmed(&f), (Some(true), asks.then_some(true)));
        f.held();
        f.game.mic_opening();
        assert_eq!(f.game.link.epoch.as_ref().unwrap().mic.is_some(), asks);
        // Both go and come back together.
        f.game.offer_desktop_voice(|_| false);
        assert_eq!(confirmed(&f), (None, None));
        f.game.offer_desktop_voice(|_| true);
        assert_eq!(confirmed(&f), (Some(true), asks.then_some(true)));
    }
}

#[test]
fn desktop_key_does_not_refresh_heartbeat() {
    let mut fixture = DesktopKeyFixture::new();
    let epoch = fixture.game.link.epoch.as_ref().unwrap();
    let heard = epoch.heard;
    let at = epoch.game.as_ref().unwrap().at;
    fixture.key(100, 400);
    let epoch = fixture.game.link.epoch.as_ref().unwrap();
    assert_eq!(epoch.heard, heard);
    assert_eq!(epoch.game.as_ref().unwrap().at, at);
    let (_, earliest, press, _) = key_times(fixture.sample);
    assert!(
        fixture
            .game
            .claim_talk_key(Some(earliest), press, None)
            .is_some()
    );
}

#[test]
fn desktop_key_barriers_invalidate_queued_and_claimed_reports() {
    for barrier in ["ack", "generation", "decision", "clock"] {
        for claimed in [false, true] {
            let mut f = DesktopKeyFixture::new();
            let (_, earliest, press, _) = key_times(f.sample);
            f.key(100, 400);
            if claimed {
                assert!(f.game.claim_talk_key(Some(earliest), press, None).is_some());
                f.key(100, 400);
            }
            match barrier {
                "ack" | "generation" => {
                    let epoch = f.game.link.epoch.as_ref().unwrap();
                    let welcome = epoch.key_welcome.unwrap();
                    let mut first = status("k3h9x0qa", f.next_s, welcome);
                    if barrier == "ack" {
                        first["ack"] = json!(welcome - 1);
                    } else {
                        first["gen"] = json!(epoch.r#gen + 1);
                    }
                    app(
                        &f.mailbox,
                        2,
                        [first, status("k3h9x0qa", f.next_s + 1, welcome)],
                    );
                    f.game.tick_with(&mut f.host, false).unwrap();
                }
                "decision" => {
                    let epoch = f.game.link.epoch.as_mut().unwrap();
                    epoch.request_decision(
                        DecisionStatus::Enabled,
                        &mut Out::default(),
                        Instant::now(),
                    );
                }
                "clock" => {
                    let epoch = f.game.link.epoch.as_mut().unwrap();
                    let mut offset = f.sample;
                    offset.wall -= Duration::from_secs(2);
                    assert!(epoch.key_matcher.arm(offset));
                    let (up, _, _, at) = key_times(offset);
                    let mut receipt = offset;
                    receipt.before += Duration::from_millis(500);
                    receipt.after += Duration::from_millis(500);
                    receipt.wall += Duration::from_millis(500);
                    assert!(epoch.key_matcher.report(7, up, at, receipt));
                    f.game.tick_with(&mut f.host, false).unwrap();
                }
                _ => unreachable!(),
            }
            assert!(f.game.take_key_reset(), "{barrier}, claimed={claimed}");
            assert!(!f.game.take_key_reset(), "{barrier}, claimed={claimed}");
            assert_eq!(
                f.game.claim_talk_key(Some(earliest), press, None),
                None,
                "{barrier}, claimed={claimed}"
            );
        }
    }
}

#[test]
fn desktop_key_fixture_claims_a_real_report_only_once() {
    for report in [false, true] {
        let mut fixture = super::DesktopKeyFixture::new();
        let base = fixture.base();
        if report {
            fixture.key(100, 400);
        }
        let earliest = base + Duration::from_millis(200);
        let press = base + Duration::from_millis(250);
        assert_eq!(
            fixture
                .game
                .claim_talk_key(Some(earliest), press, None)
                .is_some(),
            report
        );
        assert_eq!(
            fixture.game.claim_talk_key(Some(earliest), press, None),
            None
        );
    }
}

#[test]
fn a_refused_key_tells_a_closed_desktop_from_a_missed_comparison() {
    let mut f = DesktopKeyFixture::new();
    let (_, earliest, press, _) = key_times(f.sample);
    let base = f.base();
    let at = |ms| base + Duration::from_millis(ms);
    let refused = |f: &mut DesktopKeyFixture, earliest, press| {
        assert_eq!(f.game.claim_talk_key(Some(earliest), press, None), None);
        f.game.key_refusal(Some(earliest), press, None)
    };
    assert_eq!(refused(&mut f, earliest, press), Refusal::NoReport);
    f.key(100, 400);
    let refusal = refused(&mut f, at(50), at(95));
    assert!(
        matches!(refusal, Refusal::Report { lower, upper, .. } if lower < 0.0 && upper > 0.0),
        "{refusal}"
    );
    // The pending write closes the key, although the clock is armed again.
    let epoch = f.game.link.epoch.as_mut().unwrap();
    epoch.request_decision(DecisionStatus::Enabled, &mut Out::default(), Instant::now());
    assert!(epoch.key_matcher.armed());
    assert_eq!(refused(&mut f, earliest, press), Refusal::Closed);
    f.game.link.epoch.as_mut().unwrap().hard_fence_key();
    assert_eq!(refused(&mut f, earliest, press), Refusal::Unarmed);
}

/// Only an app that asks for assistance waits for the files. It chats meanwhile, without actions.
#[test]
fn a_desktop_game_is_not_enabled_before_the_host_allows_it() {
    for (version, request, native) in [
        (1, Some("enabled"), true),
        (2, None, true),
        (2, Some("enabled"), false),
    ] {
        let mailbox = Mailbox::new();
        let mut first = hello("k3h9x0qa");
        first["tools"] = json!([{"name": "wait", "description": "Wait here.",
            "parameters": {"type": "object"}}]);
        first["turn_tool_choice"] = json!(true);
        if let Some(request) = request {
            first["decision_model"] = json!(request);
        }
        let (mut game, mut host, stage) = staged_by(&mailbox, version, first, |game, host| {
            host.decides = true;
            game.activate_desktop("k3h9x0qa", "test-runner-key", |_| true);
        });
        assert!(stage.replace());
        stage.record();
        let chat = until(&mut game, &mut host, &mailbox, |m| m["text"] == true);
        assert_eq!(
            chat.get("turn_tool_choice").is_some(),
            version == 2 && native
        );
        let s = chat["s"].as_u64().unwrap();
        let mut turn = turn(4);
        turn["offered"] = json!(["wait"]);
        app(&mailbox, version, [status("k3h9x0qa", 3, s), turn]);
        answered_once(&mut game, &mut host, &mailbox, 4);
        let sent = json!(host.sent).to_string();
        assert_eq!(sent.contains("Wait here."), native);
        assert!(!sent.contains("decision_model"));
        // Fresh, so that a slow machine does not count as a pause.
        let mut fresh = status("k3h9x0qa", 5, s);
        fresh["gen"] = json!(1);
        app(&mailbox, version, [fresh]);
        game.tick_with(&mut host, false).unwrap();
        assert_eq!(game.assistance(), (!native).then_some(false));
        assert!(game.takes_speech());
        assert_eq!(game.configure_assistance(true), !native);
        assert_eq!(game.takes_speech(), native, "not while the model loads");
        if native {
            continue;
        }

        assert!(game.assistance_pending());
        assert_eq!(chat["decision_model"], "unavailable");
        let ready = until(&mut game, &mut host, &mailbox, |m| {
            m["decision_model"] == "enabled"
        });
        assert_eq!((&ready["e"], &ready["b"]), (&chat["e"], &chat["b"]));
        assert_eq!(ready["turn_tool_choice"], true);
        assert_eq!(game.assistance(), None, "no acknowledgement yet");
        let mut seen = status("k3h9x0qa", 6, ready["s"].as_u64().unwrap());
        seen["gen"] = json!(1);
        app(&mailbox, version, [seen]);
        game.tick_with(&mut host, false).unwrap();
        assert_eq!(game.assistance(), Some(true));
        assert!(game.takes_speech());

        // The player turns it off.
        game.withdraw_assistance();
        let off = until(&mut game, &mut host, &mailbox, |m| {
            m["decision_model"] == "unavailable"
        });
        assert!(off.get("turn_tool_choice").is_none());
        assert!(game.configure_assistance(false));
        game.tick_with(&mut host, false).unwrap();
        assert!(!game.assistance_pending());
        let last = host.sent.last().unwrap();
        assert_eq!(last["session"]["decision_model"], "disabled");
    }
}

#[test]
fn every_conversation_asks_anew_whether_its_game_gets_voice() {
    for version in [1, 2] {
        let mailbox = Mailbox::new();
        let (mut game, mut host) = waiting(&mailbox);
        // The microphone stops between two saves. Then another game uses the same folder.
        for (epoch, name, voice) in [
            ("k3h9x0qa", "projectzomboid", true),
            ("m4j0y1rb", "projectzomboid", false),
            ("p8d2w6mf", "example", true),
        ] {
            let mut first = hello(epoch);
            first["game"] = json!(name);
            if version == 2 {
                first["talk_key"] = json!(true);
            }
            app(&mailbox, version, [first]);
            game.tick_with(&mut host, false).unwrap();
            app(&mailbox, version, [status(epoch, 2, 1)]);
            // Nothing is read until the last welcome's delivery is recorded.
            let deadline = Instant::now() + Duration::from_secs(5);
            while game.reserved() != Some(epoch) || !game.eligible() {
                assert!(Instant::now() < deadline);
                game.tick_with(&mut host, false).unwrap();
                std::thread::sleep(Duration::from_millis(5));
            }
            host.loading = false;
            let mut asked = Vec::new();
            game.activate_desktop(epoch, "test-runner-key", |app| {
                asked.push(app == App::Named(name));
                voice
            });
            assert_eq!(asked, [true]);
            let welcome = until(&mut game, &mut host, &mailbox, |m| {
                m["e"] == epoch && m["text"] == true
            });
            assert_eq!(
                welcome["voice"],
                voice && version == 2,
                "version {version}, {epoch}"
            );
        }
    }
}

/// The desktop's menu shows this.
#[test]
fn a_desktop_game_is_connected_from_its_answer_until_its_conversation_ends() {
    for version in [1, 2] {
        let mailbox = Mailbox::new();
        let mut group = desktop::DesktopGroup::new(vec![mailbox.0.clone()], |_| false);
        let mut host = Scripted::default();
        let mut until = |group: &mut desktop::DesktopGroup,
                         done: &dyn Fn(&desktop::DesktopGroup) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !done(group) {
                assert!(Instant::now() < deadline, "{:?}", mailbox.host());
                group_tick(group, &mut host, false).unwrap();
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let welcomed = |epoch: &str, ready: bool, after: u64| {
            mailbox.host().iter().any(|m| {
                m["e"] == epoch && m["s"].as_u64() > Some(after) && m["text"].is_null() != ready
            })
        };
        let pause = |mut status: Value| {
            status["paused"] = json!(true);
            status
        };
        let paused =
            |group: &desktop::DesktopGroup| matches!(group.selected_lease(), Some((_, false)));
        // The second save takes over from the first.
        for epoch in ["k3h9x0qa", "m4j0y1rb"] {
            app(&mailbox, version, [hello(epoch)]);
            until(&mut group, &|_| welcomed(epoch, false, 0));
            assert_eq!(group.connected(), None, "told to wait");
            app(&mailbox, version, [status(epoch, 2, 1)]);
            until(&mut group, &|_| welcomed(epoch, true, 0));
            assert_eq!(group.connected(), None, "ready, but no answer yet");
            let s = ready(&mailbox).unwrap();
            app(&mailbox, version, [pause(status(epoch, 3, s))]);
            until(&mut group, &paused);
            assert_eq!(group.connected(), None, "paused in its answer");
            app(&mailbox, version, [status(epoch, 4, s)]);
            until(&mut group, &|group| group.connected().is_some());
            assert_eq!(group.connected(), Some(App::Named("example")));

            // Neither a pause nor a newer welcome undoes the answer, nor three silent seconds.
            app(&mailbox, version, [pause(status(epoch, 5, s))]);
            until(&mut group, &paused);
            assert_eq!(group.connected(), Some(App::Named("example")));
            group
                .poll(|game, _| {
                    let epoch = game.link.epoch.as_mut().unwrap();
                    epoch.queue(Body::Welcome(epoch.welcome.clone()));
                    away(game, 3_000);
                    Ok(None::<()>)
                })
                .unwrap();
            until(&mut group, &|_| welcomed(epoch, true, s));
            assert_eq!(group.connected(), Some(App::Named("example")));
        }
        group_tick(&mut group, &mut host, true).unwrap();
        assert_eq!(group.connected(), None, "silent for more than five seconds");
    }
}

#[test]
fn desktop_key_survives_welcome_delivery_before_writer_records_it() {
    let mailbox = Mailbox::new();
    let (mut game, mut host, stage) = staged(&mailbox, 2);
    let sample = past_key_sample();
    game.link.epoch.as_mut().unwrap().staged_key_sample = Some(sample);
    assert!(stage.replace());
    let s = ready(&mailbox).unwrap();
    let (up, earliest, press, at) = key_times(sample);
    app(
        &mailbox,
        2,
        [
            status("k3h9x0qa", 3, s),
            json!({"e": "k3h9x0qa", "s": 4, "t": "key", "up": up, "at": at}),
        ],
    );
    game.tick_with(&mut host, false).unwrap();
    assert_eq!(game.link.epoch.as_ref().unwrap().handled, 2);
    stage.record();
    let deadline = Instant::now() + Duration::from_secs(5);
    while game.link.epoch.as_ref().unwrap().handled < 4 {
        game.tick_with(&mut host, false).unwrap();
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(game.claim_talk_key(Some(earliest), press, None).is_some());
    app(
        &mailbox,
        2,
        [json!({"e": "k3h9x0qa", "s": 4, "t": "key", "up": up, "at": at})],
    );
    game.tick_with(&mut host, false).unwrap();
    assert_eq!(game.claim_talk_key(Some(earliest), press, None), None);
}

#[test]
fn desktop_grant_lapse_fences_before_status_recovery() {
    for (extension, expired) in [(None, true), (Some(1), true), (Some(3), false)] {
        let mailbox = Mailbox::new();
        let (mut game, _host, welcome) = connected(&mailbox, true);
        game.take_key_reset();
        let now = Instant::now();
        let base = now - Duration::from_secs(1);
        let wall = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            - Duration::from_secs(1);
        let wall_ms = wall.as_millis() as u64;
        let sample = |ms| desktop::key::Sample {
            before: base + Duration::from_millis(ms),
            after: base + Duration::from_millis(ms),
            wall: Duration::from_millis(wall_ms + ms),
        };
        let epoch = game.link.epoch.as_mut().unwrap();
        epoch.game.as_mut().unwrap().at = now - Duration::from_secs(2);
        assert!(epoch.key_matcher.arm(sample(0)));
        assert!(
            epoch
                .key_matcher
                .report(7, wall_ms + 10, wall_ms + 30, sample(40))
        );
        let grant =
            extension.map(|seconds| now - Duration::from_secs(2) + Duration::from_secs(seconds));
        game.fence_expired_key(now, grant);
        assert_eq!(game.take_key_reset(), expired);

        // A fresh status in the same mailbox pass cannot restore pre-fence evidence.
        let mut fresh = status("k3h9x0qa", 4, welcome);
        fresh["v"] = json!(2);
        game.link
            .handle(Message::parse(&fresh.to_string()).unwrap(), now);
        let old_press = base + Duration::from_millis(20);
        let claim = game
            .link
            .epoch
            .as_mut()
            .unwrap()
            .key_matcher
            .claim(old_press, old_press, None);
        assert_eq!(claim.is_none(), expired);
    }
}

#[test]
fn desktop_key_pause_resume_invalidates_queued_and_claimed_permission() {
    let mailbox = Mailbox::new();
    let (mut game, _host, s) = connected(&mailbox, true);
    game.take_key_reset();
    let now = Instant::now();
    let wall = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap();
    let base = now - Duration::from_secs(1);
    let wall_ms = wall.as_millis() as u64 - 1000;
    let sample = |ms| desktop::key::Sample {
        before: base + Duration::from_millis(ms),
        after: base + Duration::from_millis(ms),
        wall: Duration::from_millis(wall_ms + ms),
    };
    let matcher = &mut game.link.epoch.as_mut().unwrap().key_matcher;
    assert!(matcher.arm(sample(0)));
    assert!(matcher.report(7, wall_ms + 10, wall_ms + 30, sample(40)));
    let press = base + Duration::from_millis(20);

    let mut paused = status("k3h9x0qa", 4, s);
    paused["v"] = json!(2);
    paused["paused"] = json!(true);
    let mut resumed = status("k3h9x0qa", 5, s);
    resumed["v"] = json!(2);
    game.link
        .handle(Message::parse(&paused.to_string()).unwrap(), now);
    game.link
        .handle(Message::parse(&resumed.to_string()).unwrap(), now);

    assert!(game.take_key_reset());
    assert!(!game.take_key_reset());
    assert_eq!(game.claim_talk_key(Some(press), press, None), None);
    assert!(game.talk_until().is_some());
}

#[test]
fn desktop_key_reset_checks_the_old_clock_before_rearming() {
    for fault in [false, true] {
        let mailbox = Mailbox::new();
        let (mut game, _host, welcome) = connected(&mailbox, true);
        game.take_key_reset();
        let now = Instant::now();
        let sample = desktop::key::Sample {
            before: now,
            after: now,
            wall: Duration::from_secs(1_700_000_000),
        };
        let next = desktop::key::Sample {
            before: now + Duration::from_secs(2),
            after: now + Duration::from_secs(2),
            wall: sample.wall + Duration::from_secs(if fault { 1 } else { 2 }),
        };
        let epoch = game.link.epoch.as_mut().unwrap();
        assert!(epoch.key_matcher.arm(sample));
        epoch.reset_key_with(Some(next));
        assert_eq!(epoch.key_fence, fault.then_some(None));
        assert_eq!(epoch.key_matcher.armed(), !fault);
        assert!(game.take_key_reset());

        if fault {
            let epoch = game.link.epoch.as_mut().unwrap();
            epoch.key_fence = Some(Some(welcome + 1));
            epoch.reset_key_with(Some(next));
            assert_eq!(epoch.key_fence, Some(Some(welcome + 1)));
            assert!(!epoch.key_matcher.armed());
        }
    }

    let mailbox = Mailbox::new();
    let (mut game, _host, _) = connected(&mailbox, true);
    let epoch = game.link.epoch.as_mut().unwrap();
    epoch.reset_key_with(None);
    assert_eq!(epoch.key_fence, Some(None));
    assert!(!epoch.key_matcher.armed());
}

#[test]
fn desktop_post_io_clock_check_fences_claimed_permission_before_grant_expires() {
    for fault in [false, true] {
        let mailbox = Mailbox::new();
        let (mut game, _host, _) = connected(&mailbox, true);
        game.take_key_reset();
        let mut sample = past_key_sample();
        if fault {
            sample.wall += Duration::from_secs(1);
        }
        let (up, earliest, press, at) = key_times(sample);
        let epoch = game.link.epoch.as_mut().unwrap();
        assert!(epoch.key_matcher.arm(sample));
        let receipt = desktop::key::Sample {
            before: sample.before + Duration::from_millis(450),
            after: sample.after + Duration::from_millis(450),
            wall: sample.wall + Duration::from_millis(450),
        };
        assert!(epoch.key_matcher.report(7, up, at, receipt));
        assert!(epoch.key_matcher.claim(earliest, press, None).is_some());
        assert!(game.talk_until().is_some());

        // Model the post-read sample while the earlier grant remains live.
        game.check_desktop_key_clock();
        assert_eq!(game.take_key_reset(), fault);
        assert_eq!(game.talk_until().is_none(), fault);
        assert_eq!(
            game.link.epoch.as_ref().unwrap().key_fence,
            fault.then_some(None)
        );
    }
}

#[test]
fn desktop_clock_fault_requires_a_new_status_acknowledgement() {
    for unavailable in [false, true] {
        let mailbox = Mailbox::new();
        let (mut game, _host, welcome) = connected(&mailbox, true);
        game.take_key_reset();
        let now = Instant::now();
        let sample = desktop::key::Sample {
            before: now,
            after: now,
            wall: Duration::from_secs(1_700_000_000),
        };
        let epoch = game.link.epoch.as_mut().unwrap();
        assert!(epoch.key_matcher.arm(sample));
        let bad = desktop::key::Sample {
            wall: sample.wall + Duration::from_secs(2),
            ..sample
        };
        epoch.check_key_clock((!unavailable).then_some(bad));
        assert_eq!(epoch.key_fence, Some(None));
        epoch.reset_key();
        assert!(!epoch.key_matcher.armed());
        assert!(game.take_key_reset());
        assert!(game.talk_until().is_none());

        let send_status = |game: &mut Game, seq, ack, paused| {
            let mut line = status("k3h9x0qa", seq, ack);
            line["v"] = json!(2);
            line["paused"] = json!(paused);
            game.link
                .handle(Message::parse(&line.to_string()).unwrap(), Instant::now());
        };
        send_status(&mut game, 4, welcome, true);
        send_status(&mut game, 5, welcome, false);
        assert!(game.talk_until().is_none());

        let epoch = game.link.epoch.as_mut().unwrap();
        let body = Message::parse(
            r#"{"v":2,"e":"k3h9x0qa","s":1,"t":"status","ack":0,"b":"k3h9x0qa","mode":"idle"}"#,
        )
        .unwrap()
        .body;
        epoch.queue(body);
        let host_status = epoch.next_s;
        epoch.file(Instant::now());
        assert_eq!(epoch.key_fence, Some(Some(host_status)));
        send_status(&mut game, 6, welcome, false);
        assert!(game.talk_until().is_none());
        send_status(&mut game, 7, host_status, false);
        assert!(game.talk_until().is_some());
        assert!(
            game.take_key_reset(),
            "recovery must not consume the sticky reset"
        );
        assert_eq!(game.claim_talk_key(Some(now), now, None), None);
    }
}

#[test]
fn desktop_voice_does_not_depend_on_assistance_gate() {
    let mailbox = Mailbox::new();
    let (mut game, _host, _) = connected(&mailbox, true);
    for gate in [DecisionGate::WaitingForFiles, DecisionGate::WaitingForApp] {
        let epoch = game.link.epoch.as_mut().unwrap();
        epoch.hello.decision_model = Some(DecisionRequest::Enabled);
        epoch.welcome.decision_model = Some(DecisionStatus::Unavailable);
        epoch.decision_gate = gate;
        assert!(game.takes_speech());
        assert!(game.talk_until().is_some());
    }
}

#[test]
fn desktop_key_requires_preceding_ack_and_is_consumed_once() {
    for status_first in [true, false] {
        let mailbox = Mailbox::new();
        let (mut game, mut host, s) = connected(&mailbox, true);
        let epoch = game.link.epoch.as_mut().unwrap();
        epoch.game.as_mut().unwrap().ack = s - 1;
        epoch.awaiting_state = Some(s);

        let sample = past_key_sample();
        assert!(epoch.key_matcher.arm(sample));
        let (up, earliest, press, at) = key_times(sample);

        let (status_s, key_s) = if status_first { (4, 5) } else { (5, 4) };
        let status = status("k3h9x0qa", status_s, s);
        let key = json!({"e": "k3h9x0qa", "s": key_s, "t": "key", "up": up, "at": at});
        if status_first {
            app(&mailbox, 2, [status, key.clone()]);
        } else {
            app(&mailbox, 2, [key.clone(), status]);
        }
        game.tick_with(&mut host, false).unwrap();
        let claim = game.claim_talk_key(Some(earliest), press, None);
        assert_eq!(claim.is_some(), status_first);
        app(&mailbox, 2, [key]);
        game.tick_with(&mut host, false).unwrap();
        assert_eq!(game.claim_talk_key(Some(earliest), press, None), None);
    }
}

const RIGHT_CTRL: Button = Button::Key(157);

#[test]
fn an_app_that_asks_names_changes_and_withdraws_its_talk_key() {
    let side = Button::Mouse(4);
    for (asks, named) in [
        (true, Some(RIGHT_CTRL)),
        (true, Some(side)),
        (true, None),
        (false, Some(side)),
        (false, None),
    ] {
        let mailbox = Mailbox::new();
        let mut greeting = hello("k3h9x0qa");
        if asks {
            greeting["named_key"] = json!(true);
        }
        let (mut game, _host, s) = connected_by(&mailbox, true, greeting);
        let name = |game: &mut Game, seq, named: Option<Button>| {
            let mut line = status("k3h9x0qa", seq, s);
            line["v"] = json!(2);
            if let Some(named) = named {
                line["talk_key"] = json!(named);
            }
            let message = Message::parse(&line.to_string()).unwrap();
            game.link.handle(message, Instant::now());
        };
        name(&mut game, 4, Some(RIGHT_CTRL));
        assert_eq!(game.talk_until().unwrap().1, RIGHT_CTRL);
        game.take_key_reset();
        let sample = past_key_sample();
        let (up, earliest, press, at) = key_times(sample);
        let matcher = &mut game.link.epoch.as_mut().unwrap().key_matcher;
        assert!(matcher.arm(sample));
        assert!(matcher.report(5, up, at, desktop::key::Sample::now().unwrap()));

        name(&mut game, 6, named);
        // Without the request it stays Right Ctrl.
        let counts = if asks { named } else { Some(RIGHT_CTRL) };
        assert_eq!(game.talk_until().map(|(_, named, _)| named), counts);
        // Speech and reports of the last key end with it.
        let same = counts == Some(RIGHT_CTRL);
        assert_eq!(game.take_key_reset(), !same);
        let claim = game.claim_talk_key(Some(earliest), press, None);
        assert_eq!(claim.is_some(), same);
        assert_eq!(game.connected_app(), Some("example"));
    }
}

#[test]
fn held_speech_waits_until_the_game_answers_the_ready_welcome() {
    for version in [1, 2] {
        let mailbox = Mailbox::new();
        let (mut game, mut host) = waiting(&mailbox);
        let app = |mut line: Value| {
            line["v"] = json!(version);
            mailbox.app(&[line]);
        };
        let mut greeting = hello("k3h9x0qa");
        if version == 2 {
            greeting["talk_key"] = json!(true);
        }
        app(greeting);
        game.tick_with(&mut host, false).unwrap();
        assert_eq!(game.talk_until(), None);
        // The game is live, but has been told to wait.
        app(status("k3h9x0qa", 2, 1));
        game.tick_with(&mut host, false).unwrap();
        assert!(game.eligible());
        assert_eq!(game.connected_app(), None);
        assert_eq!(game.talk_until(), None);

        // The session is being set up.
        host.loading = false;
        game.activate_desktop("k3h9x0qa", "test-runner-key", |_| true);
        game.tick_with(&mut host, false).unwrap();
        assert!(game.linked() && game.configuring());
        assert_eq!(game.talk_until(), None);
        let deadline = Instant::now() + Duration::from_secs(5);
        while game.configuring() {
            game.tick_with(&mut host, false).unwrap();
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }

        // The game can read the ready welcome, but its latest status does not answer it.
        let ready = until(&mut game, &mut host, &mailbox, |m| m["text"] == true);
        let s = ready["s"].as_u64().unwrap();
        app(status("k3h9x0qa", 3, s - 1));
        game.tick_with(&mut host, false).unwrap();
        assert!(game.linked() && game.eligible() && !game.configuring());
        assert_eq!(game.talk_until(), None);

        app(status("k3h9x0qa", 4, s));
        game.tick_with(&mut host, false).unwrap();
        let epoch = game.link.epoch.as_ref().unwrap();
        let end = epoch.game.as_ref().unwrap().at + STALE;
        assert_eq!(
            game.talk_until(),
            (version == 2).then_some((App::Named("example"), RIGHT_CTRL, end))
        );
    }
}

#[test]
fn held_speech_lasts_until_the_latest_status_goes_stale_or_pauses() {
    let mailbox = Mailbox::new();
    let (mut game, mut host, s) = connected(&mailbox, true);
    let (_, _, first) = game.talk_until().unwrap();
    // A pass that reads no new status moves nothing.
    game.tick_with(&mut host, false).unwrap();
    assert_eq!(
        game.talk_until(),
        Some((App::Named("example"), RIGHT_CTRL, first))
    );
    app(&mailbox, 2, [status("k3h9x0qa", 4, s)]);
    game.tick_with(&mut host, false).unwrap();
    assert!(game.talk_until().unwrap().2 > first);

    let mut paused = status("k3h9x0qa", 5, s);
    paused["paused"] = json!(true);
    app(&mailbox, 2, [paused]);
    game.tick_with(&mut host, false).unwrap();
    assert!(game.linked());
    assert_eq!(game.talk_until(), None);
    app(&mailbox, 2, [status("k3h9x0qa", 6, s)]);
    game.tick_with(&mut host, false).unwrap();
    assert!(game.talk_until().is_some());

    // The next status is overdue, but the link is still open.
    let epoch = game.link.epoch.as_mut().unwrap();
    epoch.game.as_mut().unwrap().at = Instant::now() - STALE - Duration::from_millis(1);
    assert!(game.linked());
    assert_eq!(game.talk_until(), None);
}

#[test]
fn held_speech_needs_a_welcome_that_offers_voice() {
    let mailbox = Mailbox::new();
    let (game, _host, _) = connected(&mailbox, false);
    assert_eq!(game.connected_app(), Some("example"));
    assert_eq!(game.talk_until(), None);

    // The microphone stops during a conversation.
    let mailbox = Mailbox::new();
    let (mut game, mut host, _) = connected(&mailbox, true);
    assert!(game.talk_until().is_some());
    game.voice_lost();
    assert_eq!(game.talk_until(), None);
    let later = until(&mut game, &mut host, &mailbox, |m| m["voice"] == false);
    app(
        &mailbox,
        2,
        [status("k3h9x0qa", 4, later["s"].as_u64().unwrap())],
    );
    game.tick_with(&mut host, false).unwrap();
    assert_eq!(game.connected_app(), Some("example"));
    assert_eq!(game.talk_until(), None);
}

#[test]
fn held_speech_ends_with_the_connection_and_with_the_save() {
    // The game goes silent.
    let mailbox = Mailbox::new();
    let (mut game, mut host, _) = connected(&mailbox, true);
    assert!(game.talk_until().is_some());
    game.link.epoch.as_mut().unwrap().heard = Instant::now() - SILENT - Duration::from_secs(1);
    game.tick_with(&mut host, false).unwrap();
    assert!(!game.linked());
    assert_eq!(game.talk_until(), None);

    // Another save has to be welcomed first, however live it is.
    let mailbox = Mailbox::new();
    let (mut game, mut host, _) = connected(&mailbox, true);
    mailbox.app(&[hello("m4j0y1rb")]);
    game.tick_with(&mut host, false).unwrap();
    assert_eq!(game.talk_until(), None);
    mailbox.app(&[status("m4j0y1rb", 2, 1)]);
    game.tick_with(&mut host, false).unwrap();
    assert!(game.eligible());
    assert_eq!(game.talk_until(), None);
}

#[test]
fn held_speech_is_not_taken_from_a_game_linked_before_this_start() {
    let mailbox = Mailbox::new();
    let (mut game, mut host) = waiting(&mailbox);
    // Its first lines already answer an earlier BouBou.
    mailbox.app(&[hello("k3h9x0qa"), status("k3h9x0qa", 7, 3)]);
    game.tick_with(&mut host, false).unwrap();
    host.loading = false;
    game.activate_desktop("k3h9x0qa", "test-runner-key", |_| true);
    mailbox.app(&[status("k3h9x0qa", 8, 3)]);
    game.tick_with(&mut host, false).unwrap();
    assert!(!game.linked());
    assert_eq!(game.talk_until(), None);
}

#[test]
fn a_microphone_that_works_again_is_offered_on_the_same_conversation() {
    let mailbox = Mailbox::new();
    let (mut game, mut host, mut s) = connected(&mailbox, true);
    let restarts = host.restarts.clone();
    for (n, voice) in [(4, false), (5, true)] {
        game.offer_desktop_voice(|_| voice);
        // Saying it again changes nothing.
        game.offer_desktop_voice(|_| voice);
        let welcome = until(&mut game, &mut host, &mailbox, |m| m["voice"] == voice);
        let newer = welcome["s"].as_u64().unwrap();
        assert!(newer > s && welcome["e"] == "k3h9x0qa" && welcome["text"] == true);
        s = newer;
        app(&mailbox, 2, [status("k3h9x0qa", n, s)]);
        let deadline = Instant::now() + Duration::from_secs(5);
        while game.talk_until().is_some() != voice {
            game.tick_with(&mut host, false).unwrap();
            assert!(Instant::now() < deadline);
        }
    }
    assert!(game.linked());
    assert_eq!(host.restarts, restarts);
}

#[test]
fn the_game_hears_that_voice_is_off_while_action_assistance_loads() {
    for (decides, withdrawn, paused) in [
        (true, false, false),
        (true, false, true),
        (false, false, true),
        (true, true, true),
    ] {
        let mailbox = Mailbox::new();
        let mut greeting = hello("k3h9x0qa");
        greeting["decision_model"] = json!("enabled");
        let (mut game, mut host, s) = connected_by(&mailbox, true, greeting);
        let welcomes = |mailbox: &Mailbox| {
            let mut mail = mailbox.host();
            mail.retain(|m| m["t"] == "welcome");
            mail
        };
        // One pass of the desktop, which always offers its microphone.
        let pass = |game: &mut Game, host: &mut Scripted| {
            game.offer_desktop_voice(|_| true);
            game.tick_with(host, false).unwrap();
            std::thread::sleep(Duration::from_millis(5));
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        assert!(game.talk_until().is_some());

        host.decides = decides;
        host.withheld = true;
        assert!(game.configure_assistance(true));
        let off = loop {
            pass(&mut game, &mut host);
            if let Some(off) = welcomes(&mailbox).pop().filter(|m| m["s"] != s) {
                break off;
            }
            assert!(Instant::now() < deadline);
        };
        assert_eq!((&off["voice"], &off["text"]), (&json!(false), &json!(true)));
        assert_eq!((&off["e"], off.get("talk_key")), (&json!("k3h9x0qa"), None));
        let loading = off["s"].as_u64().unwrap();
        let mut seen = status("k3h9x0qa", 4, s);
        seen["paused"] = json!(paused);
        app(&mailbox, 2, [seen]);
        for _ in 0..5 {
            pass(&mut game, &mut host);
        }
        assert_eq!(welcomes(&mailbox), [off]);
        assert!(!game.takes_speech() && game.talk_until().is_none());

        // The runner answers. The game has only seen the welcome before that.
        if withdrawn {
            game.withdraw_assistance();
        }
        host.withheld = false;
        while game.assistance_pending() {
            pass(&mut game, &mut host);
            assert!(Instant::now() < deadline);
        }
        app(&mailbox, 2, [status("k3h9x0qa", 5, loading)]);
        let enabled = decides && !withdrawn;
        let on = loop {
            pass(&mut game, &mut host);
            let epoch = game.link.epoch.as_ref().unwrap();
            assert!(!enabled || epoch.decision_gate == DecisionGate::WaitingForApp);
            if let Some(on) = welcomes(&mailbox).pop().filter(|m| m["s"] != loading) {
                break on;
            }
            assert!(Instant::now() < deadline);
        };
        // A withdrawal ends before the runner answers, so voice follows it.
        let on = if withdrawn {
            until(&mut game, &mut host, &mailbox, |m| m["voice"] == true)
        } else {
            on
        };
        assert_eq!(
            (&on["voice"], &on["talk_key"]),
            (&json!(true), &json!(true))
        );
        let state = if enabled { "enabled" } else { "unavailable" };
        assert_eq!(on["decision_model"], state);
        app(
            &mailbox,
            2,
            [status("k3h9x0qa", 6, on["s"].as_u64().unwrap())],
        );
        while game.talk_until().is_none() {
            pass(&mut game, &mut host);
            assert!(Instant::now() < deadline);
        }
        assert_eq!(game.assistance(), Some(enabled));
        assert!(game.takes_speech() && host.restarts.len() == 1);
    }
}

#[test]
fn desktop_voice_requires_v2_opt_in_and_recovers_without_losing_text() {
    for version in [1, 2] {
        for wants in [false, true] {
            for initially_ready in [false, true] {
                let mailbox = Mailbox::new();
                let (mut game, mut host) = waiting(&mailbox);
                let mut greeting = hello("k3h9x0qa");
                if wants {
                    greeting["talk_key"] = json!(true);
                }
                app(&mailbox, version, [greeting]);
                until(&mut game, &mut host, &mailbox, |m| m["t"] == "welcome");
                app(&mailbox, version, [status("k3h9x0qa", 2, 1)]);
                game.tick_with(&mut host, false).unwrap();
                host.loading = false;
                game.activate_desktop("k3h9x0qa", "test-runner-key", |_| initially_ready);
                let welcome = until(&mut game, &mut host, &mailbox, |m| m["text"] == true);
                let capable = version == 2 && wants;
                assert_eq!(welcome["voice"], capable && initially_ready);
                assert_eq!(
                    welcome.get("talk_key"),
                    (capable && initially_ready).then_some(&json!(true))
                );
                let mut ack = welcome["s"].as_u64().unwrap();
                app(&mailbox, version, [status("k3h9x0qa", 3, ack)]);
                let deadline = Instant::now() + Duration::from_secs(5);
                while game.connected_app().is_none() {
                    game.tick_with(&mut host, false).unwrap();
                    assert!(Instant::now() < deadline);
                }
                let mut seq = 4;
                let mut previous = initially_ready;
                for ready in [!initially_ready, true] {
                    game.offer_desktop_voice(|_| ready);
                    game.offer_desktop_voice(|_| ready);
                    if capable && ready != previous {
                        let corrected = until(&mut game, &mut host, &mailbox, |m| {
                            m["text"] == true && m["s"].as_u64().is_some_and(|s| s > ack)
                        });
                        assert_eq!(corrected["voice"], ready);
                        assert_eq!(corrected.get("talk_key"), ready.then_some(&json!(true)));
                        ack = corrected["s"].as_u64().unwrap();
                        app(&mailbox, version, [status("k3h9x0qa", seq, ack)]);
                        seq += 1;
                        while game.connected_app().is_none() || game.talk_until().is_some() != ready
                        {
                            game.tick_with(&mut host, false).unwrap();
                            assert!(Instant::now() < deadline);
                        }
                    }
                    previous = ready;
                }
                assert_eq!(game.talk_until().is_some(), capable);
                app(&mailbox, version, [turn(seq)]);
                answered_once(&mut game, &mut host, &mailbox, seq);
            }
        }
    }
}

#[test]
fn a_microphone_that_is_back_before_the_ready_welcome_lands_stays_offered() {
    for version in [1, 2] {
        let mailbox = Mailbox::new();
        let (mut game, mut host, stage) = staged(&mailbox, version);
        game.offer_desktop_voice(|_| false);
        game.offer_desktop_voice(|_| true);
        game.tick_with(&mut host, false).unwrap();
        stage.replace();
        stage.record();
        app(&mailbox, version, [status("k3h9x0qa", 3, 1)]);
        let welcome = until(&mut game, &mut host, &mailbox, |m| m["text"] == true);
        assert_eq!(welcome["voice"], version == 2);
        assert_eq!(
            welcome.get("talk_key"),
            (version == 2).then_some(&json!(true))
        );
    }
}
