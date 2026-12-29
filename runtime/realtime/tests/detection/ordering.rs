//! Order capture boundaries and session edits while model work is pending.
use super::*;

fn pending_automatic_reply() -> (Driver, Job) {
    let models = Selection::resolve([STT, VAD, ("llm", "Qwen3.5-4B-Q4_K_M")]).unwrap();
    let d = Driver::new(models);
    d.update(
        json!({"tools":[{"type":"function","name":"move"}],"tool_choice":"required",
        "audio":{"input":{"format":{"rate":16000},"transcription":{"language":"en"},
        "turn_detection":{"silence_duration_ms":32,"interrupt_response":false}}}}),
    );
    d.append(vec![1; WINDOW * 2]);
    let (utterance, _) = check(&d, VAD.1);
    d.finish(
        &utterance,
        ResultPart::Scores(vec![0; STATE_BYTES], vec![1., 0.]),
    );
    let (stt, Work::Recognize(..)) = d.job() else {
        panic!()
    };
    (d, stt)
}

#[test]
fn a_damaged_utterance_is_discarded_until_a_pause_then_detection_recovers() {
    let d = Driver::new(Selection::resolve([STT, VAD]).unwrap());
    d.update(json!({"audio":{"input":{"format":{"rate":16000},"turn_detection":{"silence_duration_ms":32}}}}));
    d.append(vec![1; WINDOW]);
    let (vad, _) = check(&d, VAD.1);
    let start = d.finish(&vad, ResultPart::Scores(vec![0; STATE_BYTES], vec![1.]));
    let id = &started(&start).0;
    d.session
        .send(
            None,
            Command::Invalid {
                field: "audio".into(),
                input: InvalidInput::Append,
            },
        )
        .unwrap();
    let rejected = d.take();
    error(&rejected);
    d.append([[2; WINDOW * 2], [3; WINDOW * 2]].concat());
    let (vad, _) = check(&d, VAD.1);
    let events = d.finish(
        &vad,
        ResultPart::Scores(vec![0; STATE_BYTES], vec![1., 0., 1., 0.]),
    );
    assert_eq!(&stopped(&rejected).0, id);
    let committed = &committed(&events);
    assert_ne!(id, committed);
    let (_, Work::Recognize(pcm, _)) = d.job() else {
        panic!()
    };
    assert_eq!(pcm, [3; WINDOW * 2]);
    d.idle();
}

#[test]
fn a_bad_chunk_cannot_cancel_an_earlier_completed_utterance() {
    let (d, first) = pending_automatic_reply();
    d.cancel();
    d.finish(&first, ResultPart::Transcript("first".into(), None));
    d.update(json!({"audio":{"input":{"turn_detection":{"create_response":false}}}}));
    d.append(vec![2; WINDOW * 2]);
    let (vad, _) = check(&d, VAD.1);
    d.send(reply(json!({})));
    d.session
        .send(
            None,
            Command::Invalid {
                field: "audio".into(),
                input: InvalidInput::Append,
            },
        )
        .unwrap();
    let events = d.finish(&vad, ResultPart::Scores(vec![0; STATE_BYTES], vec![1., 0.]));
    committed(&events);
    let (stt, Work::Recognize(pcm, _)) = d.job() else {
        panic!()
    };
    assert_eq!(pcm, [2; WINDOW * 2]);
    d.finish(&stt, ResultPart::Transcript("second".into(), None));
    let (_, p) = d.generate();
    assert_eq!(contents(&p), ["first", "second"]);
}

