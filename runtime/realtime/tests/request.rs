use super::*;

#[test]
fn unavailable_desktop_voice_keeps_the_current_session_settings() -> Result<()> {
    use crate::{models::catalog::Model, test_support::isolated_host};
    use std::fs;
    let Some(dir) = isolated_host()? else {
        return Ok(());
    };
    let runtime = Runtime::desktop(&dir);
    let models = Selection::resolve([("tts", "pocket-tts:english_2026-10"), ("voice", "alba")])?;
    let next = models
        .tts
        .as_ref()
        .unwrap()
        .with_voice(Some("marius"))
        .unwrap();
    let session = Session::new(
        models.clone(),
        Jobs::start(Arc::new(runtime.executor), models.clone())?,
    );
    let _ = session.read()?;
    let before = session.position();
    let change = || -> Result<_> {
        session.send(None, update(json!({"audio":{"output":{"voice":"marius"}}})))?;
        Ok([session.read()?.unwrap()])
    };
    let refused = || -> Result<()> {
        assert_eq!(
            error(&change()?),
            ("missing_files", "session.audio.output.voice")
        );
        assert_eq!(session.0.borrow().settings.voice, models.tts);
        assert_eq!(session.position(), before);
        Ok(())
    };

    let worker = dir.join(format!("boubou-pocket{}", std::env::consts::EXE_SUFFIX));
    #[cfg(unix)]
    crate::test_support::write_program(&worker, "#!/bin/sh\nexit 1\n");
    #[cfg(windows)]
    fs::write(&worker, b"unused")?;
    refused()?;
    let absent = dir.join("absent");
    fs::rename(&worker, &absent)?;
    for asset in Model::Speech(next).assets() {
        let file = dir.join("qwen").join(asset.path);
        fs::create_dir_all(file.parent().unwrap())?;
        fs::File::create(file)?.set_len(asset.size)?;
    }
    refused()?;
    // Only presence is checked here. A cold launch still has to verify the bytes.
    fs::rename(absent, worker)?;
    assert_eq!(updated(&change()?)["audio"]["output"]["voice"], "marius");
    Ok(())
}

fn system(text: &str) -> Value {
    json!({"type":"message","role":"system","content":[{"type":"input_text","text":text}]})
}

fn finish_text(d: &Driver, job: &Job, text: &str) -> Vec<Event> {
    let deltas = d.finish(job, ResultPart::Text(text.into()));
    one!(deltas, Output::Delta { audio: false, .. } => ());
    let events = d.finish(job, ResultPart::Finished(Finish::Stop));
    assert_eq!(done(&events, Status::Completed), text);
    events
}

#[test]
fn one_request_composes_ephemeral_context_and_retains_only_delivered_dialogue() {
    let d = Driver::new(all());
    d.update(json!({"instructions":"guide","output_modalities":["text"]}));
    assert_eq!(error(&d.send(reply(json!({})))).1, "response.after");
    let first = d.session.position();
    let (g, p) = d.begin(json!({"after":first,"context":[user("an event")]}));
    assert_eq!(contents(&p), ["guide", "an event"]);
    finish_text(&d, &g, "Welcome.");
    assert_eq!(
        error(&d.send(reply(json!({"after":first,"say":"stale"})))).0,
        "stale_position"
    );
    d.submit(
        "question",
        reply(json!({
            "instructions":"once", "context":[user("temporary")], "user_text":"new"
        })),
    );
    let (count, Work::Count(prompt)) = d.job() else {
        panic!()
    };
    assert_eq!(contents(&prompt), ["once", "Welcome.", "temporary", "new"]);
    let events = d.finish(&count, ResultPart::Count(Some(23)));
    assert!(matches!(events[0].kind, Output::Recorded { .. }));
    assert!(matches!(events[1].kind, Output::Created(_)));
    assert!(
        events
            .iter()
            .all(|e| e.request.as_deref() == Some("question"))
    );
    let (g, Work::Generate(sent)) = d.job() else {
        panic!()
    };
    assert_eq!(sent.messages, prompt.messages);
    let done = finish_text(&d, &g, "Answer.");
    assert_ne!(
        one!(events,Output::Recorded{position,..}=>position),
        one!(done,Output::Done{position:Some(position),..}=>position)
    );
    let (g, p) = d.begin(json!({"input":[system("local"),user("replace")]}));
    assert_eq!(contents(&p), ["guide", "local", "replace"]);
    finish_text(&d, &g, "Only this survives.");
    let (_, p) = d.continuation();
    assert_eq!(
        contents(&p),
        ["guide", "Welcome.", "new", "Answer.", "Only this survives."]
    );
}

