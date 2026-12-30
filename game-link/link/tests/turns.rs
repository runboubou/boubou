use super::*;

#[test]
fn all_stage_subsets_select_only_the_requested_models() {
    for mask in 1..=7 {
        let mut config = json!({});
        for (bit, name, model) in [(1, "stt", STT), (2, "llm", LLM), (4, "tts", TTS)] {
            if mask & bit != 0 {
                config[name] = model.into();
            }
        }
        if mask == 7 {
            config["instructions"] = "Keep this out of the mailbox.".into();
            config["stop_note"] = "Private reminder.".into();
            config["language"] = "en".into();
        }
        let mut c = Client::open(config.clone());
        let state = &c.step()["state"];
        for name in ["stt", "llm", "tts"] {
            assert_eq!(state["session"].get(name), config.get(name));
        }
        let session = state["session"].as_object().unwrap();
        for key in session.keys() {
            assert!(
                matches!(
                    key.as_str(),
                    "stt"
                        | "stt_backend"
                        | "llm"
                        | "llm_backend"
                        | "tts"
                        | "tts_backend"
                        | "audio"
                        | "context_budget"
                        | "max_output_tokens"
                        | "output_modalities"
                        | "reply_language"
                        | "temperature"
                        | "top_p"
                        | "truncation"
                ),
                "{key}"
            );
        }
        assert_eq!(state["voice"], mask & 1 != 0);
        assert_eq!(
            state["playback"],
            if mask & 4 != 0 { "idle" } else { "off" }
        );
        if mask & 1 != 0 {
            let input = &state["session"]["audio"]["input"];
            assert_eq!(
                input,
                &json!({"format":{"type":"audio/pcm","rate":16000},
                "turn_detection":null,"transcription":{"language":config["language"]}})
            );
        }
        if mask & 2 != 0 {
            assert_eq!(state["session"]["context_budget"]["total_tokens"], 8192);
        }
    }
}

#[test]
fn ignore_one_transcript_and_take_the_next_without_a_review_or_history_write() {
    let mut c = Client::open(json!({"stt":STT}));
    c.arm();
    let position = read(&c.game)["state"]["position"].clone();
    for (seq, start, text) in [(1, 20, "first"), (2, 310, "second")] {
        c.hold(seq, start);
        let mail = c.transcribe(text);
        let transcript = record(&mail, seq, "transcript");
        assert_eq!(transcript["text"], text);
        assert_eq!(transcript["position"], position);
        assert_eq!(mail["state"]["position"], position);
        assert!(c.player.jobs.next().is_none());
    }
    let mail = c.send(json!({"seq":3,"type":"reply","source":1,"response":{"user_text":"first"}}));
    assert_eq!(record(&mail, 3, "done")["code"], "stale_source");
    let mail = c.send(json!({"seq":4,"type":"reply","source":2,"response":{"user_text":"second"}}));
    assert_eq!(record(&mail, 4, "done")["field"], "llm");
    assert_eq!(mail["state"]["ready"], true);
}

#[test]
fn a_question_refused_on_budget_keeps_the_position_without_answering_an_older_question() {
    for background in [None, Some(true), Some(false)] {
        let mut c = Client::open(json!({"llm":LLM}));
        c.send(json!({"seq":1,"type":"record","user_text":"earlier"}));
        let after = record(&c.count(), 1, "recorded")["position"].clone();
        let seq = if let Some(background) = background {
            c.send(json!({"seq":2,"type":"reply","background":background,
            "response":{"conversation":"none","input":[{"type":"message","role":"user",
            "content":[{"type":"input_text","text":"private"}]}]}}));
            let (job, Work::Count(_)) = c.player.job() else {
                panic!()
            };
            c.send(json!({"seq":3,"type":"reply","response":{"user_text":"new"}}));
            assert!(job.cancelled());
            3
        } else {
            c.send(json!({"seq":2,"type":"reply","response":{"user_text":"new"}}));
            2
        };
        for _ in 0..2 {
            let (count, Work::Count(_)) = c.player.job() else {
                panic!()
            };
            count.send(ResultPart::Count(Some(65535)));
            c.step();
        }
        let output = c.step();
        assert_eq!(record(&output, seq, "done")["admitted"], false);
        assert_eq!(output["state"]["position"], after);
        let bare = c.send(json!({"seq":seq+1,"type":"reply","response":{}}));
        assert_eq!(record(&bare, seq + 1, "done")["field"], "input");
        assert!(c.player.jobs.next().is_none());
    }
}

#[test]
fn a_matched_press_retires_an_old_continuation_even_after_the_answer_drains() {
    let mut c = Client::open(json!({"stt":STT,"tts":TTS}));
    let opening = c.step()["state"]["position"].clone();
    c.send(json!({"seq":1,"type":"reply","response":{"after":opening,"say":"Here."}}));
    let after = record(&c.synthesize("Here.", 24000), 1, "done")["position"].clone();
    c.player.reports.push(c.player.items.pop_front().unwrap());
    assert_eq!(c.step()["state"]["position"], after);
    c.arm();
    c.hold(2, 20);
    let transcript = record(&c.transcribe("Next."), 2, "transcript");
    let stale = c.send(json!({"seq":3,"type":"reply","response":{"after":after,"say":"Old."}}));
    assert_eq!(record(&stale, 3, "done")["code"], "stale_position");
    assert!(c.player.jobs.next().is_none());
    c.send(json!({"seq":4,"type":"reply","source":2,"response":{"after":transcript["position"],"say":"Fresh."}}));
    assert_eq!(
        record(&c.synthesize("Fresh.", 24000), 4, "done")["status"],
        "completed"
    );
}

