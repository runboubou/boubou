use super::*;

#[test]
fn queued_speech_waits_for_capture_and_playback_refuses_an_overlapping_hold() {
    let mut c = Client::open(json!({"stt":STT,"tts":TTS,"interrupt_response":false}));
    c.arm();
    c.send(json!({"seq":1,"type":"reply","response":{"conversation":"none","say":"Hello."}}));
    let (voice, Work::Speak(..)) = c.player.job() else {
        panic!()
    };
    c.hold(2, 20);
    voice.send(ResultPart::Pcm(vec![1; 1024]));
    voice.send(ResultPart::Pcm(vec![2; 4096]));
    voice.send(ResultPart::Spoken);
    c.step();
    assert!(!c.player.playing());
    assert!(!voice.cancelled());
    // Another hold can replace the first while the only PCM is deferred.
    c.hold(3, 230);
    let mail = c.transcribe("Wait.");
    assert_eq!(record(&mail, 1, "done")["status"], "completed");
    assert_eq!(record(&mail, 2, "done")["status"], "cancelled");
    assert_eq!(record(&mail, 3, "transcript")["text"], "Wait.");
    assert_eq!(c.player.items.front().unwrap().samples, 5120);
    c.send(c.report(4, 480, 570));
    let edge = c.sample.unwrap().before + Duration::from_millis(530);
    c.game.claim_talk_key(Some(edge), edge, None).unwrap();
    assert!(!c.game.accept_press(&mut c.player).unwrap());
    let refusal = record(&c.step(), 4, "done");
    assert_eq!(refusal["code"], "busy");
    assert_eq!(refusal["field"], "playback");
    assert_eq!(c.player.cuts, 0);
    assert!(c.player.playing());
}

#[test]
fn queued_audio_submitted_during_capture_waits_for_release() {
    for interrupt in [true, false] {
        let mut c = Client::open(json!({"stt":STT,"tts":TTS,"interrupt_response":interrupt}));
        c.arm();
        c.hold(1, 20);
        c.send(json!({"seq":2,"type":"reply","response":{"conversation":"none","say":"Hello."}}));
        let (voice, Work::Speak(..)) = c.player.job() else {
            panic!()
        };
        voice.send(ResultPart::Pcm(vec![1; 1024]));
        voice.send(ResultPart::Spoken);
        c.step();
        assert!(!c.player.playing());
        let mail = c.transcribe("Wait.");
        assert_eq!(record(&mail, 2, "done")["status"], "completed");
        assert_eq!(record(&mail, 1, "transcript")["text"], "Wait.");
        assert_eq!(c.player.items.front().unwrap().samples, 1024);
    }
}

#[test]
fn a_match_after_drain_still_rejects_an_edge_during_playback() {
    let mut c = Client::open(json!({"stt":STT,"tts":TTS,"interrupt_response":false}));
    c.arm();
    c.send(json!({"seq":1,"type":"reply","response":{"conversation":"none","say":"Hi."}}));
    c.synthesize("Hi.", 2400);
    c.send(c.report(2, 30, 120));
    let edge = c.sample.unwrap().before + Duration::from_millis(90);
    c.game.claim_talk_key(Some(edge), edge, None).unwrap();
    c.player.reports.push(c.player.items.pop_front().unwrap());
    c.step();
    assert!(!c.player.playing());
    assert!(!c.game.accept_press(&mut c.player).unwrap());
    assert_eq!(record(&c.step(), 2, "done")["field"], "playback");
}