#[test]
fn context_can_accompany_a_pending_input_without_predicting_its_position() {
    let d = Driver::new(all());
    let facts = || reply(json!({"context":[user("current facts")]}));
    assert_eq!(error(&d.send(facts())).1, "response.after");
    d.send(record("question"));
    d.send(facts());
    recorded(&d.count(20));
    let (_, prompt) = d.generate();
    assert_eq!(contents(&prompt), ["question", "current facts"]);
}

#[test]
fn invalid_forms_cannot_retain_system_instructions_or_mix_prompt_sources() {
    for raw in [
        json!({"user_text":" ","context":[]}),
        json!({"user_text":"x","input":[user("y")]}),
        json!({"context":[],"input":[user("y")]}),
        json!({"input":[user("x"),system("late")]}),
        json!({"after":"p","context":[system("temp")]}),
        json!({"conversation":"none"}),
        json!({"conversation":"none","input":[]}),
        json!({"conversation":"none","after":"p","input":[user("x")]}),
        json!({"say":"unbound"}),
        json!({"say":"   ","after":"p"}),
        json!({"say":"line","after":"p","tools":[]}),
        json!({"say":"line","after":"p","user_text":"x"}),
        json!({"say":"line","after":"p","instructions":"hidden"}),
        json!({"say":"line","after":"p","temperature":1.0}),
        json!({"say":"line","after":"p","conversation":"none"}),
    ] {
        assert!(Response::try_from(raw.clone()).is_err(), "{raw}");
    }
    let d = Driver::new(all());
    assert_eq!(
        error(&d.send(Command::Record {
            item: Item::try_from(system("policy")).unwrap(),
            after: None
        }))
        .1,
        "item"
    );
    d.idle();
}

#[test]
fn a_private_decision_starts_without_inherited_offers_and_leaves_the_recorded_position_usable() {
    let d = Driver::new(all());
    d.update(json!({"instructions":"public","reply_language":"en","tools":[{"type":"function","name":"old"}],"tool_choice":"required"}));
    d.insert("question");
    let after = d.session.position();
    let (g, p) = d.begin(json!({"conversation":"none","input":[user("private")]}));
    assert_eq!(contents(&p), ["private"]);
    assert!(p.tools.is_empty());
    assert_eq!(p.tool_choice, "auto");
    let events = finish_text(&d, &g, "internal");
    one!(events,Output::Done{position:None,response:ReplyInfo{conversation_id:None,..},..}=>());
    assert_eq!(d.session.position(), after);
    let spoken = d.send(reply(
        json!({"after":after,"say":"Visible.","output_modalities":["text"]}),
    ));
    assert_eq!(done(&spoken, Status::Completed), "Visible.");
    d.idle();
    let (_, p) = d.continuation();
    assert_eq!(
        contents(&p),
        ["public", "Reply in English.", "question", "Visible."]
    );
    assert_eq!(p.tool_choice, "required");
}

#[test]
fn private_lines_queue_in_order_regardless_of_unanswered_dialogue() {
    for pending in [false, true] {
        let d = Driver::new(all());
        if pending {
            d.insert("unrelated");
        }
        let position = d.session.position();
        let line = |s: &str| reply(json!({"conversation":"none","say":s}));
        created(&d.send(line("One.")));
        assert!(d.send(line("Two.")).is_empty());
        for expected in ["One.", "Two."] {
            let (voice, Work::Speak(_, _, text)) = d.job() else {
                panic!()
            };
            assert_eq!(text, expected);
            d.finish(&voice, ResultPart::Pcm(vec![1; 2400]));
            let events = d.finish(&voice, ResultPart::Spoken);
            assert_eq!(done(&events, Status::Completed), expected);
        }
        assert_eq!(d.session.position(), position);
    }
}

