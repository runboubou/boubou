use super::*;

#[test]
fn budget_updates_confirm_the_binding_and_count_the_exact_next_prompt() {
    let d = Driver::new(Mode::Public, all());
    let apply = |total, instructions: &str| {
        d.send(json!({"type":"session.update","session":{
            "instructions":instructions,"context_budget":{"total_tokens":total}
        }}))
    };
    for total in [2000, 4000, 10000, 33002] {
        assert!(apply(total, "keep").is_empty());
        let events = d.count(100);
        let updated = find(&events, "session.updated");
        assert_eq!(
            updated["context_budget_confirmed"],
            json!({"total_tokens":total,"maximum_tokens":262144})
        );
    }
    let refused = apply(262145, "lose");
    let error = &find(&refused, "error")["error"];
    assert_eq!(error["param"], "session.context_budget.total_tokens");
    assert_eq!(
        (error["minimum"].as_u64(), error["maximum"].as_u64()),
        (Some(1025), Some(262144))
    );
    d.idle();

    assert!(apply(2000, "lose").is_empty());
    assert_eq!(
        find(&d.count(2500), "error")["error"]["code"],
        "input_too_long"
    );
    assert!(apply(65536, "lose").is_empty());
    let (id, _) = d.job();
    assert_eq!(
        find(&d.finish(&id, ResultPart::Capacity), "error")["error"]["code"],
        "insufficient_capacity"
    );
    assert!(
        d.send(json!({"type":"response.create","response":{"max_output_tokens":9000}}))
            .is_empty()
    );
    find(&d.count(24002), "response.created");
    let (id, Work::Generate(prompt)) = d.job() else {
        panic!()
    };
    assert_eq!(contents(&prompt), ["keep"]);
    assert_eq!((prompt.context_tokens, prompt.max_tokens), (33002, 9000));
    let events = d.finish(&id, ResultPart::Capacity);
    let failure = &find(&events, "response.done")["response"];
    assert_eq!(failure["status"], "failed");
    assert_eq!(
        failure["status_details"]["error"]["code"],
        "insufficient_capacity"
    );
    d.send(json!({"type":"response.create","response":{"max_output_tokens":9000}}));
    find(&d.count(24003), "error");
    let (_, prompt) = d.begin(json!({"max_output_tokens":"inf"}));
    assert_eq!(
        (prompt.context_tokens, prompt.max_tokens),
        (33002, 33002 - 80)
    );
    d.cancel();
    assert_eq!(
        d.update(json!({"context_budget":{}}))["context_budget"]["total_tokens"],
        8192
    );
}

#[test]
fn an_uncapped_reply_must_fit_after_the_rendered_prompt_is_counted() {
    let d = Driver::new(Mode::Public, all());
    let start = |description: &str| {
        d.send(json!({"type":"response.create","response":{
            "tools":[{"type":"function","name":"unused","description":description}],
            "tool_choice":"none","max_output_tokens":"inf"
        }}));
        let (id, Work::Count(prompt)) = d.job() else {
            panic!()
        };
        (id, prompt)
    };
    let (_, empty) = start("");
    d.cancel();
    let padding =
        crate::generation::MAX_PROMPT - serde_json::to_vec(&(false, empty)).unwrap().len();
    let (count, _) = start(&"x".repeat(padding));
    let refused = d.finish(&count, ResultPart::Count(Some(80)));
    assert_eq!(find(&refused, "error")["error"]["code"], "input_too_long");
    d.idle();
}

#[test]
fn a_small_explicit_budget_and_text_language_follow_the_selected_output() {
    let d = Driver::new(Mode::Public, all());
    let invalid = d.send(json!({"type":"session.update","session":{
        "context_budget":{"total_tokens":512},"max_output_tokens":0
    }}));
    let error = &find(&invalid, "error")["error"];
    assert_eq!(error["param"], "session.max_output_tokens");
    assert_eq!(error["maximum"], 511);
    let settings = d.update(
        json!({"context_budget":{"total_tokens":512},"max_output_tokens":64,
        "reply_language":"ZH","output_modalities":["text"],"temperature":2.5,"top_p":0.4}),
    );
    assert_eq!(settings["reply_language"], "zh");
    let bad = d.send(json!({"type":"response.create","response":{"output_modalities":["audio"]}}));
    assert_eq!(
        find(&bad, "error")["error"]["param"],
        "response.reply_language"
    );
    let (_, prompt) = d.begin(json!({}));
    assert_eq!((prompt.context_tokens, prompt.max_tokens), (512, 64));
    assert_eq!((prompt.temperature, prompt.top_p), (2.5, 0.4));
    assert_eq!(contents(&prompt), ["Reply in Chinese."]);
}

