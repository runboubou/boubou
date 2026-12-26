use super::*;

fn desktop_request() -> (LiveGame, Runner, Instant) {
    let root = TestMailbox::new();
    let mut live = LiveGame::new(vec![root.folder("example")], Ready::waiting()).unwrap();
    let now = Instant::now();
    let examples = vectors("v2.json");
    let message = |name: &str| format!("{}\n", examples[name]);
    live.link.read(&message("hello"), now);
    live.link.file(now);
    live.link.read(&message("empty"), now);
    live.activate_desktop("k3h9x0qa", "", |_| false);
    let mut runner = Runner::default();
    runner.exchange(&mut live.link, now);
    assert!(runner.decision_model.is_none());
    let mail = welcomed(&mut live, now);
    assert_eq!(mail["decision_model"], "unavailable");
    live.linked = Some("k3h9x0qa".into());
    assert_eq!(live.assistance(), None, "no acknowledgement yet");
    live.link.read(&message("offer"), now);
    assert!(live.link.epoch.as_mut().unwrap().take_ready_status(now));
    assert_eq!(live.assistance(), Some(false));
    (live, runner, now)
}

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

#[test]
fn withdrawing_before_the_socket_write_skips_loading_entirely() {
    let (mut live, mut runner, now) = desktop_request();
    assert!(live.configure_assistance(true));
    live.withdraw_assistance();
    runner.exchange(&mut live.link, now);
    assert!(!live.assistance_pending());
    assert!(runner.decision_model.is_none());
}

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
