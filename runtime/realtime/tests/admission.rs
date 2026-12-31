use super::*;

#[test]
fn one_large_eviction_cannot_shut_out_cancellation() {
    let d = Driver::new(all());
    for i in 1..=300 {
        let item = Item::user(format!("old_{i}"), "old".repeat(40), false);
        let bytes = item.bytes();
        d.session.0.borrow_mut().history.insert(item, i, bytes);
    }
    let line = reply(json!({
        "after": d.session.position(), "say": "a".repeat(crate::generation::MAX_PROMPT - 2048),
        "output_modalities": ["text"]
    }));
    d.session.send(Some("line".into()), line).unwrap();
    let events = d.cancel();
    assert!(
        events
            .iter()
            .filter(|e| matches!(e.kind, Output::Deleted { .. }))
            .count()
            > 256
    );
    created(&events);
    assert!(done(&events, Status::Cancelled).is_empty());
}

#[test]
fn a_refused_question_blocks_the_older_target_until_valid_new_words() {
    for reason in ["stale", "over_budget", "invalid_voice"] {
        let d = Driver::new(all());
        let stale = d.session.position();
        d.insert("old");
        let current = d.session.position();
        let refusal = match reason {
            "stale" => d.submit(
                "new",
                Command::Record {
                    item: Item::try_from(user("new")).unwrap(),
                    after: Some(stale),
                },
            ),
            "over_budget" => {
                d.update(json!({"truncation":"disabled"}));
                d.submit("new", reply(json!({"user_text":"new"})));
                d.count(CONTEXT as usize)
            }
            _ => d.submit(
                "new",
                reply(json!({"user_text":"new","audio":{"output":{"voice":"invalid"}}})),
            ),
        };
        error(&refusal);
        assert_eq!(refusal[0].request.as_deref(), Some("new"));
        assert_eq!(d.session.position(), current);
        assert_eq!(error(&d.send(reply(json!({})))).1, "input");
        d.idle();
        let (_, prompt) = d.begin(json!({"user_text":"valid"}));
        assert_eq!(contents(&prompt), ["old", "valid"]);
    }
}

#[test]
fn earlier_transcripts_cannot_clear_a_later_stale_write() {
    let d = Driver::new(all());
    d.update(json!({"audio":{"input":{"format":{"rate":16000},"turn_detection":null}}}));
    d.append(vec![0; 512]);
    d.send(Command::Commit { after: None });
    let (stt, _) = d.job();
    assert_eq!(
        error(&d.send(reply(json!({"after":"stale","user_text":"new"})))).0,
        "stale_position"
    );
    d.send(reply(json!({})));
    let events = d.finish(&stt, ResultPart::Transcript("late".into(), None));
    transcript(&events);
    assert_eq!(error(&events).1, "input");
    d.idle();
}

#[test]
fn queue_charges_count_and_waiting_commands_and_keeps_cancellation_live() {
    let d = Driver::new(all());
    let half = MAX_QUEUED_BYTES / 2;
    for id in ["one", "two"] {
        assert!(d.session.can_queue(half));
        d.session
            .send_sized(Some(id.into()), reply(json!({"user_text":id})), half)
            .unwrap();
        assert!(d.take().is_empty());
    }
    let (count, _) = d.job();
    assert!(!d.session.can_queue(1));
    d.session
        .send_sized(Some("full".into()), Command::Retrieve("missing".into()), 1)
        .unwrap();
    let refused = d.take();
    assert_eq!(error(&refused), ("input_too_long", "request"));
    assert_eq!(refused[0].request.as_deref(), Some("full"));
    d.session
        .send_sized(
            None,
            Command::Cancel {
                target: Some(Target::Request("one".into())),
                stopped: Some(false),
            },
            50,
        )
        .unwrap();
    assert!(count.cancelled());
    assert_eq!(error(&d.take()).0, "response_cancelled");
    let (_, prompt) = d.generate();
    assert_eq!(contents(&prompt), ["two"]);
}

#[test]
fn queue_pressure_refuses_capture_without_disconnecting_or_losing_control() {
    for by_bytes in [false, true] {
        let d = Driver::new(all());
        let (active, _) = d.begin(json!({"user_text":"question"}));
        if by_bytes {
            d.session
                .0
                .borrow_mut()
                .commit(vec![1; crate::audio::MAX_TURN_SAMPLES], true)
                .unwrap();
            let _job = d.job();
            d.take();
            for _ in 0..4 {
                d.session
                    .0
                    .borrow_mut()
                    .commit(vec![2; crate::audio::MAX_TURN_SAMPLES], true)
                    .unwrap();
            }
        } else {
            for _ in 0..64 {
                assert!(d.send(record("waiting")).is_empty());
            }
            assert!(!d.session.can_queue(0));
            d.session.0.borrow_mut().commit(vec![1; 512], true).unwrap();
        }
        let events = d.take();
        assert!(events.iter().any(|e| matches!(
            e.kind,
            Output::Refused {
                code: "input_too_long",
                ..
            } | Output::TranscriptionFailed {
                code: "input_too_long",
                ..
            }
        )));
        done(&d.cancel(), Status::Cancelled);
        assert!(active.cancelled());
    }
}

