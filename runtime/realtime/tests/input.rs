use super::*;
use crate::audio::MAX_TURN_SAMPLES;

fn manual(d: &Driver) {
    d.update(json!({"audio":{"input":{"format":{"type":"audio/pcm","rate":16000},"turn_detection":null}}}));
}

fn commit(d: &Driver, len: usize) -> Vec<Event> {
    d.append(vec![123; len]);
    d.send(Command::Commit { after: None })
}

fn recognition(d: &Driver, len: usize) -> Job {
    let (id, Work::Recognize(pcm, _)) = d.job() else {
        panic!("expected recognition")
    };
    assert_eq!(pcm.len(), len);
    id
}

#[test]
fn manual_limits_apply_to_one_turn_and_failed_audio_cannot_authorize_a_reply() {
    let d = Driver::new(all());
    manual(&d);
    for (bad, good) in [(511, 512), (MAX_TURN_SAMPLES + 1, MAX_TURN_SAMPLES)] {
        assert!(
            commit(&d, bad)
                .iter()
                .any(|e| matches!(e.kind, Output::Refused { .. }))
        );
        error(&d.send(reply(json!({}))));
        d.idle();
        committed(&commit(&d, good));
        let id = recognition(&d, good);
        d.finish(&id, ResultPart::Transcript("continue".into(), None));
        d.idle();
    }
    let (_, p) = d.begin(json!({}));
    assert_eq!(contents(&p), ["continue", "continue"]);
}

#[test]
fn broken_wire_audio_cannot_use_the_previous_transcript_or_a_partial_turn() {
    for kind in [InvalidInput::Append, InvalidInput::Commit] {
        let append = matches!(kind, InvalidInput::Append);
        let d = Driver::new(all());
        manual(&d);
        commit(&d, 512);
        let first = recognition(&d, 512);
        d.append(vec![7; 512]);
        d.session
            .send(
                Some("bad".into()),
                Command::Invalid {
                    field: "audio".into(),
                    input: kind,
                },
            )
            .unwrap();
        if append {
            commit(&d, 512);
        }
        d.send(reply(json!({})));
        let events = d.finish(&first, ResultPart::Transcript("earlier".into(), None));
        let errors: Vec<_> = events
            .iter()
            .filter(|e| matches!(e.kind, Output::Refused { .. }))
            .collect();
        assert_eq!(errors[0].request.as_deref(), Some("bad"));
        assert_eq!(
            error(std::slice::from_ref(*errors.last().unwrap())).0,
            "input_audio_transcription_failed"
        );
        d.idle();
        committed(&commit(&d, 512));
        let fresh = recognition(&d, 512);
        d.finish(&fresh, ResultPart::Transcript("fresh".into(), None));
        let (_, p) = d.begin(json!({}));
        assert_eq!(contents(&p), ["earlier", "fresh"]);
    }
}

#[test]
fn cancel_before_recognition_preserves_public_input_but_starts_no_reply() {
    let d = Driver::new(all());
    manual(&d);
    commit(&d, 1024);
    let id = recognition(&d, 1024);
    d.send(reply(json!({})));
    assert_eq!(error(&d.cancel()).0, "response_cancelled");
    assert!(!id.cancelled());
    d.send(update(
        json!({"audio":{"input":{"turn_detection":{"type":"server_vad"}}}}),
    ));
    let events = d.finish(&id, ResultPart::Transcript("keep this".into(), None));
    transcript(&events);
    updated(&events);
    d.idle();
    d.insert("typed");
    let (_, p) = d.begin(json!({}));
    assert_eq!(contents(&p), ["keep this", "typed"]);
}

#[test]
fn record_preflight_matches_the_queue_with_a_stale_position_and_no_llm() {
    let d = Driver::new(Selection::resolve([("stt", "whisper-base")]).unwrap());
    let item = Item::try_from(user("new")).unwrap();
    let refused = d.session.validate_record(&item, Some("old")).unwrap_err();
    let events = d.send(Command::Record {
        item,
        after: Some("old".into()),
    });
    assert_eq!(error(&events), ("stale_position", "after"));
    assert_eq!((refused.code, refused.field), error(&events));
}

#[test]
fn stale_commits_end_their_own_audio_before_the_next_turn() {
    for queued in [false, true] {
        let d = Driver::new(all());
        manual(&d);
        let guard = d.session.position();
        if queued {
            d.send(record("first"));
        } else {
            d.insert("first");
        }
        d.append(vec![1; 512]);
        let mut events = d.send(Command::Commit { after: Some(guard) });
        if queued {
            assert!(events.is_empty());
            events = d.count(12);
        }
        assert_eq!(error(&events), ("stale_position", "after"));
        assert_eq!(error(&d.send(reply(json!({})))).1, "input");
        d.append(vec![2; 512]);
        committed(&d.send(Command::Commit {
            after: Some(d.session.position()),
        }));
        let (_, Work::Recognize(pcm, _)) = d.job() else {
            panic!()
        };
        assert_eq!(pcm, vec![2; 512]);
    }
}