#[test]
fn an_automatic_recount_applies_the_delete_before_the_new_budget_and_offers() {
    let (d, stt) = pending_automatic_reply();
    let id = transcript(&d.finish(&stt, ResultPart::Transcript("first".into(), None))).clone();
    let (_, Work::Count(_)) = d.job() else {
        panic!()
    };
    d.send(Command::Delete {
        item_id: id.clone(),
        after: None,
    });
    let events = d.send(update(json!({"tools":[],"tool_choice":"none",
        "context_budget":{"total_tokens":512},"max_output_tokens":64})));
    deleted(&events);
    let (job, Work::Count(p)) = d.job() else {
        panic!()
    };
    assert!(contents(&p).is_empty());
    updated(&d.finish(&job, ResultPart::Count(Some(20))));
    // Deleting the target also retires its pending automatic request.
    d.idle();
}

#[test]
fn a_tool_update_respects_deletes_without_pulling_the_next_utterance_forward() {
    for delete_next in [false, true] {
        let (d, first) = pending_automatic_reply();
        d.append(vec![2; WINDOW * 2]);
        let (vad, _) = check(&d, VAD.1);
        let commits = d.finish(&vad, ResultPart::Scores(vec![0; STATE_BYTES], vec![1., 0.]));
        let next = &committed(&commits);
        let recognized = d.finish(&first, ResultPart::Transcript("first".into(), None));
        let current = &transcript(&recognized);
        let (old, Work::Count(_)) = d.job() else {
            panic!()
        };
        let id = if delete_next { next } else { current };
        d.send(Command::Delete {
            item_id: id.clone(),
            after: None,
        });
        let events = d.send(update(json!({"tools":[],"tool_choice":"none",
            "context_budget":{"total_tokens":512},"max_output_tokens":64})));
        assert!(old.cancelled());
        if delete_next {
            assert!(events.is_empty());
        } else {
            assert_eq!(&deleted(&events), current);
        }
        let (count, Work::Count(p)) = d.job() else {
            panic!()
        };
        assert_eq!(contents(&p).contains(&"first"), delete_next);
        updated(&d.finish(&count, ResultPart::Count(Some(20))));
        if delete_next {
            let (_, p) = d.generate();
            assert!(p.tools.is_empty());
            assert_eq!(contents(&p), ["first"]);
        }
        let (second, Work::Recognize(..)) = d.job() else {
            panic!()
        };
        d.finish(&second, ResultPart::Transcript("second".into(), None));
        let events = d.cancel();
        if delete_next {
            assert_eq!(&deleted(&events), next);
        }
    }
}

#[test]
fn a_later_delete_does_not_jump_a_queued_explicit_request() {
    for other in [reply(json!({})), record("second")] {
        let (d, stt) = pending_automatic_reply();
        let recognized = d.finish(&stt, ResultPart::Transcript("first".into(), None));
        let id = &transcript(&recognized);
        let (old, Work::Count(_)) = d.job() else {
            panic!()
        };
        let write = matches!(other, Command::Record { .. });
        d.submit("other", other);
        d.send(Command::Delete {
            item_id: id.clone(),
            after: write.then(|| d.session.position()),
        });
        assert!(
            d.send(update(json!({"tools":[],"tool_choice":"none"})))
                .is_empty()
        );
        assert!(old.cancelled());
        updated(&d.count(15));
        let (auto, prompt) = d.generate();
        assert_eq!(contents(&prompt), ["first"]);
        assert!(prompt.tools.is_empty());
        let events = d.finish(&auto, ResultPart::Failed);
        if write {
            let events = d.count(10);
            recorded(&events);
            assert_eq!(error(&events), ("stale_position", "after"));
        } else {
            assert_eq!(&deleted(&events), id);
        }
    }
}

#[test]
fn resending_unchanged_offers_does_not_restart_an_automatic_count() {
    let (d, stt) = pending_automatic_reply();
    d.finish(&stt, ResultPart::Transcript("first".into(), None));
    let (count, Work::Count(p)) = d.job() else {
        panic!()
    };
    d.send(update(json!({"tools":p.tools,"tool_choice":p.tool_choice})));
    created(&d.finish(&count, ResultPart::Count(Some(30))));
}