#[test]
fn an_open_audio_item_is_still_in_use_between_chunks() {
    let mut c = Client::open(json!({"stt":STT,"tts":TTS,"interrupt_response":false}));
    c.arm();
    c.send(json!({"seq":1,"type":"reply","response":{"conversation":"none","say":"Hi. More."}}));
    let (voice, Work::Speak(..)) = c.player.job() else {
        panic!()
    };
    voice.send(ResultPart::Pcm(vec![1; 2400]));
    c.step();
    c.send(c.report(2, 30, 120));
    let edge = c.sample.unwrap().before + Duration::from_millis(90);
    c.game.claim_talk_key(Some(edge), edge, None).unwrap();
    // The speaker drained its samples but cannot report a still-open item.
    let open = c.player.items.pop_front().unwrap();
    assert!(!c.player.playing());
    assert!(!c.game.accept_press(&mut c.player).unwrap());
    assert_eq!(record(&c.step(), 2, "done")["field"], "playback");
    assert!(!voice.cancelled());
    c.player.items.push_back(open);
    voice.send(ResultPart::Pcm(vec![1; 2400]));
    voice.send(ResultPart::Spoken);
    assert_eq!(record(&c.step(), 1, "done")["status"], "completed");
}

#[test]
fn a_late_transcript_cannot_revive_a_press_older_than_a_recorded_input() {
    let mut c = Client::open(json!({"stt":STT,"llm":LLM}));
    c.arm();
    c.hold(1, 30);
    c.send(json!({"seq":2,"type":"record","user_text":"Newer."}));
    record(&c.count(), 2, "recorded");
    assert_eq!(
        record(&c.transcribe("Older."), 1, "transcript")["text"],
        "Older."
    );
    let late = c.send(json!({"seq":3,"type":"reply","source":1,"response":{"user_text":"Older."}}));
    assert_eq!(record(&late, 3, "done")["code"], "stale_source");
    assert!(c.player.jobs.next().is_none());
}

#[test]
fn a_delayed_native_match_cannot_displace_a_newer_guarded_question() {
    for interrupt in [true, false] {
        let mut c = Client::open(json!({"stt":STT,"llm":LLM,"interrupt_response":interrupt}));
        c.arm();
        let after = c.step()["state"]["position"].clone();
        c.write(&[
            c.report(1, 30, 120),
            json!({"seq":2,"type":"reply","response":{"user_text":"Newer.","after":after}}),
        ]);
        assert_eq!(c.step()["through"], 2);
        let edge = c.sample.unwrap().before + Duration::from_millis(90);
        c.game.claim_talk_key(Some(edge), edge, None).unwrap();
        assert!(!c.game.accept_press(&mut c.player).unwrap());
        let mail = c.count();
        assert_eq!(record(&mail, 1, "done")["status"], "cancelled");
        record(&mail, 2, "input");
    }
}

#[test]
fn a_guarded_question_retires_an_older_source_even_before_counting() {
    for interrupt in [true, false] {
        let mut c = Client::open(json!({"stt":STT,"llm":LLM,"interrupt_response":interrupt}));
        c.arm();
        c.hold(1, 30);
        let after = c.step()["state"]["position"].clone();
        c.game.commit(c.player.session(), vec![10; 8000]).unwrap();
        let (clip, Work::Recognize(..)) = c.player.job() else {
            panic!()
        };
        c.send(json!({"seq":2,"type":"reply","response":{"user_text":"Newer.","after":after}}));
        clip.send(ResultPart::Transcript("Older.".into(), None));
        let mail = c.step();
        assert_eq!(record(&mail, 1, "transcript")["text"], "Older.");
        let late =
            c.send(json!({"seq":3,"type":"reply","source":1,"response":{"user_text":"Older."}}));
        assert_eq!(record(&late, 3, "done")["code"], "stale_source");
        record(&c.count(), 2, "input");
    }
}

#[test]
fn a_lookup_during_a_hold_does_not_retire_the_question() {
    let mut c = Client::open(json!({"stt":STT,"llm":LLM}));
    c.arm();
    c.hold(1, 30);
    let exchange = json!({"type":"function_exchange","items":[
        {"type":"function_call","call_id":"c1","name":"light","arguments":"{}"},
        {"type":"function_call_output","call_id":"c1","output":"on"}]});
    c.send(json!({"seq":2,"type":"record","user_text":null,"item":exchange}));
    record(&c.count(), 2, "recorded");
    record(&c.transcribe("Hello."), 1, "transcript");
    c.send(json!({"seq":3,"type":"reply","source":1,"response":{"user_text":"Hello."}}));
    record(&c.count(), 3, "input");
}