#[test]
fn a_stop_after_a_guarded_commit_leaves_the_committed_input_intact() {
    let d = Driver::new(all());
    manual(&d);
    d.append(vec![1; 512]);
    committed(&d.send(Command::Commit {
        after: Some(d.session.position()),
    }));
    let job = recognition(&d, 512);
    d.send(reply(json!({})));
    d.send(stop(true));
    transcript(&d.finish(&job, ResultPart::Transcript("question".into(), None)));
    d.idle();
    let (_, p) = d.begin(json!({}));
    assert_eq!(contents(&p), ["question"]);
}

#[test]
fn a_commit_queued_behind_an_update_precedes_create_and_recovers_after_failure() {
    let d = Driver::new(all());
    d.send(update(
        json!({"truncation":"disabled","audio":{"input":{"turn_detection":null}}}),
    ));
    commit(&d, 768);
    d.send(reply(json!({})));
    committed(&d.count(30));
    let id = recognition(&d, 512);
    let unread = anyhow::Error::new(crate::Unavailable::Measurement("reading"));
    let failed = d.finish(&id, unread.into());
    assert_eq!(transcription_failed(&failed), "transcription_failed");
    error(&failed);
    d.idle();
    commit(&d, 768);
    let id = recognition(&d, 512);
    d.send(reply(json!({})));
    d.finish(&id, ResultPart::Transcript("fresh".into(), None));
    let (_, p) = d.generate();
    assert_eq!(contents(&p), ["fresh"]);
}

#[test]
fn adjacent_turns_keep_both_inputs_and_do_not_revive_a_cancelled_automatic_reply() {
    let d = Driver::new(all());
    let mut s = d.session.0.borrow_mut();
    s.commit(vec![1; 512], true).unwrap();
    s.interrupt(None);
    s.commit(vec![2; 768], true).unwrap();
    drop(s);
    d.take();
    let first = recognition(&d, 512);
    d.finish(&first, ResultPart::Transcript("first".into(), None));
    let second = recognition(&d, 768);
    d.finish(&second, ResultPart::Transcript("second".into(), None));
    let (_, p) = d.generate();
    assert_eq!(contents(&p), ["first", "second"]);
    d.idle();
}

#[test]
fn a_new_transcript_ends_the_previous_pause_before_the_next_stop() {
    let d = Driver::with_stop_note();
    manual(&d);
    d.insert("first");
    let (g, _) = d.begin(json!({}));
    let (voice, _) = d.read(&g, "Paused.");
    d.finish(&voice, ResultPart::Pcm(vec![7; 48000]));
    done(&d.finish(&voice, ResultPart::Spoken), Status::Completed);
    d.send(stop(false));
    commit(&d, 512);
    d.finish(
        &recognition(&d, 512),
        ResultPart::Transcript("second".into(), None),
    );
    d.begin(json!({}));
    done(&d.cancel(), Status::Cancelled);
    d.insert("third");
    let (_, p) = d.begin(json!({}));
    let messages = contents(&p);
    assert_eq!(&messages[..2], ["first", "second"]);
    assert_eq!(messages[2], STOP_NOTE);
    assert_eq!(messages[3], "third");
}

#[test]
fn non_interrupting_endpoint_waits_for_old_reply_instead_of_losing_the_new_turn() {
    let d = Driver::new(all());
    d.update(json!({"output_modalities":["text"],"audio":{"input":{"turn_detection":{"type":"server_vad","interrupt_response":false,"create_response":true}}}}));
    d.insert("first");
    let (old, _) = d.begin(json!({}));
    d.session.0.borrow_mut().commit(vec![0; 512], true).unwrap();
    d.take();
    let id = recognition(&d, 512);
    d.finish(&id, ResultPart::Transcript("second".into(), None));
    d.session
        .0
        .borrow_mut()
        .commit(vec![0; 1024], true)
        .unwrap();
    d.take();
    d.idle();
    d.finish(&old, ResultPart::Text("one".into()));
    done(
        &d.finish(&old, ResultPart::Finished(Finish::Stop)),
        Status::Completed,
    );
    let (second, p) = d.generate();
    assert_eq!(contents(&p), ["first", "one", "second"]);
    let id = recognition(&d, 1024);
    d.finish(&id, ResultPart::Transcript("third".into(), None));
    d.finish(&second, ResultPart::Text("two".into()));
    done(
        &d.finish(&second, ResultPart::Finished(Finish::Stop)),
        Status::Completed,
    );
    let (_, p) = d.generate();
    assert_eq!(contents(&p), ["first", "one", "second", "two", "third"]);
    d.idle();
}