#[test]
fn an_audio_update_waits_for_detector_scores_before_changing_the_input() {
    for rate in [16000, 24000] {
        let (d, first) = pending_automatic_reply();
        d.append(vec![2; WINDOW * 2]);
        let (vad, _) = check(&d, VAD.1);
        d.send(update(json!({"tools":[],"tool_choice":"none",
            "audio":{"input":{"format":{"rate":rate},"transcription":{"language":"fr"}}}})));
        d.finish(&first, ResultPart::Transcript("first".into(), None));
        d.idle();
        let events = d.finish(&vad, ResultPart::Scores(vec![0; STATE_BYTES], vec![1., 0.]));
        committed(&events);
        updated(&d.count(12));
        let (_, p) = d.generate();
        assert!(p.tools.is_empty());
        let (_, Work::Recognize(pcm, hint)) = d.job() else {
            panic!()
        };
        assert_eq!(pcm, [2; WINDOW * 2]);
        assert_eq!(hint.as_deref(), Some("en"));
    }
}

#[test]
fn later_audio_cannot_hide_withdrawn_tools_from_an_automatic_reply() {
    for (speech, captured) in [(false, false), (true, false), (true, true)] {
        let (d, stt) = pending_automatic_reply();
        d.append(vec![0; WINDOW * 2]);
        let (pending, _) = check(&d, VAD.1);
        let scores =
            || ResultPart::Scores(vec![0; STATE_BYTES], vec![if speech { 1. } else { 0. }, 0.]);
        if captured {
            committed(&d.finish(&pending, scores()));
            d.send(record("after the second turn"));
        }
        d.send(update(json!({"tools":[],"tool_choice":"none",
            "audio":{"input":{"transcription":{"language":"fr"}}}})));
        d.finish(&stt, ResultPart::Transcript("next".into(), None));
        if !captured {
            d.finish(&pending, scores());
        }
        updated(&d.count(13));
        let (_, p) = d.generate();
        assert!(p.tools.is_empty());
        assert_eq!(p.tool_choice, "none");
        assert_eq!(contents(&p), ["next"]);
        if speech {
            let (_, Work::Recognize(_, hint)) = d.job() else {
                panic!()
            };
            assert_eq!(hint.as_deref(), Some("en"));
        }
        d.idle();
    }
}

#[test]
fn an_update_changes_the_offers_but_preserves_prior_manual_commits() {
    for manual in [false, true] {
        let (d, first) = pending_automatic_reply();
        if manual {
            d.send(update(json!({"audio":{"input":{"turn_detection":null}}})));
        }
        d.append(vec![7; WINDOW * 2]);
        if !manual {
            check(&d, VAD.1);
        }
        d.send(Command::Commit { after: None });
        d.send(update(json!({"tools":[],"tool_choice":"none",
            "audio":{"input":{"format":{"rate":24000},"transcription":{"language":"fr"}}}})));
        d.finish(&first, ResultPart::Transcript("first".into(), None));
        updated(&d.count(10));
        let (_, p) = d.generate();
        assert_eq!(contents(&p), ["first"]);
        assert!(p.tools.is_empty());
        let (_, Work::Recognize(pcm, hint)) = d.job() else {
            panic!()
        };
        assert_eq!(pcm, [7; WINDOW * 2]);
        assert_eq!(hint.as_deref(), Some("en"));
    }
}

#[test]
fn a_broken_capture_refuses_replies_on_both_sides_of_the_wire_error() {
    for kind in [InvalidInput::Append, InvalidInput::Commit] {
        let (d, first) = pending_automatic_reply();
        d.cancel();
        d.finish(&first, ResultPart::Transcript("first".into(), None));
        d.append(vec![1; WINDOW]);
        let (vad, _) = check(&d, VAD.1);
        d.send(record("earlier"));
        d.append(vec![2; WINDOW]);
        d.submit("before", reply(json!({})));
        d.session
            .send(
                Some("bad".into()),
                Command::Invalid {
                    field: "audio".into(),
                    input: kind,
                },
            )
            .unwrap();
        assert!(vad.cancelled());
        let mut events = d.submit("after", reply(json!({})));
        events.extend(d.count(12));
        for id in ["before", "bad", "after"] {
            assert!(
                events
                    .iter()
                    .any(|e| matches!(e.kind, Output::Refused { .. })
                        && e.request.as_deref() == Some(id))
            );
        }
        d.idle();
    }
}

