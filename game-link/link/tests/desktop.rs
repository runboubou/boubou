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

#[test]
fn desktop_promotes_only_live_text_sessions_after_the_runner_receipt() {
    for version in [1, 2] {
        let root = TestMailbox::new();
        let mut live = LiveGame::new(vec![root.folder("example")], Ready::waiting()).unwrap();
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