#[test]
fn a_queued_edit_cannot_block_audio_or_barge_in() {
    let d = Driver::new(all());
    let (g, _) = d.continuation();
    d.update(
        json!({"audio":{"input":{"format":{"type":"audio/pcm","rate":16000},
        "turn_detection":{"type":"server_vad","threshold":0.0}}}}),
    );
    d.send(update(json!({"instructions":"after"})));
    for _ in 0..128 {
        d.append(vec![1; 320]);
    }
    let events = d.take();
    started(&events);
    done(&events, Status::Cancelled);
    assert!(g.cancelled());
    updated(&d.count(50));
    d.idle();
}

#[test]
fn pending_detector_edits_keep_listening_until_the_whole_update_commits() {
    for split in [false, true] {
        let d = Driver::new(all());
        d.update(json!({"audio":{"input":{"turn_detection":{"threshold":0.0}}}}));
        let (job, _) = d.continuation();
        let mut edit = json!({"instructions":"new"});
        if split {
            d.send(update(edit.clone()));
            edit = json!({});
        }
        edit["audio"] = json!({"input":{"format":{"rate":24000},
            "turn_detection":{"threshold":0.8,"interrupt_response":false}}});
        assert!(d.send(update(edit)).is_empty());
        d.append(vec![0; 1024]);
        let events = d.take();
        started(&events);
        done(&events, Status::Cancelled);
        assert!(job.cancelled());
        let applied = d.count(42);
        let session = updated(&applied[applied.len() - 1..]);
        assert_eq!(session["instructions"], "new");
        assert_eq!(
            session["audio"]["input"]["turn_detection"]["interrupt_response"],
            false
        );
    }
}

#[test]
fn a_commit_counts_only_the_failures_left_after_taking_queued_samples() {
    let d = Driver::new(all());
    d.send(update(json!({"instructions":"new","audio":{"input":{
        "format":{"rate":16000},"turn_detection":null
    }}})));
    d.session.reject_user_input();
    d.append(vec![1; 960]);
    d.session.reject_user_input();
    for _ in 0..61 {
        assert!(d.send(Command::Retrieve("item".into())).is_empty());
    }
    d.session.reject_user_input();
    let (reset, _) = d.job();
    reset.send(ResultPart::Count(Some(10)));
    updated(&[d.session.read().unwrap().unwrap()]);
    assert!(!d.session.can_queue(1));
    committed(&d.send(Command::Commit { after: None }));
    recognition(&d, 960);
}

#[test]
fn manual_chunks_waiting_for_a_mode_change_are_limited_by_duration() {
    let d = Driver::new(all());
    d.send(update(json!({"truncation":"disabled","audio":{"input":{
        "format":{"type":"audio/pcm","rate":16000},"turn_detection":null
    }}})));
    for _ in 0..120 {
        d.append(vec![123; 320]);
    }
    d.send(Command::Commit { after: None });
    updated(&d.count(40));
    recognition(&d, 120 * 320);
}

#[test]
fn a_pending_mode_change_cannot_hide_overflow_or_commit_part_of_a_turn() {
    let d = Driver::new(all());
    d.send(update(json!({"instructions":"next",
        "audio":{"input":{"format":{"rate":24000},"turn_detection":null}}})));
    for _ in 0..100 {
        d.append(vec![0; 9600]);
    }
    d.send(Command::Commit { after: None });
    let events = d.count(40);
    updated(&events);
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(
                e.kind,
                Output::Refused {
                    code: "audio_too_long",
                    ..
                }
            ))
            .count(),
        2
    );
    d.idle();
    committed(&commit(&d, 24000));
    recognition(&d, 16000);
}

#[test]
fn failed_automatic_detection_does_not_block_a_committed_question_or_isolated_work() {
    let d = Driver::new(all());
    d.insert("typed");
    d.session.0.borrow_mut().commit(vec![0; 512], true).unwrap();
    let id = recognition(&d, 512);
    transcription_failed(&d.finish(&id, ResultPart::Transcript(String::new(), None)));
    d.idle();
    let (_, p) = d.begin(json!({}));
    assert_eq!(contents(&p), ["typed"]);
    d.cancel();
    manual(&d);
    commit(&d, 31);
    let (_, p) = d.begin(json!({"conversation":"none","input":[user("isolated")]}));
    assert_eq!(contents(&p), ["isolated"]);
}