#[test]
fn insufficient_storage_for_an_answer_refuses_before_generation() {
    let d = Driver::new(all());
    d.update(json!({"truncation":"disabled"}));
    let mut input = Item::user("question".into(), "x".into(), false);
    let len = crate::generation::MAX_PROMPT - input.bytes();
    input = Item::user("question".into(), "x".repeat(len), false);
    d.send(Command::Record {
        item: input,
        after: None,
    });
    recorded(&d.count(40));
    let position = d.session.position();
    d.send(reply(json!({})));
    assert_eq!(error(&d.count(40)).0, "input_too_long");
    assert_eq!(d.session.position(), position);
    d.idle();
}

#[test]
fn a_tts_only_cut_invalidates_the_original_position_without_retaining_dialogue() {
    let d = Driver::new(Selection::resolve([("tts", "pocket-tts:english_2026-10")]).unwrap());
    let events = d.send(reply(
        json!({"after":d.session.position(),"say":"Alpha beta gamma delta."}),
    ));
    let item = one!(events,Output::Delta{item_id,..}=>item_id.clone());
    let (voice, _) = d.job();
    d.finish(&voice, ResultPart::Pcm(vec![2; 48000]));
    done(&d.finish(&voice, ResultPart::Spoken), Status::Completed);
    let after = d.session.position();
    let corrected = d.send(Command::Playback {
        item_id: item,
        heard: Heard::Samples(24000),
        stopped: Some(false),
    });
    assert_eq!(
        one!(corrected,Output::Truncated{text,..}=>text.as_str()),
        "Alpha beta"
    );
    assert_ne!(d.session.position(), after);
    assert_eq!(
        error(&d.send(reply(json!({"say":"late","after":after})))).0,
        "stale_position"
    );
    assert!(d.session.0.borrow().history.items.is_empty());
    d.idle();
}

#[test]
fn cancelling_a_queued_request_and_duplicate_ids_never_target_the_running_generation() {
    let d = Driver::new(all());
    d.submit("first", reply(json!({"user_text":"question"})));
    let (first, _) = d.generate();
    d.submit("later", reply(json!({"user_text":"other"})));
    for id in ["first", "later"] {
        assert_eq!(
            error(&d.submit(id, reply(json!({"user_text":"duplicate"})))).0,
            "duplicate_request_id"
        );
    }
    let events = d.send(Command::Cancel {
        target: Some(Target::Request("later".into())),
        stopped: Some(false),
    });
    assert_eq!(events[0].request.as_deref(), Some("later"));
    assert_eq!(error(&events).0, "response_cancelled");
    assert!(!first.cancelled());
    assert_eq!(
        error(&d.send(Command::Cancel {
            target: Some(Target::Request("later".into())),
            stopped: Some(true)
        }))
        .0,
        "response_not_found"
    );
    done(&d.cancel(), Status::Cancelled);
    let (_, prompt) = d.continuation();
    assert_eq!(contents(&prompt), ["question"]);
}

#[test]
fn cancelling_after_dispatch_keeps_the_record_and_announces_admission_exactly_once() {
    let d = Driver::with_stop_note();
    d.submit("request", reply(json!({"user_text":"question"})));
    let (count, _) = d.job();
    count.send(ResultPart::Count(Some(20)));
    let Some(Event {
        kind: Output::Recorded { item, .. },
        ..
    }) = d.session.read().unwrap()
    else {
        panic!()
    };
    let (generate, _) = d.job();
    generate.send(ResultPart::Text("late".into()));
    let events = d.send(Command::Cancel {
        target: Some(Target::Request("request".into())),
        stopped: Some(true),
    });
    assert_eq!(events.len(), 2);
    created(&events);
    done(&events, Status::Cancelled);
    assert!(
        events
            .iter()
            .all(|e| e.request.as_deref() == Some("request"))
    );
    assert!(generate.cancelled());
    let retained = d.send(Command::Retrieve(item.id));
    assert_eq!(
        one!(retained,Output::Retrieved(item)=>item.text()),
        "question"
    );
    d.insert("next");
    let (_, p) = d.begin(json!({}));
    assert_eq!(contents(&p)[1], STOP_NOTE);
}

