use super::*;

fn tool() -> Value {
    json!({"type":"function","name":"light","parameters":{
        "type":"object","required":["id"],"additionalProperties":false,"properties":{"id":{"type":"integer"}}
    }})
}

fn call(id: u32) -> (String, Value) {
    ("light".into(), json!({"id":id.to_string()}))
}

#[test]
fn settings_and_named_choices_are_validated_as_one_change() {
    let d = Driver::new(all());
    let current = d.update(
        json!({"instructions":"original","tools":[tool()],"audio":{"output":{"voice":"marius"}}}),
    );
    for invalid in [
        json!({"audio":{"output":{"voice":"other"}}}),
        json!({"max_output_tokens":CONTEXT}),
        json!({"tools":[tool(),tool()]}),
        json!({"tool_choice":{"type":"function","name":"withdrawn"}}),
    ] {
        let mut next = json!({"instructions":"replacement","tools":[]});
        next.as_object_mut()
            .unwrap()
            .extend(invalid.as_object().unwrap().clone());
        let events = d.submit("request", update(next));
        assert_eq!(error(&events).0, "invalid_value");
        assert_eq!(events[0].request.as_deref(), Some("request"));
        d.idle();
    }
    d.send(update(json!({"instructions":"too long"})));
    assert_eq!(error(&d.count(CONTEXT as usize)).0, "input_too_long");
    assert_eq!(d.update(json!({})), current);
    let (job, prompt) =
        d.begin(json!({"user_text":"question","tool_choice":{"type":"function","name":"light"}}));
    assert_eq!(contents(&prompt), ["original", "question"]);
    assert_eq!(prompt.tools[0]["name"], "light");
    assert_eq!(prompt.tool_choice["name"], "light");
    d.finish(&job, ResultPart::Text("First. Next".into()));
    let (_, Work::Speak(binding, _, _)) = d.job() else {
        panic!()
    };
    assert_eq!((binding.backend, binding.voice()), ("xn", "marius"));
}