#[test]
fn cancelling_one_response_keeps_the_next_non_interrupting_utterance() {
    let d = Driver::with_stop_note();
    d.update(json!({"audio":{"input":{"turn_detection":{"type":"server_vad","interrupt_response":false}}}}));
    d.insert("first");
    d.begin(json!({}));
    let rid = d.session.0.borrow().reply.as_ref().unwrap().info.id.clone();
    d.session.0.borrow_mut().commit(vec![0; 512], true).unwrap();
    let id = recognition(&d, 512);
    d.finish(&id, ResultPart::Transcript("next".into(), None));
    done(
        &d.send(Command::Cancel {
            target: Some(Target::Response(rid)),
            stopped: None,
        }),
        Status::Cancelled,
    );
    let (_, p) = d.generate();
    let messages = contents(&p);
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[0], "first");
    assert_eq!(messages[1], STOP_NOTE);
    assert_eq!(messages[2], "next");
}

#[test]
fn stt_only_vad_never_requests_an_implicit_reply() {
    let d = Driver::new(Selection::resolve([("stt", "whisper-base")]).unwrap());
    assert_eq!(
        Update::try_from(json!({"stt":"whisper-large-v3-turbo"})).unwrap_err(),
        "selection"
    );
    let events = d.send(update(
        json!({"audio":{"input":{"turn_detection":{"type":"server_vad","threshold":0.4}}}}),
    ));
    let settings = &updated(&events);
    assert_eq!(
        settings["audio"]["input"]["turn_detection"]["create_response"],
        false
    );
    d.idle();
}

#[test]
fn an_explicit_commit_in_vad_mode_cannot_fall_back_to_an_old_question() {
    let d = Driver::new(all());
    d.update(json!({"audio":{"input":{"format":{"type":"audio/pcm","rate":16000},"turn_detection":{"type":"server_vad","create_response":false}}}}));
    d.insert("previous");
    commit(&d, 512);
    let id = recognition(&d, 512);
    d.send(reply(json!({})));
    error(&d.finish(&id, ResultPart::Failed));
    d.idle();
}

fn utterance(d: &Driver, samples: usize) -> Vec<Event> {
    // Voiced harmonics followed by enough silence for Earshot to end the turn.
    let signal = (0..samples).map(|i| {
        let t = i as f32 / 16000.;
        let tau = std::f32::consts::TAU;
        let phase = (161. * t + 1.4 * (4. * t).sin()) * tau;
        let gain = 0.7 + 0.3 * (4. * t * tau).sin();
        (gain
            * (phase.sin() * 12000.
                + (phase * 2.).sin() * 5400.
                + (phase * 4.).sin() * 3000.
                + (phase * 7.).sin() * 2600.
                + (phase * 14.).sin() * 2400.)) as i16
    });
    let pcm: Vec<_> = std::iter::repeat_n(0, 4000)
        .chain(signal)
        .chain(std::iter::repeat_n(0, 16000))
        .collect();
    let mut events = Vec::new();
    for frame in pcm.chunks(1024) {
        d.append(frame.to_vec());
        events.extend(d.take());
    }
    let started = started(&events);
    let stopped = stopped(&events);
    assert_eq!(started.0, stopped.0);
    assert!(started.1 < stopped.1);
    events
}

#[test]
fn a_client_cancelling_during_speech_can_distinguish_a_stop_from_a_continuation() {
    for stopped in [false, true] {
        let d = Driver::with_stop_note();
        d.update(json!({"audio":{"input":{"format":{"rate":16000},"turn_detection":{"threshold":0.0,"interrupt_response":false,"create_response":false}}}}));
        d.insert("first");
        d.begin(json!({}));
        d.append(vec![12; 512]);
        started(&d.take());
        done(
            &d.send(Command::Cancel {
                target: None,
                stopped: stopped.then_some(true),
            }),
            Status::Cancelled,
        );
        d.send(Command::Commit { after: None });
        let id = recognition(&d, 512);
        d.finish(&id, ResultPart::Transcript("second".into(), None));
        let (_, p) = d.begin(json!({}));
        let messages = contents(&p);
        assert_eq!(messages.len(), if stopped { 3 } else { 2 });
        assert_eq!(messages.first(), Some(&"first"));
        assert_eq!(messages.last(), Some(&"second"));
    }
}