#[test]
fn an_isolated_line_uses_the_selected_voice_without_the_dialogue_language() {
    let d = Driver::new(all());
    d.update(json!({"reply_language":"zh","output_modalities":["text"],"audio":{"output":{"voice":"marius"}}}));
    let before = d.session.position();
    let mut line =
        json!({"conversation":"none","say":"Inventory full.","output_modalities":["audio"]});
    line["reply_language"] = "zh".into();
    assert_eq!(
        error(&d.send(reply(line.clone()))).1,
        "response.reply_language"
    );
    line.as_object_mut().unwrap().remove("reply_language");
    created(&d.send(reply(line)));
    let (_, Work::Speak(voice, None, text)) = d.job() else {
        panic!()
    };
    assert_eq!(voice.voice(), "marius");
    assert_eq!(text, "Inventory full.");
    assert_eq!(before, d.session.position());
}

#[test]
fn an_explicit_private_audio_reply_and_its_player_never_touch_the_dialogue() {
    let d = Driver::new(all());
    d.insert("public");
    let before = d.session.position();
    let (g, p) = d.begin(json!({
        "conversation":"none","input":[user("private")],"reply_language":"en",
        "audio":{"output":{"voice":"marius"}},"output_modalities":["audio"]
    }));
    assert_eq!(contents(&p), ["Reply in English.", "private"]);
    let (v, item) = d.read(&g, "Private words.");
    d.finish(&v, ResultPart::Pcm(vec![1; 24000]));
    let terminal = d.finish(&v, ResultPart::Spoken);
    done(&terminal, Status::Completed);
    one!(terminal,Output::Done{position:None,..}=>());
    let events = d.send(Command::Playback {
        item_id: item,
        heard: Heard::Samples(0),
        stopped: Some(true),
    });
    one!(events,Output::Truncated{position:None,..}=>());
    assert_eq!(before, d.session.position());
    let (_, p) = d.begin(json!({}));
    assert_eq!(contents(&p), ["public"]);
}

#[test]
fn a_standalone_clip_never_commits_or_answers_and_cancellation_discards_late_results() {
    for models in [
        all(),
        Selection::resolve([("stt", "whisper-base")]).unwrap(),
    ] {
        let d = Driver::new(models);
        d.update(
            json!({"audio":{"input":{"format":{"rate":16000},"transcription":{"language":"en"}}}}),
        );
        let before = d.session.position();
        for (id, len) in [
            ("small", 511),
            ("large", crate::audio::MAX_TURN_SAMPLES + 1),
        ] {
            assert_eq!(
                error(&d.submit(id, Command::Transcribe(vec![1; len]))).1,
                "audio"
            );
            d.idle();
        }
        assert!(
            d.submit("old", Command::Transcribe(vec![1; 512]))
                .is_empty()
        );
        let (old, _) = d.job();
        let events = d.send(Command::Cancel {
            target: Some(Target::Request("old".into())),
            stopped: Some(false),
        });
        assert_eq!(error(&events).0, "transcription_cancelled");
        assert!(old.cancelled());
        assert!(
            d.finish(&old, ResultPart::Transcript("late".into(), None))
                .is_empty()
        );
        d.submit("clip", Command::Transcribe(vec![1; 16000]));
        let (stt, Work::Recognize(pcm, hint)) = d.job() else {
            panic!()
        };
        assert_eq!(pcm.len(), 16000);
        assert_eq!(hint.as_deref(), Some("en"));
        let events = d.finish(&stt, ResultPart::Transcript("just words".into(), None));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].request.as_deref(), Some("clip"));
        one!(events, Output::Transcript{text,position:None,..}=>assert_eq!(text,"just words"));
        assert_eq!(d.session.position(), before);
        assert!(d.session.0.borrow().history.items.is_empty());
        d.idle();
    }
}

