use super::*;
use crate::audio::MAX_TURN_SAMPLES;

fn manual(d: &Driver) {
    d.update(json!({"audio":{"input":{"format":{"type":"audio/pcm","rate":16000},"turn_detection":null}}}));
}

fn commit(d: &Driver, len: usize) -> Vec<Event> {
    d.session.append(vec![123; len]).unwrap();
    d.send(json!({"type":"input_audio_buffer.commit"}))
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
    let d = Driver::new(Mode::Public, all());
    manual(&d);
    for (bad, good) in [(511, 512), (MAX_TURN_SAMPLES + 1, MAX_TURN_SAMPLES)] {
        assert!(commit(&d, bad).iter().any(|e| e.event["type"] == "error"));
        find(&d.send(json!({"type":"response.create"})), "error");
        d.idle();
        find(&commit(&d, good), "input_audio_buffer.committed");
        let id = recognition(&d, good);
        d.finish(&id, ResultPart::Transcript("continue".into()));
        d.idle();
    }
    let (_, p) = d.begin(json!({}));
    assert_eq!(contents(&p), ["continue", "continue"]);
}

#[test]
fn broken_wire_audio_cannot_use_the_previous_transcript_or_a_partial_turn() {
    for kind in ["input_audio_buffer.append", "input_audio_buffer.commit"] {
        let d = Driver::new(Mode::Public, all());
        manual(&d);
        commit(&d, 512);
        let first = recognition(&d, 512);
        d.session.append(vec![7; 512]).unwrap();
        d.session
            .reject_input(json!({"type":kind,"event_id":"bad"}), "audio".into())
            .unwrap();
        if kind.ends_with("append") {
            commit(&d, 512);
        }
        d.send(json!({"type":"response.create"}));
        let events = d.finish(&first, ResultPart::Transcript("earlier".into()));
        let errors: Vec<_> = events
            .iter()
            .filter(|e| e.event["type"] == "error")
            .map(|e| &e.event["error"])
            .collect();
        assert_eq!(errors[0]["event_id"], "bad");
        assert_eq!(
            errors.last().unwrap()["code"],
            "input_audio_transcription_failed"
        );
        d.idle();
        find(&commit(&d, 512), "input_audio_buffer.committed");
        let fresh = recognition(&d, 512);
        d.finish(&fresh, ResultPart::Transcript("fresh".into()));
        let (_, p) = d.begin(json!({}));
        assert_eq!(contents(&p), ["earlier", "fresh"]);
    }
}

#[test]
fn cancel_before_recognition_preserves_public_input_but_starts_no_reply() {
    let d = Driver::new(Mode::Public, all());
    manual(&d);
    commit(&d, 1024);
    let id = recognition(&d, 1024);
    d.send(json!({"type":"response.create"}));
    assert!(d.cancel().is_empty());
    assert!(!id.load(Ordering::Acquire));
    d.send(json!({"type":"session.update","session":{"audio":{"input":{"turn_detection":{"type":"server_vad"}}}}}));
    let events = d.finish(&id, ResultPart::Transcript("keep this".into()));
    find(
        &events,
        "conversation.item.input_audio_transcription.completed",
    );
    find(&events, "session.updated");
    d.idle();
    d.insert("typed");
    let (_, p) = d.begin(json!({}));
    assert_eq!(contents(&p), ["keep this", "typed"]);
}

#[test]
fn a_commit_queued_behind_an_update_precedes_create_and_recovers_after_failure() {
    let d = Driver::new(Mode::Public, all());
    d.send(json!({"type":"session.update","session":{"truncation":"disabled","audio":{"input":{"turn_detection":null}}}}));
    commit(&d, 768);
    d.send(json!({"type":"response.create"}));
    find(&d.count(30), "input_audio_buffer.committed");
    let id = recognition(&d, 512);
    let failed = d.finish(&id, ResultPart::Failed);
    find(
        &failed,
        "conversation.item.input_audio_transcription.failed",
    );
    find(&failed, "error");
    d.idle();
    commit(&d, 768);
    let id = recognition(&d, 512);
    d.send(json!({"type":"response.create"}));
    d.finish(&id, ResultPart::Transcript("fresh".into()));
    let (_, p) = d.generate();
    assert_eq!(contents(&p), ["fresh"]);
}