fn heard(d: &Driver, item: &Value, ms: u64) {
    find(&d.send(json!({"type":"conversation.item.truncate","item_id":item,"audio_end_ms":ms,"content_index":0})),"conversation.item.truncated");
}

#[test]
fn a_list_marker_or_title_is_not_a_separate_speech_job() {
    let d = Driver::new(Mode::Public, all());
    let (generate, _) = d.begin(json!({}));
    for delta in ["1.", " Ask Dr.", " J.", " Smith about 3.14.", " Next"] {
        d.finish(&generate, ResultPart::Text(delta.into()));
        if delta != " Next" {
            d.idle();
        }
    }
    let (_, Work::Speak(_, _, line)) = d.job() else {
        panic!()
    };
    assert_eq!(line, "1. Ask Dr. J. Smith about 3.14.");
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
    let (voice, Work::Speak(_, _, line)) = d.job() else {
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
fn playback_corrections_wait_for_resize_but_precede_the_next_response() {
    let d = Driver::new(Mode::Public, all());
    let (g, _) = d.begin(json!({}));
    let (voice, item) = d.read(&g, "Alpha beta gamma delta.");
    d.finish(&voice, ResultPart::Pcm(vec![200; 48000]));
    d.finish(&voice, ResultPart::Spoken);
    heard(&d, &item, 0);
    d.send(json!({"type":"session.update","session":{"context_budget":{"total_tokens":33002}}}));
    let (count, Work::Count(_)) = d.job() else {
        panic!()
    };
    d.send(json!({"type":"response.create"}));
    for ms in [2000, 1000] {
        assert!(
            d.send(json!({"type":"conversation.item.truncate","item_id":item,"audio_end_ms":ms}))
                .is_empty()
        );
    }
    assert!(!count.load(Ordering::Acquire));
    let events = d.finish(&count, ResultPart::Count(Some(16)));
    assert_eq!(events[0].event["type"], "session.updated");
    assert_eq!(events[1].event["audio_end_ms"], 2000);
    assert_eq!(events[2].event["audio_end_ms"], 1000);
    let (_, prompt) = d.generate();
    assert_eq!(prompt.context_tokens, 33002);
    assert_eq!(contents(&prompt), ["Alpha beta"]);
}

#[test]
fn stopping_playback_rechecks_a_refused_settings_count_after_the_resize_settles() {
    let d = Driver::new(Mode::Public, all());
    let (generate, _) = d.begin(json!({}));
    let (voice, _) = d.read(&generate, "Unheard.");
    d.finish(&voice, ResultPart::Pcm(vec![200; 48000]));
    done(&d.finish(&voice, ResultPart::Spoken), "completed");

    d.send(
        json!({"type":"session.update","session":{"context_budget":{"total_tokens":512},
        "max_output_tokens":64}}),
    );
    let (old, Work::Count(prompt)) = d.job() else {
        panic!()
    };
    assert_eq!(contents(&prompt), ["Unheard."]);
    d.cancel();
    assert!(!old.load(Ordering::Acquire));
    assert!(d.finish(&old, ResultPart::Count(Some(510))).is_empty());
    let (new, Work::Count(prompt)) = d.job() else {
        panic!()
    };
    assert!(prompt.messages.is_empty());
    find(
        &d.finish(&new, ResultPart::Count(Some(20))),
        "session.updated",
    );
    let (_, prompt) = d.begin(json!({}));
    assert_eq!(prompt.context_tokens, 512);
}

#[test]
fn cancelling_after_playback_does_not_mark_a_heard_answer_as_unheard() {
    let d = Driver::new(Mode::Public, all());
    d.insert("question");
    let (generate, _) = d.begin(json!({}));
    let (voice, item) = d.read(&generate, "Heard.");
    d.finish(&voice, ResultPart::Pcm(vec![200; 480]));
    done(&d.finish(&voice, ResultPart::Spoken), "completed");
    d.session.0.borrow_mut().history.items[1]
        .playback
        .as_mut()
        .unwrap()
        .until = Some(Instant::now());
    d.cancel();
    find(
        &d.send(json!({"type":"conversation.item.delete","item_id":item})),
        "conversation.item.deleted",
    );
    d.insert("next");
    let (_, p) = d.begin(json!({}));
    assert_eq!(contents(&p), ["question", "next"]);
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
        assert!(d.finish(&count, ResultPart::Count(Some(100))).is_empty());
    }
    // A new correction can arrive before the worker takes the revised count.
    heard(&d, &items[1], 2000);
    heard(&d, &items[1], 0);
    let (_, prompt) = d.generate();
    assert_eq!(contents(&prompt), ["Alpha beta"]);
}

#[test]
fn stopping_queued_speech_recounts_an_incoming_message_before_trimming_history() {
    let d = Driver::new(Mode::Public, all());
    d.insert("original question");
    let (generate, _) = d.begin(json!({}));
    let (voice, _) = d.read(&generate, "Unheard.");
    d.finish(&voice, ResultPart::Pcm(vec![200; 48000]));
    done(&d.finish(&voice, ResultPart::Spoken), "completed");

    d.send(user("next"));
    let (old, _) = d.job();
    d.cancel();
    assert!(d.finish(&old, ResultPart::Count(None)).is_empty());
    let (_, Work::Count(prompt)) = d.job() else {
        panic!("expected a revised count")
    };
    let messages = contents(&prompt);
    assert_eq!(messages[0], "original question");
    assert!(messages[1].contains("cancelled"));
    assert_eq!(messages[2], "next");
}

#[test]
fn only_a_deliberate_stop_marks_an_unheard_request_in_the_next_prompt() {
    for (mode, stopped) in [
        (Mode::Public, true),
        (Mode::Game, true),
        (Mode::Game, false),
    ] {
        let d = Driver::new(mode, all());
        let id = d.insert("old request");
        let (job, _) = d.begin(json!({}));
        let cancel = if mode == Mode::Game {
            crate::audio::gaps::cancel(stopped)
        } else {
            json!({"type":"response.cancel","event_id":"client-42"})
        };
        done(&d.send(cancel), "cancelled");
        assert!(
            d.finish(&job, ResultPart::Text("Too late".into()))
                .is_empty()
        );
        let retrieved = d.send(json!({"type":"conversation.item.retrieve","item_id":id}));
        assert_eq!(
            history::text(&find(&retrieved, "conversation.item.retrieved")["item"]),
            "old request"
        );
        d.insert("new request");
        let (_, p) = d.begin(json!({}));
        let messages = contents(&p);
        assert_eq!(messages.first(), Some(&"old request"));
        assert_eq!(messages.last(), Some(&"new request"));
        assert_eq!(messages.len(), if stopped { 3 } else { 2 });
        if stopped {
            assert!(messages[1].contains("cancelled"));
        }
    }
}

#[test]
fn an_explicit_retry_after_a_stop_answers_the_original_request() {
    let d = Driver::new(Mode::Public, all());
    d.insert("retry");
    d.begin(json!({}));
    done(&d.cancel(), "cancelled");
    let (g, p) = d.begin(json!({"output_modalities":["text"]}));
    assert_eq!(contents(&p), ["retry"]);
    d.finish(&g, ResultPart::Text("answer".into()));
    done(
        &d.finish(&g, ResultPart::Finished(Finish::Stop)),
        "completed",
    );
    d.insert("next");
    let (_, p) = d.begin(json!({}));
    assert_eq!(contents(&p), ["retry", "answer", "next"]);
}

#[test]
fn stopping_during_the_prompt_count_marks_only_a_spoken_history_reply() {
    for (mode, options, stopped, marked) in [
        (Mode::Public, json!({}), true, true),
        (Mode::Game, json!({}), true, true),
        (Mode::Game, json!({}), false, false),
        (
            Mode::Public,
            json!({"output_modalities":["text"]}),
            true,
            false,
        ),
        (Mode::Public, json!({"conversation":"none"}), true, false),
        (
            Mode::Public,
            json!({"input":[user("other")["item"]]}),
            true,
            false,
        ),
    ] {
        let d = Driver::new(mode, all());
        d.insert("first");
        d.send(json!({"type":"response.create","event_id":"pending","response":options}));
        let (count, _) = d.job();
        let events = d.send(crate::audio::gaps::cancel(stopped));
        if mode == Mode::Game {
            let error = &find(&events, "error")["error"];
            assert_eq!(error["code"], "response_cancelled");
            assert_eq!(error["event_id"], "pending");
            d.send(json!({"type":"boubou.link.end_turn"}));
        } else {
            assert!(events.is_empty());
        }
        assert!(count.load(Ordering::Acquire));
        assert!(d.finish(&count, ResultPart::Count(Some(20))).is_empty());
        d.idle();
        d.insert("next");
        let (_, p) = d.begin(json!({}));
        let messages = contents(&p);
        assert_eq!(messages.len(), if marked { 3 } else { 2 });
        assert_eq!(messages[1].contains("cancelled"), marked);
    }
}

#[test]
fn stopping_a_completed_but_unplayed_reply_marks_only_its_request() {
    for (mode, cancel, stopped) in [
        (Mode::Public, None, true),
        (Mode::Public, Some(json!({"type":"response.cancel"})), true),
        (
            Mode::Public,
            Some(json!({"type":"response.cancel","stopped":false})),
            false,
        ),
        (Mode::Game, None, false),
        (
            Mode::Game,
            Some(json!({"type":"boubou.link.hold","event_id":"press"})),
            true,
        ),
    ] {
        let d = Driver::new(mode, all());
        d.insert("old");
        let (g, _) = d.begin(json!({}));
        let (voice, item) = d.read(&g, "Not played.");
        d.finish(&voice, ResultPart::Pcm(vec![12; 24000]));
        done(&d.finish(&voice, ResultPart::Spoken), "completed");
        // A buffered client can be behind the estimated end of playback.
        d.session.0.borrow_mut().history.items[1]
            .playback
            .as_mut()
            .unwrap()
            .until = Some(Instant::now());
        if let Some(event) = cancel {
            assert!(d.send(event).is_empty());
            // The playback report can race the next question.
            d.insert("next");
            heard(&d, &item, 0);
        } else {
            heard(&d, &item, 0);
            d.insert("next");
        }
        let (_, p) = d.begin(json!({}));
        let messages = contents(&p);
        assert_eq!(messages.first(), Some(&"old"));
        assert_eq!(messages.last(), Some(&"next"));
        assert_eq!(messages.len(), if stopped { 3 } else { 2 });
        if stopped {
            assert!(messages[1].contains("cancelled"));
        }
    }
}

#[test]
fn committed_context_cannot_hide_a_deliberate_stop_of_queued_audio() {
    for role in ["user", "system"] {
        let d = Driver::new(Mode::Public, all());
        d.insert("old");
        let (g, _) = d.begin(json!({}));
        let (voice, item) = d.read(&g, "Unheard.");
        d.finish(&voice, ResultPart::Pcm(vec![8; 24000]));
        done(&d.finish(&voice, ResultPart::Spoken), "completed");
        let mut update = user("context");
        update["item"]["role"] = role.into();
        d.send(update);
        find(&d.count(20), "conversation.item.created");
        d.cancel();
        heard(&d, &item, 0);
        if role == "system" {
            d.insert("next");
        }
        let (_, p) = d.begin(json!({}));
        let messages = contents(&p);
        assert!(messages[messages.len() - 2].contains("cancelled"), "{role}");
    }
}

#[test]
fn a_later_stop_does_not_cancel_the_question_before_a_pause() {
    for (audio, counting) in [(false, false), (true, false), (false, true)] {
        let d = Driver::new(Mode::Public, all());
        d.insert("first");
        let (g, _) = d.begin(json!({}));
        let (voice, _) = d.read(&g, "Unheard.");
        d.finish(&voice, ResultPart::Pcm(vec![7; 48000]));
        done(&d.finish(&voice, ResultPart::Spoken), "completed");
        let mut expected = vec!["first"];
        if counting {
            // Successive inputs can share a turn if counting is interrupted.
            d.insert("intervening");
            expected.push("intervening");
            d.send(json!({"type":"response.create"}));
            d.job();
        }
        d.send(crate::audio::gaps::cancel(false));
        d.insert("second");
        expected.push("second");
        let modality = if audio { "audio" } else { "text" };
        d.begin(json!({"output_modalities":[modality]}));
        done(&d.cancel(), "cancelled");
        d.insert("third");
        let (_, p) = d.begin(json!({}));
        let messages = contents(&p);
        assert_eq!(&messages[..expected.len()], expected);
        assert_eq!(messages.len(), expected.len() + 1 + usize::from(audio));
        assert_eq!(messages[expected.len()].contains("cancelled"), audio);
    }
}

#[test]
fn a_global_stop_accounts_for_each_unheard_reply_in_the_player_queue() {
    for pause in [false, true] {
        let d = Driver::new(Mode::Public, all());
        let mut items = vec![];
        for question in ["first", "second"] {
            d.insert(question);
            let (g, _) = d.begin(json!({}));
            let (voice, item) = d.read(&g, "Unheard.");
            d.finish(&voice, ResultPart::Pcm(vec![8; 48000]));
            done(&d.finish(&voice, ResultPart::Spoken), "completed");
            items.push(item);
        }
        if pause {
            d.send(crate::audio::gaps::cancel(false));
        }
        d.cancel();
        for item in &items {
            heard(&d, item, 0);
        }
        d.insert("third");
        let (_, p) = d.begin(json!({}));
        let messages = contents(&p);
        assert_eq!(messages.len(), 5);
        assert!(messages[1].contains("cancelled") && messages[3].contains("cancelled"));
    }
}

#[test]
fn stopping_a_paused_reply_recounts_the_next_question_but_keeps_retries() {
    use crate::audio::gaps::cancel;
    for retry in [false, true] {
        let d = Driver::new(Mode::Public, all());
        d.insert("first");
        let (g, _) = d.begin(json!({}));
        let (voice, item) = d.read(&g, "Unheard.");
        d.finish(&voice, ResultPart::Pcm(vec![7; 48000]));
        done(&d.finish(&voice, ResultPart::Spoken), "completed");
        d.send(cancel(false));
        if !retry {
            d.send(user("next"));
        }
        let pending = (!retry).then(|| d.job().0);
        d.send(cancel(true));
        if let Some(old) = pending {
            assert!(old.load(Ordering::Acquire));
            find(&d.count(30), "conversation.item.created");
        }
        let (fresh, p) = d.begin(json!({}));
        let messages = contents(&p);
        if retry {
            assert_eq!(messages, ["first"]);
        } else {
            assert_eq!(messages.len(), 3);
            assert!(messages[1].contains("cancelled"));
        }
        for _ in 0..2 {
            heard(&d, &item, 0);
            assert!(!fresh.load(Ordering::Acquire));
        }
    }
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
    heard(&d, item, 0);
    d.insert("follow-up");
    assert!(
        d.session.0.borrow().history.messages(0, None)[1]["content"]
            .as_str()
            .unwrap()
            .contains("cancelled")
    );
    heard(&d, item, 1000);
    let (_, p) = d.begin(json!({}));
    assert_eq!(contents(&p), ["committed", "First line.", "follow-up"]);
}

#[test]
fn isolated_reading_background_ask_and_incomplete_replies_stay_out_of_the_next_prompt() {
    let d = Driver::new(Mode::Game, all());
    d.update(json!({"exact_instructions":true,"reply_language":"en"}));
    d.insert("ordinary");
    d.send(json!({"type":"boubou.link.speak","text":"An exact line.","event_id":"ask"}));
    let (voice, Work::Speak(_, _, line)) = d.job() else {
        panic!("expected speech only")
    };
    assert_eq!(line, "An exact line.");
    d.finish(&voice, ResultPart::Pcm(vec![34; 4096]));
    done(&d.finish(&voice, ResultPart::Spoken), "completed");
    let (g, p) = d.begin(json!({
        "conversation":"none","input":[user("separate")["item"]],"instructions":"Return a number.",
        "output_modalities":["text"],"tools":[],"tool_choice":"none"
    }));
    assert_eq!(contents(&p), ["Return a number.", "separate"]);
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
    assert_eq!(contents(&p), ["Reply in English.", "ordinary"]);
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
fn interrupted_audio_keeps_completed_words_without_requiring_spaces() {
    for (line, prefix) in [
        ("今天早上天气很好", "今天早上"),
        ("今日は外で遊ぼう", "今日は外"),
    ] {
        let mut playback = history::Playback::new(24000);
        playback.sentences.push((line.into(), 48000));
        playback.samples = 48000;
        assert_eq!(playback.heard(1000), prefix);
        assert_eq!(playback.heard(2000), line);
        playback.samples = 24000;
        playback.unfinished();
        assert_eq!(playback.heard(1000), prefix);
        assert_eq!(playback.heard(u64::MAX), prefix);
        assert_eq!(playback.heard(0), "");
    }
}

#[test]
fn a_spoken_reply_needs_audio_before_it_can_enter_history() {
    let d = Driver::new(Mode::Public, all());
    d.insert("Question");
    let (job, _) = d.begin(json!({}));
    d.finish(&job, ResultPart::Text("…".into()));
    let events = d.finish(&job, ResultPart::Finished(Finish::Stop));
    done(&events, "failed");
    d.idle();
    let (_, prompt) = d.begin(json!({}));
    assert_eq!(contents(&prompt), ["Question"]);
}

#[test]
fn a_closing_symbol_alone_does_not_start_a_second_speech_job() {
    let d = Driver::new(Mode::Public, all());
    let (g, _) = d.begin(json!({}));
    d.finish(&g, ResultPart::Text("Hello! 😊".into()));
    let (voice, Work::Speak(_, _, line)) = d.job() else {
        panic!()
    };
    assert_eq!(line, "Hello!");
    d.finish(&g, ResultPart::Finished(Finish::Stop));
    d.finish(&voice, ResultPart::Pcm(vec![30; 1000]));
    done(&d.finish(&voice, ResultPart::Spoken), "completed");
    d.idle();
}

#[test]
fn long_unpunctuated_speech_respects_the_synthesizer_limit_and_keeps_all_text() {
    let d = Driver::new(Mode::Public, all());
    let (g, _) = d.begin(json!({}));
    let words = "café ".repeat(crate::models::MAX_INPUT_CHARS / 5);
    let line = format!("{words}remaining words");
    d.finish(&g, ResultPart::Text(words.clone()));
    d.finish(&g, ResultPart::Text("remaining words".into()));
    let (first, Work::Speak(_, _, part)) = d.job() else {
        panic!()
    };
    assert_eq!(part, words.trim());
    d.finish(&g, ResultPart::Finished(Finish::Stop));
    d.finish(&first, ResultPart::Pcm(vec![1; 24000]));
    d.finish(&first, ResultPart::Spoken);
    let (second, Work::Speak(_, _, part)) = d.job() else {
        panic!()
    };
    assert_eq!(part, "remaining words");
    d.finish(&second, ResultPart::Pcm(vec![1; 24000]));
    done(&d.finish(&second, ResultPart::Spoken), "completed");
    let (_, p) = d.begin(json!({}));
    assert_eq!(contents(&p), [line]);
}

#[test]
fn a_symbol_between_sentences_does_not_discard_the_last_sentence() {
    let d = Driver::new(Mode::Public, all());
    let (g, _) = d.begin(json!({}));
    d.finish(&g, ResultPart::Text("First. 😊! Last line.".into()));
    let (first, Work::Speak(_, _, line)) = d.job() else {
        panic!()
    };
    assert_eq!(line, "First.");
    d.finish(&g, ResultPart::Finished(Finish::Stop));
    d.finish(&first, ResultPart::Pcm(vec![1; 24000]));
    assert!(d.finish(&first, ResultPart::Spoken).is_empty());
    let (last, Work::Speak(_, _, line)) = d.job() else {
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
    d.updates
        .send((count, ResultPart::Count(Some(100))))
        .unwrap();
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
    for (mode, isolated) in [
        (Mode::Public, true),
        (Mode::Public, false),
        (Mode::Game, false),
    ] {
        let d = Driver::new(mode, all());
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
fn a_rejected_item_cannot_be_cleared_by_an_earlier_accepted_write() {
    let d = Driver::new(Mode::Public, all());
    d.send(user("earlier"));
    d.session
        .reject_input(user("ambiguous"), "item.content.0.text".into())
        .unwrap();
    d.send(json!({"type":"response.create"}));
    let events = d.count(22);
    assert_eq!(events[0].event["type"], "conversation.item.created");
    assert_eq!(events[1].event["error"]["param"], "item.content.0.text");
    assert_eq!(events[2].event["error"]["param"], "input");
    d.idle();
    d.insert("replacement");
    let (_, p) = d.begin(json!({}));
    assert_eq!(contents(&p), ["earlier", "replacement"]);
}

#[test]
fn an_incomplete_item_cannot_authorize_an_earlier_instruction() {
    let d = Driver::new(Mode::Public, all());
    d.insert("earlier input");
    let mut invalid = user("next instruction");
    invalid["item"].as_object_mut().unwrap().remove("type");
    find(&d.send(invalid), "error");
    find(&d.send(json!({"type":"response.create"})), "error");
    d.idle();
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
fn a_game_press_keeps_a_finished_caption_until_the_device_reports_a_cut() {
    for cut in [false, true] {
        let d = Driver::new(Mode::Game, all());
        d.insert("question");
        let (g, _) = d.begin(json!({}));
        let (voice, item) = d.read(&g, "Alpha beta gamma delta.");
        d.finish(&voice, ResultPart::Pcm(vec![88; 48000]));
        done(&d.finish(&voice, ResultPart::Spoken), "completed");
        assert!(
            d.send(json!({"type":"boubou.link.hold","event_id":"press"}))
                .is_empty()
        );
        if cut {
            heard(&d, &item, 1000);
        }
        d.insert("next");
        let (_, p) = d.begin(json!({}));
        let expected = if cut {
            "Alpha beta"
        } else {
            "Alpha beta gamma delta."
        };
        assert_eq!(contents(&p), ["question", expected, "next"]);
    }
}

#[test]
fn stopping_queued_audio_during_or_after_a_background_ask() {
    use crate::audio::gaps::cancel;
    for expired in [false, true] {
        for stop in [
            cancel(true),
            json!({"type":"boubou.link.hold","event_id":"press"}),
        ] {
            let (d, item, ask) = background_ask(Mode::Game);
            if expired {
                done(&d.send(cancel(false)), "cancelled");
                assert!(d.send(stop).is_empty());
            } else {
                done(&d.send(stop), "cancelled");
            }
            assert!(ask.load(Ordering::Acquire));
            heard(&d, &item, 0);
            d.insert("next");
            let (_, prompt) = d.begin(json!({}));
            let messages = contents(&prompt);
            assert_eq!(messages.len(), 3);
            assert!(messages[1].contains("cancelled"));
        }
    }
}

#[test]
fn a_public_stop_can_target_just_the_background_ask() {
    for (targeted, stopped) in [(true, true), (false, false), (false, true)] {
        let (d, item, ask) = background_ask(Mode::Public);
        let end = d.session.0.borrow().queued_until;
        let mut cancel = crate::audio::gaps::cancel(stopped);
        if targeted {
            cancel["response_id"] = json!(d.session.0.borrow().reply.as_ref().unwrap().id);
        }
        done(&d.send(cancel), "cancelled");
        assert!(ask.load(Ordering::Acquire));
        if targeted {
            assert_eq!(d.session.0.borrow().queued_until, end);
            // A later pause must not inherit the unrelated stop.
            assert!(d.send(crate::audio::gaps::cancel(false)).is_empty());
        }
        heard(&d, &item, 0);
        d.insert("next");
        let (_, prompt) = d.begin(json!({}));
        let messages = contents(&prompt);
        if stopped && !targeted {
            assert_eq!(messages.len(), 3);
            assert!(messages[1].contains("cancelled"));
        } else {
            assert_eq!(messages, ["old", "next"]);
        }
    }
}

fn background_ask(mode: Mode) -> (Driver, Value, Job) {
    let d = Driver::new(mode, all());
    d.insert("old");
    let (g, _) = d.begin(json!({}));
    let (voice, item) = d.read(&g, "Queued.");
    d.finish(&voice, ResultPart::Pcm(vec![8; 24000]));
    done(&d.finish(&voice, ResultPart::Spoken), "completed");
    let (ask, _) = d.begin(json!({
        "conversation":"none","input":[user("aside")["item"]],
        "output_modalities":["text"],"tools":[],"tool_choice":"none"
    }));
    (d, item, ask)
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
    assert!(d.session.0.borrow().queued_until <= Instant::now());
    let (_, p) = d.begin(json!({}));
    assert_eq!(contents(&p), ["Still playing."]);
}

#[test]
fn a_cancelled_text_reply_reports_only_delivered_deltas() {
    for visible in [false, true] {
        let d = Driver::new(Mode::Public, all());
        let (g, _) = d.begin(json!({"output_modalities":["text"]}));
        d.updates
            .send((g, ResultPart::Text("你好".into())))
            .unwrap();
        assert_eq!(
            d.session.read().unwrap().unwrap().event["type"],
            "response.output_item.added"
        );
        if visible {
            assert_eq!(
                find(&d.take(), "response.output_text.delta")["delta"],
                "你好"
            );
        }
        let events = d.cancel();
        let expected = if visible { "你好" } else { "" };
        assert_eq!(find(&events, "response.output_text.done")["text"], expected);
        assert_eq!(
            find(&events, "response.content_part.done")["part"]["text"],
            expected
        );
        assert_eq!(
            done(&events, "cancelled")[0]["content"][0]["text"],
            expected
        );
        assert!(events.iter().all(|e| e.event.get("delta").is_none()));
    }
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
    let item = &find(&events, "response.output_item.done")["item"]["id"];
    done(&events, "cancelled");
    assert!(
        !events
            .iter()
            .any(|e| e.pcm.is_some() || e.event.get("delta").is_some())
    );
    heard(&d, item, 0);
    for (id, ms) in [(json!("unknown"), 0), (item.clone(), 1)] {
        let refused =
            d.send(json!({"type":"conversation.item.truncate","item_id":id,"audio_end_ms":ms}));
        assert_eq!(find(&refused, "error")["error"]["code"], "item_not_found");
    }
    let (_, next) = d.begin(json!({}));
    assert!(next.messages.is_empty());
}

#[test]
fn game_cancellation_settles_queued_requests_before_any_output_is_published() {
    for kind in ["response.create", "boubou.link.speak"] {
        for cancel in ["response.cancel", "boubou.link.hold"] {
            let d = Driver::new(Mode::Game, all());
            d.send(user("pending"));
            d.send(json!({"type":kind,"event_id":"queued","text":"A line."}));
            let events = d.send(json!({"type":cancel,"event_id":"fresh"}));
            let error = &find(&events, "error")["error"];
            assert_eq!(error["event_id"], "queued");
            assert_eq!(error["code"], "response_cancelled");
            find(&d.count(24), "conversation.item.created");
            d.idle();
        }
    }
}

#[test]
fn an_unread_game_response_is_cancelled_by_request_without_a_phantom_response() {
    let d = Driver::new(Mode::Game, all());
    d.session
        .send(json!({"type":"boubou.link.speak","text":"A line.","event_id":"old"}))
        .unwrap();
    let (ticket, _) = d.job();
    let events = d.cancel();
    assert_eq!(events.len(), 1);
    let error = &find(&events, "error")["error"];
    assert_eq!(error["code"], "response_cancelled");
    assert_eq!(error["event_id"], "old");
    assert!(ticket.load(Ordering::Acquire));
    assert!(d.finish(&ticket, ResultPart::Pcm(vec![1; 100])).is_empty());
}
