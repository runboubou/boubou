//! Order capture boundaries and session edits while model work is pending.
use super::*;

fn pending_automatic_reply() -> (Driver, Job) {
    let models = Selection::resolve([STT, VAD, ("llm", "Qwen3.5-4B-Q4_K_M")]).unwrap();
    let d = Driver::new(Mode::Public, models);
    d.update(
        json!({"tools":[{"type":"function","name":"move"}],"tool_choice":"required",
        "audio":{"input":{"format":{"rate":16000},"transcription":{"language":"en"},
        "turn_detection":{"silence_duration_ms":32,"interrupt_response":false}}}}),
    );
    d.session.append(vec![1; WINDOW * 2]).unwrap();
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
    let d = Driver::new(Mode::Public, Selection::resolve([STT, VAD]).unwrap());
    d.update(json!({"audio":{"input":{"format":{"rate":16000},"turn_detection":{"silence_duration_ms":32}}}}));
    d.session.append(vec![1; WINDOW]).unwrap();
    let (vad, _) = check(&d, VAD.1);
    let start = d.finish(&vad, ResultPart::Scores(vec![0; STATE_BYTES], vec![1.]));
    let id = &find(&start, "input_audio_buffer.speech_started")["item_id"];
    d.session
        .reject_input(json!({"type":"input_audio_buffer.append"}), "audio".into())
        .unwrap();
    let rejected = d.take();
    find(&rejected, "error");
    d.session
        .append([[2; WINDOW * 2], [3; WINDOW * 2]].concat())
        .unwrap();
    let (vad, _) = check(&d, VAD.1);
    let events = d.finish(
        &vad,
        ResultPart::Scores(vec![0; STATE_BYTES], vec![1., 0., 1., 0.]),
    );
    assert_eq!(
        &find(&rejected, "input_audio_buffer.speech_stopped")["item_id"],
        id
    );
    let committed = &find(&events, "input_audio_buffer.committed")["item_id"];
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
    d.finish(&first, ResultPart::Transcript("first".into()));
    d.update(json!({"audio":{"input":{"turn_detection":{"create_response":false}}}}));
    d.session.append(vec![2; WINDOW * 2]).unwrap();
    let (vad, _) = check(&d, VAD.1);
    d.send(json!({"type":"response.create"}));
    d.session
        .reject_input(json!({"type":"input_audio_buffer.append"}), "audio".into())
        .unwrap();
    let events = d.finish(&vad, ResultPart::Scores(vec![0; STATE_BYTES], vec![1., 0.]));
    find(&events, "input_audio_buffer.committed");
    let (stt, Work::Recognize(pcm, _)) = d.job() else {
        panic!()
    };
    assert_eq!(pcm, [2; WINDOW * 2]);
    d.finish(&stt, ResultPart::Transcript("second".into()));
    let (_, p) = d.generate();
    assert_eq!(contents(&p), ["first", "second"]);
}

#[test]
fn an_automatic_recount_applies_the_delete_before_the_new_budget_and_offers() {
    let (d, stt) = pending_automatic_reply();
    let id = find(
        &d.finish(&stt, ResultPart::Transcript("first".into())),
        "conversation.item.input_audio_transcription.completed",
    )["item_id"]
        .clone();
    let (_, Work::Count(_)) = d.job() else {
        panic!()
    };
    d.send(json!({"type":"conversation.item.delete","item_id":id}));
    let events = d.send(
        json!({"type":"session.update","session":{"tools":[],"tool_choice":"none",
        "context_budget":{"total_tokens":512},"max_output_tokens":64}}),
    );
    find(&events, "conversation.item.deleted");
    let (job, Work::Count(p)) = d.job() else {
        panic!()
    };
    assert!(contents(&p).is_empty());
    find(
        &d.finish(&job, ResultPart::Count(Some(20))),
        "session.updated",
    );
    let (_, p) = d.generate();
    assert!(p.tools.is_empty());
    assert!(contents(&p).is_empty());
}

