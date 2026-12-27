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
    d.insert("try again");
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
    d.session
        .reject_item(result(&items[0], "ambiguous"), "item.output".into())
        .unwrap();
    assert_eq!(find(&d.take(), "error")["error"]["param"], "item.output");
    assert_eq!(
        find(&d.send(json!({"type":"response.create"})), "error")["error"]["param"],
        "input"
    );
    let too_large = d.send(result(
        &items[0],
        &"x".repeat(crate::generation::MAX_PROMPT),
    ));
    assert_eq!(find(&too_large, "error")["error"]["code"], "input_too_long");
    for i in [1, 0] {
        if i == 0 {
            find(&d.send(json!({"type":"response.create"})), "error");
        }
        let mut event = result(&items[i], ["first", "second"][i]);
        event["item"]["role"] = "user".into();
        find(&other.send(event.clone()), "error");
        find(&d.send(event.clone()), "conversation.item.created");
        find(&d.send(event), "error");
        d.idle();
    }
    let (_, p) = d.begin(json!({"tool_choice":"none"}));
    assert_eq!(contents(&p)[0], "choose");
    assert!(contents(&p)[1].contains("cancelled"));
    assert_eq!(contents(&p)[2..], ["try again", "", "second", "first"]);
    assert_eq!(p.messages[3]["tool_calls"][0]["id"], items[0]["call_id"]);
    assert_eq!(p.messages[4]["tool_call_id"], items[1]["call_id"]);
    assert_eq!(p.tool_choice, "none");
}