#[test]
fn only_the_game_transcript_approved_for_this_hold_reaches_the_model() {
    let d = Driver::new(Mode::Game, all());
    let press = |name: &str| {
        d.send(json!({"type":"boubou.link.hold","event_id":name}));
        let events = commit(&d, 1024);
        let receipt = find(&events, "input_audio_buffer.committed");
        assert_eq!(receipt["boubou_hold"], name);
        (recognition(&d, 1024), receipt["item_id"].clone())
    };
    let (old, _) = press("a");
    d.send(json!({"type":"boubou.link.discard"}));
    assert!(old.load(Ordering::Acquire));
    d.insert("typed first");
    let (pending, item) = press("b");
    assert!(
        d.finish(&old, ResultPart::Transcript("late".into()))
            .is_empty()
    );
    d.finish(&pending, ResultPart::Transcript("unconfirmed".into()));
    let (approved, current) = press("c");
    d.finish(&approved, ResultPart::Transcript("accepted".into()));
    let accept = |id: &Value| d.send(json!({"type":"boubou.link.accept","item_id":id}));
    find(&accept(&item), "error");
    assert!(accept(&current).is_empty());
    find(&d.count(80), "conversation.item.created");
    find(&accept(&current), "error");
    let (_, p) = d.begin(json!({}));
    assert_eq!(contents(&p), ["typed first", "accepted"]);
}

#[test]
fn adjacent_turns_keep_both_inputs_and_do_not_revive_a_cancelled_automatic_reply() {
    let d = Driver::new(Mode::Public, all());
    let mut s = d.session.0.borrow_mut();
    s.commit(vec![1; 512], true).unwrap();
    s.interrupt(false).unwrap();
    s.commit(vec![2; 768], true).unwrap();
    drop(s);
    d.take();
    let first = recognition(&d, 512);
    d.finish(&first, ResultPart::Transcript("first".into()));
    let second = recognition(&d, 768);
    d.finish(&second, ResultPart::Transcript("second".into()));
    let (_, p) = d.generate();
    assert_eq!(contents(&p), ["first", "second"]);
    d.idle();
}

#[test]
fn a_new_transcript_ends_the_previous_pause_before_the_next_stop() {
    let d = Driver::new(Mode::Public, all());
    manual(&d);
    d.insert("first");
    let (g, _) = d.begin(json!({}));
    let (voice, _) = d.read(&g, "Paused.");
    d.finish(&voice, ResultPart::Pcm(vec![7; 48000]));
    done(&d.finish(&voice, ResultPart::Spoken), "completed");
    d.send(crate::audio::gaps::cancel(false));
    commit(&d, 512);
    d.finish(
        &recognition(&d, 512),
        ResultPart::Transcript("second".into()),
    );
    d.begin(json!({}));
    done(&d.cancel(), "cancelled");
    d.insert("third");
    let (_, p) = d.begin(json!({}));
    let messages = contents(&p);
    assert_eq!(&messages[..2], ["first", "second"]);
    assert!(messages[2].contains("cancelled"));
    assert_eq!(messages[3], "third");
}

#[test]
fn non_interrupting_endpoint_waits_for_old_reply_instead_of_losing_the_new_turn() {
    let d = Driver::new(Mode::Public, all());
    d.update(json!({"output_modalities":["text"],"audio":{"input":{"turn_detection":{"type":"server_vad","interrupt_response":false,"create_response":true}}}}));
    d.insert("first");
    let (old, _) = d.begin(json!({}));
    d.session.0.borrow_mut().commit(vec![0; 512], true).unwrap();
    d.take();
    let id = recognition(&d, 512);
    d.finish(&id, ResultPart::Transcript("second".into()));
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
        "completed",
    );
    let (second, p) = d.generate();
    assert_eq!(contents(&p), ["first", "one", "second"]);
    let id = recognition(&d, 1024);
    d.finish(&id, ResultPart::Transcript("third".into()));
    d.finish(&second, ResultPart::Text("two".into()));
    done(
        &d.finish(&second, ResultPart::Finished(Finish::Stop)),
        "completed",
    );
    let (_, p) = d.generate();
    assert_eq!(contents(&p), ["first", "one", "second", "two", "third"]);
    d.idle();
}