#[test]
fn a_transcript_can_return_once_as_a_supplied_line_without_an_llm() {
    let mut c = Client::open(json!({"stt":STT,"tts":TTS,"voice":"alba"}));
    c.arm();
    c.hold(1, 10);
    let transcript = record(&c.transcribe("Hello"), 1, "transcript");
    let response = json!({"after":transcript["position"],"say":"Welcome."});
    c.send(json!({"seq":2,"type":"reply","source":1,"response":response}));
    let mail = c.synthesize("Welcome.", 24000);
    assert_eq!(record(&mail, 2, "done")["status"], "completed");
    let duplicate = c.send(json!({"seq":3,"type":"reply","source":1,"response":response}));
    assert_eq!(record(&duplicate, 3, "done")["code"], "stale_source");
    assert!(c.player.playing());
}

#[test]
fn two_guarded_lines_do_not_cut_each_other_and_stop_corrects_both_after_synthesis() {
    let mut c = Client::open(json!({"tts":TTS}));
    let mut position = c.step()["state"]["position"].clone();
    for (seq, line) in [(1, "First sentence."), (2, "Second sentence.")] {
        c.send(json!({"seq":seq,"type":"reply","response":{"after":position,"say":line}}));
        let output = c.synthesize(line, 48000);
        let done = record(&output, seq, "done");
        assert_eq!(done["status"], "completed");
        assert_ne!(done["position"], position);
        position = done["position"].clone();
    }
    assert_eq!(c.player.cuts, 0);
    assert_eq!(c.player.items.len(), 2);
    c.player.heard = 24000;
    c.player.full = true;
    c.cut = 2;
    c.write(&[]);
    let mail = c.step();
    assert_eq!(c.player.cuts, 1);
    assert!(!c.player.playing());
    for (seq, samples) in [(1, 24000), (2, 0)] {
        let report = record(&mail, seq, "playback");
        assert_eq!(report["item_id"], record(&mail, seq, "done")["item_id"]);
        assert_eq!(report["samples"], samples);
        assert_eq!(report["rate"], 24000);
        assert_eq!(report["status"], "interrupted");
    }
    assert_ne!(mail["state"]["position"], position);
    let stale = c.send(json!({"seq":3,"type":"reply","response":{"after":position,"say":"Late."}}));
    assert_eq!(record(&stale, 3, "done")["code"], "stale_position");
    assert_eq!(c.player.cuts, 1);
    assert!(c.player.jobs.next().is_none());
}

#[test]
fn an_unavailable_speaker_stops_synthesis_but_keeps_the_complete_answer() {
    let mut c = Client::open(json!({"llm":LLM,"tts":TTS}));
    c.send(json!({"seq":1,"type":"reply","response":{"user_text":"Question."}}));
    c.count();
    let (generate, _) = c.player.job();
    generate.send(ResultPart::Text("First. Second".into()));
    c.step();
    let (voice, Work::Speak(..)) = c.player.job() else {
        panic!()
    };
    voice.send(ResultPart::Pcm(vec![1; 480]));
    c.step();
    c.player.reports.push(Playback {
        item: c.player.items[0].item.clone(),
        rate: 24000,
        samples: 0,
        status: DeliveryStatus::TextOnly,
    });
    let mail = c.step();
    assert!(
        !mail["records"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["type"] == "playback")
    );
    assert!(voice.cancelled());
    c.player.items.clear();
    voice.send(ResultPart::Failed);
    generate.send(ResultPart::Text(" sentence.".into()));
    generate.send(ResultPart::Finished(Decoded::Stop));
    let mail = c.step();
    let result = record(&mail, 1, "done");
    assert_eq!(result["status"], "completed");
    assert_eq!(result["text"], "First. Second sentence.");
    assert_eq!(mail["state"]["playback"], "unavailable");
    let playback = record(&mail, 1, "playback");
    assert_eq!(playback["status"], "text_only");
    assert_eq!(playback["text"], result["text"]);
    assert_eq!(playback["position"], result["position"]);
    c.send(json!({"seq":2,"type":"reply","response":{"user_text":"Next?"}}));
    let (_, Work::Count(prompt)) = c.player.job() else {
        panic!()
    };
    assert_eq!(prompt.messages[1]["content"], result["text"]);
}

#[test]
fn a_lost_speaker_after_done_preserves_the_completed_caption_and_releases_progress() {
    let mut c = Client::open(json!({"tts":TTS}));
    let after = c.step()["state"]["position"].clone();
    c.send(json!({"seq":1,"type":"reply","response":{"after":after,"say":"A visible caption."}}));
    let done = record(&c.synthesize("A visible caption.", 24000), 1, "done");
    let mut report = c.player.items.pop_front().unwrap();
    report.status = DeliveryStatus::TextOnly;
    report.samples = 0;
    c.player.reports.push(report);
    let mail = c.step();
    let playback = record(&mail, 1, "playback");
    assert_eq!(playback["text"], done["text"]);
    assert_eq!(playback["position"], done["position"]);
    assert_eq!(playback["status"], "text_only");
    assert_eq!(mail["state"]["playback"], "unavailable");
}