#[test]
fn a_false_barge_in_does_not_mark_a_user_request_as_cancelled() {
    let d = Driver::with_stop_note();
    d.update(json!({"audio":{"input":{"format":{"rate":16000},"turn_detection":{"threshold":0.5,"interrupt_response":true,"create_response":true}}}}));
    d.insert("still valid");
    d.begin(json!({}));
    done(&utterance(&d, 11200), Status::Cancelled);
    let (id, Work::Recognize(_, _)) = d.job() else {
        panic!()
    };
    d.cancel();
    d.finish(&id, ResultPart::Transcript(String::new(), None));
    d.idle();
    let (_, p) = d.begin(json!({}));
    assert_eq!(contents(&p), ["still valid"]);
    // A subsequent deliberate stop belongs to the retried question.
    done(&d.send(stop(true)), Status::Cancelled);
    d.insert("next");
    let (_, p) = d.begin(json!({}));
    assert_eq!(contents(&p)[1], STOP_NOTE);
}

#[test]
fn a_queued_reply_cannot_reuse_the_previous_question_when_vad_transcription_fails() {
    for create in [false, true] {
        let d = Driver::new(all());
        d.update(json!({"audio":{"input":{"format":{"rate":16000},"turn_detection":{"threshold":0.5,"create_response":create}}}}));
        d.insert("previous");
        committed(&utterance(&d, 11200));
        let (id, Work::Recognize(_, _)) = d.job() else {
            panic!()
        };
        d.send(reply(json!({})));
        let events = d.finish(&id, ResultPart::Transcript(String::new(), None));
        transcription_failed(&events);
        assert_eq!(error(&events).0, "input_audio_transcription_failed");
        d.idle();
        d.insert("new question");
        let (_, p) = d.begin(json!({}));
        assert_eq!(contents(&p), ["previous", "new question"]);
    }
}

#[test]
fn passive_speech_cannot_authorize_a_pending_reply_to_refused_text() {
    let d = Driver::new(all());
    d.update(json!({"audio":{"input":{"format":{"type":"audio/pcm","rate":16000},"turn_detection":{"type":"server_vad","threshold":0.5,"interrupt_response":false,"create_response":false}}}}));
    let overflow = utterance(&d, MAX_TURN_SAMPLES + 16000);
    assert_eq!(error(&overflow).0, "audio_too_long");
    let refused = d.send(reply(json!({})));
    assert_eq!(error(&refused).0, "audio_too_long");
    d.idle();
    d.send(record("too long"));
    d.send(reply(json!({})));
    let events = utterance(&d, 11200);
    committed(&events);
    let errors = d.count(CONTEXT as usize);
    assert_eq!(
        errors
            .iter()
            .filter(|e| matches!(e.kind, Output::Refused { .. }))
            .count(),
        2
    );
    let (id, Work::Recognize(_, _)) = d.job() else {
        panic!()
    };
    d.finish(&id, ResultPart::Transcript("new speech".into(), None));
    d.idle();
    let (_, p) = d.begin(json!({}));
    assert_eq!(contents(&p), ["new speech"]);
}

#[test]
fn a_24khz_turn_cannot_hide_excess_samples_in_resampling_lookahead() {
    let d = Driver::new(all());
    d.update(json!({"audio":{"input":{"format":{"type":"audio/pcm","rate":24000},"turn_detection":null}}}));
    let limit = MAX_TURN_SAMPLES * 3 / 2;
    d.append(vec![23; limit + 1]);
    assert_eq!(error(&d.take()).0, "audio_too_long");
    let refused = d.send(Command::Commit { after: None });
    assert_eq!(error(&refused).0, "audio_too_long");
    d.idle();
    committed(&commit(&d, limit));
    recognition(&d, MAX_TURN_SAMPLES);
}

#[test]
fn changing_idle_padding_applies_to_the_next_voiced_frame() {
    let d = Driver::new(all());
    d.update(json!({"audio":{"input":{"format":{"rate":16000},
        "turn_detection":{"prefix_padding_ms":1000,"threshold":1.0}}}}));
    d.append(vec![0; 16384]);
    assert!(d.take().is_empty());
    d.update(json!({"audio":{"input":{"turn_detection":{"prefix_padding_ms":0,"threshold":0.0}}}}));
    d.append(vec![123; 512]);
    let events = d.take();
    assert_eq!(started(&events).1, 1024);
}