#[test]
fn a_queued_edit_cannot_block_audio_or_barge_in() {
    let d = Driver::new(Mode::Public, all());
    let (g, _) = d.begin(json!({}));
    d.update(
        json!({"audio":{"input":{"format":{"type":"audio/pcm","rate":16000},
        "turn_detection":{"type":"server_vad","threshold":0.0}}}}),
    );
    d.send(json!({"type":"session.update","session":{"instructions":"after"}}));
    for _ in 0..128 {
        d.session.append(vec![1; 320]).unwrap();
    }
    let events = d.take();
    find(&events, "input_audio_buffer.speech_started");
    done(&events, "cancelled");
    assert!(g.load(Ordering::Acquire));
    find(&d.count(50), "session.updated");
    d.idle();
}

#[test]
fn pending_detector_edits_keep_listening_until_the_whole_update_commits() {
    for split in [false, true] {
        let d = Driver::new(Mode::Public, all());
        d.update(json!({"audio":{"input":{"turn_detection":{"threshold":0.0}}}}));
        let (job, _) = d.begin(json!({}));
        let mut update = json!({"type":"session.update","session":{"instructions":"new"}});
        if split {
            d.send(update.clone());
            update["session"] = json!({});
        }
        update["session"]["audio"] = json!({"input":{"format":{"rate":24000},
            "turn_detection":{"threshold":0.8,"interrupt_response":false}}});
        assert!(d.send(update).is_empty());
        d.session.append(vec![0; 1024]).unwrap();
        let events = d.take();
        find(&events, "input_audio_buffer.speech_started");
        done(&events, "cancelled");
        assert!(job.load(Ordering::Acquire));
        let applied = d.count(42);
        let session = &applied.last().unwrap().event["session"];
        assert_eq!(session["instructions"], "new");
        assert_eq!(
            session["audio"]["input"]["turn_detection"]["interrupt_response"],
            false
        );
    }
}

#[test]
fn manual_chunks_waiting_for_a_mode_change_are_limited_by_duration() {
    let d = Driver::new(Mode::Public, all());
    d.send(
        json!({"type":"session.update","session":{"truncation":"disabled","audio":{"input":{
            "format":{"type":"audio/pcm","rate":16000},"turn_detection":null
        }}}}),
    );
    for _ in 0..120 {
        d.session.append(vec![123; 320]).unwrap();
    }
    d.send(json!({"type":"input_audio_buffer.commit"}));
    find(&d.count(40), "session.updated");
    recognition(&d, 120 * 320);
}

#[test]
fn a_pending_mode_change_cannot_hide_overflow_or_commit_part_of_a_turn() {
    let d = Driver::new(Mode::Public, all());
    d.send(
        json!({"type":"session.update","session":{"instructions":"next",
        "audio":{"input":{"format":{"rate":24000},"turn_detection":null}}}}),
    );
    for _ in 0..100 {
        d.session.append(vec![0; 9600]).unwrap();
    }
    d.send(json!({"type":"input_audio_buffer.commit"}));
    let events = d.count(40);
    find(&events, "session.updated");
    assert_eq!(
        events
            .iter()
            .filter(|e| e.event["error"]["code"] == "audio_too_long")
            .count(),
        2
    );
    d.idle();
    find(&commit(&d, 24000), "input_audio_buffer.committed");
    recognition(&d, 16000);
}

#[test]
fn failed_automatic_detection_does_not_block_a_committed_question_or_isolated_work() {
    let d = Driver::new(Mode::Public, all());
    d.insert("typed");
    d.session.0.borrow_mut().commit(vec![0; 512], true).unwrap();
    let id = recognition(&d, 512);
    find(
        &d.finish(&id, ResultPart::Transcript(String::new())),
        "conversation.item.input_audio_transcription.failed",
    );
    d.idle();
    let (_, p) = d.begin(json!({}));
    assert_eq!(contents(&p), ["typed"]);
    d.cancel();
    manual(&d);
    commit(&d, 31);
    let (_, p) = d.begin(json!({"conversation":"none","input":[user("isolated")["item"]]}));
    assert_eq!(contents(&p), ["isolated"]);
}

