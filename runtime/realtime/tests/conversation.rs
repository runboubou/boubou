use super::*;

fn heard(d: &Driver, item: &Value, ms: u64) {
    find(&d.send(json!({"type":"conversation.item.truncate","item_id":item,"audio_end_ms":ms,"content_index":0})),"conversation.item.truncated");
}

#[test]
fn a_sentence_can_play_before_generation_and_synthesis_end_without_replaying_a_tail() {
    let d = Driver::new(Mode::Public, all());
    d.update(json!({"audio":{"output":{"format":{"type":"audio/pcm","rate":16000}}}}));
    let (generate, _) = d.begin(json!({}));
    d.finish(&generate, ResultPart::Text("One.".into()));
    d.idle();
    let events = d.finish(&generate, ResultPart::Text(" Two".into()));
    find(&events, "response.output_audio_transcript.delta");
    let (voice, Work::Speak(line)) = d.job() else {
        panic!("expected the first sentence")
    };
    assert_eq!(line, "One.");
    let events = d.finish(&voice, ResultPart::Pcm(vec![89; 768]));
    let part = find(&events, "response.output_audio.delta");
    let len = events[0].pcm.as_ref().unwrap().len();
    assert!(len > 0 && len < 512);
    heard(&d, &part["item_id"], 0);
    let cancelled = d.cancel();
    assert!(cancelled.iter().all(|e| e.pcm.is_none()));
    done(&cancelled, "cancelled");
    assert!(voice.load(Ordering::Acquire) && generate.load(Ordering::Acquire));
    assert!(d.finish(&voice, ResultPart::Pcm(vec![77; 768])).is_empty());
    assert!(
        d.finish(&generate, ResultPart::Finished(Finish::Stop))
            .is_empty()
    );
    d.idle();
    let (generate, p) = d.begin(json!({}));
    assert!(p.messages.is_empty());
    let (voice, _) = d.read(&generate, "Replacement.");
    let mut delivered = d.finish(&voice, ResultPart::Pcm(vec![55; 768]));
    delivered.extend(d.finish(&voice, ResultPart::Spoken));
    done(&delivered, "completed");
    assert_eq!(
        delivered
            .iter()
            .filter_map(|e| e.pcm.as_ref().map(Vec::len))
            .sum::<usize>(),
        512
    );
}

#[test]
fn queued_audio_corrections_invalidate_a_pending_count_and_rebuild_the_exact_next_input() {
    let d = Driver::new(Mode::Public, all());
    let mut items = vec![];
    for line in ["Alpha beta gamma delta.", "Never heard."] {
        let (generate, _) = d.begin(json!({}));
        let (voice, item) = d.read(&generate, line);
        items.push(item);
        d.finish(&voice, ResultPart::Pcm(vec![200; 48000]));
        done(&d.finish(&voice, ResultPart::Spoken), "completed");
    }
    d.send(json!({"type":"response.create"}));
    let (first, _) = d.job();
    heard(&d, &items[0], 1000);
    let (second, _) = d.job();
    heard(&d, &items[1], 0);
    for count in [first, second] {
        assert!(count.load(Ordering::Acquire));
        assert!(d.finish(&count, ResultPart::Count(100)).is_empty());
    }
    // A new correction can arrive before the worker takes the revised count.
    heard(&d, &items[1], 2000);
    heard(&d, &items[1], 0);
    let (_, prompt) = d.generate();
    assert_eq!(contents(&prompt), ["Alpha beta"]);
}

#[test]
fn late_offset_after_cancellation_can_replace_the_estimate_but_never_add_unsent_text() {
    let d = Driver::new(Mode::Public, all());
    d.insert("committed");
    let (generate, _) = d.begin(json!({}));
    let events = d.finish(
        &generate,
        ResultPart::Text("First line. Still generating".into()),
    );
    let item = &find(&events, "response.output_item.added")["item"]["id"];
    let (voice, _) = d.job();
    d.finish(&voice, ResultPart::Pcm(vec![50; 24000]));
    d.finish(&voice, ResultPart::Spoken);
    done(&d.cancel(), "cancelled");
    heard(&d, item, 1000);
    let (_, p) = d.begin(json!({}));
    assert_eq!(contents(&p), ["committed", "First line."]);
}