#[test]
fn a_full_conversation_makes_room_for_speech_only_by_dropping_complete_turns() {
    let d = Driver::new(all());
    manual(&d);
    d.update(json!({"truncation":"disabled"}));
    let id = d.insert("previous");
    let (job, _) = d.begin(json!({"output_modalities":["text"]}));
    d.finish(
        &job,
        ResultPart::Text("a".repeat(crate::generation::MAX_PROMPT - 512)),
    );
    done(
        &d.finish(&job, ResultPart::Finished(Finish::Stop)),
        Status::Completed,
    );
    let next = "n".repeat(512);
    let hear = || {
        commit(&d, 512);
        d.finish(
            &recognition(&d, 512),
            ResultPart::Transcript(next.clone(), None),
        )
    };
    let events = hear();
    transcription_failed(&events);
    assert!(d.session.0.borrow().history.contains(&id));
    d.update(json!({"truncation":"auto"}));
    let events = hear();
    transcript(&events);
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e.kind, Output::Deleted { .. }))
            .count(),
        2
    );
    let (_, p) = d.begin(json!({}));
    assert_eq!(contents(&p), [next]);
}

#[test]
fn live_vad_controls_keep_the_active_turn_and_all_its_samples() {
    let d = Driver::new(all());
    d.update(
        json!({"audio":{"input":{"format":{"rate":16000},"turn_detection":{"threshold":0.0}}}}),
    );
    d.append(vec![123; 1024]);
    let start = started(&d.take()).0;
    d.update(json!({"audio":{"input":{"turn_detection":{"interrupt_response":false}}}}));
    let end = commit(&d, 512);
    assert_eq!(committed(&end), start);
    recognition(&d, 1536);
}

#[test]
fn rejecting_a_whole_spoken_turn_allows_the_next_short_utterance() {
    let d = Driver::new(all());
    let hear = |text: &str| {
        d.session.0.borrow_mut().commit(vec![0; 512], true).unwrap();
        d.finish(
            &recognition(&d, 512),
            ResultPart::Transcript(text.into(), None),
        );
    };
    hear("oversized");
    let failure = d.count(CONTEXT as usize);
    assert_eq!(failure.len(), 1);
    assert_eq!(error(&failure).0, "input_too_long");
    hear("short");
    assert!(d.count(CONTEXT as usize).is_empty());
    let events = d.count(30);
    deleted(&events);
    let (_, Work::Generate(prompt)) = d.job() else {
        panic!()
    };
    assert_eq!(contents(&prompt), ["short"]);
}

#[test]
fn partial_audio_updates_preserve_the_robot_controls_until_reset() {
    let d = Driver::new(all());
    let initial = d.update(json!({}));
    let mut expected = d.update(json!({"audio":{
        "input":{"format":{"type":"audio/pcm","rate":16000},"transcription":{"language":"en"},
            "turn_detection":{"type":"server_vad","threshold":0.3,"prefix_padding_ms":10000,
                "create_response":false,"interrupt_response":false}},
        "output":{"format":{"type":"audio/pcm","rate":16000}}
    }}));
    let changed = d.update(json!({"audio":{
        "input":{"format":{"type":"audio/pcm"},"transcription":{},
            "turn_detection":{"threshold":null}},
        "output":{"format":{"type":"audio/pcm"}}
    }}));
    expected["audio"]["input"]["turn_detection"]["threshold"] =
        initial["audio"]["input"]["turn_detection"]["threshold"].clone();
    assert_eq!(changed, expected);
    let manual = d.update(json!({"audio":{
        "input":{"format":null,"transcription":null,"turn_detection":null},
        "output":{"format":{"type":"audio/pcm","rate":null}}
    }}));
    assert!(manual["audio"]["input"]["turn_detection"].is_null());
    assert_eq!(
        d.update(json!({"audio":{"input":{"turn_detection":{"type":"server_vad"}}}})),
        initial
    );
}

#[test]
fn detection_resets_respect_the_selected_stages_and_turn_capacity() {
    let d = Driver::new(Selection::resolve([("stt", "whisper-base")]).unwrap());
    let configure = |settings| {
        d.send(update(json!({"audio":{
            "input":{"turn_detection":settings}
        }})))
    };
    updated(&configure(Value::Null));
    error(&configure(json!({})));
    let settings = configure(json!({"type":"server_vad","create_response":null}));
    let input = &updated(&settings)["audio"]["input"];
    assert_eq!(input["turn_detection"]["create_response"], false);
    for invalid in [
        json!({"type":"server_vad","create_response":true}),
        json!({"type":"server_vad","prefix_padding_ms":MAX_TURN_SAMPLES / 16 + 1}),
        json!({"silence_duration_ms":30000,"prefix_padding_ms":0}),
        json!({"silence_duration_ms":20000,"prefix_padding_ms":10000}),
    ] {
        error(&configure(invalid));
    }
    d.idle();
}