#[test]
fn a_game_can_supersede_an_approval_while_counting_and_refuse_an_oversized_turn() {
    let d = Driver::new(Mode::Game, all());
    let approve = |name: &str| {
        d.send(json!({"type":"boubou.link.hold","event_id":name}));
        let events = commit(&d, 1024);
        let item = &find(&events, "input_audio_buffer.committed")["item_id"];
        d.finish(&recognition(&d, 1024), ResultPart::Transcript(name.into()));
        assert!(
            d.send(json!({"type":"boubou.link.accept","event_id":name,"item_id":item}))
                .is_empty()
        );
        let (job, Work::Count(p)) = d.job() else {
            panic!("missing count")
        };
        assert_eq!(contents(&p), [name]);
        job
    };
    let old = approve("superseded");
    let too_big = approve("over budget");
    assert!(old.load(Ordering::Acquire));
    assert!(d.finish(&old, ResultPart::Count(Some(18))).is_empty());
    let events = d.finish(&too_big, ResultPart::Count(Some(CONTEXT as usize)));
    assert_eq!(find(&events, "error")["error"]["event_id"], "over budget");
    d.insert("typed");
    let (_, prompt) = d.begin(json!({}));
    assert_eq!(contents(&prompt), ["typed"]);
}

#[test]
fn cancelling_one_response_keeps_the_next_non_interrupting_utterance() {
    let d = Driver::new(Mode::Public, all());
    d.update(json!({"audio":{"input":{"turn_detection":{"type":"server_vad","interrupt_response":false}}}}));
    d.insert("first");
    d.begin(json!({}));
    let rid = d.session.0.borrow().reply.as_ref().unwrap().id.clone();
    d.session.0.borrow_mut().commit(vec![0; 512], true).unwrap();
    let id = recognition(&d, 512);
    d.finish(&id, ResultPart::Transcript("next".into()));
    done(
        &d.send(json!({"type":"response.cancel","response_id":rid})),
        "cancelled",
    );
    let (_, p) = d.generate();
    let messages = contents(&p);
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[0], "first");
    assert!(messages[1].contains("cancelled"));
    assert_eq!(messages[2], "next");
}

#[test]
fn stt_only_vad_never_requests_an_implicit_reply() {
    let d = Driver::new(
        Mode::Public,
        Selection::resolve([("stt", "whisper-base")]).unwrap(),
    );
    let denied =
        d.send(json!({"type":"session.update","session":{"stt":"whisper-large-v3-turbo"}}));
    assert_eq!(
        find(&denied, "error")["error"]["param"],
        "session.selection"
    );
    let events=d.send(json!({"type":"session.update","session":{"audio":{"input":{"turn_detection":{"type":"server_vad","threshold":0.4}}}}}));
    let settings = &find(&events, "session.updated")["session"];
    assert_eq!(
        settings["audio"]["input"]["turn_detection"]["create_response"],
        false
    );
    d.idle();
}

#[test]
fn an_explicit_commit_in_vad_mode_cannot_fall_back_to_an_old_question() {
    let d = Driver::new(Mode::Public, all());
    d.update(json!({"audio":{"input":{"format":{"type":"audio/pcm","rate":16000},"turn_detection":{"type":"server_vad","create_response":false}}}}));
    d.insert("previous");
    commit(&d, 512);
    let id = recognition(&d, 512);
    d.send(json!({"type":"response.create"}));
    find(&d.finish(&id, ResultPart::Failed), "error");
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
        d.session.append(frame.to_vec()).unwrap();
        events.extend(d.take());
    }
    let started = find(&events, "input_audio_buffer.speech_started");
    let stopped = find(&events, "input_audio_buffer.speech_stopped");
    assert_eq!(started["item_id"], stopped["item_id"]);
    assert!(started["audio_start_ms"].as_u64() < stopped["audio_end_ms"].as_u64());
    events
}