#[test]
fn a_tool_update_respects_deletes_without_pulling_the_next_utterance_forward() {
    for delete_next in [false, true] {
        let (d, first) = pending_automatic_reply();
        d.session.append(vec![2; WINDOW * 2]).unwrap();
        let (vad, _) = check(&d, VAD.1);
        let committed = d.finish(&vad, ResultPart::Scores(vec![0; STATE_BYTES], vec![1., 0.]));
        let next = &find(&committed, "input_audio_buffer.committed")["item_id"];
        let recognized = d.finish(&first, ResultPart::Transcript("first".into()));
        let current = &find(
            &recognized,
            "conversation.item.input_audio_transcription.completed",
        )["item_id"];
        let (old, Work::Count(_)) = d.job() else {
            panic!()
        };
        let id = if delete_next { next } else { current };
        d.send(json!({"type":"conversation.item.delete","item_id":id}));
        let events = d.send(
            json!({"type":"session.update","session":{"tools":[],"tool_choice":"none",
            "context_budget":{"total_tokens":512},"max_output_tokens":64}}),
        );
        assert!(old.load(Ordering::Acquire));
        if delete_next {
            assert!(events.is_empty());
        } else {
            assert_eq!(
                &find(&events, "conversation.item.deleted")["item_id"],
                current
            );
        }
        let (count, Work::Count(p)) = d.job() else {
            panic!()
        };
        assert_eq!(contents(&p).contains(&"first"), delete_next);
        find(
            &d.finish(&count, ResultPart::Count(Some(20))),
            "session.updated",
        );
        let (_, p) = d.generate();
        assert!(p.tools.is_empty());
        assert_eq!(contents(&p).contains(&"first"), delete_next);
        let (second, Work::Recognize(..)) = d.job() else {
            panic!()
        };
        d.finish(&second, ResultPart::Transcript("second".into()));
        let events = d.cancel();
        if delete_next {
            assert_eq!(&find(&events, "conversation.item.deleted")["item_id"], next);
        }
    }
}

#[test]
fn a_later_delete_does_not_jump_a_queued_explicit_request() {
    let (d, stt) = pending_automatic_reply();
    let recognized = d.finish(&stt, ResultPart::Transcript("first".into()));
    let id = &find(
        &recognized,
        "conversation.item.input_audio_transcription.completed",
    )["item_id"];
    let (old, Work::Count(_)) = d.job() else {
        panic!()
    };
    d.send(json!({"type":"response.create","event_id":"other"}));
    d.send(json!({"type":"conversation.item.delete","item_id":id}));
    assert!(
        d.send(json!({"type":"session.update","session":{"tools":[],"tool_choice":"none"}}))
            .is_empty()
    );
    assert!(old.load(Ordering::Acquire));
    find(&d.count(15), "session.updated");
    let (_, prompt) = d.generate();
    assert_eq!(contents(&prompt), ["first"]);
    assert!(prompt.tools.is_empty());
    assert_eq!(
        &find(&d.cancel(), "conversation.item.deleted")["item_id"],
        id
    );
}

#[test]
fn resending_unchanged_offers_does_not_restart_an_automatic_count() {
    let (d, stt) = pending_automatic_reply();
    d.finish(&stt, ResultPart::Transcript("first".into()));
    let (count, Work::Count(p)) = d.job() else {
        panic!()
    };
    d.send(
        json!({"type":"session.update","session":{"tools":p.tools,"tool_choice":p.tool_choice}}),
    );
    find(
        &d.finish(&count, ResultPart::Count(Some(30))),
        "response.created",
    );
}

