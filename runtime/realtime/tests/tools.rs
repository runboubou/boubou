use super::*;

fn tool() -> Value {
    json!({"type":"function","name":"light","parameters":{
        "type":"object","required":["id"],"additionalProperties":false,"properties":{"id":{"type":"integer"}}
    }})
}

fn call(args: &str) -> Value {
    json!({"function":{"name":"light","arguments":args}})
}

fn result(call: &Value, value: &str) -> Value {
    json!({"type":"conversation.item.create","item":{"type":"function_call_output","call_id":call["call_id"],"output":value}})
}

#[test]
fn instructions_voice_and_tools_are_validated_and_counted_as_one_change() {
    let d = Driver::new(Mode::Public, all());
    let options =
        json!({"instructions":"original","tools":[tool()],"audio":{"output":{"voice":"alba"}}});
    let current = d.update(options);
    for invalid in [
        json!({"audio":{"output":{"voice":"other"}}}),
        json!({"audio":{"input":{"format":{"type":"audio/pcm","rate":22050}}}}),
        json!({"tts_backend":"xn"}),
        json!({"max_output_tokens":CONTEXT}),
        json!({"tools":[tool(),tool()]}),
    ] {
        let mut next = json!({"instructions":"replacement","tools":[]});
        next.as_object_mut()
            .unwrap()
            .extend(invalid.as_object().unwrap().clone());
        let events = d.send(json!({"type":"session.update","event_id":"request","session":next}));
        assert_eq!(find(&events, "error")["error"]["event_id"], "request");
        d.idle();
    }
    d.send(json!({"type":"session.update","session":{"instructions":"too long"}}));
    find(&d.count(CONTEXT as usize), "error");
    assert_eq!(d.update(json!({})), current);
    let (_, prompt) = d.begin(json!({"tool_choice":{"type":"function","name":"light"}}));
    assert_eq!(contents(&prompt), ["original"]);
    assert_eq!(prompt.tools[0]["name"], "light");
    assert_eq!(prompt.tool_choice["name"], "light");
}