#[test]
fn a_client_cancelling_during_speech_can_distinguish_a_stop_from_a_continuation() {
    for stopped in [false, true] {
        let d = Driver::new(Mode::Public, all());
        d.update(json!({"audio":{"input":{"format":{"rate":16000},"turn_detection":{"threshold":0.0,"interrupt_response":false,"create_response":false}}}}));
        d.insert("first");
        d.begin(json!({}));
        d.session.append(vec![12; 512]).unwrap();
        find(&d.take(), "input_audio_buffer.speech_started");
        let invalid = d.send(json!({"type":"response.cancel","stopped":"true"}));
        assert_eq!(find(&invalid, "error")["error"]["param"], "stopped");
        let mut cancel = json!({"type":"response.cancel"});
        if stopped {
            cancel["stopped"] = true.into();
        }
        done(&d.send(cancel), "cancelled");
        d.send(json!({"type":"input_audio_buffer.commit"}));
        let id = recognition(&d, 512);
        d.finish(&id, ResultPart::Transcript("second".into()));
        let (_, p) = d.begin(json!({}));
        let messages = contents(&p);
        assert_eq!(messages.len(), if stopped { 3 } else { 2 });
        assert_eq!(messages.first(), Some(&"first"));
        assert_eq!(messages.last(), Some(&"second"));
    }
}

#[test]
fn a_false_barge_in_does_not_mark_a_user_request_as_cancelled() {
    let d = Driver::new(Mode::Public, all());
    d.update(json!({"audio":{"input":{"format":{"rate":16000},"turn_detection":{"threshold":0.5,"interrupt_response":true,"create_response":true}}}}));
    d.insert("still valid");
    d.begin(json!({}));
    done(&utterance(&d, 11200), "cancelled");
    let (id, Work::Recognize(_, _)) = d.job() else {
        panic!()
    };
    d.cancel();
    d.finish(&id, ResultPart::Transcript(String::new()));
    d.idle();
    let (_, p) = d.begin(json!({}));
    assert_eq!(contents(&p), ["still valid"]);
    // A subsequent deliberate stop belongs to the retried question.
    done(&d.send(crate::audio::gaps::cancel(true)), "cancelled");
    d.insert("next");
    let (_, p) = d.begin(json!({}));
    assert!(contents(&p)[1].contains("cancelled"));
}

#[test]
fn a_queued_reply_cannot_reuse_the_previous_question_when_vad_transcription_fails() {
    for create in [false, true] {
        let d = Driver::new(Mode::Public, all());
        d.update(json!({"audio":{"input":{"format":{"rate":16000},"turn_detection":{"threshold":0.5,"create_response":create}}}}));
        d.insert("previous");
        find(&utterance(&d, 11200), "input_audio_buffer.committed");
        let (id, Work::Recognize(_, _)) = d.job() else {
            panic!()
        };
        d.send(json!({"type":"response.create"}));
        let events = d.finish(&id, ResultPart::Transcript(String::new()));
        find(
            &events,
            "conversation.item.input_audio_transcription.failed",
        );
        assert_eq!(
            find(&events, "error")["error"]["code"],
            "input_audio_transcription_failed"
        );
        d.idle();
        d.insert("new question");
        let (_, p) = d.begin(json!({}));
        assert_eq!(contents(&p), ["previous", "new question"]);
    }
}

#[test]
fn passive_speech_cannot_authorize_a_pending_reply_to_refused_text() {
    let d = Driver::new(Mode::Public, all());
    d.update(json!({"audio":{"input":{"format":{"type":"audio/pcm","rate":16000},"turn_detection":{"type":"server_vad","threshold":0.5,"interrupt_response":false,"create_response":false}}}}));
    let overflow = utterance(&d, MAX_TURN_SAMPLES + 16000);
    assert_eq!(find(&overflow, "error")["error"]["code"], "audio_too_long");
    let refused = d.send(json!({"type":"response.create"}));
    assert_eq!(find(&refused, "error")["error"]["code"], "audio_too_long");
    d.idle();
    d.send(user("too long"));
    d.send(json!({"type":"response.create"}));
    let events = utterance(&d, 11200);
    find(&events, "input_audio_buffer.committed");
    let errors = d.count(CONTEXT as usize);
    assert_eq!(
        errors.iter().filter(|e| e.event["type"] == "error").count(),
        2
    );
    let (id, Work::Recognize(_, _)) = d.job() else {
        panic!()
    };
    d.finish(&id, ResultPart::Transcript("new speech".into()));
    d.idle();
    let (_, p) = d.begin(json!({}));
    assert_eq!(contents(&p), ["new speech"]);
}