#[test]
fn admission_failure_after_a_trim_plan_leaves_all_prior_history_intact() {
    let d = Driver::new(all());
    let old = d.insert("old");
    let before = d.session.position();
    d.submit("new", reply(json!({"user_text":"new"})));
    assert!(d.count(CONTEXT as usize).is_empty());
    let (count, Work::Count(p)) = d.job() else {
        panic!()
    };
    assert_eq!(contents(&p), ["new"]);
    // Simulate the generation thread exiting before taking a ticket.
    drop(d.controller);
    count.send(ResultPart::Count(Some(20)));
    let event = d.session.read().unwrap().unwrap();
    assert_eq!(error(&[event]).0, "inference_failed");
    assert_eq!(d.session.position(), before);
    d.session.send(None, Command::Retrieve(old)).unwrap();
    let Some(Event {
        kind: Output::Retrieved(item),
        ..
    }) = d.session.read().unwrap()
    else {
        panic!()
    };
    assert_eq!(item.text(), "old");
}

#[test]
fn a_silent_decision_and_a_delivered_line_each_leave_whole_evictable_turns() {
    for with_line in [false, true] {
        let d = Driver::new(all());
        let old = d.insert("old");
        if with_line {
            let events = d.send(reply(
                json!({"after":d.session.position(),"say":"line","output_modalities":["text"]}),
            ));
            done(&events, Status::Completed);
        }
        let (private, _) = d.begin(json!({"conversation":"none","input":[user("private")]}));
        d.finish(&private, ResultPart::Text("silent".into()));
        done(
            &d.finish(&private, ResultPart::Finished(Finish::Stop)),
            Status::Completed,
        );
        d.send(reply(json!({"user_text":"new","max_output_tokens":64})));
        assert!(d.count((CONTEXT - 63) as usize).is_empty());
        let (next, Work::Count(prompt)) = d.job() else {
            panic!()
        };
        assert_eq!(contents(&prompt), ["new"]);
        let events = d.finish(&next, ResultPart::Count(Some((CONTEXT - 64) as usize)));
        let removed: Vec<_> = events
            .iter()
            .filter_map(|e| match &e.kind {
                Output::Deleted { item_id, .. } => Some(item_id),
                _ => None,
            })
            .collect();
        assert_eq!(removed[0], &old);
        assert_eq!(removed.len(), 1 + usize::from(with_line));
        recorded(&events);
        created(&events);
        let (_, Work::Generate(p)) = d.job() else {
            panic!()
        };
        assert_eq!(p.max_tokens, 64);
        assert_eq!(contents(&p), ["new"]);
    }
}

#[test]
fn repeated_targeted_cancellations_replace_work_without_stale_output() {
    let d = Driver::new(all());
    for _ in 0..32 {
        d.submit("same", reply(json!({"user_text":"superseded"})));
        let events = d.send(Command::Cancel {
            target: Some(Target::Request("same".into())),
            stopped: Some(false),
        });
        assert_eq!(error(&events).0, "response_cancelled");
    }
    let (g, p) = d.begin(json!({"user_text":"latest","output_modalities":["text"]}));
    d.idle();
    assert_eq!(contents(&p), ["latest"]);
    d.finish(&g, ResultPart::Text("answer".into()));
    done(
        &d.finish(&g, ResultPart::Finished(Finish::Stop)),
        Status::Completed,
    );
}

#[test]
fn a_pending_update_receipt_shares_current_settings_and_allows_control() {
    let d = Driver::new(all());
    let large = "x".repeat(MAX_QUEUED_BYTES / 2 - 64);
    d.update(json!({"stop_note":large}));
    d.session.send(Some(large), update(json!({}))).unwrap();
    assert!(d.session.poll(false).unwrap().is_none());
    d.session.send(None, stop(true)).unwrap();
    assert!(matches!(
        d.session.read().unwrap().unwrap().kind,
        Output::Updated(_)
    ));
}

#[test]
fn a_blocked_reader_bounds_stale_and_control_feedback() {
    for control in [
        Command::Cancel {
            target: Some(Target::Response("unknown".into())),
            stopped: Some(true),
        },
        Command::Playback {
            item_id: "unknown".into(),
            heard: Heard::Millis(0),
            stopped: None,
        },
        reply(json!({"say":"stale","after":"wrong"})),
    ] {
        let d = Driver::new(all());
        for _ in 0..2 {
            d.session
                .send(
                    Some("x".repeat(MAX_QUEUED_BYTES / 2)),
                    Command::Retrieve("absent".into()),
                )
                .unwrap();
        }
        assert!(d.session.send(None, control).is_err());
    }
}