#[test]
fn isolated_results_are_matched_once_without_entering_the_next_prompt() {
    let d = Driver::new(Mode::Public, all());
    d.insert("ordinary");
    let (job, _) =
        d.begin(json!({"conversation":"none","tools":[tool()],"tool_choice":"required"}));
    let calls = done(
        &d.finish(
            &job,
            ResultPart::Finished(Finish::Calls(vec![call(r#"{"id":1}"#)])),
        ),
        "completed",
    );
    let output = result(&calls[0], "applied");
    let mut malformed = output.clone();
    malformed["item"]["output"] = Value::Null;
    find(&d.send(malformed), "error");
    find(
        &Driver::new(Mode::Public, all()).send(output.clone()),
        "error",
    );
    find(&d.send(output.clone()), "conversation.item.created");
    find(&d.send(output), "error");
    let (_, p) = d.begin(json!({}));
    assert_eq!(contents(&p), ["ordinary"]);
}

#[test]
fn a_compact_game_result_fits_the_space_reserved_by_its_call() {
    let item = json!({
        "type":"function_call_output",
        "id":format!("boubou_0123456789abcdef_{}", u64::MAX),
        "call_id":format!("call_{}", u64::MAX),
        "output":json!({"status":"refused","reason":"Not available","can_retry":false}).to_string()
    });
    assert_eq!(Item::cost(&item), 0);
}

#[test]
fn explicit_input_cannot_overfill_history_or_strand_an_earlier_proposal() {
    let d = Driver::new(Mode::Public, all());
    d.update(json!({"tools":[tool()],"output_modalities":["text"]}));
    let reply = || d.begin(json!({"input":[user("choose")["item"]]})).0;
    let calls = || ResultPart::Finished(Finish::Calls(vec![call(r#"{"id":1}"#)]));
    let first = done(&d.finish(&reply(), calls()), "completed");
    let job = reply();
    let used = d.session.0.borrow().history.items[0].bytes;
    // Leave space for one proposal, but not the entire next batch.
    let bytes = crate::generation::MAX_PROMPT - used - 512;
    d.finish(&job, ResultPart::Text("a".repeat(bytes)));
    done(
        &d.finish(&job, ResultPart::Finished(Finish::Stop)),
        "completed",
    );
    let batch = vec![
        call(r#"{"id":2}"#),
        call(r#"{"id":3}"#),
        call(r#"{"id":4}"#),
    ];
    let refused = d.finish(&reply(), ResultPart::Finished(Finish::Calls(batch)));
    assert_eq!(refused.len(), 1);
    assert_eq!(done(&refused, "failed"), json!([]));
    let job = reply();
    d.finish(&job, ResultPart::Text("b".repeat(512)));
    let refused = d.finish(&job, ResultPart::Finished(Finish::Stop));
    assert_eq!(
        find(&refused, "response.done")["response"]["status_details"]["error"]["code"],
        "input_too_long"
    );
    find(
        &d.send(result(&first[0], "ok")),
        "conversation.item.created",
    );
    d.idle();
    find(&d.send(result(&first[0], "duplicate")), "error");
    let job = reply();
    d.finish(&job, ResultPart::Text("c".repeat(512)));
    let events = d.finish(&job, ResultPart::Finished(Finish::Stop));
    done(&events, "completed");
    assert!(
        events
            .iter()
            .any(|e| e.event["type"] == "conversation.item.deleted")
    );
}

#[test]
fn one_complete_batch_is_not_mistaken_for_a_stalled_reader() {
    let d = Driver::new(Mode::Public, all());
    d.update(json!({"tools":[tool()],"tool_choice":"required"}));
    let (g, _) = d.begin(json!({}));
    let calls = (0..86)
        .map(|id| call(&json!({"id":id}).to_string()))
        .collect();
    d.updates
        .send((g, ResultPart::Finished(Finish::Calls(calls))))
        .unwrap();
    assert_eq!(
        d.session.read().unwrap().unwrap().event["type"],
        "response.output_item.added"
    );
    d.session.append(vec![0; 320]).unwrap();
    let events = d.take();
    assert_eq!(done(&events, "completed").as_array().unwrap().len(), 86);
    for _ in 0..256 {
        d.session
            .send(json!({"type":"conversation.item.retrieve","item_id":"absent"}))
            .unwrap();
    }
    assert!(d.session.append(vec![0; 320]).is_err());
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
    find(&d.send(result(&call[0], "ok")), "conversation.item.created");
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
fn a_settled_result_can_outgrow_the_context_without_preventing_recovery() {
    let d = Driver::new(Mode::Public, all());
    d.update(json!({"tools":[tool()],"truncation":"disabled"}));
    d.insert("choose");
    let (job, _) = d.begin(json!({}));
    let calls = done(
        &d.finish(
            &job,
            ResultPart::Finished(Finish::Calls(vec![call(r#"{"id":1}"#)])),
        ),
        "completed",
    );
    let output = result(&calls[0], "applied");
    find(&d.send(output.clone()), "conversation.item.created");
    d.send(json!({"type":"response.create"}));
    find(&d.count(CONTEXT as usize), "error");
    find(&d.send(output), "error");
    let change = d.send(json!({"type":"session.update","session":{"truncation":"auto"}}));
    find(&change, "session.updated");
    d.idle();
    d.send(user("next"));
    assert!(d.count(CONTEXT as usize).is_empty());
    let events = d.count(30);
    assert_eq!(
        events
            .iter()
            .filter(|e| e.event["type"] == "conversation.item.deleted")
            .count(),
        3
    );
    let (_, p) = d.begin(json!({}));
    assert_eq!(contents(&p), ["next"]);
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
    find(
        &d.send(result(&calls[0], "applied")),
        "conversation.item.created",
    );
    d.idle();
    d.send(json!({"type":"response.create"}));
    let (id, Work::Count(plan)) = d.job() else {
        panic!()
    };
    find(
        &d.finish(&id, ResultPart::Count(Some(100))),
        "response.created",
    );
    let (_, Work::Generate(actual)) = d.job() else {
        panic!()
    };
    assert_eq!(contents(&actual), ["choose", "", "applied", "follow up"]);
    assert_eq!(plan.messages, actual.messages);
}

#[test]
fn offered_voice_is_applied_to_the_job_and_a_refusal_keeps_it() {
    let d = Driver::new(Mode::Public, all());
    let updated = d.update(json!({
        "instructions":"hello", "tools":[tool()], "audio":{"output":{"voice":"marius"}}
    }));
    assert_eq!(updated["audio"]["output"]["voice"], "marius");
    let errors = d.send(json!({"type":"session.update","session":{
        "instructions":"next","audio":{"output":{"voice":"unknown"}}
    }}));
    assert_eq!(
        find(&errors, "error")["error"]["param"],
        "session.audio.output.voice"
    );
    d.insert("hello");
    let (job, prompt) = d.begin(json!({}));
    assert_eq!(prompt.messages[0]["content"], "hello");
    d.finish(&job, ResultPart::Text("Hello.".into()));
    d.finish(&job, ResultPart::Finished(Finish::Stop));
    let (_, Work::Speak(binding, _, _)) = d.job() else {
        panic!("no speech")
    };
    assert_eq!((binding.backend, binding.voice), ("xn", "marius"));
}

#[test]
fn both_transports_pass_exact_app_offers_to_the_model() {
    for mode in [Mode::Game, Mode::Public] {
        let d = Driver::new(mode, all());
        let offers =
            json!([tool(),{"type":"function","name":"other","description":"A second action"}]);
        let mut options = json!({"tools": offers});
        if mode == Mode::Game {
            options["decision_turns"] = true.into();
        }
        let updated = d.update(options);
        assert_eq!(updated["tools"], offers);
        d.insert("a new request");
        let (job, prompt) = d.begin(json!({"tool_choice":"auto"}));
        assert_eq!(json!(prompt.tools), offers);
        assert_eq!(prompt.tool_choice, "auto");
        let events = d.finish(
            &job,
            ResultPart::Finished(Finish::Calls(vec![call(r#"{"id":3}"#)])),
        );
        let proposal = done(&events, "completed")[0].clone();
        assert_eq!(proposal["name"], "light");
        find(
            &d.send(result(&proposal, "applied")),
            "conversation.item.created",
        );
        let (_, next) = d.begin(json!({"tool_choice":"none"}));
        assert_eq!(next.messages.last().unwrap()["content"], "applied");
        assert_eq!(next.tool_choice, "none");
    }
}

#[test]
fn scripted_speech_is_independent_of_generated_tool_choice_and_text_only_language() {
    let d = Driver::new(Mode::Game, all());
    for (choice, modality, language, spoken) in [
        (json!("required"), "audio", "en", Some("en")),
        (
            json!({"type":"function","name":"light"}),
            "text",
            "zh",
            None,
        ),
    ] {
        d.update(json!({"tools":[tool()],"tool_choice":choice,"reply_language":language,"output_modalities":[modality]}));
        d.send(json!({"type":"boubou.link.speak","text":"An exact line.","event_id":"request"}));
        let (job, Work::Speak(_, language, line)) = d.job() else {
            panic!("expected scripted speech")
        };
        assert_eq!(language, spoken);
        assert_eq!(line, "An exact line.");
        d.finish(&job, ResultPart::Pcm(vec![2; 1200]));
        done(&d.finish(&job, ResultPart::Spoken), "completed");
        let (_, prompt) = d.begin(json!({}));
        assert_eq!(prompt.tool_choice, choice);
        d.cancel();
    }
}

#[test]
fn an_unspoken_prefix_does_not_hide_a_call_or_create_an_empty_audio_item() {
    let d = Driver::new(Mode::Public, all());
    d.update(json!({"tools":[tool()]}));
    let (g, _) = d.begin(json!({}));
    assert!(d.finish(&g, ResultPart::Text("\n ".into())).is_empty());
    assert!(d.finish(&g, ResultPart::Text("…".into())).is_empty());
    let events = d.finish(
        &g,
        ResultPart::Finished(Finish::Calls(vec![call(r#"{"id":12}"#)])),
    );
    assert_eq!(
        find(&events, "response.output_item.added")["output_index"],
        0
    );
    let call = &done(&events, "completed")[0];
    assert_eq!(call["type"], "function_call");
    find(&d.send(result(call, "done")), "conversation.item.created");
    d.idle();
}

#[test]
fn spoken_text_and_calls_in_one_response_form_one_assistant_message() {
    let d = Driver::new(Mode::Public, all());
    d.update(json!({"tools":[tool()]}));
    d.insert("choose");
    let (g, _) = d.begin(json!({}));
    d.finish(&g, ResultPart::Text("…".into()));
    d.finish(&g, ResultPart::Text("First.".into()));
    d.finish(
        &g,
        ResultPart::Finished(Finish::Calls(vec![call(r#"{"id":12}"#)])),
    );
    let (voice, Work::Speak(_, _, _)) = d.job() else {
        panic!()
    };
    d.finish(&voice, ResultPart::Pcm(vec![234; 24000]));
    let items = done(&d.finish(&voice, ResultPart::Spoken), "completed");
    find(
        &d.send(result(&items[1], "done")),
        "conversation.item.created",
    );
    let (_, prompt) = d.begin(json!({}));
    assert_eq!(contents(&prompt), ["choose", "…First.", "done"]);
    assert_eq!(
        prompt.messages[1]["tool_calls"][0]["id"],
        items[1]["call_id"]
    );
}

#[test]
fn invalid_batch_stops_speech_and_keeps_only_confirmed_words() {
    let d = Driver::new(Mode::Public, all());
    d.update(json!({"tools":[tool()]}));
    d.insert("choose");
    let (g, _) = d.begin(json!({}));
    let text = d.finish(&g, ResultPart::Text("First. Next. Unspoken".into()));
    let id = find(&text, "response.output_item.added")["item"]["id"].clone();
    let (voice, _) = d.job();
    d.finish(&voice, ResultPart::Pcm(vec![90; 24000]));
    d.finish(&voice, ResultPart::Spoken);
    let (unfinished, _) = d.job();
    let events = d.finish(&g, ResultPart::Finished(Finish::Calls(vec![call("{}")])));
    assert!(unfinished.load(Ordering::Acquire));
    assert_eq!(done(&events, "failed").as_array().unwrap().len(), 1);
    assert!(
        d.finish(&unfinished, ResultPart::Pcm(vec![90; 24000]))
            .is_empty()
    );
    find(&d.send(json!({"type":"conversation.item.truncate","item_id":id,"audio_end_ms":1000,"content_index":0})),"conversation.item.truncated");
    let (_, prompt) = d.begin(json!({}));
    assert_eq!(contents(&prompt), ["choose", "First."]);
}
