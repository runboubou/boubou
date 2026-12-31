//! Preserve input order and recover detection after a refused capture.
use super::*;

fn voice_chat(interrupt_response: bool) -> Driver {
    let d = Driver::new(Selection::resolve([STT, VAD, ("llm", "Qwen3.5-4B-Q4_K_M")]).unwrap());
    d.update(json!({"audio":{"input":{"format":{"rate":16000},"turn_detection":{
        "silence_duration_ms":32,"create_response":false,"interrupt_response":interrupt_response}}}}));
    d
}

fn refusal_for(events: &[Event], request: &str) -> &'static str {
    events
        .iter()
        .find_map(|e| match e.kind {
            Output::Refused { code, .. } if e.request.as_deref() == Some(request) => Some(code),
            _ => None,
        })
        .expect("expected a refusal for this request")
}

#[test]
fn refusing_audio_cannot_redirect_a_reply_waiting_for_detection() {
    for failure in ["append", "commit", "clear", "partial"] {
        let d = voice_chat(false);
        let old = d.insert("old");
        let short = matches!(failure, "append" | "commit");
        d.append(vec![1; if short { WINDOW } else { WINDOW * 2 }]);
        let (vad, _) = check(&d, VAD.1);
        d.submit("waiting", reply(json!({})));
        if failure == "commit" {
            for _ in 0..2 {
                d.session
                    .send_sized(None, Command::Retrieve(old.clone()), MAX_QUEUED_BYTES / 2)
                    .unwrap();
            }
            d.session
                .send_sized(Some("full".into()), Command::Commit { after: None }, 64)
                .unwrap();
        } else {
            for _ in 0..62 {
                d.send(Command::Retrieve(old.clone()));
            }
            d.session
                .send(Some("full".into()), Command::Append(vec![2; WINDOW]))
                .unwrap();
        }
        let events = match failure {
            "clear" => d.send(Command::Clear),
            "partial" => d.finish(&vad, ResultPart::Scores(vec![0; STATE_BYTES], vec![1., 1.])),
            _ => d.take(),
        };
        assert_eq!(refusal_for(&events, "full"), "input_too_long");
        assert_eq!(
            refusal_for(&events, "waiting"),
            "input_audio_transcription_failed",
            "{failure}"
        );
        if failure == "partial" {
            started(&events);
            stopped(&events);
        } else {
            assert!(vad.cancelled());
        }
        d.idle();
    }
}

#[test]
fn a_waiting_reply_cannot_use_silence_to_get_past_a_wire_failure() {
    for input in [None, Some(InvalidInput::Append), Some(InvalidInput::Commit)] {
        let d = voice_chat(false);
        d.insert("old");
        d.append(vec![0; 2 * WINDOW]);
        let (vad, _) = check(&d, VAD.1);
        d.submit("waiting", reply(json!({})));
        let damaged = input.is_some();
        if let Some(input) = input {
            d.submit(
                "bad",
                Command::Invalid {
                    field: "audio".into(),
                    input,
                },
            );
        }
        let events = d.finish(&vad, ResultPart::Scores(vec![0; STATE_BYTES], vec![0., 0.]));
        if damaged {
            assert_eq!(
                refusal_for(&events, "waiting"),
                "input_audio_transcription_failed"
            );
            d.idle();
        } else {
            let (_, prompt) = d.generate();
            assert_eq!(contents(&prompt), ["old"]);
        }
    }
}