#[test]
fn a_late_failure_keeps_its_cause() {
    use crate::{InferenceError, Unavailable, models::pin::Incompatible};
    for (cause, code) in [
        (Unavailable::Capacity.into(), "insufficient_capacity"),
        (
            Unavailable::Limit("limit".into()).into(),
            "insufficient_capacity",
        ),
        (
            Unavailable::Measurement("reading").into(),
            "inference_failed",
        ),
        (Unavailable::Busy.into(), "busy"),
        (InferenceError::MissingFiles.into(), "missing_files"),
        (Incompatible.into(), "unsupported_model"),
        (InferenceError::Failed.into(), "inference_failed"),
    ] {
        let part = anyhow::Error::context(cause, "late").into();
        let d = Driver::new(all());
        let before = d.session.position();
        d.submit("q", reply(json!({"user_text":"proposed"})));
        let (count, _) = d.job();
        let events = d.finish(&count, part);
        assert_eq!(error(&events).0, code);
        assert_eq!(d.session.position(), before);
        assert!(d.session.0.borrow().history.items.is_empty());
        d.idle();
    }
}

#[test]
fn cancelling_between_failed_inputs_preserves_queue_capacity() {
    for targeted in [true, false] {
        let d = Driver::new(all());
        d.send(record("earlier"));
        for _ in 0..100 {
            d.session.reject_user_input();
            assert!(d.submit("pending", reply(json!({}))).is_empty());
            d.session.reject_user_input();
            let events = d.send(Command::Cancel {
                target: targeted.then(|| Target::Request("pending".into())),
                stopped: Some(false),
            });
            assert_eq!(error(&events), ("response_cancelled", "response"));
        }
        assert_eq!(d.session.0.borrow().waiting.len(), 1);
        assert!(d.session.can_queue(1));
        assert!(d.send(reply(json!({}))).is_empty());
        let events = d.count(20);
        recorded(&events);
        assert_eq!(error(&events), ("invalid_conversation_item", "input"));
        d.idle();
    }
}

#[test]
fn cancelling_newest_first_keeps_the_failure_before_each_waiter() {
    let d = Driver::new(all());
    d.send(record("earlier"));
    d.submit("first", reply(json!({"user_text":"first"})));
    d.session.reject_user_input();
    d.submit("waiter", reply(json!({})));
    for n in 0..61 {
        assert!(
            d.submit(&n.to_string(), reply(json!({"user_text":"later"})))
                .is_empty()
        );
    }
    assert!(!d.session.can_queue(1));
    for id in (0..61).rev().map(|n| n.to_string()).chain(["first".into()]) {
        let events = d.send(Command::Cancel {
            target: Some(Target::Request(id.clone())),
            stopped: Some(false),
        });
        assert_eq!(events[0].request.as_ref(), Some(&id));
        assert_eq!(error(&events).0, "response_cancelled");
    }
    assert!(d.send(reply(json!({}))).is_empty());
    let events = d.count(20);
    recorded(&events);
    assert_eq!(events[1].request.as_deref(), Some("waiter"));
    assert_eq!(error(&events[1..2]), ("invalid_conversation_item", "input"));
    assert_eq!(error(&events[2..]), ("response_cancelled", "input"));
    d.idle();
    let (_, p) = d.begin(json!({"user_text":"fresh"}));
    assert_eq!(contents(&p), ["earlier", "fresh"]);
}

#[test]
fn cancelling_a_queued_question_cannot_redirect_its_follower_to_an_older_question() {
    let d = Driver::new(all());
    d.insert("old");
    let (private, _) = d.begin(json!({"conversation":"none","input":[user("aside")]}));
    d.submit("queued", reply(json!({"user_text":"new"})));
    d.submit("follower", reply(json!({})));
    d.send(Command::Cancel {
        target: Some(Target::Request("queued".into())),
        stopped: Some(false),
    });
    d.finish(&private, ResultPart::Text("private".into()));
    let events = d.finish(&private, ResultPart::Finished(Finish::Stop));
    assert_eq!(error(&events).1, "input");
    d.idle();
}

#[test]
fn a_global_stop_preserves_pending_input_without_retargeting_a_cancelled_question() {
    let d = Driver::new(all());
    d.send(record("old"));
    d.submit("queued", reply(json!({"user_text":"new"})));
    assert_eq!(error(&d.send(stop(true))).0, "response_cancelled");
    recorded(&d.count(10));
    assert_eq!(error(&d.send(reply(json!({})))).1, "input");
    d.idle();
}