#[test]
fn only_complete_valid_batches_can_authorize_out_of_order_results_once() {
    let d = Driver::new(Mode::Public, all());
    d.update(json!({"tools":[tool()],"tool_choice":"required","truncation":"disabled"}));
    d.insert("choose");
    let calls = || vec![call(r#"{"id":1}"#), call(r#"{"id":2}"#)];
    let (old, _) = d.begin(json!({}));
    done(&d.cancel(), "cancelled");
    assert!(
        d.finish(&old, ResultPart::Finished(Finish::Calls(calls())))
            .is_empty()
    );
    let (invalid, _) = d.begin(json!({}));
    let rejected = d.finish(
        &invalid,
        ResultPart::Finished(Finish::Calls(vec![call(r#"{"id":1}"#), call("{}")])),
    );
    assert!(done(&rejected, "failed").as_array().unwrap().is_empty());
    assert_eq!(rejected.len(), 1);
    let (g, _) = d.begin(json!({}));
    let items = done(
        &d.finish(&g, ResultPart::Finished(Finish::Calls(calls()))),
        "completed",
    );
    assert_eq!(items.as_array().unwrap().len(), 2);
    let other = Driver::new(Mode::Public, all());
    d.send(result(&items[0], "too large"));
    find(&d.count(CONTEXT as usize), "error");
    for i in [1, 0] {
        if i == 0 {
            find(&d.send(json!({"type":"response.create"})), "error");
        }
        let event = result(&items[i], ["first", "second"][i]);
        find(&other.send(event.clone()), "error");
        d.send(event.clone());
        find(&d.count(100), "conversation.item.created");
        find(&d.send(event), "error");
        d.idle();
    }
    let (_, p) = d.begin(json!({"tool_choice":"none"}));
    assert_eq!(contents(&p), ["choose", "", "second", "first"]);
    assert_eq!(p.messages[1]["tool_calls"][0]["id"], items[0]["call_id"]);
    assert_eq!(p.messages[2]["tool_call_id"], items[1]["call_id"]);
    assert_eq!(p.tool_choice, "none");
}

#[test]
fn trim_old_turns_together_without_dropping_an_outstanding_call() {
    let d = Driver::new(Mode::Public, all());
    d.update(json!({"tools":[tool()],"output_modalities":["text"]}));
    let id = d.insert("old");
    let (g, _) = d.begin(json!({}));
    d.finish(&g, ResultPart::Text("answer".into()));
    d.finish(&g, ResultPart::Finished(Finish::Stop));
    d.send(user("new"));
    let deleted = d.count(8192);
    assert!(deleted.is_empty());
    let events = d.count(8192 - 1024);
    assert_eq!(events[0].event["item_id"], id);
    find(&events, "conversation.item.created");
    let (g, p) = d.begin(json!({}));
    assert_eq!(contents(&p), ["new"]);
    let call = done(
        &d.finish(
            &g,
            ResultPart::Finished(Finish::Calls(vec![call(r#"{"id":3}"#)])),
        ),
        "completed",
    );
    d.send(user("cannot fit"));
    find(&d.count(8192), "error");
    d.send(result(&call[0], "ok"));
    find(&d.count(300), "conversation.item.created");
    d.idle();
}

#[test]
fn only_a_game_can_make_room_for_new_offers_by_trimming_complete_turns() {
    for mode in [Mode::Public, Mode::Game] {
        let d = Driver::new(mode, all());
        d.insert("older");
        let (g, _) = d.begin(json!({"output_modalities":["text"]}));
        d.finish(&g, ResultPart::Text("earlier".into()));
        done(
            &d.finish(&g, ResultPart::Finished(Finish::Stop)),
            "completed",
        );
        d.insert("current");
        d.send(json!({"type":"session.update","session":{"tools":[tool()]}}));
        let reply = d.count(7200);
        if mode == Mode::Public {
            find(&reply, "error");
            let (_, p) = d.begin(json!({}));
            assert!(p.tools.is_empty());
            assert_eq!(contents(&p), ["older", "earlier", "current"]);
        } else {
            assert!(reply.is_empty());
            find(&d.count(85), "session.updated");
            let (_, p) = d.begin(json!({}));
            assert_eq!(p.tools.len(), 1);
            assert_eq!(contents(&p), ["current"]);
        }
    }
}

#[test]
fn withdrawing_a_game_input_also_withdraws_its_proposed_history_trim() {
    let d = Driver::new(Mode::Game, all());
    d.insert("old fact");
    d.send(json!({"type":"boubou.link.end_turn"}));
    d.send(user("tentative"));
    let (id, _) = d.job();
    // An oversized serialized prompt uses the same whole-turn trim path.
    assert!(d.finish(&id, ResultPart::Count(None)).is_empty());
    let new = d.count(80);
    let item = &find(&new, "conversation.item.created")["item"]["id"];
    d.send(json!({"type":"conversation.item.delete","item_id":item}));
    d.insert("replacement");
    let (_, prompt) = d.begin(json!({}));
    assert_eq!(contents(&prompt), ["old fact", "replacement"]);
}

#[test]
fn a_text_only_game_can_trim_a_scripted_turn_and_use_a_smaller_reply_limit() {
    let models = Selection::resolve([("llm", "Qwen3.5-4B-Q4_K_M")]).unwrap();
    let d = Driver::new(Mode::Game, models);
    d.insert("old state");
    assert!(d.send(json!({"type":"boubou.link.end_turn"})).is_empty());
    d.send(user("new question"));
    assert!(d.count(CONTEXT as usize).is_empty());
    let tokens = (CONTEXT - 64) as usize;
    find(&d.count(tokens), "conversation.item.created");
    d.send(json!({"type":"response.create","response":{"max_output_tokens":64}}));
    find(&d.count(tokens), "response.created");
    let (_, Work::Generate(prompt)) = d.job() else {
        panic!()
    };
    assert_eq!(contents(&prompt), ["new question"]);
    assert_eq!(prompt.max_tokens, 64);
}

#[test]
fn a_completed_game_effect_settles_even_if_its_continuation_does_not_fit() {
    let d = Driver::new(Mode::Game, all());
    d.update(json!({"tools":[tool()]}));
    d.insert("turn it on");
    let (g, _) = d.begin(json!({}));
    let output = done(
        &d.finish(
            &g,
            ResultPart::Finished(Finish::Calls(vec![call(r#"{"id":5}"#)])),
        ),
        "completed",
    );
    let result = result(&output[0], "applied");
    find(&d.send(result.clone()), "conversation.item.created");
    find(&d.send(result), "error");
    d.send(json!({"type":"response.create"}));
    find(&d.count(CONTEXT as usize), "error");
    d.send(user("new turn"));
    assert!(d.count(CONTEXT as usize).is_empty());
    find(&d.count(30), "conversation.item.created");
    let (_, p) = d.begin(json!({}));
    assert_eq!(contents(&p), ["new turn"]);
}

#[test]
fn a_delayed_result_is_budgeted_in_the_originating_turn() {
    let d = Driver::new(Mode::Public, all());
    d.update(json!({"tools":[tool()],"tool_choice":"required"}));
    d.insert("choose");
    let (g, _) = d.begin(json!({}));
    let calls = done(
        &d.finish(
            &g,
            ResultPart::Finished(Finish::Calls(vec![call(r#"{"id":1}"#)])),
        ),
        "completed",
    );
    d.insert("follow up");
    d.send(result(&calls[0], "applied"));
    let (id, Work::Count(plan)) = d.job() else {
        panic!()
    };
    find(
        &d.finish(&id, ResultPart::Count(Some(100))),
        "conversation.item.created",
    );
    let (_, actual) = d.begin(json!({}));
    assert_eq!(contents(&actual), ["choose", "", "applied", "follow up"]);
    assert_eq!(plan.messages, actual.messages);
}
