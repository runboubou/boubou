use super::*;

#[test]
fn a_null_reply_limit_uses_the_model_default_only_for_this_request() {
    let d = Driver::new(all());
    d.update(json!({"max_output_tokens":64}));
    let (_, prompt) = d.begin(json!({"user_text":"first","max_output_tokens":null}));
    assert_eq!(Some(prompt.max_tokens), all().llm.unwrap().defaults.output);
    d.cancel();
    let (_, prompt) = d.begin(json!({"user_text":"next"}));
    assert_eq!(prompt.max_tokens, 64);
}

#[test]
fn budget_updates_confirm_the_binding_and_count_the_exact_next_prompt() {
    let d = Driver::new(all());
    let apply = |total, instructions: &str| {
        d.send(update(json!({
            "instructions":instructions,"context_budget":{"total_tokens":total}
        })))
    };
    for total in [2000, 4000, 10000, 33002] {
        assert!(apply(total, "keep").is_empty());
        let events = d.count(100);
        assert_eq!(updated(&events)["context_budget"]["total_tokens"], total);
        assert_eq!(
            one!(events, Output::Updated(s) => s.models.llm.as_ref().unwrap().context_tokens),
            262144
        );
    }
    let refused = apply(262145, "lose");
    assert_eq!(error(&refused).1, "session.context_budget.total_tokens");
    assert_eq!(
        one!(refused, Output::Refused {range,..} => *range),
        Some((1025, 262144))
    );
    d.idle();

    assert!(apply(2000, "lose").is_empty());
    assert_eq!(error(&d.count(2500)).0, "input_too_long");
    assert!(apply(65536, "unsupported").is_empty());
    let (id, _) = d.job();
    let refused = d.finish(
        &id,
        ResultPart::from(anyhow::Error::from(crate::InferenceError::InvalidInput)),
    );
    assert_eq!(error(&refused), ("invalid_value", "llm"));
    assert!(apply(65536, "lose").is_empty());
    let (id, _) = d.job();
    assert_eq!(
        error(&d.finish(&id, ResultPart::Capacity)).0,
        "insufficient_capacity"
    );
    assert!(
        d.send(reply(
            json!({"max_output_tokens":9000,"after":d.session.position()})
        ))
        .is_empty()
    );
    created(&d.count(24002));
    let (id, Work::Generate(prompt)) = d.job() else {
        panic!()
    };
    assert_eq!(contents(&prompt), ["keep"]);
    assert_eq!((prompt.context_tokens, prompt.max_tokens), (33002, 9000));
    let events = d.finish(&id, ResultPart::Capacity);
    done(&events, Status::Failed("insufficient_capacity"));
    d.send(reply(
        json!({"max_output_tokens":9000,"after":d.session.position()}),
    ));
    error(&d.count(24003));
    let (_, prompt) = d.begin(json!({"max_output_tokens":"inf","after":d.session.position()}));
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
    let d = Driver::new(all());
    let start = |description: &str| {
        d.send(reply(json!({
            "tools":[{"type":"function","name":"unused","description":description}],
            "tool_choice":"none","max_output_tokens":"inf","after":d.session.position()
        })));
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
    assert_eq!(error(&refused).0, "input_too_long");
    d.idle();
}

#[test]
fn a_small_explicit_budget_and_text_language_follow_the_selected_output() {
    let d = Driver::new(all());
    let invalid = d.send(update(json!({
        "context_budget":{"total_tokens":512},"max_output_tokens":0
    })));
    assert_eq!(error(&invalid).1, "session.max_output_tokens");
    assert_eq!(
        one!(invalid, Output::Refused {range,..} => *range),
        Some((1, 511))
    );
    let settings = d.update(
        json!({"context_budget":{"total_tokens":512},"max_output_tokens":64,
        "reply_language":"ZH","output_modalities":["text"],"temperature":2.5,"top_p":0.4}),
    );
    assert_eq!(settings["reply_language"], "zh");
    let bad = d.send(reply(json!({"output_modalities":["audio"]})));
    assert_eq!(error(&bad).1, "response.reply_language");
    let (_, prompt) = d.continuation();
    assert_eq!((prompt.context_tokens, prompt.max_tokens), (512, 64));
    assert_eq!((prompt.temperature, prompt.top_p), (2.5, 0.4));
    assert_eq!(contents(&prompt), ["Reply in Chinese."]);
}

fn playback(item: &str, heard: Heard) -> Command {
    Command::Playback {
        item_id: item.into(),
        heard,
        stopped: None,
    }
}

fn heard(d: &Driver, item: &str, ms: u64) {
    one!(d.send(playback(item,Heard::Millis(ms))), Output::Truncated{..} => ());
}

#[test]
fn a_list_marker_or_title_is_not_a_separate_speech_job() {
    let d = Driver::new(all());
    let (generate, _) = d.continuation();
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
    let d = Driver::new(all());
    d.update(json!({"audio":{"output":{"format":{"type":"audio/pcm","rate":16000}}}}));
    let (generate, _) = d.continuation();
    d.finish(&generate, ResultPart::Text("One.".into()));
    d.idle();
    let events = d.finish(&generate, ResultPart::Text(" Two".into()));
    one!(events,Output::Delta{audio:true,..}=>());
    let (voice, Work::Speak(_, _, line)) = d.job() else {
        panic!("expected the first sentence")
    };
    assert_eq!(line, "One.");
    let events = d.finish(&voice, ResultPart::Pcm(vec![89; 768]));
    let (item, len) =
        one!(events, Output::Audio{item_id,rate:16000,pcm,..} => (item_id.clone(),pcm.len()));
    assert!(len > 0 && len < 512);
    heard(&d, &item, 0);
    let cancelled = d.cancel();
    assert!(
        cancelled
            .iter()
            .all(|e| !matches!(e.kind, Output::Audio { .. }))
    );
    done(&cancelled, Status::Cancelled);
    assert!(voice.cancelled() && generate.cancelled());
    assert!(d.finish(&voice, ResultPart::Pcm(vec![77; 768])).is_empty());
    assert!(
        d.finish(&generate, ResultPart::Finished(Finish::Stop))
            .is_empty()
    );
    d.idle();
    let (generate, p) = d.continuation();
    assert!(p.messages.is_empty());
    let (voice, _) = d.read(&generate, "Replacement.");
    let mut delivered = d.finish(&voice, ResultPart::Pcm(vec![55; 768]));
    delivered.extend(d.finish(&voice, ResultPart::Spoken));
    done(&delivered, Status::Completed);
    assert_eq!(
        delivered
            .iter()
            .filter_map(|e| match &e.kind {
                Output::Audio { pcm, .. } => Some(pcm.len()),
                _ => None,
            })
            .sum::<usize>(),
        512
    );
}

#[test]
fn playback_corrections_bypass_a_blocked_reader_and_recount_after_resize() {
    let d = Driver::new(all());
    let (g, _) = d.continuation();
    let (voice, item) = d.read(&g, "Alpha beta gamma delta.");
    d.finish(&voice, ResultPart::Pcm(vec![200; 48000]));
    d.finish(&voice, ResultPart::Spoken);
    heard(&d, &item, 0);
    d.send(update(json!({"context_budget":{"total_tokens":33002}})));
    let (count, Work::Count(_)) = d.job() else {
        panic!()
    };
    d.send(reply(json!({"user_text":"next"})));
    for ms in [2000, 1000] {
        d.session
            .send(None, playback(&item, Heard::Millis(ms)))
            .unwrap();
        assert!(d.session.poll(false).unwrap().is_none());
        assert!(d.session.0.borrow().waiting.len() == 1);
    }
    assert!(!count.cancelled());
    let events = d.finish(&count, ResultPart::Count(Some(16)));
    assert!(matches!(
        events[0].kind,
        Output::Truncated {
            audio_end_ms: 2000,
            ..
        }
    ));
    assert!(matches!(
        events[1].kind,
        Output::Truncated {
            audio_end_ms: 1000,
            ..
        }
    ));
    updated(&d.count(16));
    let (_, prompt) = d.generate();
    assert_eq!(prompt.context_tokens, 33002);
    assert_eq!(contents(&prompt), ["Alpha beta", "next"]);
}

#[test]
fn stopping_playback_rechecks_a_refused_settings_count_after_the_resize_settles() {
    for old_result in [ResultPart::Count(Some(510)), ResultPart::InvalidInput] {
        let d = Driver::new(all());
        let (generate, _) = d.continuation();
        let (voice, _) = d.read(&generate, "Unheard.");
        d.finish(&voice, ResultPart::Pcm(vec![200; 48000]));
        done(&d.finish(&voice, ResultPart::Spoken), Status::Completed);

        d.send(update(json!({"context_budget":{"total_tokens":512},
        "max_output_tokens":64})));
        let (old, Work::Count(prompt)) = d.job() else {
            panic!()
        };
        assert_eq!(contents(&prompt), ["Unheard."]);
        d.cancel();
        assert!(!old.cancelled());
        assert!(d.finish(&old, old_result).is_empty());
        let (new, Work::Count(prompt)) = d.job() else {
            panic!()
        };
        assert!(prompt.messages.is_empty());
        updated(&d.finish(&new, ResultPart::Count(Some(20))));
        let (_, prompt) = d.continuation();
        assert_eq!(prompt.context_tokens, 512);
    }
}

#[test]
fn cancelling_after_playback_does_not_mark_a_heard_answer_as_unheard() {
    let d = Driver::with_stop_note();
    d.insert("question");
    let (generate, _) = d.continuation();
    let (voice, item) = d.read(&generate, "Heard.");
    d.finish(&voice, ResultPart::Pcm(vec![200; 480]));
    done(&d.finish(&voice, ResultPart::Spoken), Status::Completed);
    d.session
        .0
        .borrow_mut()
        .history
        .playback
        .get_mut(&item)
        .unwrap()
        .until = Some(Instant::now());
    d.cancel();
    deleted(&d.send(Command::Delete {
        item_id: item,
        after: None,
    }));
    d.insert("next");
    let (_, p) = d.continuation();
    assert_eq!(contents(&p), ["question", "next"]);
}

#[test]
fn queued_audio_corrections_invalidate_a_pending_count_and_rebuild_the_exact_next_input() {
    let d = Driver::new(all());
    let mut items = vec![];
    for line in ["Alpha beta gamma delta.", "Never heard."] {
        let (generate, _) = d.continuation();
        let (voice, item) = d.read(&generate, line);
        items.push(item);
        d.finish(&voice, ResultPart::Pcm(vec![200; 48000]));
        done(&d.finish(&voice, ResultPart::Spoken), Status::Completed);
    }
    d.send(reply(json!({"user_text":"next"})));
    let (first, _) = d.job();
    heard(&d, &items[0], 1000);
    let (second, _) = d.job();
    heard(&d, &items[1], 0);
    for count in [first, second] {
        assert!(count.cancelled());
        assert!(d.finish(&count, ResultPart::Count(Some(100))).is_empty());
    }
    // A new correction can arrive before the worker takes the revised count.
    heard(&d, &items[1], 2000);
    heard(&d, &items[1], 0);
    let (_, prompt) = d.generate();
    assert_eq!(contents(&prompt), ["Alpha beta", "next"]);
}

#[test]
fn a_stop_keeps_the_question_without_inventing_a_user_message() {
    let d = Driver::new(all());
    d.begin(json!({"user_text":"first"}));
    done(&d.send(stop(true)), Status::Cancelled);
    let (_, prompt) = d.begin(json!({"user_text":"second"}));
    assert_eq!(contents(&prompt), ["first", "second"]);
}

#[test]
fn a_zero_playback_offset_alone_is_not_an_explicit_stop() {
    let d = Driver::with_stop_note();
    let (g, _) = d.begin(json!({"user_text":"first"}));
    let (voice, item) = d.read(&g, "Not played.");
    d.finish(&voice, ResultPart::Pcm(vec![1; 48000]));
    done(&d.finish(&voice, ResultPart::Spoken), Status::Completed);
    heard(&d, &item, 0);
    let (_, prompt) = d.begin(json!({"user_text":"second"}));
    assert_eq!(contents(&prompt), ["first", "second"]);
}

#[test]
fn stopping_queued_speech_recounts_an_incoming_message_before_trimming_history() {
    let d = Driver::with_stop_note();
    d.insert("original question");
    let (generate, _) = d.continuation();
    let (voice, _) = d.read(&generate, "Unheard.");
    d.finish(&voice, ResultPart::Pcm(vec![200; 48000]));
    done(&d.finish(&voice, ResultPart::Spoken), Status::Completed);

    d.send(record("next"));
    let (old, _) = d.job();
    d.cancel();
    assert!(d.finish(&old, ResultPart::Count(None)).is_empty());
    let (_, Work::Count(prompt)) = d.job() else {
        panic!("expected a revised count")
    };
    let messages = contents(&prompt);
    assert_eq!(messages[0], "original question");
    assert_eq!(messages[1], STOP_NOTE);
    assert_eq!(messages[2], "next");
}

#[test]
fn an_explicit_retry_after_a_stop_answers_the_original_request() {
    let d = Driver::with_stop_note();
    d.insert("retry");
    d.continuation();
    done(&d.cancel(), Status::Cancelled);
    let (g, p) = d.begin(json!({"output_modalities":["text"]}));
    assert_eq!(contents(&p), ["retry"]);
    d.finish(&g, ResultPart::Text("answer".into()));
    done(
        &d.finish(&g, ResultPart::Finished(Finish::Stop)),
        Status::Completed,
    );
    d.insert("next");
    let (_, p) = d.continuation();
    assert_eq!(contents(&p), ["retry", "answer", "next"]);
}

#[test]
fn a_later_stop_does_not_cancel_the_question_before_a_pause() {
    for (audio, counting) in [(false, false), (true, false), (false, true)] {
        let d = Driver::with_stop_note();
        d.insert("first");
        let (g, _) = d.continuation();
        let (voice, _) = d.read(&g, "Unheard.");
        d.finish(&voice, ResultPart::Pcm(vec![7; 48000]));
        done(&d.finish(&voice, ResultPart::Spoken), Status::Completed);
        let mut expected = vec!["first"];
        if counting {
            d.insert("intervening");
            expected.push("intervening");
            d.send(reply(json!({})));
            d.job();
        }
        d.send(stop(false));
        d.insert("second");
        expected.push("second");
        let modality = if audio { "audio" } else { "text" };
        d.begin(json!({"output_modalities":[modality]}));
        done(&d.cancel(), Status::Cancelled);
        d.insert("third");
        let (_, p) = d.continuation();
        let messages = contents(&p);
        assert_eq!(&messages[..expected.len()], expected);
        assert_eq!(messages.len(), expected.len() + 1 + usize::from(audio));
        assert_eq!(messages[expected.len()] == STOP_NOTE, audio);
    }
}

#[test]
fn a_global_stop_accounts_for_each_unheard_reply_in_the_player_queue() {
    for pause in [false, true] {
        let d = Driver::with_stop_note();
        let mut items = vec![];
        for question in ["first", "second"] {
            d.insert(question);
            let (g, _) = d.continuation();
            let (voice, item) = d.read(&g, "Unheard.");
            d.finish(&voice, ResultPart::Pcm(vec![8; 48000]));
            done(&d.finish(&voice, ResultPart::Spoken), Status::Completed);
            items.push(item);
        }
        if pause {
            d.send(stop(false));
        }
        d.cancel();
        for item in &items {
            heard(&d, item, 0);
        }
        d.insert("third");
        let (_, p) = d.continuation();
        let messages = contents(&p);
        assert_eq!(messages, ["first", STOP_NOTE, "second", STOP_NOTE, "third"]);
    }
}

#[test]
fn stopping_a_paused_reply_recounts_the_next_question_but_keeps_retries() {
    for retry in [false, true] {
        let d = Driver::with_stop_note();
        d.insert("first");
        let (g, _) = d.continuation();
        let (voice, item) = d.read(&g, "Unheard.");
        d.finish(&voice, ResultPart::Pcm(vec![7; 48000]));
        done(&d.finish(&voice, ResultPart::Spoken), Status::Completed);
        d.send(stop(false));
        if !retry {
            d.send(record("next"));
        }
        let pending = (!retry).then(|| d.job().0);
        d.send(stop(true));
        if let Some(old) = pending {
            assert!(old.cancelled());
            recorded(&d.count(30));
        }
        let (fresh, p) = d.continuation();
        let messages = contents(&p);
        if retry {
            assert_eq!(messages, ["first"]);
        } else {
            assert_eq!(messages.len(), 3);
            assert_eq!(messages[1], STOP_NOTE);
        }
        for _ in 0..2 {
            heard(&d, &item, 0);
            assert!(!fresh.cancelled());
        }
    }
}

#[test]
fn late_offset_after_cancellation_can_replace_the_estimate_but_never_add_unsent_text() {
    let d = Driver::with_stop_note();
    d.insert("committed");
    let (generate, _) = d.continuation();
    let events = d.finish(
        &generate,
        ResultPart::Text("First line. Still generating".into()),
    );
    let item = &one!(events,Output::Delta{item_id,..}=>item_id.clone());
    let (voice, _) = d.job();
    d.finish(&voice, ResultPart::Pcm(vec![50; 24000]));
    d.finish(&voice, ResultPart::Spoken);
    done(&d.cancel(), Status::Cancelled);
    heard(&d, item, 0);
    d.send(record("follow-up"));
    let (count, Work::Count(prompt)) = d.job() else {
        panic!()
    };
    assert_eq!(contents(&prompt), ["committed", STOP_NOTE, "follow-up"]);
    recorded(&d.finish(&count, ResultPart::Count(Some(20))));
    heard(&d, item, 1000);
    let (_, p) = d.continuation();
    assert_eq!(contents(&p), ["committed", "First line.", "follow-up"]);
}

#[test]
fn terminating_a_whole_word_at_its_boundary_keeps_that_word() {
    let mut playback = history::Playback::new(24000);
    playback.samples = 48000;
    playback.sentences.push(("First next".into(), 48000));
    assert_eq!(playback.heard(24000), "First");
    assert_eq!(playback.heard(23999), "");
    playback.samples = 12000;
    assert_eq!(playback.heard(usize::MAX), "");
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
        assert_eq!(playback.heard(24000), prefix);
        assert_eq!(playback.heard(48000), line);
        playback.samples = 24000;
        playback.unfinished();
        assert_eq!(playback.heard(24000), prefix);
        assert_eq!(playback.heard(usize::MAX), prefix);
        assert_eq!(playback.heard(0), "");
    }
}