#[test]
fn cancellation_keeps_admission_and_an_announced_item_but_not_the_pending_words() {
    for modality in ["audio", "text"] {
        for announced in [false, true] {
            let d = Driver::new(all());
            let line = reply(
                json!({"say":"not delivered","after":d.session.position(),"output_modalities":[modality]}),
            );
            d.session.send(Some("line".into()), line).unwrap();
            created(&[d.session.read().unwrap().unwrap()]);
            let item = announced.then(|| {
                let event = d.session.read().unwrap().unwrap();
                one!([event], Output::Announced{item_id,..}=>item_id.clone())
            });
            let events = d.send(Command::Cancel {
                target: Some(Target::Request("line".into())),
                stopped: Some(true),
            });
            assert_eq!(events.len(), 1);
            assert_eq!(
                one!(events,Output::Done{item_id,status:Status::Cancelled,text,..}=>(item_id,text.as_str())),
                (&item, "")
            );
            assert!(d.session.0.borrow().history.items.is_empty());
        }
    }
}

#[test]
fn committed_deletions_and_new_words_report_the_same_resulting_position() {
    let d = Driver::new(all());
    d.insert("old");
    d.send(reply(json!({"user_text":"new"})));
    assert!(d.count(CONTEXT as usize).is_empty());
    let events = d.count(12);
    let position = d.session.position();
    assert_eq!(
        one!(events,Output::Deleted{position,..}=>position),
        &position
    );
    assert_eq!(
        one!(events,Output::Recorded{position,..}=>position),
        &position
    );
}

#[test]
fn repeated_stop_notes_cannot_expand_an_update_past_the_prompt_budget() {
    let d = Driver::with_stop_note();
    for question in ["first", "second"] {
        d.begin(json!({"user_text":question}));
        done(&d.send(stop(true)), Status::Cancelled);
    }
    d.insert("third");
    let too_long = "x".repeat(crate::generation::MAX_PROMPT / 2 + 1);
    let events = d.send(update(json!({"stop_note":too_long})));
    assert_eq!(error(&events), ("input_too_long", "session.context_budget"));
    d.idle();
    let (_, prompt) = d.continuation();
    assert_eq!(
        contents(&prompt),
        ["first", STOP_NOTE, "second", STOP_NOTE, "third"]
    );
}

#[test]
fn a_stop_during_count_marks_only_a_spoken_answer_to_the_pending_question() {
    for (options, stopped, marked) in [
        (json!({}), true, true),
        (json!({}), false, false),
        (json!({"output_modalities":["text"]}), true, false),
        (json!({"input":[user("other")]}), true, false),
        (json!({"user_text":"uncommitted"}), true, false),
        (
            json!({"conversation":"none","input":[user("private")],"output_modalities":["audio"]}),
            true,
            false,
        ),
    ] {
        let d = Driver::with_stop_note();
        d.insert("first");
        d.submit("pending", reply(options));
        let (count, Work::Count(_)) = d.job() else {
            panic!()
        };
        let events = d.send(Command::Cancel {
            target: Some(Target::Request("pending".into())),
            stopped: Some(stopped),
        });
        assert_eq!(error(&events).0, "response_cancelled");
        assert!(count.cancelled());
        assert!(d.finish(&count, ResultPart::Count(Some(20))).is_empty());
        d.idle();
        let (_, p) = d.begin(json!({"user_text":"next"}));
        let mut messages = contents(&p);
        if marked {
            assert_eq!(messages.remove(1), STOP_NOTE);
        }
        assert_eq!(messages, ["first", "next"]);
    }
}

#[test]
fn a_cancelled_text_reply_reports_only_delivered_deltas() {
    for delivered in [false, true] {
        let d = Driver::new(all());
        let (job, _) = d.begin(json!({"user_text":"first","output_modalities":["text"]}));
        job.send(ResultPart::Text("你好".into()));
        let announced = d.session.read().unwrap().unwrap();
        one!([announced],Output::Announced{..}=>());
        if delivered {
            one!(d.take(), Output::Delta{text,..}=>assert_eq!(text,"你好"));
        }
        job.send(ResultPart::Text("，世界".into()));
        let events = d.cancel();
        assert_eq!(events.len(), 1);
        assert_eq!(
            done(&events, Status::Cancelled),
            if delivered { "你好" } else { "" }
        );
        let (_, p) = d.begin(json!({"user_text":"next"}));
        assert_eq!(contents(&p), ["first", "next"]);
    }
}