#[test]
fn an_audio_update_waits_for_detector_scores_before_changing_the_input() {
    for rate in [16000, 24000] {
        let (d, first) = pending_automatic_reply();
        d.session.append(vec![2; WINDOW * 2]).unwrap();
        let (vad, _) = check(&d, VAD.1);
        d.send(
            json!({"type":"session.update","session":{"tools":[],"tool_choice":"none",
            "audio":{"input":{"format":{"rate":rate},"transcription":{"language":"fr"}}}}}),
        );
        d.finish(&first, ResultPart::Transcript("first".into()));
        d.idle();
        let events = d.finish(&vad, ResultPart::Scores(vec![0; STATE_BYTES], vec![1., 0.]));
        find(&events, "input_audio_buffer.committed");
        find(&d.count(12), "session.updated");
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
    for (speech, committed) in [(false, false), (true, false), (true, true)] {
        let (d, stt) = pending_automatic_reply();
        d.session.append(vec![0; WINDOW * 2]).unwrap();
        let (pending, _) = check(&d, VAD.1);
        let scores =
            || ResultPart::Scores(vec![0; STATE_BYTES], vec![if speech { 1. } else { 0. }, 0.]);
        if committed {
            find(
                &d.finish(&pending, scores()),
                "input_audio_buffer.committed",
            );
            d.send(user("after the second turn"));
        }
        d.send(
            json!({"type":"session.update","session":{"tools":[],"tool_choice":"none",
            "audio":{"input":{"transcription":{"language":"fr"}}}}}),
        );
        d.finish(&stt, ResultPart::Transcript("next".into()));
        if !committed {
            d.finish(&pending, scores());
        }
        find(&d.count(13), "session.updated");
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
            d.send(json!({"type":"session.update","session":{"audio":{"input":{"turn_detection":null}}}}));
        }
        d.session.append(vec![7; WINDOW * 2]).unwrap();
        if !manual {
            check(&d, VAD.1);
        }
        d.send(json!({"type":"input_audio_buffer.commit"}));
        d.send(
            json!({"type":"session.update","session":{"tools":[],"tool_choice":"none",
            "audio":{"input":{"format":{"rate":24000},"transcription":{"language":"fr"}}}}}),
        );
        d.finish(&first, ResultPart::Transcript("first".into()));
        find(&d.count(10), "session.updated");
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
    for kind in ["input_audio_buffer.append", "input_audio_buffer.commit"] {
        let (d, first) = pending_automatic_reply();
        d.cancel();
        d.finish(&first, ResultPart::Transcript("first".into()));
        d.session.append(vec![1; WINDOW]).unwrap();
        let (vad, _) = check(&d, VAD.1);
        d.send(user("earlier"));
        d.session.append(vec![2; WINDOW]).unwrap();
        d.send(json!({"type":"response.create","event_id":"before"}));
        d.session
            .reject_input(json!({"type":kind,"event_id":"bad"}), "audio".into())
            .unwrap();
        assert!(vad.load(Ordering::Acquire));
        let mut events = d.send(json!({"type":"response.create","event_id":"after"}));
        events.extend(d.count(12));
        for id in ["before", "bad", "after"] {
            assert!(events.iter().any(|e| e.event["error"]["event_id"] == id));
        }
        d.idle();
    }
}

#[test]
fn manual_control_owns_the_samples_buffered_behind_a_format_change() {
    for action in ["clear", "commit", "append"] {
        let models = Selection::resolve([STT, VAD, ("llm", "Qwen3.5-4B-Q4_K_M")]).unwrap();
        let d = Driver::new(Mode::Public, models);
        d.send(
            json!({"type":"session.update","session":{"tools":[{"type":"function","name":"move"}],
            "tool_choice":"required","audio":{"input":{"format":{"rate":16000}}}}}),
        );
        d.session.append(vec![7; WINDOW * 2]).unwrap();
        let event = json!({"type":format!("input_audio_buffer.{action}")});
        if action == "append" {
            d.session.reject_input(event, "audio".into()).unwrap();
        } else {
            d.send(event);
        }
        let events = d.count(18);
        find(&events, "session.updated");
        match action {
            "commit" => {
                find(&events, "input_audio_buffer.committed");
                let (job, Work::Recognize(pcm, _)) = d.job() else {
                    panic!()
                };
                assert_eq!(pcm, [7; WINDOW * 2]);
                d.finish(&job, ResultPart::Transcript("manual".into()));
            }
            "clear" => {
                find(&events, "input_audio_buffer.cleared");
            }
            _ => {
                find(&events, "error");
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
        d.finish(&first, ResultPart::Transcript("first".into()));
        if !automatic {
            d.send(json!({"type":"response.create"}));
        }
        let (old, Work::Count(p)) = d.job() else {
            panic!()
        };
        assert_eq!(p.tool_choice, "required");
        if queued {
            d.send(json!({"type":"response.create","event_id":"another"}));
        }
        d.send(json!({"type":"session.update","session":{"tools":[],"tool_choice":"none"}}));
        assert_eq!(old.load(Ordering::Acquire), automatic);
        if automatic {
            assert!(d.finish(&old, ResultPart::Count(Some(15))).is_empty());
            find(&d.count(10), "session.updated");
            let events = d.count(12);
            find(&events, "response.created");
            if queued {
                let error = &find(&events, "error")["error"];
                assert_eq!(error["event_id"], "another");
                assert_eq!(error["code"], "conversation_already_has_active_response");
            }
            let (_, Work::Generate(p)) = d.job() else {
                panic!()
            };
            assert!(p.tools.is_empty());
        } else {
            find(
                &d.finish(&old, ResultPart::Count(Some(15))),
                "response.created",
            );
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
        .reject_input(json!({"type":"input_audio_buffer.append"}), "audio".into())
        .unwrap();
    d.send(json!({"type":"session.update","session":{"tools":[],"tool_choice":"none"}}));
    d.finish(&first, ResultPart::Transcript("first".into()));
    find(&d.count(10), "session.updated");
    let (_, p) = d.generate();
    assert!(p.tools.is_empty());
    assert_eq!(contents(&p), ["first"]);
}