#[test]
fn a_spoken_reply_needs_audio_before_it_can_enter_history() {
    let d = Driver::new(all());
    d.insert("Question");
    let (job, _) = d.continuation();
    d.finish(&job, ResultPart::Text("…".into()));
    let events = d.finish(&job, ResultPart::Finished(Finish::Stop));
    done(&events, Status::Failed("inference_failed"));
    d.idle();
    let (_, prompt) = d.continuation();
    assert_eq!(contents(&prompt), ["Question"]);
}

#[test]
fn a_closing_symbol_alone_does_not_start_a_second_speech_job() {
    let d = Driver::new(all());
    let (g, _) = d.continuation();
    d.finish(&g, ResultPart::Text("Hello! 😊".into()));
    let (voice, Work::Speak(_, _, line)) = d.job() else {
        panic!()
    };
    assert_eq!(line, "Hello!");
    d.finish(&g, ResultPart::Finished(Finish::Stop));
    d.finish(&voice, ResultPart::Pcm(vec![30; 1000]));
    done(&d.finish(&voice, ResultPart::Spoken), Status::Completed);
    d.idle();
}

#[test]
fn long_unpunctuated_speech_respects_the_synthesizer_limit_and_keeps_all_text() {
    let d = Driver::new(all());
    let (g, _) = d.continuation();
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
    done(&d.finish(&second, ResultPart::Spoken), Status::Completed);
    let (_, p) = d.continuation();
    assert_eq!(contents(&p), [line]);
}

#[test]
fn a_symbol_between_sentences_does_not_discard_the_last_sentence() {
    let d = Driver::new(all());
    let (g, _) = d.continuation();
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
    done(&d.finish(&last, ResultPart::Spoken), Status::Completed);
}