#[test]
fn a_bad_chunk_cannot_block_clear_or_barge_in_behind_conversation_edits() {
    for full in [true, false] {
        for clear in [true, false] {
            let d = voice_chat(true);
            let (reply, _) = d.begin(json!({"user_text":"first"}));
            d.append(vec![0; WINDOW * 2]);
            let (vad, _) = check(&d, VAD.1);
            let edits = if full { 63 } else { 1 };
            for _ in 0..edits {
                d.send(record("queued"));
            }
            let mut events = if full {
                d.send(Command::Append(vec![2; WINDOW]))
            } else {
                d.send(Command::Invalid {
                    field: "audio".into(),
                    input: InvalidInput::Append,
                })
            };
            if clear {
                let cleared_events = d.send(Command::Clear);
                cleared(&cleared_events);
                assert!(vad.cancelled());
                events.extend(cleared_events);
            } else {
                events
                    .extend(d.finish(&vad, ResultPart::Scores(vec![0; STATE_BYTES], vec![0., 0.])));
            }
            assert_eq!(
                error(&events).0,
                if full {
                    "input_too_long"
                } else {
                    "invalid_request"
                }
            );
            d.append(vec![1; WINDOW * 2]);
            let (next, _) = check(&d, VAD.1);
            let events = d.finish(
                &next,
                ResultPart::Scores(vec![0; STATE_BYTES], vec![0., 1.]),
            );
            started(&events);
            assert!(reply.cancelled());
        }
    }
}

#[test]
fn clearing_the_remaining_window_keeps_the_turn_completed_in_the_first_batch() {
    let d = voice_chat(false);
    d.append(vec![1; 9 * WINDOW]);
    let (first, _) = check(&d, VAD.1);
    d.submit("waiting", reply(json!({})));
    d.send(Command::Invalid {
        field: "audio".into(),
        input: InvalidInput::Append,
    });
    let mut scores = vec![0.; 8];
    scores[0] = 1.;
    committed(&d.finish(&first, ResultPart::Scores(vec![0; STATE_BYTES], scores)));
    let (last, _) = check(&d, VAD.1);
    let (stt, Work::Recognize(..)) = d.job() else {
        panic!()
    };
    transcript(&d.finish(&stt, ResultPart::Transcript("kept".into(), None)));
    let events = d.send(Command::Clear);
    cleared(&events);
    assert!(last.cancelled());
    assert!(!events.iter().any(
        |e| e.request.as_deref() == Some("waiting") && matches!(e.kind, Output::Refused { .. })
    ));
    let (_, prompt) = d.generate();
    assert_eq!(contents(&prompt), ["kept"]);
}

#[test]
fn a_refused_append_preserves_a_complete_turn_that_still_fits() {
    let d = voice_chat(false);
    let old = d.insert("old");
    d.append(vec![2; WINDOW * 2]);
    let (vad, _) = check(&d, VAD.1);
    // Two slots left, with byte room only for the existing turn.
    for _ in 0..59 {
        d.send(Command::Retrieve(old.clone()));
    }
    for _ in 0..2 {
        d.session
            .send_sized(
                None,
                Command::Retrieve(old.clone()),
                MAX_QUEUED_BYTES / 2 - 2 * WINDOW,
            )
            .unwrap();
    }
    d.append(vec![3; WINDOW * 3]);
    let events = d.finish(&vad, ResultPart::Scores(vec![0; STATE_BYTES], vec![1., 0.]));
    assert_eq!(error(&events), ("input_too_long", "request"));
    committed(&events);
    let (_, Work::Recognize(pcm, _)) = d.job() else {
        panic!()
    };
    assert_eq!(pcm, [2; WINDOW * 2]);
}

#[test]
fn a_stale_commit_cannot_redirect_a_reply_behind_queued_audio() {
    for manual in [false, true] {
        for read_update in [false, true] {
            let d = Driver::new(all());
            let stale = d.session.position();
            d.insert("old");
            let mut settings =
                json!({"instructions":"new","audio":{"input":{"format":{"rate":16000}}}});
            if manual {
                settings["audio"]["input"]["turn_detection"] = Value::Null;
            }
            d.send(update(settings));
            let (count, _) = d.job();
            d.append(vec![1; WINDOW * 2]);
            d.submit("waiting", reply(json!({})));
            count.send(ResultPart::Count(Some(12)));
            if read_update {
                // Settings have changed, but the queued samples have not been read.
                updated(&[d.session.read().unwrap().unwrap()]);
            }
            let events = d.send(Command::Commit { after: Some(stale) });
            if !read_update {
                updated(&events);
            }
            let (_, prompt) = if manual {
                // Manual samples cannot supply a question before their commit.
                assert_eq!(error(&events), ("stale_position", "after"));
                d.generate()
            } else {
                assert_eq!(
                    refusal_for(&events, "waiting"),
                    "input_audio_transcription_failed"
                );
                d.idle();
                d.continuation()
            };
            assert_eq!(contents(&prompt), ["new", "old"]);
        }
    }
}