#[test]
fn a_fresh_press_cuts_the_previous_reply_before_capture_even_when_the_player_is_full() {
    let mut c = Client::open(json!({"stt":STT,"llm":LLM,"tts":TTS}));
    c.arm();
    c.hold(1, 30);
    let transcript = record(&c.transcribe("Question."), 1, "transcript");
    c.send(json!({"seq":2,"type":"reply","source":1,"response":{"user_text":transcript["text"]}}));
    c.count();
    let (generate, Work::Generate(prompt)) = c.player.job() else {
        panic!()
    };
    assert_eq!(
        prompt.messages,
        json!([{"role":"user","content":"Question."}])
            .as_array()
            .unwrap()
            .as_slice()
    );
    generate.send(ResultPart::Text("Here I am.".into()));
    generate.send(ResultPart::Finished(Decoded::Stop));
    c.step();
    c.synthesize("Here I am.", 24000);
    c.player.full = true;
    c.hold(3, 400);
    assert!(!c.player.playing());
    let mail = c.step();
    assert_eq!(record(&mail, 2, "playback")["samples"], 0);
    let late =
        c.send(json!({"seq":4,"type":"reply","source":1,"response":{"user_text":"obsolete"}}));
    assert_eq!(record(&late, 4, "done")["code"], "stale_source");
    assert_eq!(c.game.binding.as_ref().unwrap().voice.held, Some(3));
    let mail = c.transcribe("New words.");
    assert_eq!(record(&mail, 3, "transcript")["text"], "New words.");
}

