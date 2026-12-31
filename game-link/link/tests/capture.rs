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
fn deferred_speech_without_a_speaker_does_not_block_the_next_press() {
    let mut c = Client::open(json!({"stt":STT,"tts":TTS,"interrupt_response":false}));
    c.player.silent = true;
    c.arm();
    c.hold(1, 20);
    c.send(json!({"seq":2,"type":"reply","response":{"conversation":"none","say":"Hello."}}));
    let (voice, Work::Speak(..)) = c.player.job() else {
        panic!()
    };
    voice.send(ResultPart::Pcm(vec![1; 1024]));
    c.step();
    c.write(&[c.report(3, 230, 320)]);
    c.transcribe("Wait.");
    let edge = c.sample.unwrap().before + Duration::from_millis(290);
    c.game.claim_talk_key(Some(edge), edge, None).unwrap();
    assert!(c.game.accept_press(&mut c.player).unwrap());
    assert!(voice.cancelled());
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
    c.player.heard = 2400;
    assert!(!c.player.playing());
    assert!(!c.game.accept_press(&mut c.player).unwrap());
    assert_eq!(record(&c.step(), 2, "done")["field"], "playback");
    assert!(!voice.cancelled());
    voice.send(ResultPart::Pcm(vec![1; 2400]));
    voice.send(ResultPart::Spoken);
    assert_eq!(record(&c.step(), 1, "done")["status"], "completed");
}

#[test]
fn a_transcript_can_only_continue_on_the_grant_that_recorded_it() {
    for available in [true, false] {
        let mut c = Client::open(json!({"stt":STT,"llm":LLM}));
        c.arm();
        c.hold(1, 30);
        c.game.show_mic(None);
        c.game.commit(c.player.session(), vec![10; 8000]).unwrap();
        let (job, Work::Recognize(..)) = c.player.job() else {
            panic!("expected recognition")
        };
        c.game.offer_desktop_voice(|_| available);
        c.game.offer_desktop_voice(|_| true);
        job.send(ResultPart::Transcript("Wait.".into(), None));
        let mail = c.step();
        assert_eq!(record(&mail, 1, "transcript")["text"], "Wait.");
        assert_eq!(mail["state"]["source"].as_u64(), available.then_some(1));
    }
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

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn a_mac_owner_change_precedes_released_audio_and_a_returned_transcript() {
    let owner = 77;
    for next in [None, Some((1 << 32) | owner), Some(owner)] {
        for returned in [false, true] {
            let mut c = Client::open(json!({"stt":STT,"llm":LLM}));
            let mut input = crate::macos::Input::default();
            c.arm();
            input.observe_release(&mut c.game, &mut c.player, Some(owner));
            c.hold(1, 30);
            if returned {
                c.transcribe("Hello.");
                c.write(&[
                    json!({"seq":2,"type":"reply","source":1,"response":{"user_text":"Hello."}}),
                ]);
            } else {
                // The session just regained room for a previously released hold.
                let voice = &mut c.game.binding.as_mut().unwrap().voice;
                voice.clip = Some((voice.held.take().unwrap(), vec![1; 8_000]));
            }
            input.observe_release(&mut c.game, &mut c.player, next);
            assert_eq!(c.player.jobs.next().is_some(), next == Some(owner));
            if next != Some(owner) {
                let mail = read(&c.game);
                if returned {
                    assert_eq!(record(&mail, 2, "done")["code"], "stale_source");
                } else {
                    assert_eq!(record(&mail, 1, "done")["status"], "cancelled");
                }
            }
        }
    }
}

#[test]
fn a_non_interrupting_press_must_start_after_playback() {
    // The speaker drained at 60 ms, before the first native down at 70.
    // Either observer can establish that the key was still up after drain.
    for (native_up, game_up, accepted) in [(50, 40, false), (65, 40, true), (50, 65, true)] {
        let mut c = Client::open(json!({"stt":STT,"tts":TTS,"interrupt_response":false}));
        c.arm();
        let at = |ms| c.sample.unwrap().before + Duration::from_millis(ms);
        let (end, lo, hi) = (at(60), at(native_up), at(70));
        c.player.last_sound = Some(end);
        c.send(c.report(1, game_up, 110));
        c.game.claim_talk_key(Some(lo), hi, None).unwrap();
        assert_eq!(c.game.accept_press(&mut c.player).unwrap(), accepted);
        if !accepted {
            let result = record(&c.step(), 1, "done");
            assert_eq!(result["code"], "busy");
            assert_eq!(result["field"], "playback");
        }
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn a_short_mac_capture_at_the_limit_notifies_without_submitting() {
    use boubou_runtime::audio::MIN_TURN_SAMPLES;
    for samples in [0, MIN_TURN_SAMPLES - 1, MIN_TURN_SAMPLES] {
        let mut c = Client::open(json!({"stt":STT}));
        c.arm();
        c.hold(1, 30);
        if let Some(pcm) = crate::macos::Input::limited(&mut c.game, samples) {
            c.game.commit(c.player.session(), pcm).unwrap();
        }
        let mail = c.step();
        let records = mail["records"].as_array().unwrap();
        assert_eq!(records[0]["type"] == "capture_limit", samples > 0);
        if samples < MIN_TURN_SAMPLES {
            assert_eq!(record(&mail, 1, "done")["status"], "cancelled");
            assert!(c.player.jobs.next().is_none());
        } else {
            assert!(matches!(c.player.job().1, Work::Recognize(..)));
        }
    }
}