#[test]
fn isolated_reading_background_ask_and_incomplete_replies_stay_out_of_the_next_prompt() {
    let d = Driver::new(Mode::Game, all());
    d.insert("ordinary");
    d.send(json!({"type":"boubou.link.speak","text":"An exact line.","event_id":"ask"}));
    let (voice, Work::Speak(line)) = d.job() else {
        panic!("expected speech only")
    };
    assert_eq!(line, "An exact line.");
    d.finish(&voice, ResultPart::Pcm(vec![34; 4096]));
    done(&d.finish(&voice, ResultPart::Spoken), "completed");
    let (g,p)=d.begin(json!({"conversation":"none","input":[user("separate")["item"]],"output_modalities":["text"],"tools":[],"tool_choice":"none"}));
    assert_eq!(contents(&p), ["separate"]);
    d.finish(&g, ResultPart::Text("secret".into()));
    done(
        &d.finish(&g, ResultPart::Finished(Finish::Stop)),
        "completed",
    );
    let (g, _) = d.begin(json!({"output_modalities":["text"]}));
    d.finish(&g, ResultPart::Text("incomplete".into()));
    done(
        &d.finish(&g, ResultPart::Finished(Finish::Length)),
        "incomplete",
    );
    let (g, _) = d.begin(json!({}));
    done(&d.finish(&g, ResultPart::Failed), "failed");
    let (_, p) = d.begin(json!({}));
    assert_eq!(contents(&p), ["ordinary"]);
}

#[test]
fn terminating_a_whole_word_at_its_boundary_keeps_that_word() {
    let mut playback = history::Playback::new(24000);
    playback.samples = 48000;
    playback.sentences.push(("First next".into(), 48000));
    assert_eq!(playback.heard(1000), "First");
    assert_eq!(playback.heard(999), "");
    playback.samples = 12000;
    assert_eq!(playback.heard(u64::MAX), "");
}

#[test]
fn a_closing_symbol_alone_does_not_start_a_second_speech_job() {
    let d = Driver::new(Mode::Public, all());
    let (g, _) = d.begin(json!({}));
    d.finish(&g, ResultPart::Text("Hello! 😊".into()));
    let (voice, Work::Speak(line)) = d.job() else {
        panic!()
    };
    assert_eq!(line, "Hello!");
    d.finish(&g, ResultPart::Finished(Finish::Stop));
    d.finish(&voice, ResultPart::Pcm(vec![30; 1000]));
    done(&d.finish(&voice, ResultPart::Spoken), "completed");
    d.idle();
}

#[test]
fn a_symbol_between_sentences_does_not_discard_the_last_sentence() {
    let d = Driver::new(Mode::Public, all());
    let (g, _) = d.begin(json!({}));
    d.finish(&g, ResultPart::Text("First. 😊! Last line.".into()));
    let (first, Work::Speak(line)) = d.job() else {
        panic!()
    };
    assert_eq!(line, "First.");
    d.finish(&g, ResultPart::Finished(Finish::Stop));
    d.finish(&first, ResultPart::Pcm(vec![1; 24000]));
    assert!(d.finish(&first, ResultPart::Spoken).is_empty());
    let (last, Work::Speak(line)) = d.job() else {
        panic!()
    };
    assert_eq!(line, "Last line.");
    d.finish(&last, ResultPart::Pcm(vec![1; 24000]));
    done(&d.finish(&last, ResultPart::Spoken), "completed");
}

#[test]
fn cancelling_while_notifying_history_deletions_cannot_create_a_reply() {
    let d = Driver::new(Mode::Public, all());
    d.insert("old");
    let (g, _) = d.begin(json!({"output_modalities":["text"]}));
    d.finish(&g, ResultPart::Text("answer".into()));
    d.finish(&g, ResultPart::Finished(Finish::Stop));
    d.insert("new");
    d.send(json!({"type":"response.create"}));
    d.count(CONTEXT as usize);
    let (count, Work::Count(_)) = d.job() else {
        panic!()
    };
    d.updates.send((count, ResultPart::Count(100))).unwrap();
    assert_eq!(
        d.session.read().unwrap().unwrap().event["type"],
        "conversation.item.deleted"
    );
    assert!(
        d.cancel()
            .iter()
            .all(|e| e.event["type"] == "conversation.item.deleted")
    );
    let (g, _) = d.job();
    assert!(g.load(Ordering::Acquire));
    assert!(d.finish(&g, ResultPart::Text("late".into())).is_empty());
}