#[test]
fn a_24khz_turn_cannot_hide_excess_samples_in_resampling_lookahead() {
    let d = Driver::new(Mode::Public, all());
    d.update(json!({"audio":{"input":{"format":{"type":"audio/pcm","rate":24000},"turn_detection":null}}}));
    let limit = MAX_TURN_SAMPLES * 3 / 2;
    d.session.append(vec![23; limit + 1]).unwrap();
    assert_eq!(find(&d.take(), "error")["error"]["code"], "audio_too_long");
    let refused = d.send(json!({"type":"input_audio_buffer.commit"}));
    assert_eq!(find(&refused, "error")["error"]["code"], "audio_too_long");
    d.idle();
    find(&commit(&d, limit), "input_audio_buffer.committed");
    recognition(&d, MAX_TURN_SAMPLES);
}

#[test]
fn changing_idle_padding_applies_to_the_next_voiced_frame() {
    let d = Driver::new(Mode::Public, all());
    d.update(json!({"audio":{"input":{"format":{"rate":16000},
        "turn_detection":{"prefix_padding_ms":1000,"threshold":1.0}}}}));
    d.session.append(vec![0; 16384]).unwrap();
    assert!(d.take().is_empty());
    d.update(json!({"audio":{"input":{"turn_detection":{"prefix_padding_ms":0,"threshold":0.0}}}}));
    d.session.append(vec![123; 512]).unwrap();
    let events = d.take();
    assert_eq!(
        find(&events, "input_audio_buffer.speech_started")["audio_start_ms"],
        1024
    );
}

#[test]
fn a_full_conversation_makes_room_for_speech_only_by_dropping_complete_turns() {
    let d = Driver::new(Mode::Public, all());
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
        "completed",
    );
    let next = "n".repeat(512);
    let hear = || {
        commit(&d, 512);
        d.finish(&recognition(&d, 512), ResultPart::Transcript(next.clone()))
    };
    let events = hear();
    find(
        &events,
        "conversation.item.input_audio_transcription.failed",
    );
    assert!(d.session.0.borrow().history.contains(&id));
    d.update(json!({"truncation":"auto"}));
    let events = hear();
    find(
        &events,
        "conversation.item.input_audio_transcription.completed",
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| e.event["type"] == "conversation.item.deleted")
            .count(),
        2
    );
    let (_, p) = d.begin(json!({}));
    assert_eq!(contents(&p), [next]);
}

#[test]
fn live_vad_controls_keep_the_active_turn_and_all_its_samples() {
    let d = Driver::new(Mode::Public, all());
    d.update(
        json!({"audio":{"input":{"format":{"rate":16000},"turn_detection":{"threshold":0.0}}}}),
    );
    d.session.append(vec![123; 1024]).unwrap();
    let start = find(&d.take(), "input_audio_buffer.speech_started")["item_id"].clone();
    d.update(json!({"audio":{"input":{"turn_detection":{"interrupt_response":false}}}}));
    let end = commit(&d, 512);
    assert_eq!(find(&end, "input_audio_buffer.committed")["item_id"], start);
    recognition(&d, 1536);
}

#[test]
fn rejecting_a_whole_spoken_turn_allows_the_next_short_utterance() {
    let d = Driver::new(Mode::Public, all());
    let hear = |text: &str| {
        d.session.0.borrow_mut().commit(vec![0; 512], true).unwrap();
        d.finish(&recognition(&d, 512), ResultPart::Transcript(text.into()));
    };
    hear("oversized");
    let failure = d.count(CONTEXT as usize);
    assert_eq!(failure.len(), 1);
    assert_eq!(failure[0].event["error"]["code"], "input_too_long");
    hear("short");
    assert!(d.count(CONTEXT as usize).is_empty());
    let events = d.count(30);
    find(&events, "conversation.item.deleted");
    let (_, Work::Generate(prompt)) = d.job() else {
        panic!()
    };
    assert_eq!(contents(&prompt), ["short"]);
}