#[test]
fn manual_control_owns_the_samples_buffered_behind_a_format_change() {
    for action in ["clear", "commit", "append"] {
        let models = Selection::resolve([STT, VAD, ("llm", "Qwen3.5-4B-Q4_K_M")]).unwrap();
        let d = Driver::new(models);
        d.send(update(json!({"tools":[{"type":"function","name":"move"}],
            "tool_choice":"required","audio":{"input":{"format":{"rate":16000}}}})));
        d.append(vec![7; WINDOW * 2]);
        d.send(match action {
            "clear" => Command::Clear,
            "commit" => Command::Commit { after: None },
            _ => Command::Invalid {
                field: "audio".into(),
                input: InvalidInput::Append,
            },
        });
        let events = d.count(18);
        updated(&events);
        match action {
            "commit" => {
                committed(&events);
                let (job, Work::Recognize(pcm, _)) = d.job() else {
                    panic!()
                };
                assert_eq!(pcm, [7; WINDOW * 2]);
                d.finish(&job, ResultPart::Transcript("manual".into(), None));
            }
            "clear" => {
                cleared(&events);
            }
            _ => {
                error(&events);
            }
        }
        d.idle();
    }
}

#[test]
fn only_an_automatic_reply_yields_to_withdrawn_tools_during_its_count() {
    for (automatic, queued) in [(false, false), (true, false), (true, true)] {
        let (d, first) = pending_automatic_reply();
        if !automatic {
            d.cancel();
        }
        d.finish(&first, ResultPart::Transcript("first".into(), None));
        if !automatic {
            d.send(reply(json!({})));
        }
        let (old, Work::Count(p)) = d.job() else {
            panic!()
        };
        assert_eq!(p.tool_choice, "required");
        if queued {
            d.submit("another", reply(json!({})));
        }
        d.send(update(json!({"tools":[],"tool_choice":"none"})));
        assert_eq!(old.cancelled(), automatic);
        if automatic {
            assert!(d.finish(&old, ResultPart::Count(Some(15))).is_empty());
            updated(&d.count(10));
            let events = d.count(12);
            created(&events);
            if queued {
                assert_eq!(events.last().unwrap().request.as_deref(), Some("another"));
                assert_eq!(error(&events).0, "conversation_already_has_active_response");
            }
            let (_, Work::Generate(p)) = d.job() else {
                panic!()
            };
            assert!(p.tools.is_empty());
        } else {
            created(&d.finish(&old, ResultPart::Count(Some(15))));
            let (_, Work::Generate(p)) = d.job() else {
                panic!()
            };
            assert_eq!(p.tool_choice, "required");
        }
    }
}

#[test]
fn a_wire_refusal_does_not_hide_an_offer_withdrawal() {
    let (d, first) = pending_automatic_reply();
    d.session
        .send(
            None,
            Command::Invalid {
                field: "audio".into(),
                input: InvalidInput::Append,
            },
        )
        .unwrap();
    d.send(update(json!({"tools":[],"tool_choice":"none"})));
    d.finish(&first, ResultPart::Transcript("first".into(), None));
    updated(&d.count(10));
    let (_, p) = d.generate();
    assert!(p.tools.is_empty());
    assert_eq!(contents(&p), ["first"]);
}