#[test]
fn replayed_held_audio_still_interrupts_pending_replies() {
    let d = Driver::new(all());
    d.send(update(json!({"instructions":"new","audio":{"input":{"format":{"rate":16000},"turn_detection":{"threshold":0.}}}})));
    d.append(vec![0; 1024]);
    d.send(reply(json!({})));
    let events = d.count(12);
    started(&events);
    d.idle();
}

#[test]
fn automatic_response_includes_edits_received_before_the_final_transcript() {
    let d = Driver::new(all());
    d.session.0.borrow_mut().commit(vec![1; 512], true).unwrap();
    d.take();
    let stt = recognition(&d, 512);
    d.send(update(json!({"instructions":"latest"})));
    d.finish(&stt, ResultPart::Transcript("question".into(), None));
    updated(&d.count(17));
    let (_, prompt) = d.generate();
    assert_eq!(contents(&prompt), ["latest", "question"]);
}

#[test]
fn pending_transcription_reserves_its_announced_item_id() {
    let d = Driver::new(all());
    d.send(update(json!({"instructions":"new"})));
    let mut item = user("duplicate");
    item["id"] = "spoken".into();
    d.send(Command::Record {
        item: Item::try_from(item).unwrap(),
        after: None,
    });
    let mut state = d.session.0.borrow_mut();
    state.speech = Some("spoken".into());
    state.commit(vec![2; 512], false).unwrap();
    drop(state);
    let result = d.count(13);
    assert_eq!(error(&result).0, "invalid_conversation_item");
    let job = recognition(&d, 512);
    d.finish(&job, ResultPart::Transcript("heard".into(), None));
    let (_, p) = d.begin(json!({}));
    assert_eq!(contents(&p), ["new", "heard"]);
}

#[test]
fn missing_recognition_rejects_buffer_commands_without_invalidating_text() {
    let d = Driver::new(Selection::resolve([("llm", "Qwen3.5-4B-Q4_K_M")]).unwrap());
    let initial = d.session.position();
    assert!(d.send(record("question")).is_empty());
    for (op, cmd) in [
        ("clear", Command::Clear),
        (
            "append",
            Command::Invalid {
                field: "stt".into(),
                input: InvalidInput::Append,
            },
        ),
        ("commit", Command::Commit { after: None }),
        (
            "queued",
            Command::Commit {
                after: Some(initial.clone()),
            },
        ),
    ] {
        d.submit(op, cmd);
    }
    let events = d.count(20);
    recorded(&events);
    assert_eq!(events.len(), 5);
    for (event, op) in events[1..]
        .iter()
        .zip(["clear", "append", "commit", "queued"])
    {
        assert_eq!(error(std::slice::from_ref(event)).1, "stt");
        assert_eq!(event.request.as_deref(), Some(op));
    }
    assert_eq!(
        error(&d.send(Command::Commit {
            after: Some(initial)
        }))
        .1,
        "stt"
    );
    let (_, prompt) = d.begin(json!({}));
    assert_eq!(contents(&prompt), ["question"]);
}

#[test]
fn an_empty_passive_detection_is_distinct_from_a_failed_recognizer() {
    for (create, failed) in [(false, false), (true, false), (false, true), (true, true)] {
        let d = Driver::new(all());
        d.insert("typed");
        d.session
            .0
            .borrow_mut()
            .commit(vec![1; 512], create)
            .unwrap();
        d.take();
        let stt = recognition(&d, 512);
        let answer = d.finish(
            &stt,
            if failed {
                ResultPart::Failed
            } else {
                ResultPart::Transcript(String::new(), None)
            },
        );
        transcription_failed(&answer);
        if failed {
            assert_eq!(
                error(&d.send(reply(json!({})))).0,
                "input_audio_transcription_failed"
            );
            d.idle();
        } else {
            let (_, prompt) = d.begin(json!({}));
            assert_eq!(contents(&prompt), ["typed"]);
        }
    }
}

#[test]
fn a_guarded_request_does_not_bind_to_an_empty_detection() {
    let d = Driver::new(all());
    d.insert("typed");
    d.session
        .0
        .borrow_mut()
        .commit(vec![1; 512], false)
        .unwrap();
    d.take();
    let stt = recognition(&d, 512);
    d.send(reply(
        json!({"after":d.session.position(),"say":"UI","output_modalities":["audio"],
        "audio":{"output":{"voice":"invalid"}}}),
    ));
    let events = d.finish(&stt, ResultPart::Transcript(String::new(), None));
    transcription_failed(&events);
    error(&events);
    let (_, p) = d.begin(json!({}));
    assert_eq!(contents(&p), ["typed"]);
}

