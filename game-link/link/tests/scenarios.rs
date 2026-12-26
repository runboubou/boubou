use super::*;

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
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("link/vectors/scenarios");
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