#[test]
fn an_automatic_recount_keeps_each_explicit_requests_defaults() {
    let (d, stt) = pending_automatic_reply();
    d.finish(&stt, ResultPart::Transcript("first".into(), None));
    let (old, Work::Count(_)) = d.job() else {
        panic!()
    };
    d.send(reply(json!({"user_text":"second"})));
    d.send(update(
        json!({"tools":[],"tool_choice":"none","instructions":"middle",
        "context_budget":{"total_tokens":512},"max_output_tokens":32}),
    ));
    d.send(record("third"));
    d.send(reply(json!({})));
    d.send(update(
        json!({"tools":[{"type":"function","name":"scan"}],"tool_choice":"auto",
        "instructions":"last","context_budget":{"total_tokens":1024}}),
    ));
    assert!(old.cancelled());
    updated(&d.count(10));
    updated(&d.count(10));
    let (auto, p) = d.generate();
    assert_eq!(contents(&p), ["last", "first"]);
    assert_eq!(p.tools[0]["name"], "scan");
    d.finish(&auto, ResultPart::Failed);
    let (second, p) = d.generate();
    assert_eq!(contents(&p), ["first", "second"]);
    assert_eq!(p.tools[0]["name"], "move");
    assert_eq!(p.tool_choice, "required");
    d.finish(&second, ResultPart::Failed);
    let (record, Work::Count(p)) = d.job() else {
        panic!()
    };
    assert_eq!(p.context_tokens, 512);
    assert_eq!(contents(&p), ["middle", "first", "second", "third"]);
    recorded(&d.finish(&record, ResultPart::Count(Some(10))));
    let (_, p) = d.generate();
    assert!(p.tools.is_empty());
    assert_eq!(p.tool_choice, "none");
    assert_eq!(p.context_tokens, 512);
    assert_eq!(p.max_tokens, 32);
}

#[test]
fn an_automatic_recount_keeps_earlier_clips_and_manual_replies_on_their_settings() {
    for clip in [true, false] {
        let (d, stt) = pending_automatic_reply();
        d.finish(&stt, ResultPart::Transcript("first".into(), None));
        let (_, Work::Count(_)) = d.job() else {
            panic!()
        };
        let pcm = vec![5; WINDOW * 2];
        if clip {
            d.send(Command::Transcribe(pcm.clone()));
        } else {
            d.append(pcm.clone());
            check(&d, VAD.1);
            d.send(Command::Commit { after: None });
            d.send(reply(json!({})));
        }
        d.send(update(json!({"tools":[],"tool_choice":"none",
            "audio":{"input":{"format":{"rate":24000},"transcription":{"language":"fr"}}}})));
        updated(&d.count(10));
        let (auto, p) = d.generate();
        assert!(p.tools.is_empty());
        let (next, Work::Recognize(samples, hint)) = d.job() else {
            panic!()
        };
        assert_eq!(hint.as_deref(), Some("en"));
        assert_eq!(samples, pcm);
        d.finish(&next, ResultPart::Transcript("second".into(), None));
        d.finish(&auto, ResultPart::Failed);
        if !clip {
            let (_, p) = d.generate();
            assert_eq!(contents(&p), ["first", "second"]);
            assert_eq!(p.tool_choice, "required");
        }
        d.idle();
    }
}