#[test]
fn partial_audio_updates_preserve_the_robot_controls_until_reset() {
    let d = Driver::new(Mode::Public, all());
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
    let d = Driver::new(
        Mode::Public,
        Selection::resolve([("stt", "whisper-base")]).unwrap(),
    );
    let configure = |settings| {
        d.send(json!({"type":"session.update","session":{"audio":{
            "input":{"turn_detection":settings}
        }}}))
    };
    find(&configure(Value::Null), "session.updated");
    find(&configure(json!({})), "error");
    let settings = configure(json!({"type":"server_vad","create_response":null}));
    let input = &find(&settings, "session.updated")["session"]["audio"]["input"];
    assert_eq!(input["turn_detection"]["create_response"], false);
    for invalid in [
        json!({"type":"server_vad","create_response":true}),
        json!({"type":"server_vad","prefix_padding_ms":MAX_TURN_SAMPLES / 16 + 1}),
        json!({"silence_duration_ms":30000,"prefix_padding_ms":0}),
        json!({"silence_duration_ms":20000,"prefix_padding_ms":10000}),
    ] {
        find(&configure(invalid), "error");
    }
    d.idle();
}

#[test]
fn replayed_held_audio_still_interrupts_pending_replies() {
    let d = Driver::new(Mode::Public, all());
    d.send(json!({"type":"session.update","session":{"instructions":"new","audio":{"input":{"format":{"rate":16000},"turn_detection":{"threshold":0.}}}}}));
    d.session.append(vec![0; 1024]).unwrap();
    d.send(json!({"type":"response.create"}));
    let events = d.count(12);
    find(&events, "input_audio_buffer.speech_started");
    d.idle();
}

#[test]
fn automatic_response_includes_edits_received_before_the_final_transcript() {
    let d = Driver::new(Mode::Public, all());
    d.session.0.borrow_mut().commit(vec![1; 512], true).unwrap();
    d.take();
    let stt = recognition(&d, 512);
    d.send(json!({"type":"session.update","session":{"instructions":"latest"}}));
    d.finish(&stt, ResultPart::Transcript("question".into()));
    find(&d.count(17), "session.updated");
    let (_, prompt) = d.generate();
    assert_eq!(contents(&prompt), ["latest", "question"]);
}

#[test]
fn pending_transcription_reserves_its_announced_item_id() {
    let d = Driver::new(Mode::Public, all());
    d.send(json!({"type":"session.update","session":{"instructions":"new"}}));
    let mut item = user("duplicate");
    item["item"]["id"] = "spoken".into();
    d.send(item);
    let mut state = d.session.0.borrow_mut();
    state.speech = Some("spoken".into());
    state.commit(vec![2; 512], false).unwrap();
    drop(state);
    let result = d.count(13);
    assert_eq!(
        find(&result, "error")["error"]["code"],
        "invalid_conversation_item"
    );
    let job = recognition(&d, 512);
    d.finish(&job, ResultPart::Transcript("heard".into()));
    let (_, p) = d.begin(json!({}));
    assert_eq!(contents(&p), ["new", "heard"]);
}

#[test]
fn missing_recognition_rejects_buffer_commands_without_invalidating_text() {
    let d = Driver::new(
        Mode::Public,
        Selection::resolve([("llm", "Qwen3.5-4B-Q4_K_M")]).unwrap(),
    );
    assert!(d.send(user("question")).is_empty());
    d.session
        .send(json!({"type":"input_audio_buffer.clear","event_id":"clear"}))
        .unwrap();
    d.session
        .reject_input(
            json!({"type":"input_audio_buffer.append","event_id":"append"}),
            "stt".into(),
        )
        .unwrap();
    d.session
        .send(json!({"type":"input_audio_buffer.commit","event_id":"commit"}))
        .unwrap();
    let events = d.count(20);
    assert_eq!(events[0].event["type"], "conversation.item.created");
    assert_eq!(events.len(), 4);
    for (event, op) in events[1..].iter().zip(["clear", "append", "commit"]) {
        let error = &event.event["error"];
        assert_eq!(error["param"], "stt");
        assert_eq!(error["event_id"], op);
    }
    let (_, prompt) = d.begin(json!({}));
    assert_eq!(contents(&prompt), ["question"]);
}
