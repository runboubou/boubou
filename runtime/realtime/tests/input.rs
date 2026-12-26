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
    s.commit(vec![1; 512], Some(true)).unwrap();
    s.interrupt();
    s.commit(vec![2; 768], Some(true)).unwrap();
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
fn non_interrupting_endpoint_waits_for_old_reply_instead_of_losing_the_new_turn() {
    let d = Driver::new(Mode::Public, all());
    d.update(json!({"output_modalities":["text"],"audio":{"input":{"turn_detection":{"type":"server_vad","interrupt_response":false,"create_response":true}}}}));
    d.insert("first");
    let (old, _) = d.begin(json!({}));
    d.session
        .0
        .borrow_mut()
        .commit(vec![0; 512], Some(true))
        .unwrap();
    d.take();
    let id = recognition(&d, 512);
    d.finish(&id, ResultPart::Transcript("second".into()));
    d.session
        .0
        .borrow_mut()
        .commit(vec![0; 1024], Some(true))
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
fn failed_automatic_detection_does_not_block_a_committed_question_or_isolated_work() {
    let d = Driver::new(Mode::Public, all());
    d.insert("typed");
    d.session
        .0
        .borrow_mut()
        .commit(vec![0; 512], Some(true))
        .unwrap();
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
    assert!(d.finish(&old, ResultPart::Count(18)).is_empty());
    let events = d.finish(&too_big, ResultPart::Count(CONTEXT as usize));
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
    d.session
        .0
        .borrow_mut()
        .commit(vec![0; 512], Some(true))
        .unwrap();
    let id = recognition(&d, 512);
    d.finish(&id, ResultPart::Transcript("next".into()));
    done(
        &d.send(json!({"type":"response.cancel","response_id":rid})),
        "cancelled",
    );
    let (_, p) = d.generate();
    assert_eq!(contents(&p), ["first", "next"]);
}

#[test]
fn stt_only_vad_never_requests_an_implicit_reply() {
    let d = Driver::new(
        Mode::Public,
        Selection::resolve([("stt", "whisper-base")]).unwrap(),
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
fn passive_speech_cannot_authorize_a_pending_reply_to_refused_text() {
    let d = Driver::new(Mode::Public, all());
    d.update(json!({"audio":{"input":{"format":{"type":"audio/pcm","rate":16000},"turn_detection":{"type":"server_vad","threshold":0.5,"interrupt_response":false,"create_response":false}}}}));
    let overflow = utterance(&d, MAX_TURN_SAMPLES + 16000);
    assert_eq!(find(&overflow, "error")["error"]["code"], "audio_too_long");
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