#[test]
fn queued_speech_and_text_preserve_their_truncation_policy() {
    for manual in [false, true] {
        let (d, stt) = pending_automatic_reply();
        d.finish(&stt, ResultPart::Transcript("first".into(), None));
        let (_, Work::Count(_)) = d.job() else {
            panic!()
        };
        if manual {
            d.append(vec![2; WINDOW * 2]);
            check(&d, VAD.1);
            d.send(Command::Commit { after: None });
        } else {
            d.send(reply(
                json!({"user_text":"second","tools":[],"tool_choice":"none"}),
            ));
        }
        d.send(update(
            json!({"tools":[],"tool_choice":"none","truncation":"disabled"}),
        ));
        updated(&d.count(10));
        let (job, _) = d.generate();
        d.finish(
            &job,
            ResultPart::Text("a".repeat(crate::generation::MAX_PROMPT - 1200)),
        );
        done(
            &d.finish(&job, ResultPart::Finished(Finish::Stop)),
            Status::Completed,
        );
        let words = "b".repeat(2048);
        let events = if manual {
            let (next, Work::Recognize(..)) = d.job() else {
                panic!()
            };
            let events = d.finish(&next, ResultPart::Transcript(words, None));
            transcript(&events);
            events
        } else {
            let (next, _) = d.generate();
            d.finish(&next, ResultPart::Text(words));
            let events = d.finish(&next, ResultPart::Finished(Finish::Stop));
            done(&events, Status::Completed);
            events
        };
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e.kind, Output::Deleted { .. }))
                .count(),
            2
        );
    }
}

#[test]
fn a_stale_commit_cannot_block_an_earlier_automatic_reply_on_recount() {
    let (d, stt) = pending_automatic_reply();
    d.append(vec![7; WINDOW * 2]);
    let (vad, _) = check(&d, VAD.1);
    let after = Some(d.session.position());
    assert!(d.send(Command::Commit { after }).is_empty());
    assert!(vad.cancelled());
    d.send(update(json!({"tools":[],"tool_choice":"none",
        "audio":{"input":{"transcription":{"language":"fr"}}}})));
    let events = d.finish(&stt, ResultPart::Transcript("first".into(), None));
    assert_eq!(error(&events), ("stale_position", "after"));
    updated(&d.count(10));
    let (_, prompt) = d.generate();
    assert_eq!(contents(&prompt), ["first"]);
    assert!(prompt.tools.is_empty());
}

#[test]
fn withdrawing_tools_does_not_let_a_later_delete_discard_a_guarded_clip() {
    let (d, first) = pending_automatic_reply();
    let item_id = transcript(&d.finish(&first, ResultPart::Transcript("first".into(), None)));
    let (old, _) = d.job();
    d.append(vec![7; WINDOW * 2]);
    check(&d, VAD.1);
    d.send(Command::Commit {
        after: Some(d.session.position()),
    });
    d.send(Command::Delete {
        item_id,
        after: None,
    });
    assert!(
        d.send(update(json!({"tools":[],"tool_choice":"none"})))
            .is_empty()
    );
    assert!(old.cancelled());
    updated(&d.count(10));
    committed(&d.count(20));
}

#[test]
fn a_queued_manual_capture_charges_both_the_commit_and_the_samples() {
    let (d, first) = pending_automatic_reply();
    d.finish(&first, ResultPart::Transcript("first".into(), None));
    let (old, _) = d.job();
    d.append(vec![7; WINDOW * 2]);
    check(&d, VAD.1);
    let bytes = MAX_QUEUED_BYTES / 2;
    d.session
        .send_sized(
            Some("x".repeat(bytes - 64)),
            Command::Commit { after: None },
            bytes,
        )
        .unwrap();

    let check_room = |remaining| {
        assert!(d.session.can_queue(remaining));
        assert!(!d.session.can_queue(remaining + 1));
    };
    check_room(MAX_QUEUED_BYTES - bytes);

    // A format change takes the samples before the earlier automatic reply runs.
    let events = d.send(update(json!({"tools":[],"tool_choice":"none",
        "audio":{"input":{"format":{"rate":24000}}}})));
    committed(&events);
    assert!(old.cancelled());
    let remaining = MAX_QUEUED_BYTES - bytes - WINDOW * 2 * size_of::<i16>();
    check_room(remaining);
    updated(&d.count(10));
    d.generate();
    let (next, Work::Recognize(..)) = d.job() else {
        panic!()
    };
    check_room(remaining);
    transcript(&d.finish(&next, ResultPart::Transcript("second".into(), None)));
    check_room(MAX_QUEUED_BYTES);
}