#[test]
fn automatic_generation_and_interruption_are_independent() {
    for (create, interrupt) in [(false, false), (true, false), (false, true), (true, true)] {
        let d = Driver::new(all());
        d.update(
            json!({"output_modalities":["text"],"audio":{"input":{"format":{"rate":16000},
            "turn_detection":{"interrupt_response":interrupt,"create_response":create}}}}),
        );
        let (g, _) = d.begin(json!({"user_text":"previous"}));
        let events = utterance(&d, 11200);
        assert_eq!(g.cancelled(), interrupt);
        if interrupt {
            done(&events, Status::Cancelled);
        }
        let (stt, Work::Recognize(..)) = d.job() else {
            panic!()
        };
        transcript(&d.finish(&stt, ResultPart::Transcript("latest".into(), None)));
        if !interrupt {
            d.idle();
            d.finish(&g, ResultPart::Text("earlier".into()));
            done(
                &d.finish(&g, ResultPart::Finished(Finish::Stop)),
                Status::Completed,
            );
        }
        if !create {
            d.idle();
            d.send(reply(json!({})));
        }
        let (_, p) = d.generate();
        let expected = if interrupt {
            vec!["previous", "latest"]
        } else {
            vec!["previous", "earlier", "latest"]
        };
        assert_eq!(contents(&p), expected);
    }
}

#[test]
fn explicit_stop_marks_a_committed_automatic_question_waiting_on_new_offers() {
    let d = Driver::with_stop_note();
    d.session.0.borrow_mut().commit(vec![1; 512], true).unwrap();
    let stt = recognition(&d, 512);
    d.finish(&stt, ResultPart::Transcript("question".into(), None));
    let (count, _) = d.job();
    d.send(update(
        json!({"tools":[{"type":"function","name":"offer"}]}),
    ));
    assert!(count.cancelled());
    d.cancel();
    updated(&d.count(12));
    d.insert("next");
    let (_, p) = d.begin(json!({}));
    assert_eq!(contents(&p)[1], STOP_NOTE);
}

#[test]
fn idle_detection_without_a_dialogue_write_preserves_the_position() {
    for models in [
        all(),
        Selection::resolve([("stt", "whisper-base")]).unwrap(),
    ] {
        let d = Driver::new(models.clone());
        d.update(
            json!({"audio":{"input":{"format":{"rate":16000},"turn_detection":{"threshold":0.0}}}}),
        );
        let before = d.session.position();
        d.append(vec![0; 512]);
        let events = d.take();
        started(&events);
        assert_eq!(d.session.position(), before);
        let events = d.send(Command::Commit { after: None });
        assert_eq!(
            one!(events,Output::Committed{retained,..}=>*retained),
            models.llm.is_some()
        );
        let job = recognition(&d, 512);
        let events = d.finish(&job, ResultPart::Transcript("words".into(), None));
        assert_eq!(
            one!(events,Output::Transcript{position,..}=>position.is_some()),
            models.llm.is_some()
        );
        assert_eq!(d.session.position() == before, models.llm.is_none());
    }
}

#[test]
fn a_refused_clip_neither_erases_a_pending_commit_nor_leaks_into_the_next() {
    for failure in ["stale", "commit", "append"] {
        let d = Driver::new(all());
        manual(&d);
        let old = d.session.position();
        let id = d.insert("earlier");
        d.send(record("pending"));
        d.append(vec![1; 512]);
        d.send(Command::Commit { after: None });
        d.append(vec![2; 512]);
        if failure != "stale" {
            for _ in 0..62 {
                d.send(Command::Retrieve(id.clone()));
            }
        }
        for _ in 0..100 {
            let request = match failure {
                "append" => Command::Append(vec![2; 512]),
                "commit" => Command::Commit { after: None },
                _ => Command::Commit {
                    after: Some(old.clone()),
                },
            };
            let code = if failure == "stale" {
                "stale_position"
            } else {
                "input_too_long"
            };
            assert_eq!(error(&d.send(request)).0, code);
        }
        assert!(d.session.0.borrow().waiting.len() <= 65);
        committed(&d.count(10));
        let (job, Work::Recognize(pcm, _)) = d.job() else {
            panic!()
        };
        assert_eq!(pcm, vec![1; 512]);
        d.finish(&job, ResultPart::Transcript("first".into(), None));
        assert_eq!(error(&d.send(reply(json!({})))).1, "input");
        if failure == "append" {
            assert_eq!(
                error(&d.send(Command::Commit { after: None })).0,
                "invalid_request"
            );
        }
        d.append(vec![3; 512]);
        committed(&d.send(Command::Commit { after: None }));
        let (_, Work::Recognize(pcm, _)) = d.job() else {
            panic!()
        };
        assert_eq!(pcm, vec![3; 512]);
    }
}