#[test]
fn completed_proposals_are_one_ordered_batch_and_never_enter_history() {
    let d = Driver::new(all());
    let mut catalog: Vec<_> = (0..300)
        .map(|n| json!({"type":"function","name":format!("unused_{n}")}))
        .collect();
    catalog.push(tool());
    let (job, p) = d.begin(json!({"user_text":"choose","tools":catalog,"tool_choice":"required"}));
    assert_eq!(p.tools, catalog);
    let before = d.session.position();
    let events = d.finish(
        &job,
        ResultPart::Finished(Finish::Calls(vec![call(1), call(2)])),
    );
    assert_eq!(events.len(), 1);
    let calls = one!(events,Output::Done{status:Status::Completed,calls,position:Some(position),..}=>{
        assert_ne!(*position,before);
        calls
    });
    assert_eq!(calls.len(), 2);
    assert_ne!(calls[0].call_id, calls[1].call_id);
    assert_eq!(calls[0].arguments, r#"{"id":1}"#);
    assert_eq!(calls[1].arguments, r#"{"id":2}"#);
    assert_eq!(error(&d.send(reply(json!({})))).1, "response.after");
    let (_, next) = d.begin(json!({"user_text":"next"}));
    assert_eq!(contents(&next), ["choose", "next"]);
    assert!(next.tools.is_empty());
}

#[test]
fn cancellation_invalid_members_and_empty_answers_never_publish_calls() {
    for result in [
        Finish::Calls(vec![call(1), ("unknown".into(), json!({"id":1}))]),
        Finish::Calls(vec![call(1), ("light".into(), json!({}))]),
        Finish::Calls(vec![]),
        Finish::Stop,
    ] {
        let d = Driver::new(all());
        let (job, _) = d.begin(json!({"user_text":"first","tools":[tool()]}));
        done(
            &d.finish(&job, ResultPart::Finished(result)),
            Status::Failed("inference_failed"),
        );
        d.idle();
        let (job, _) = d.begin(json!({"user_text":"next","tools":[tool()]}));
        done(&d.cancel(), Status::Cancelled);
        assert!(
            d.finish(&job, ResultPart::Finished(Finish::Calls(vec![call(1)])))
                .is_empty()
        );
    }
}

#[test]
fn invalid_batch_stops_speech_and_keeps_only_confirmed_words() {
    let d = Driver::new(all());
    let (g, _) = d.begin(json!({"user_text":"choose","tools":[tool()]}));
    let text = d.finish(&g, ResultPart::Text("First. Next. Unspoken".into()));
    let id = one!(text, Output::Delta{item_id,..} => item_id.clone());
    let (voice, _) = d.job();
    d.finish(&voice, ResultPart::Pcm(vec![90; 24000]));
    d.finish(&voice, ResultPart::Spoken);
    let (unfinished, _) = d.job();
    let events = d.finish(
        &g,
        ResultPart::Finished(Finish::Calls(vec![("light".into(), json!({}))])),
    );
    assert!(unfinished.cancelled());
    done(&events, Status::Failed("inference_failed"));
    assert!(
        d.finish(&unfinished, ResultPart::Pcm(vec![90; 24000]))
            .is_empty()
    );
    d.send(Command::Playback {
        item_id: id,
        heard: Heard::Millis(1000),
        stopped: None,
    });
    let (_, prompt) = d.continuation();
    assert_eq!(contents(&prompt), ["choose", "First."]);
}

fn exchange() -> Value {
    json!({"type":"function_exchange","items":[
        {"type":"function_call","call_id":"a","name":"find","arguments":"{\"id\":1}"},
        {"type":"function_call","call_id":"b","name":"find","arguments":"{\"id\":2}"},
        {"type":"function_call_output","call_id":"b","output":"b".repeat(36*1024)},
        {"type":"function_call_output","call_id":"a","output":"a".repeat(36*1024)}
    ]})
}

#[test]
fn a_complete_exchange_is_one_record_and_a_late_observation_stays_in_place() {
    let d = Driver::new(all());
    d.insert("first");
    d.insert("later");
    let before = d.session.position();
    let input = exchange();
    let item = Item::try_from(input.clone()).unwrap();
    d.send(Command::Record {
        item,
        after: Some(before.clone()),
    });
    let (count, Work::Count(p)) = d.job() else {
        panic!()
    };
    assert_eq!(p.messages.len(), 5);
    assert_eq!(p.messages[2]["tool_calls"][0]["id"], "a");
    assert_eq!(p.messages[2]["tool_calls"][1]["id"], "b");
    assert_eq!(p.messages[3]["tool_call_id"], "b");
    assert_eq!(p.messages[3]["content"], "b".repeat(36 * 1024));
    assert_eq!(p.messages[4]["tool_call_id"], "a");
    assert_eq!(p.messages[4]["content"], "a".repeat(36 * 1024));
    let events = d.finish(&count, ResultPart::Count(Some(100)));
    let id = recorded(&events);
    assert_ne!(before, d.session.position());
    let event = d.send(Command::Retrieve(id.clone()));
    assert_eq!(
        one!(event,Output::Retrieved(item)=> json!(item)["items"].take()),
        input["items"]
    );
    let (g, next) = d.begin(json!({}));
    assert_eq!(p.messages, next.messages);
    d.send(stop(false));
    assert!(g.cancelled());
    let events = d.send(Command::Delete {
        item_id: id.clone(),
        after: Some(d.session.position()),
    });
    assert_eq!(deleted(&events), id);
    assert_eq!(error(&d.send(Command::Retrieve(id))).0, "item_not_found");
    let (g, p) = d.begin(json!({"user_text":"new","context":[input]}));
    assert_eq!(p.messages.len(), 6);
    assert_eq!(p.messages[2]["tool_calls"][0]["id"], "a");
    d.send(stop(false));
    assert!(g.cancelled());
    let (_, p) = d.begin(json!({"input":[input]}));
    assert_eq!(p.messages.len(), 3);
    d.send(stop(false));
    let (_, p) = d.continuation();
    assert_eq!(contents(&p), ["first", "later", "new"]);
}

#[test]
fn reject_orphans_duplicates_interleaving_and_bad_arguments_before_count() {
    let mut raw = exchange();
    let entries = raw["items"].as_array_mut().unwrap();
    entries[2]["output"] = json!("two");
    entries[3]["output"] = json!("one");
    let [a, b, y, x] = entries.as_slice() else {
        panic!()
    };
    for group in [
        json!([]),
        json!([a]),
        json!([x]),
        json!([a, y]),
        json!([a, a, x, x]),
        json!([a, b, x, x]),
        json!([a, x, b, y]),
        json!([a, b, y]),
        json!([a, x, x]),
        json!([x, a]),
    ] {
        let invalid = json!({"type":"function_exchange","items":group});
        assert!(Item::try_from(invalid.clone()).is_err());
        assert!(Response::try_from(json!({"user_text":"test","context":[invalid]})).is_err());
        assert!(Response::try_from(json!({"input":[invalid]})).is_err());
    }
    assert!(Item::try_from(x.clone()).is_err());
    assert!(Item::try_from(a.clone()).is_err());
    for (key, value) in [
        ("type", "unknown"),
        ("other", "unknown"),
        ("name", "bad name"),
        ("arguments", "[]"),
        ("arguments", r#"{"a":1,"a":2}"#),
        ("call_id", ""),
    ] {
        let mut invalid = raw.clone();
        invalid["items"][0][key] = json!(value);
        assert!(Item::try_from(invalid).is_err());
    }
}

#[test]
fn only_the_requested_calls_can_accompany_a_delivered_answer() {
    for choice in [
        json!("none"),
        json!({"type":"function","name":"other"}),
        json!("auto"),
    ] {
        let d = Driver::new(all());
        let (g,_)=d.begin(json!({"user_text":"choose","tools":[tool(),{"type":"function","name":"other"}],"tool_choice":choice}));
        assert!(d.finish(&g, ResultPart::Text("…".into())).is_empty());
        d.finish(&g, ResultPart::Text("First.".into()));
        let pending = d.finish(&g, ResultPart::Finished(Finish::Calls(vec![call(3)])));
        if choice != "auto" {
            done(&pending, Status::Failed("inference_failed"));
        } else {
            assert!(pending.is_empty());
            let (v, Work::Speak(_, _, text)) = d.job() else {
                panic!()
            };
            assert_eq!(text, "…First.");
            d.finish(&v, ResultPart::Pcm(vec![1; 24000]));
            let events = d.finish(&v, ResultPart::Spoken);
            assert_eq!(done(&events, Status::Completed), "…First.");
            assert_eq!(one!(events,Output::Done{calls,..}=>calls.len()), 1);
            let (_, p) = d.continuation();
            assert_eq!(contents(&p), ["choose", "…First."]);
        }
        d.idle();
    }
}

#[test]
fn a_speech_failure_keeps_only_a_complete_generation_and_never_retries_it() {
    for early in [false, true] {
        let d = Driver::new(all());
        let (g, _) = d.begin(json!({"user_text":"choose","tools":[tool()]}));
        let before = d.session.position();
        d.finish(&g, ResultPart::Text("First. More.".into()));
        let (voice, Work::Speak(..)) = d.job() else {
            panic!()
        };
        let batch = ResultPart::Finished(Finish::Calls(vec![call(1), call(2)]));
        let events = if early {
            assert!(d.finish(&voice, ResultPart::Failed).is_empty());
            assert!(!g.cancelled());
            d.finish(&g, batch)
        } else {
            assert!(d.finish(&g, batch).is_empty());
            d.finish(&voice, ResultPart::Failed)
        };
        one!(events, Output::Done { status: Status::SpeechFailed("inference_failed"), text, calls,
        position: Some(position), .. } => {
            assert!(text.is_empty());
            assert_ne!(position, &before);
            assert_eq!(calls.len(), 2);
        });
        assert_eq!(error(&d.send(reply(json!({})))).1, "response.after");
        let (_, next) = d.begin(json!({"user_text":"next"}));
        assert_eq!(contents(&next), ["choose", "next"]);
    }
}

#[test]
fn a_rounded_drain_never_claims_later_resampler_samples() {
    let d = Driver::new(all());
    d.update(json!({"audio":{"output":{"format":{"rate":16000}}}}));
    let (g, _) = d.begin(json!({"user_text":"choose","tools":[tool()]}));
    let events = d.finish(&g, ResultPart::Text("Alpha testing one.".into()));
    let item = one!(events,Output::Delta{item_id,..}=>item_id.clone());
    d.finish(&g, ResultPart::Finished(Finish::Calls(vec![call(1)])));
    let (voice, _) = d.job();
    let audio = d.finish(&voice, ResultPart::Pcm(vec![1; 24003]));
    let samples = one!(audio, Output::Audio{pcm,..}=>pcm.len());
    let ms = (samples as u64 * 1000).div_ceil(16000);
    let ack = d.send(Command::Playback {
        item_id: item,
        heard: Heard::Millis(ms),
        stopped: Some(false),
    });
    let prefix = one!(ack,Output::Truncated{text,..}=>text.clone());
    let terminal = d.finish(&voice, ResultPart::Failed);
    one!(terminal, Output::Done{status:Status::SpeechFailed(_),text,calls,..}=>{
        assert_eq!(calls.len(),1);
        assert_eq!(text,&prefix);
    });
    let (_, next) = d.continuation();
    assert_eq!(contents(&next), ["choose", prefix.as_str()]);
}

#[test]
fn a_failed_speaker_cannot_bypass_cancellation_or_batch_validation() {
    for cancel in [false, true] {
        let d = Driver::new(all());
        let (g, _) = d.begin(json!({"user_text":"choose","tools":[tool()]}));
        d.finish(&g, ResultPart::Text("First. More.".into()));
        let (voice, _) = d.job();
        d.finish(&voice, ResultPart::Failed);
        if cancel {
            done(&d.cancel(), Status::Cancelled);
            assert!(
                d.finish(&g, ResultPart::Finished(Finish::Calls(vec![call(1)])))
                    .is_empty()
            );
        } else {
            let invalid = Finish::Calls(vec![call(1), ("other".into(), json!({}))]);
            done(
                &d.finish(&g, ResultPart::Finished(invalid)),
                Status::Failed("inference_failed"),
            );
        }
    }
}

#[test]
fn no_synthetic_speech_or_events_for_a_tool_only_completion() {
    let d = Driver::new(all());
    let (g, _) = d.begin(json!({"user_text":"choose","tools":[tool()]}));
    for text in ["\n ", "…"] {
        assert!(d.finish(&g, ResultPart::Text(text.into())).is_empty());
    }
    let events = d.finish(
        &g,
        ResultPart::Finished(Finish::Calls((0..300).map(call).collect())),
    );
    assert_eq!(events.len(), 1);
    assert_eq!(
        one!(events,Output::Done{status:Status::Completed,item_id:None,calls,..}=>calls.len()),
        300
    );
    d.idle();
}

#[test]
fn a_complete_lookup_does_not_hide_a_deliberately_stopped_question() {
    let d = Driver::with_stop_note();
    d.insert("question");
    d.begin(json!({}));
    d.cancel();
    d.send(Command::Record {
        item: Item::try_from(exchange()).unwrap(),
        after: None,
    });
    recorded(&d.count(20));
    d.insert("next");
    let (_, p) = d.begin(json!({}));
    let messages = contents(&p);
    assert_eq!(messages[messages.len() - 2], STOP_NOTE);
}

#[test]
fn a_text_only_model_refuses_functions_and_keeps_the_conversation() {
    let record = crate::test_support::gguf().record().unwrap();
    let models = Selection::resolve_pins([("llm", record.pin.as_str())]).unwrap();
    let offer = json!({"tools":[tool()],"tool_choice":"none"});
    let invalid = Session::validate(models.clone(), &Update::try_from(offer.clone()).unwrap());
    assert_eq!(invalid.unwrap_err().field, "tools");
    let d = Driver::new(models);
    for choice in ["auto", "none"] {
        let current = d.update(json!({"tools":[],"tool_choice":choice}));
        assert_eq!(current["tools"], json!([]));
        assert_eq!(current["tool_choice"], choice);
    }
    d.insert("first");
    let before = d.session.position();
    let (g, _) = d.begin(json!({"user_text":"question"}));
    for (request, field) in [
        (offer.clone(), "tools"),
        (json!({"tools":[tool()],"tool_choice":"required"}), "tools"),
        (json!({"tool_choice":"required"}), "tool_choice"),
        (
            json!({"user_text":"next","context":[exchange()]}),
            "context",
        ),
        (json!({"input":[exchange()]}), "input"),
        (json!({"conversation":"none","input":[exchange()]}), "input"),
    ] {
        let response = Response::try_from(request).unwrap();
        let invalid = d.session.validate_response(&response).unwrap_err();
        assert_eq!((invalid.code, invalid.field), ("invalid_value", field));
    }
    assert!(!g.cancelled());
    d.finish(&g, ResultPart::Text("Answer.".into()));
    done(
        &d.finish(&g, ResultPart::Finished(Finish::Stop)),
        Status::Completed,
    );
    let settled = d.session.position();
    assert_ne!(settled, before);
    for (command, refused) in [
        (update(offer.clone()), ("invalid_value", "session.tools")),
        (
            Command::Record {
                item: Item::try_from(exchange()).unwrap(),
                after: None,
            },
            ("invalid_conversation_item", "item"),
        ),
        (
            reply(json!({"input":[exchange()]})),
            ("invalid_value", "response.input"),
        ),
    ] {
        assert_eq!(error(&d.send(command)), refused);
        d.idle();
        assert_eq!(d.session.position(), settled);
    }
    let (_, prompt) = d.begin(json!({"user_text":"next","tools":[],"tool_choice":"auto"}));
    assert_eq!(contents(&prompt), ["first", "question", "Answer.", "next"]);
    assert!(prompt.tools.is_empty());
}