#[test]
fn missing_stages_are_checked_per_request_and_captions_have_no_speech_limit() {
    let d = Driver::new(Selection::resolve([("stt", "whisper-base")]).unwrap());
    assert_eq!(error(&d.send(reply(json!({"user_text":"x"})))).1, "llm");
    assert_eq!(error(&d.send(record("x"))).1, "llm");
    assert_eq!(
        error(&d.send(update(json!({"reply_language":"en"})))).1,
        "session.reply_language"
    );
    let caption = "word".repeat(1025);
    let line = d.send(reply(
        json!({"after":d.session.position(),"say":caption,"output_modalities":["text"]}),
    ));
    assert_eq!(done(&line, Status::Completed), caption);
    d.idle();
    let d = Driver::new(Selection::resolve([("tts", "pocket-tts:english_2026-10")]).unwrap());
    let settings = d.update(json!({"reply_language":"EN","audio":{"output":{"voice":"marius"}}}));
    assert_eq!(settings["reply_language"], "en");
    assert_eq!(settings["audio"]["output"]["voice"], "marius");
    assert_eq!(error(&d.send(Command::Transcribe(vec![1; 512]))).1, "stt");
    let after = d.session.position();
    for options in [
        json!({"say":"无法朗读","after":after,"reply_language":"zh"}),
        json!({"say":"test","after":after,"audio":{"output":{"voice":"unknown"}}}),
        json!({"say":"说".repeat(4097),"after":after}),
    ] {
        let response = Response::try_from(options).unwrap();
        assert!(d.session.validate_response(&response).is_err());
        error(&d.send(Command::Reply(response)));
        d.idle();
    }
    let text = "x".repeat(4096);
    let events = d.send(reply(json!({"after":after,"say":text})));
    created(&events);
    let (voice, Work::Speak(speaker, Some("en"), line)) = d.job() else {
        panic!()
    };
    assert_eq!(speaker.voice(), "marius");
    assert_eq!(line, text);
    done(
        &d.finish(&voice, ResultPart::MissingFiles),
        Status::SpeechFailed("missing_files"),
    );
    assert!(d.session.0.borrow().history.items.is_empty());
    d.idle();
}

#[test]
fn submissions_queue_explicit_inputs_and_refuse_a_competing_bare_request() {
    let d = Driver::new(all());
    d.update(json!({"output_modalities":["text"]}));
    let (first, _) = d.begin(json!({"user_text":"one"}));
    assert_eq!(
        error(&d.send(reply(json!({})))).0,
        "conversation_already_has_active_response"
    );
    d.submit("second", reply(json!({"user_text":"two"})));
    d.submit(
        "third",
        reply(json!({"conversation":"none","input":[user("three")]})),
    );
    d.submit("fourth", reply(json!({"input":[user("four")]})));
    d.idle();
    finish_text(&d, &first, "first answer");
    let (second, p) = d.generate();
    assert_eq!(contents(&p), ["one", "first answer", "two"]);
    finish_text(&d, &second, "second answer");
    let (third, p) = d.generate();
    assert_eq!(contents(&p), ["three"]);
    finish_text(&d, &third, "third answer");
    let (fourth, p) = d.generate();
    assert_eq!(contents(&p), ["four"]);
    finish_text(&d, &fourth, "fourth answer");
    let (_, p) = d.continuation();
    assert_eq!(
        contents(&p),
        [
            "one",
            "first answer",
            "two",
            "second answer",
            "fourth answer"
        ]
    );
}

#[test]
fn a_second_event_can_trim_an_earlier_standalone_announcement() {
    let d = Driver::new(all());
    let events = d.send(reply(
        json!({"say":"announcement","after":d.session.position(),"output_modalities":["text"]}),
    ));
    let item = one!(events,Output::Done{item_id:Some(item),..}=>item.clone());
    d.send(reply(
        json!({"after":d.session.position(),"context":[user("another event")]}),
    ));
    assert!(d.count(CONTEXT as usize).is_empty());
    let events = d.count(60);
    assert_eq!(deleted(&events), item);
    let (_, Work::Generate(prompt)) = d.job() else {
        panic!()
    };
    assert_eq!(contents(&prompt), ["another event"]);
}

#[test]
fn an_event_after_an_answer_can_evict_the_whole_answered_turn() {
    let d = Driver::new(all());
    d.insert("first");
    done(
        &d.send(reply(
            json!({"after":d.session.position(),"say":"arrived","output_modalities":["text"]}),
        )),
        Status::Completed,
    );
    d.send(reply(
        json!({"after":d.session.position(),"context":[user("next event")]}),
    ));
    assert!(d.count(CONTEXT as usize).is_empty());
    let events = d.count(20);
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e.kind, Output::Deleted { .. }))
            .count(),
        2
    );
    let (_, Work::Generate(prompt)) = d.job() else {
        panic!()
    };
    assert_eq!(contents(&prompt), ["next event"]);
}

#[test]
fn recording_a_delivered_answer_closes_the_unanswered_question() {
    let d = Driver::new(all());
    d.insert("question");
    let answer=Item::try_from(json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"answer"}]})).unwrap();
    d.send(Command::Record {
        item: answer,
        after: Some(d.session.position()),
    });
    recorded(&d.count(20));
    assert_eq!(error(&d.send(reply(json!({})))).1, "response.after");
    let (_, prompt) = d.continuation();
    assert_eq!(contents(&prompt), ["question", "answer"]);
}