#[test]
fn private_text_and_background_cancellation_leave_dialogue_and_playback_alone() {
    let mut c = Client::open(json!({"llm":LLM,"tts":TTS,"instructions":"Only in dialogue."}));
    c.send(json!({"seq":1,"type":"record","user_text":"Find the door."}));
    let position = record(&c.count(), 1, "recorded")["position"].clone();
    let decision = json!({"conversation":"none","input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"Decide."}]}]});
    c.send(json!({"seq":2,"type":"reply","response":decision}));
    c.count();
    let (decide, Work::Generate(prompt)) = c.player.job() else {
        panic!()
    };
    assert_eq!(prompt.messages.len(), 1);
    assert_eq!(prompt.messages[0]["content"], "Decide.");
    decide.send(ResultPart::Text("left".into()));
    let mail = c.step();
    assert!(mail["state"].get("caption").is_none());
    decide.send(ResultPart::Finished(Decoded::Stop));
    let private = c.step();
    assert!(record(&private, 2, "done").get("position").is_none());
    assert_eq!(private["state"]["position"], position);
    c.send(json!({"seq":3,"type":"reply","response":{"after":position,"say":"Left side."}}));
    let line = record(&c.synthesize("Left side.", 24000), 3, "done");
    c.send(json!({"seq":4,"type":"reply","response":decision,"background":true}));
    let (count, Work::Count(_)) = c.player.job() else {
        panic!()
    };
    let mail = c.send(json!({"seq":5,"type":"cancel","request":4}));
    assert!(count.cancelled());
    assert_eq!(record(&mail, 4, "done")["status"], "cancelled");
    assert_eq!(record(&mail, 4, "done")["admitted"], false);
    assert_eq!(record(&mail, 5, "done")["status"], "completed");
    assert_eq!(mail["state"]["position"], line["position"]);
    assert!(c.player.playing());
    assert_eq!(c.player.cuts, 0);
}

#[test]
fn only_complete_proposals_survive_and_the_next_question_needs_no_action_receipt() {
    let mut c = Client::open(json!({"llm":LLM}));
    let tool = json!({"type":"function","name":"last_available","parameters":{
        "type":"object","required":["id"],"additionalProperties":false,"properties":{"id":{"type":"integer"}}}});
    let ask = |seq| json!({"seq":seq,"type":"reply","response":{"user_text":"Do it.","tools":[tool],"tool_choice":"required"}});
    for (seq, last) in [(1, json!({"id":"2"})), (2, json!({}))] {
        c.send(ask(seq));
        let (count, Work::Count(prompt)) = c.player.job() else {
            panic!("missing count")
        };
        assert_eq!(
            prompt.messages,
            vec![json!({"role":"user","content":"Do it."}); seq as usize]
        );
        assert_eq!(prompt.tools, std::slice::from_ref(&tool));
        count.send(ResultPart::Count(Some(10)));
        let input = record(&c.step(), seq, "input");
        assert!(input["position"].is_string());
        let (generate, Work::Generate(actual)) = c.player.job() else {
            panic!("missing generation")
        };
        assert_eq!(actual.messages, prompt.messages);
        assert_eq!(actual.tools, prompt.tools);
        generate.send(ResultPart::Finished(Decoded::Calls(vec![
            ("last_available".into(), json!({"id":"1"})),
            ("last_available".into(), last),
        ])));
        let done = record(&c.step(), seq, "done");
        assert_eq!(done["admitted"], true);
        if seq == 1 {
            assert_eq!(done["status"], "completed");
            assert_ne!(done["position"], input["position"]);
            assert_eq!(done["calls"].as_array().unwrap().len(), 2);
            assert_ne!(done["calls"][0]["call_id"], done["calls"][1]["call_id"]);
            assert_eq!(done["calls"][0]["arguments"], r#"{"id":1}"#);
            assert_eq!(done["calls"][1]["arguments"], r#"{"id":2}"#);
        } else {
            assert_eq!(done["status"], "failed");
            assert!(done.get("calls").is_none());
        }
    }
}

#[test]
fn a_refusal_cannot_consume_a_source_or_cut_independent_output() {
    let mut c = Client::open(json!({"stt":STT,"tts":TTS}));
    c.arm();
    c.hold(1, 20);
    let transcript = record(&c.transcribe("Hello"), 1, "transcript");
    let after = transcript["position"].clone();
    for (seq, op) in [
        (
            2,
            json!({"seq":2,"type":"record","source":1,"user_text":"Hello"}),
        ),
        (
            3,
            json!({"seq":3,"type":"reply","source":1,"response":{"user_text":"Hello"}}),
        ),
        (
            4,
            json!({"seq":4,"type":"reply","source":1,"response":{"after":after,"say":"Hi","audio":{"output":{"voice":"wrong"}}}}),
        ),
    ] {
        let result = record(&c.send(op), seq, "done");
        assert_eq!(result["admitted"], false);
        assert_ne!(result["code"], "stale_source");
    }
    c.send(json!({"seq":5,"type":"reply","source":1,"response":{"after":after,"say":"Hi."}}));
    let position = record(&c.synthesize("Hi.", 24000), 5, "done")["position"].clone();
    let invalid =
        c.send(json!({"seq":6,"type":"reply","response":{"user_text":"Invalid question."}}));
    assert_eq!(record(&invalid, 6, "done")["field"], "llm");
    assert_eq!(invalid["state"]["position"], position);
    assert_eq!(invalid["state"]["foreground"], 1);
    let stream =
        c.send(json!({"seq":7,"type":"reply","response":{"after":position,"say":{"stream":true}}}));
    assert_eq!(record(&stream, 7, "done")["field"], "say");
    assert!(c.player.playing());
    assert_eq!(c.player.cuts, 0);
}

#[test]
fn idle_tool_proposals_must_finish_before_preemption_and_deadline() {
    let check = json!({"conversation":"none","input":[{"type":"message","role":"user",
        "content":[{"type":"input_text","text":"Check the room."}]}],
        "tools":[{"type":"function","name":"look"}],"tool_choice":"required"});
    for outcome in [
        "complete",
        "preempt",
        "late",
        "expired",
        "cancelled",
        "invalid",
    ] {
        let mut c = Client::open(json!({"llm":LLM,"tts":TTS}));
        let position = c.player.session.position();
        c.send(json!({"seq":1,"type":"reply","background":true,"response":check}));
        c.count();
        let (job, Work::Generate(prompt)) = c.player.job() else {
            panic!()
        };
        assert_eq!(prompt.tools[0]["name"], "look");
        let last = if outcome == "invalid" {
            "other"
        } else {
            "look"
        };
        job.send(ResultPart::Finished(Decoded::Calls(vec![
            ("look".into(), json!({})),
            (last.into(), json!({})),
        ])));
        let mail = match outcome {
            "preempt" => c.send(json!({"seq":2,"type":"record","user_text":"New question."})),
            "late" | "expired" | "cancelled" => {
                let now = Instant::now();
                let b = c.game.binding.as_mut().unwrap();
                let late = now + Duration::from_secs(31);
                if outcome != "late" {
                    let at = if outcome == "expired" { late } else { now };
                    b.interrupt(&mut c.player, Interrupt::Cancel, at).unwrap();
                }
                let event = c.player.session.read().unwrap().unwrap();
                b.event(&mut c.player, event, late, false).unwrap();
                c.step()
            }
            _ => c.step(),
        };
        let result = record(&mail, 1, "done");
        if outcome == "complete" {
            assert_eq!(result["calls"].as_array().unwrap().len(), 2);
        } else {
            assert!(result.get("calls").is_none(), "{outcome}");
            if matches!(outcome, "late" | "expired") {
                assert_eq!(result["code"], "timeout");
                assert_eq!(result["field"], "timeout_ms");
            } else if matches!(outcome, "preempt" | "cancelled") {
                assert_eq!(result["status"], "cancelled");
            }
        }
        assert_eq!(mail["state"]["position"], position);
        assert!(!c.player.playing());
    }
}

#[test]
fn background_restrictions_and_timeout_precede_response_errors() {
    let mut c = Client::open(json!({"llm":LLM}));
    for (seq, modality, timeout, field) in [
        (1, "audio", 0, "background"),
        (2, "text", 0, "timeout_ms"),
        (3, "text", 1000, "input"),
    ] {
        let mail = c.send(
            json!({"seq":seq,"type":"reply","background":true,"timeout_ms":timeout,
            "response":{"conversation":"none","input":[],"output_modalities":[modality]}}),
        );
        let error = record(&mail, seq, "done");
        assert_eq!(error["code"], "invalid_request");
        assert_eq!(error["field"], field);
    }
    // A supplied text-only line has no effects to undo, just like idle generation.
    let position = c.player.session.position();
    c.send(json!({"seq":4,"type":"reply","background":true,
        "response":{"conversation":"none","say":"Hello.","output_modalities":["text"]}}));
    assert_eq!(record(&c.step(), 4, "done")["text"], "Hello.");
    assert_eq!(c.player.session.position(), position);
    assert!(c.player.jobs.next().is_none());
}

#[test]
fn a_foreground_record_preempts_an_isolated_job_and_explicit_audio_stays_private() {
    let mut c = Client::open(json!({"llm":LLM,"tts":TTS}));
    let isolated = json!({"conversation":"none","input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"Private."}]}],
        "tools":[],"tool_choice":"auto"});
    c.send(json!({"seq":1,"type":"reply","background":true,"response":isolated}));
    let (background, Work::Count(_)) = c.player.job() else {
        panic!()
    };
    let mail = c.send(json!({"seq":2,"type":"record","user_text":"Keep this."}));
    assert!(background.cancelled());
    assert_eq!(record(&mail, 1, "done")["status"], "cancelled");
    let position = record(&c.count(), 2, "recorded")["position"].clone();
    let mut spoken = isolated;
    spoken["output_modalities"] = json!(["audio"]);
    let invalid = c.send(json!({"seq":3,"type":"reply","background":true,"response":spoken}));
    assert_eq!(record(&invalid, 3, "done")["field"], "background");
    c.send(json!({"seq":4,"type":"reply","response":spoken}));
    c.count();
    let (generate, Work::Generate(prompt)) = c.player.job() else {
        panic!()
    };
    assert_eq!(prompt.messages.len(), 1);
    assert_eq!(prompt.messages[0]["content"], "Private.");
    generate.send(ResultPart::Text("Listen.".into()));
    generate.send(ResultPart::Finished(Decoded::Stop));
    c.step();
    let terminal = record(&c.synthesize("Listen.", 24000), 4, "done");
    assert_eq!(terminal["status"], "completed");
    assert!(terminal.get("position").is_none());
    let mut item = c.player.items.pop_front().unwrap();
    item.samples = 12000;
    item.status = DeliveryStatus::Failed;
    c.player.reports.push(item);
    let mail = c.step();
    assert!(record(&mail, 4, "playback").get("position").is_none());
    assert_eq!(mail["state"]["position"], position);
    let line = json!({"conversation":"none","say":"Inventory full."});
    let refused = c.send(json!({"seq":5,"type":"reply","response":line,"background":true}));
    assert_eq!(record(&refused, 5, "done")["field"], "background");
    c.send(json!({"seq":6,"type":"reply","response":line}));
    let terminal = record(&c.synthesize("Inventory full.", 24000), 6, "done");
    assert_eq!(terminal["status"], "completed");
    assert!(terminal.get("position").is_none());
    let mut item = c.player.items.pop_front().unwrap();
    item.samples = 12000;
    item.status = DeliveryStatus::Failed;
    c.player.reports.push(item);
    let mail = c.step();
    assert!(record(&mail, 6, "playback").get("position").is_none());
    assert_eq!(mail["state"]["position"], position);
    c.send(
        json!({"seq":7,"type":"reply","response":{"after":position,"output_modalities":["text"]}}),
    );
    let (_, Work::Count(next)) = c.player.job() else {
        panic!()
    };
    assert_eq!(next.messages.len(), 1);
    assert_eq!(next.messages[0]["content"], "Keep this.");
}

#[test]
fn per_request_settings_and_large_function_exchanges_do_not_become_offers() {
    let mut c = Client::open(
        json!({"llm":LLM,"instructions":"Open","temperature":0.6,"max_output_tokens":100}),
    );
    let first = "first".repeat(7400);
    let second = "second".repeat(6200);
    let exchange = json!({"type":"function_exchange","items":[
        {"type":"function_call","call_id":"c1","name":"light","arguments":"{}"},
        {"type":"function_call","call_id":"c2","name":"light","arguments":"{}"},
        {"type":"function_call_output","call_id":"c2","output":second},
        {"type":"function_call_output","call_id":"c1","output":first}]});
    c.send(json!({"seq":1,"type":"record","item":exchange}));
    assert!(record(&c.count(), 1, "recorded")["position"].is_string());
    let fact = json!({"type":"message","role":"user","content":[{"type":"input_text","text":"Temporary."}]});
    c.send(
        json!({"seq":2,"type":"reply","response":{"instructions":"Override","context":[fact],
        "temperature":0.2,"max_output_tokens":10,"user_text":"Which?"}}),
    );
    c.count();
    let (job, Work::Generate(prompt)) = c.player.job() else {
        panic!()
    };
    assert_eq!(prompt.max_tokens, 10);
    assert!((prompt.temperature - 0.2).abs() < 1e-5);
    assert!(prompt.tools.is_empty());
    assert_eq!(prompt.messages[0]["content"], "Override");
    assert_eq!(prompt.messages[1]["tool_calls"][0]["id"], "c1");
    assert_eq!(prompt.messages[2]["tool_call_id"], "c2");
    assert_eq!(prompt.messages[2]["content"], second);
    assert_eq!(prompt.messages[3]["content"], first);
    assert_eq!(prompt.messages[4]["content"], "Temporary.");
    assert_eq!(prompt.messages[5]["content"], "Which?");
    job.send(ResultPart::Text("First.".into()));
    job.send(ResultPart::Finished(Decoded::Stop));
    c.step();
    c.send(json!({"seq":3,"type":"reply","response":{"user_text":"Again?"}}));
    let (_, Work::Count(prompt)) = c.player.job() else {
        panic!()
    };
    assert_eq!(prompt.max_tokens, 100);
    assert_eq!(prompt.messages[0]["content"], "Open");
    assert_eq!(prompt.messages[4]["content"], "Which?");
    assert_eq!(prompt.messages[5]["content"], "First.");
    assert_eq!(prompt.messages[6]["content"], "Again?");
}

#[test]
fn a_second_matched_press_replaces_a_hold_still_opening_on_the_same_grant() {
    let mut c = Client::open(json!({"stt":STT}));
    c.arm();
    c.hold(1, 20);
    // A release followed by another verified press arrived during device open.
    // The old hold has no clip yet when the native host accepts the new one.
    c.hold(2, 310);
    let mail = c.transcribe("Second.");
    assert_eq!(record(&mail, 1, "done")["status"], "cancelled");
    assert_eq!(record(&mail, 2, "transcript")["text"], "Second.");
    assert_eq!(mail["state"]["foreground"], 2);
    assert_eq!(mail["state"]["grant"], c.state["grant"]);
    assert!(!c.game.take_key_reset());
}

fn advance(c: &Client) -> (Job, Vec<i16>, Vec<u8>, bool) {
    let (job, Work::Advance { pcm, state, last }) = c.player.job() else {
        panic!("expected live recognition")
    };
    (job, pcm, state, last)
}

#[test]
fn a_hold_recognizes_privately_and_its_release_finishes_that_progress_once() {
    let mut c = Client::open(json!({"stt":"zipformer2:en"}));
    c.arm();
    let audio: Vec<i16> = (0..20000).collect();
    for (seq, start) in [(1, 20), (2, 310)] {
        c.hold(seq, start);
        c.game.preview(&c.player.session, &audio[..7319]);
        assert!(c.player.jobs.next().is_none());
        c.game.preview(&c.player.session, &audio[..8000]);
        let (job, pcm, state, last) = advance(&c);
        assert_eq!(
            (&pcm[..], &state[..], last),
            (&audio[..7320], &[][..], false)
        );
        job.send(ResultPart::Preview("DRAFT".into(), vec![7]));
        assert!(!c.step().to_string().contains("DRAFT"));
        c.game.preview(&c.player.session, &audio[..12440]);
        let (job, pcm, state, last) = advance(&c);
        assert_eq!(
            (&pcm[..], &state[..], last),
            (&audio[5000..12440], &[7][..], false)
        );
        // The release waits for the running step, then decodes only the rest.
        c.game.commit(&c.player.session, audio.clone()).unwrap();
        c.step();
        assert!(c.player.jobs.next().is_none());
        job.send(ResultPart::Preview("DRAFT".into(), vec![8]));
        assert!(!c.step().to_string().contains("DRAFT"));
        let (job, pcm, state, last) = advance(&c);
        assert_eq!(
            (&pcm[..], &state[..], last),
            (&audio[10120..], &[8][..], true)
        );
        job.send(ResultPart::Transcript("FINAL".into(), None));
        assert_eq!(record(&c.step(), seq, "transcript")["text"], "FINAL");
    }
}

#[test]
fn a_new_hold_drops_the_previous_release_waiting_for_recognition() {
    for interrupt in [true, false] {
        let mut c = Client::open(json!({"stt":"zipformer2:en","interrupt_response":interrupt}));
        c.arm();
        c.hold(1, 20);
        let audio = vec![10; 16000];
        c.game.preview(&c.player.session, &audio);
        let (old, ..) = advance(&c);
        c.game.commit(&c.player.session, audio.clone()).unwrap();
        c.hold(2, 310);
        assert_eq!(record(&c.step(), 1, "done")["status"], "cancelled");
        assert!(old.cancelled());
        old.send(ResultPart::Preview("OLD".into(), vec![1]));
        c.step();
        c.game.preview(&c.player.session, &audio);
        let (_, _, state, last) = advance(&c);
        assert!(state.is_empty() && !last);
    }
}

#[test]
fn progress_that_no_longer_matches_the_clip_or_grant_is_never_reused() {
    for change in [
        "edited", "shorter", "revised", "failed", "replaced", "revoked",
    ] {
        let mut c = Client::open(json!({"stt":"zipformer2:en"}));
        c.arm();
        c.hold(1, 20);
        let mut audio = vec![10; 16000];
        c.game.preview(&c.player.session, &audio);
        let (job, ..) = advance(&c);
        let mut seq = 1;
        if change == "revoked" {
            c.game.revoke_key();
            assert_eq!(record(&c.step(), 1, "done")["status"], "cancelled");
            assert!(job.cancelled());
            c.game.preview(&c.player.session, &audio);
            c.game.commit(&c.player.session, audio.clone()).unwrap();
            assert!(c.player.jobs.next().is_none());
            c.arm();
        }
        job.send(match change {
            "failed" => ResultPart::Failed,
            _ => ResultPart::Preview("OLD".into(), vec![7]),
        });
        c.step();
        match change {
            "edited" => audio[0] = 11,
            "shorter" => audio.truncate(7000),
            "revised" => {
                audio[0] = 11;
                c.game.preview(&c.player.session, &audio);
            }
            "replaced" | "revoked" => {
                seq = 2;
                c.hold(2, 310);
            }
            _ => {}
        }
        c.game.commit(&c.player.session, audio.clone()).unwrap();
        let (job, Work::Recognize(pcm, _)) = c.player.job() else {
            panic!("{change}: expected the whole clip")
        };
        assert_eq!(pcm, audio, "{change}");
        job.send(ResultPart::Transcript("FINAL".into(), None));
        assert_eq!(record(&c.step(), seq, "transcript")["text"], "FINAL");
    }
}

#[test]
fn targeted_cancel_stops_the_live_item_even_when_the_device_is_full() {
    let mut c = Client::open(json!({"tts":TTS}));
    let after = c.step()["state"]["position"].clone();
    c.send(json!({"seq":1,"type":"reply","response":{"after":after,"say":"On the left."}}));
    let (job, Work::Speak(..)) = c.player.job() else {
        panic!()
    };
    job.send(ResultPart::Pcm(vec![1; 24000]));
    c.step();
    assert!(c.player.playing());
    c.player.heard = 12000;
    c.player.full = true;
    job.send(ResultPart::Pcm(vec![1; 4096]));
    c.step();
    assert_eq!(c.player.items[0].samples, 24000);
    assert!(c.game.binding.as_ref().unwrap().requests.deferred.is_some());
    let mail = c.send(json!({"seq":2,"type":"cancel","request":1}));
    assert_eq!(c.player.cuts, 1);
    assert!(!c.player.playing());
    assert!(job.cancelled());
    let report = record(&mail, 1, "playback");
    assert_eq!(report["status"], "interrupted");
    assert_eq!(report["samples"], 12000);
    assert_eq!(record(&mail, 1, "done")["status"], "cancelled");
    assert_eq!(record(&mail, 2, "done")["status"], "completed");
    assert_eq!(mail["cut"], 0);
    job.send(ResultPart::Pcm(vec![1; 24000]));
    job.send(ResultPart::Spoken);
    c.step();
    assert!(!c.player.playing());
    assert_eq!(c.player.cuts, 1);
}

#[test]
fn an_unfinished_second_line_can_be_cut_without_losing_the_first() {
    for action in ["cancel", "drain", "stop"] {
        let mut c = Client::open(json!({"tts":TTS}));
        let after = c.step()["state"]["position"].clone();
        c.send(json!({"seq":1,"type":"reply","response":{"after":after,"say":"First."}}));
        let first = record(&c.synthesize("First.", 24000), 1, "done");
        c.send(
            json!({"seq":2,"type":"reply","response":{"after":first["position"],"say":"Second."}}),
        );
        let (job, Work::Speak(..)) = c.player.job() else {
            panic!()
        };
        job.send(ResultPart::Pcm(vec![2; 24000]));
        c.step();
        assert_eq!(c.player.items.len(), 1);
        if action == "drain" {
            c.player.reports.push(c.player.items.pop_front().unwrap());
            let mail = c.step();
            assert_eq!(record(&mail, 1, "playback")["status"], "completed");
            assert_eq!(c.player.items.len(), 1);
            assert_eq!(c.player.items[0].samples, 24000);
            job.send(ResultPart::Spoken);
            let done = record(&c.step(), 2, "done");
            assert_eq!(done["item_id"], c.player.items[0].item);
            assert_eq!(done["status"], "completed");
            continue;
        }
        let mail = if action == "cancel" {
            let mail = c.send(json!({"type":"cancel","seq":3,"request":2}));
            assert_eq!(c.player.cuts, 0);
            assert_eq!(c.player.items.len(), 1);
            assert_eq!(c.player.items[0].item, first["item_id"]);
            assert_eq!(record(&mail, 3, "done")["status"], "completed");
            mail
        } else {
            c.cut = 2;
            c.player.heard = 12000;
            c.write(&[]);
            let mail = c.step();
            assert_eq!(c.player.cuts, 1);
            assert!(!c.player.playing());
            assert_eq!(record(&mail, 1, "playback")["samples"], 12000);
            mail
        };
        assert!(job.cancelled());
        assert_eq!(record(&mail, 2, "done")["status"], "cancelled");
        let report = record(&mail, 2, "playback");
        assert_eq!(report["samples"], 0);
        assert_eq!(report["status"], "interrupted");
    }
}

#[test]
fn only_effective_audio_uses_the_native_playback_rate() {
    let mut c = Client::open(json!({"tts":TTS}));
    let position = c.step()["state"]["position"].clone();
    let line = |seq, mode, rate| {
        json!({"seq":seq,"type":"reply","response":{
        "after":position,"say":"Here.","output_modalities":[mode],"audio":{"output":{"format":{"rate":rate}}}}})
    };
    let malformed = record(&c.send(line(1, "audio", 8000)), 1, "done");
    assert_eq!(malformed["field"], "audio.output.format");
    assert_eq!(malformed["code"], "invalid_request");
    let unavailable = record(&c.send(line(2, "audio", 16000)), 2, "done");
    assert_eq!(unavailable["code"], "unsupported_setting");
    assert_eq!(unavailable["field"], "audio.output.format.rate");
    let caption = record(&c.send(line(3, "text", 16000)), 3, "done");
    assert_eq!(caption["text"], "Here.");
    assert_eq!(caption["status"], "completed");
    assert!(!c.player.playing());
    assert!(c.player.jobs.next().is_none());
}

#[test]
fn stopping_an_unheard_reply_and_a_queued_line_marks_only_the_actual_question() {
    let mut c = Client::open(json!({"llm":LLM,"tts":TTS,"stop_note":"Stopped here."}));
    c.send(json!({"seq":1,"type":"reply","response":{"user_text":"Which?"}}));
    c.count();
    let (answer, Work::Generate(_)) = c.player.job() else {
        panic!()
    };
    answer.send(ResultPart::Text("This one.".into()));
    answer.send(ResultPart::Finished(Decoded::Stop));
    c.step();
    let first = record(&c.synthesize("This one.", 24000), 1, "done");
    c.send(json!({"seq":2,"type":"reply","response":{"after":first["position"],"say":"Look."}}));
    c.synthesize("Look.", 24000);
    c.cut = 2;
    c.write(&[]);
    let mail = c.step();
    assert_eq!(record(&mail, 1, "playback")["samples"], 0);
    assert_eq!(record(&mail, 2, "playback")["samples"], 0);
    c.send(json!({"seq":3,"type":"reply","response":{"user_text":"Next?"}}));
    let (_, Work::Count(prompt)) = c.player.job() else {
        panic!()
    };
    assert_eq!(prompt.messages.len(), 3);
    assert_eq!(prompt.messages[0]["content"], "Which?");
    assert_eq!(
        prompt.messages[1],
        json!({"role":"user","content":"Stopped here."})
    );
    assert_eq!(prompt.messages[2]["content"], "Next?");
}

#[test]
fn a_file_refusal_blocks_a_bare_reply_even_if_the_older_record_finishes_later() {
    for new in [
        json!({"seq":2,"type":"record","user_text":"new","item":{"type":"function_exchange"}}),
        json!({"seq":2,"type":"record","user_text":"new","after":"stale"}),
        json!({"seq":2,"type":"record","user_text":"private","conversation":"none"}),
        json!({"seq":2,"type":"record","user_text":" "}),
        json!({"seq":2,"type":"reply","response":{"user_text":null}}),
        json!({"seq":2,"type":"reply","response":{"user_text":" "}}),
        json!({"seq":2,"type":"reply","response":{"user_text":"new","audio":{"output":{"voice":"bad"}}}}),
    ] {
        let mut c = Client::open(json!({"llm":LLM}));
        c.send(json!({"seq":1,"type":"record","user_text":"old"}));
        assert_eq!(record(&c.send(new), 2, "done")["admitted"], false);
        c.send(json!({"seq":3,"type":"reply","response":{}}));
        c.count();
        // The poll budget can split the older record and refusal across ticks.
        let mail = c.step();
        assert_eq!(record(&mail, 3, "done")["field"], "input");
        assert!(c.player.jobs.next().is_none());

        c.send(json!({"seq":4,"type":"record","user_text":"valid"}));
        c.count();
        let late =
            c.send(json!({"seq":5,"type":"reply","source":2,"response":{"user_text":"late"}}));
        assert_eq!(record(&late, 5, "done")["code"], "stale_source");
        let bad = c.send(json!({"seq":6,"type":"record","user_text":null,"item":{"type":"function_call_output"}}));
        assert_eq!(record(&bad, 6, "done")["admitted"], false);
        c.send(json!({"seq":7,"type":"reply","response":{}}));
        c.count();
        let (_, Work::Generate(prompt)) = c.player.job() else {
            panic!()
        };
        assert_eq!(prompt.messages.last().unwrap()["content"], "valid");
    }
}

#[test]
fn refusing_an_impossible_token_limit_keeps_the_current_answer_and_returns_its_range() {
    let mut c = Client::open(json!({"llm":LLM,"context_budget":{"total_tokens":4096}}));
    c.send(json!({"seq":1,"type":"reply","response":{"user_text":"First?"}}));
    c.count();
    let (job, Work::Generate(_)) = c.player.job() else {
        panic!()
    };
    let invalid = c.send(
        json!({"seq":2,"type":"reply","response":{"user_text":"Next?","max_output_tokens":4096}}),
    );
    let error = record(&invalid, 2, "done");
    assert_eq!(error["field"], "max_output_tokens");
    assert_eq!(error["minimum"], 1);
    assert_eq!(error["maximum"], 4095);
    assert!(!job.cancelled());
    job.send(ResultPart::Text("Partial.".into()));
    job.send(ResultPart::Finished(Decoded::Length));
    let answer = record(&c.step(), 1, "done");
    assert_eq!(answer["status"], "incomplete");
    assert_eq!(answer["text"], "Partial.");
    assert!(answer.get("calls").is_none());
}

#[test]
fn background_timeout_races_cancellation_in_both_queues_and_during_count() {
    for stop in [false, true] {
        for delay in [999, 1000] {
            let mut c = Client::open(json!({"llm":LLM}));
            let job = |seq| {
                json!({"seq":seq,"type":"reply","background":true,"timeout_ms":1000,
                "response":{"conversation":"none","input":[{"type":"message","role":"user",
                "content":[{"type":"input_text","text":"Check."}]}]}})
            };
            // One running count, one waiting behind it, one still in the file queue.
            let start = Instant::now();
            c.write(&[job(1), job(2)]);
            c.game.receive(start).unwrap();
            c.step();
            let (count, Work::Count(_)) = c.player.job() else {
                panic!()
            };
            c.write(&[job(3)]);
            c.game.receive(start).unwrap();
            let mut records = vec![job(3)];
            if stop {
                c.cut = 3;
            } else {
                records.extend((1..=3).map(|n| json!({"seq":n+3,"type":"cancel","request":n})));
            }
            c.write(&records);
            c.game
                .receive(start + Duration::from_millis(delay))
                .unwrap();
            let mail = c.step();
            assert!(count.cancelled());
            for seq in 1..=3 {
                let result = record(&mail, seq, "done");
                if delay == 999 {
                    assert_eq!(result["status"], "cancelled");
                } else {
                    assert_eq!(result["code"], "timeout");
                    assert_eq!(result["field"], "timeout_ms");
                }
            }
            assert!(c.player.jobs.next().is_none());
        }
    }
}

#[test]
fn invalid_records_and_unsupported_tools_leave_background_generation_running() {
    let llm = boubou_runtime::test_support::gguf().record().unwrap().pin;
    let mut c = Client::open(json!({"llm":llm}));
    let before = c.step()["state"]["position"].clone();
    let previous = json!({"type":"message","role":"user","id":"saved",
        "content":[{"type":"input_text","text":"Earlier."}]});
    c.send(json!({"seq":1,"type":"record","item":previous}));
    c.count();
    let private = json!({"conversation":"none","input":[
        {"type":"message","role":"user","content":[{"type":"input_text","text":"Private."}]}]});
    c.send(json!({"seq":2,"type":"reply","background":true,"response":private}));
    c.count();
    let (job, Work::Generate(_)) = c.player.job() else {
        panic!()
    };
    let exchange = json!({"type":"function_exchange","items":[
        {"type":"function_call","call_id":"c1","name":"light","arguments":"{}"},
        {"type":"function_call_output","call_id":"c1","output":"on"}]});
    let offer = json!([{"type":"function","name":"light"}]);
    for (seq, mut request, field) in [
        (3, json!({"type":"record","item":exchange}), "item"),
        (4, json!({"type":"record","item":previous}), "item"),
        (
            5,
            json!({"type":"record","item":{"type":"message","role":"system",
            "content":[{"type":"input_text","text":"Rule."}]}}),
            "item",
        ),
        (
            6,
            json!({"type":"reply","response":{"user_text":"Which?","context":[exchange]}}),
            "context",
        ),
        (
            7,
            json!({"type":"reply","response":{"user_text":"Which?","tools":offer}}),
            "tools",
        ),
        (
            8,
            json!({"type":"record","item":previous,"after":before}),
            "after",
        ),
    ] {
        request["seq"] = seq.into();
        let mail = c.send(request);
        assert!(
            !job.cancelled(),
            "request {seq} interrupted background work"
        );
        let refused = record(&mail, seq, "done");
        assert_eq!(refused["admitted"], false);
        assert_eq!(refused["field"], field);
        if field == "after" {
            assert_eq!(refused["code"], "stale_position");
        } else if field == "item" {
            assert_eq!(refused["code"], "invalid_conversation_item");
        }
    }
    job.send(ResultPart::Text("Done.".into()));
    job.send(ResultPart::Finished(Decoded::Stop));
    assert_eq!(record(&c.step(), 2, "done")["text"], "Done.");
}