#[test]
fn a_late_offset_invalidates_dependent_generation_only() {
    for isolated in [true, false] {
        let d = Driver::new(Mode::Public, all());
        d.insert("question");
        let (g, _) = d.begin(json!({}));
        let (v, item) = d.read(&g, "An unheard line.");
        d.finish(&v, ResultPart::Pcm(vec![2; 48000]));
        done(&d.finish(&v, ResultPart::Spoken), "completed");
        d.insert("next");
        let conversation = if isolated { "none" } else { "auto" };
        let (next, p) = d.begin(json!({"conversation":conversation,"output_modalities":["text"]}));
        assert_eq!(contents(&p).contains(&"An unheard line."), !isolated);
        let events =
            d.send(json!({"type":"conversation.item.truncate","item_id":item,"audio_end_ms":0}));
        find(&events, "conversation.item.truncated");
        if !isolated {
            done(&events, "cancelled");
        }
        let late = d.finish(&next, ResultPart::Text("late".into()));
        assert_eq!(late.is_empty(), !isolated);
        if isolated {
            d.cancel();
        }
        let (_, p) = d.begin(json!({}));
        assert_eq!(contents(&p), ["question", "next"]);
    }
}

#[test]
fn rejected_text_cannot_replay_the_previous_instruction() {
    let d = Driver::new(Mode::Public, all());
    d.insert("earlier input");
    d.send(user("over budget"));
    d.send(json!({"type":"response.create"}));
    let errors = d.count(CONTEXT as usize);
    assert_eq!(errors[0].event["error"]["code"], "input_too_long");
    assert_eq!(errors[1].event["error"]["param"], "input");
    d.idle();
    let mut instruction = user("policy");
    instruction["item"]["role"] = "system".into();
    d.send(instruction);
    find(&d.count(30), "conversation.item.created");
    find(&d.send(json!({"type":"response.create"})), "error");
    d.insert("replacement");
    let (_, p) = d.begin(json!({}));
    assert_eq!(contents(&p), ["earlier input", "policy", "replacement"]);
}

#[test]
fn stopping_a_specific_item_clears_its_remaining_playback_time() {
    for complete in [false, true] {
        let d = Driver::new(Mode::Public, all());
        let (g, _) = d.begin(json!({}));
        let (voice, _) = d.read(&g, "A long line.");
        let events = d.finish(&voice, ResultPart::Pcm(vec![88; 96000]));
        let part = find(&events, "response.output_audio.delta");
        assert!(d.session.0.borrow().queued_until > Instant::now());
        if complete {
            d.finish(&voice, ResultPart::Spoken);
            heard(&d, &part["item_id"], 0);
        } else {
            done(
                &d.send(json!({"type":"response.cancel", "response_id":part["response_id"]})),
                "cancelled",
            );
        }
        assert!(d.session.0.borrow().queued_until <= Instant::now());
    }
}

#[test]
fn repeated_cancels_keep_only_the_latest_job_while_a_worker_is_busy() {
    let d = Driver::new(Mode::Public, all());
    for _ in 0..32 {
        d.send(json!({"type":"response.create"}));
        assert!(d.cancel().is_empty());
    }
    let (current, _) = d.begin(json!({"output_modalities":["text"]}));
    d.idle();
    d.finish(&current, ResultPart::Text("Ready".into()));
    done(
        &d.finish(&current, ResultPart::Finished(Finish::Stop)),
        "completed",
    );
}

#[test]
fn an_app_line_queues_without_shortening_the_reply_still_playing() {
    let d = Driver::new(Mode::Game, all());
    let (g, _) = d.begin(json!({}));
    let (voice, _) = d.read(&g, "Still playing.");
    d.finish(&voice, ResultPart::Pcm(vec![38; 48000]));
    done(&d.finish(&voice, ResultPart::Spoken), "completed");
    d.send(json!({"type":"boubou.link.speak","text":"Next line.","event_id":"reply"}));
    let (voice, _) = d.job();
    d.finish(&voice, ResultPart::Pcm(vec![39; 24000]));
    done(&d.finish(&voice, ResultPart::Spoken), "completed");
    let (_, p) = d.begin(json!({}));
    assert_eq!(contents(&p), ["Still playing."]);
}

#[test]
fn cancelling_between_item_events_pairs_the_markers_without_delivering_a_delta() {
    let d = Driver::new(Mode::Public, all());
    let (g, _) = d.begin(json!({}));
    d.updates
        .send((g, ResultPart::Text("Pending.".into())))
        .unwrap();
    assert_eq!(
        d.session.read().unwrap().unwrap().event["type"],
        "response.output_item.added"
    );
    let events = d.cancel();
    assert_eq!(events[0].event["type"], "response.content_part.added");
    find(&events, "response.content_part.done");
    find(&events, "response.output_item.done");
    done(&events, "cancelled");
    assert!(
        !events
            .iter()
            .any(|e| e.pcm.is_some() || e.event.get("delta").is_some())
    );
    let (_, next) = d.begin(json!({}));
    assert!(next.messages.is_empty());
}