#[test]
fn repeated_refusals_during_detection_share_one_failure() {
    let stale_record = || Command::Record {
        item: Item::try_from(user("new")).unwrap(),
        after: Some("stale".into()),
    };
    for silence in [false, true] {
        let d = voice_chat(false);
        d.submit("clip", Command::Transcribe(vec![1; WINDOW]));
        let (clip, _) = d.job();
        for attempt in 0..100 {
            d.send(stale_record());
            d.append(vec![2; WINDOW]);
            let (vad, _) = check(&d, VAD.1);
            if attempt == 0 {
                d.submit("waiting", reply(json!({})));
            }
            d.send(stale_record());
            if silence {
                d.finish(&vad, ResultPart::Scores(vec![0; STATE_BYTES], vec![0.]));
            } else {
                d.send(Command::Commit {
                    after: Some("stale".into()),
                });
                assert!(vad.cancelled());
            }
        }
        assert!(d.session.can_queue(1));
        assert!(!clip.cancelled());
        let events = d.finish(&clip, ResultPart::Transcript("kept".into(), None));
        transcript(&events);
        assert_eq!(
            refusal_for(&events, "waiting"),
            if silence {
                "invalid_conversation_item"
            } else {
                "input_audio_transcription_failed"
            }
        );
        d.append(vec![3; WINDOW]);
        check(&d, VAD.1);
    }
}

#[test]
fn merging_rejected_clips_preserves_the_speech_stop_and_final_buffer_state() {
    for append_first in [true, false] {
        let d = voice_chat(false);
        let id = started(&hear(&d, &[1; WINDOW], &[1.])).0;
        // Hold an input reset and leave too little room for a new chunk.
        let reset = update(json!({"instructions":"new","audio":{"input":{"turn_detection":null}}}));
        d.session
            .send_sized(None, reset, MAX_QUEUED_BYTES - WINDOW)
            .unwrap();
        let (count, _) = d.job();
        for i in 0..100 {
            assert!(d.send(reply(json!({}))).is_empty());
            let stale = Command::Commit {
                after: Some("stale".into()),
            };
            let (command, code) = if (i % 2 == 0) == append_first {
                (Command::Append(vec![2; WINDOW]), "input_too_long")
            } else {
                (stale, "stale_position")
            };
            assert_eq!(error(&d.send(command)).0, code);
            assert_eq!(error(&d.cancel()).0, "response_cancelled");
        }
        d.session.reject_user_input();
        let events = d.finish(&count, ResultPart::Failed);
        let stops = events
            .iter()
            .filter(|e| matches!(&e.kind, Output::Stopped{item_id,..} if item_id == &id));
        assert_eq!(stops.count(), usize::from(append_first));
        assert_eq!(
            error(&d.send(reply(json!({})))),
            ("invalid_conversation_item", "input")
        );
        let expected = if append_first {
            "input_audio_buffer_commit_empty"
        } else {
            "invalid_request"
        };
        assert_eq!(error(&d.send(Command::Commit { after: None })).0, expected);
    }
}

#[test]
fn applying_edits_ahead_of_an_automatic_reply_releases_queue_slots() {
    let d = voice_chat(false);
    d.update(json!({"audio":{"input":{"turn_detection":{"create_response":true}}}}));
    let (running, _) = d.begin(json!({"user_text":"first"}));
    committed(&hear(&d, &[1; 2 * WINDOW], &[1., 0.]));
    let (stt, _) = d.job();
    transcript(&d.finish(&stt, ResultPart::Transcript("second".into(), None)));
    d.session.reject_user_input();
    for _ in 0..100 {
        let edit = update(json!({"audio":{"input":{"turn_detection":{"threshold":0.5}}}}));
        d.session.send(None, edit).unwrap();
        d.session.reject_user_input();
        updated(&d.take());
    }
    assert_eq!(d.session.0.borrow().waiting.len(), 2);
    assert!(!running.cancelled());
}
