use super::*;

fn report(item: &str, heard: Heard) -> Command {
    Command::Playback {
        item_id: item.into(),
        heard,
        stopped: Some(false),
    }
}

fn played(d: &Driver, frames: usize) -> String {
    let (g, _) = d.begin(json!({"user_text":"question"}));
    let (v, item) = d.read(&g, "Alpha beta gamma delta.");
    d.finish(&v, ResultPart::Pcm(vec![3; frames]));
    done(&d.finish(&v, ResultPart::Spoken), Status::Completed);
    item
}

#[test]
fn full_drain_rounds_up_partial_reports_round_down_and_unchanged_drain_keeps_the_guard() {
    for (heard, ms, full) in [
        (Heard::Millis(1000), 1000, false),
        (Heard::Millis(1001), 1001, true),
        (Heard::Millis(u64::MAX), 1001, true),
        (Heard::Samples(23999), 999, false),
        (Heard::Samples(24001), 1001, true),
    ] {
        let d = Driver::new(all());
        let item = played(&d, 24001);
        let before = d.session.position();
        let events = d.submit("heard", report(&item, heard));
        assert_eq!(events[0].request.as_deref(), Some("heard"));
        one!(events,Output::Truncated{text,audio_end_ms,position:Some(position),..}=>{
            assert_eq!(*audio_end_ms,ms);
            assert_eq!(*position==before,full);
            assert_eq!(text== "Alpha beta gamma delta.",full);
        });
    }
}

#[test]
fn cut_during_count_rejects_a_guard_and_preserves_the_original_wording_for_recorrection() {
    let d = Driver::new(all());
    let item = played(&d, 48000);
    let after = d.session.position();
    d.submit(
        "delayed",
        reply(json!({"after":after,"context":[user("temporary")]})),
    );
    let (count, _) = d.job();
    let events = d.submit("progress", report(&item, Heard::Millis(1000)));
    assert!(count.cancelled());
    assert_eq!(error(&events), ("stale_position", "after"));
    assert!(events.iter().any(
        |e| e.request.as_deref() == Some("delayed") && matches!(e.kind, Output::Refused { .. })
    ));
    assert_eq!(
        one!(events,Output::Truncated{text,..}=>text.as_str()),
        "Alpha beta"
    );
    assert!(d.finish(&count, ResultPart::Count(Some(3))).is_empty());
    d.idle();
    let events = d.send(report(&item, Heard::Millis(2000)));
    assert_eq!(
        one!(events,Output::Truncated{text,..}=>text.as_str()),
        "Alpha beta gamma delta."
    );
    assert_ne!(after, d.session.position());
    assert_eq!(
        error(&d.send(reply(json!({"say":"late","after":after})))).0,
        "stale_position"
    );
}

#[test]
fn only_a_live_generation_that_used_the_old_prefix_is_cancelled() {
    for mode in ["dependent", "private", "replace"] {
        let d = Driver::new(all());
        let item = played(&d, 48000);
        let (g, _) = d.begin(match mode {
            "private" => json!({"conversation":"none","input":[user("internal")]}),
            "replace" => json!({"input":[user("complete")],"output_modalities":["text"]}),
            _ => json!({"user_text":"new"}),
        });
        let events = d.send(report(&item, Heard::Millis(1000)));
        assert_eq!(g.cancelled(), mode == "dependent");
        if mode == "dependent" {
            done(&events, Status::Cancelled);
            assert!(d.finish(&g, ResultPart::Text("late".into())).is_empty());
        } else {
            d.finish(&g, ResultPart::Text("visible".into()));
            done(
                &d.finish(&g, ResultPart::Finished(Finish::Stop)),
                Status::Completed,
            );
        }
        let (_, p) = d.continuation();
        assert_eq!(&contents(&p)[..2], ["question", "Alpha beta"]);
    }
}

#[test]
fn a_queued_device_item_survives_the_estimate_until_its_final_report() {
    let d = Driver::new(all());
    let item = played(&d, 48000);
    assert!(d.send(report(&item, Heard::Queued)).is_empty());
    d.session
        .0
        .borrow_mut()
        .history
        .playback
        .get_mut(&item)
        .unwrap()
        .until = Some(Instant::now());
    d.send(reply(json!({"user_text":"next"})));
    assert_eq!(error(&d.count(CONTEXT as usize)).0, "input_too_long");
    d.idle();
    let heard = d.send(report(&item, Heard::Samples(24000)));
    assert_eq!(
        one!(heard,Output::Truncated{text,..}=>text.as_str()),
        "Alpha beta"
    );
    assert!(!d.session.0.borrow().history.playback.contains_key(&item));
    d.send(reply(json!({"user_text":"replacement"})));
    assert!(d.count(CONTEXT as usize).is_empty());
    let (_, p) = d.generate();
    assert_eq!(contents(&p), ["replacement"]);
}

#[test]
fn a_speaker_unavailable_at_first_output_retains_only_completed_visible_text() {
    for (late, success) in [(false, true), (true, true), (true, false)] {
        let d = Driver::new(all());
        let (g, _) = d.begin(json!({"user_text":"question"}));
        let (voice, item) = d.read(&g, "Visible.");
        d.finish(&voice, ResultPart::Pcm(vec![1; 48000]));
        d.send(report(&item, Heard::Queued));
        if late {
            let terminal = d.finish(
                &voice,
                if success {
                    ResultPart::Spoken
                } else {
                    ResultPart::Failed
                },
            );
            done(
                &terminal,
                if success {
                    Status::Completed
                } else {
                    Status::SpeechFailed("inference_failed")
                },
            );
        }
        let events = d.send(report(&item, Heard::TextOnly));
        assert_eq!(
            one!(events,Output::Truncated{text,..}=>text.as_str()),
            if success { "Visible." } else { "" }
        );
        if !late {
            done(&events, Status::Completed);
            assert!(voice.cancelled());
        }
        assert!(!d.session.0.borrow().history.playback.contains_key(&item));
        let (_, p) = d.continuation();
        let expected = if success {
            vec!["question", "Visible."]
        } else {
            vec!["question"]
        };
        assert_eq!(contents(&p), expected);
    }
}

#[test]
fn captions_stay_provisional_until_the_reply_completes() {
    for status in [
        Status::Incomplete,
        Status::Cancelled,
        Status::Failed("inference_failed"),
    ] {
        let d = Driver::new(all());
        let (g, _) = d.begin(json!({"user_text":"question"}));
        let events = d.finish(&g, ResultPart::Text("First. Second".into()));
        let item = one!(events,Output::Delta{item_id,..}=>item_id.clone());
        let (voice, _) = d.job();
        d.finish(&voice, ResultPart::Pcm(vec![1; 480]));
        assert!(
            d.submit("player", report(&item, Heard::TextOnly))
                .is_empty()
        );
        assert!(voice.cancelled());
        let events = match status {
            Status::Cancelled => d.cancel(),
            Status::Incomplete => d.finish(&g, ResultPart::Finished(Finish::Length)),
            _ => d.finish(&g, ResultPart::Failed),
        };
        assert_eq!(done(&events, status), "");
        let event = events
            .iter()
            .find(|e| e.request.as_deref() == Some("player"))
            .unwrap();
        assert!(
            matches!(&event.kind, Output::Truncated {text,position:Some(p),..}
            if text.is_empty() && *p == d.session.position())
        );
        let (_, p) = d.continuation();
        assert_eq!(contents(&p), ["question"]);
    }
}

#[test]
fn token_limit_or_failure_after_audio_keeps_only_words_that_reached_the_player() {
    for (part, status) in [
        (ResultPart::Finished(Finish::Length), Status::Incomplete),
        (ResultPart::Failed, Status::Failed("inference_failed")),
    ] {
        let d = Driver::new(all());
        let (g, _) = d.begin(json!({"user_text":"question"}));
        let events = d.finish(&g, ResultPart::Text("First. Never sent".into()));
        let item = one!(events,Output::Delta{item_id,..}=>item_id.clone());
        let (voice, _) = d.job();
        d.finish(&voice, ResultPart::Pcm(vec![1; 24000]));
        d.finish(&voice, ResultPart::Spoken);
        let events = d.finish(&g, part);
        assert_eq!(done(&events, status), "First.");
        assert!(d.session.0.borrow().history.playback[&item].pending());
        let after = d.session.position();
        let (live, p) = d.continuation();
        assert_eq!(contents(&p), ["question", "First."]);
        d.send(report(&item, Heard::Millis(1000)));
        assert_eq!(after, d.session.position());
        assert!(!live.cancelled());
    }
}

#[test]
fn a_failed_synthesis_drains_its_partial_sentence_unless_the_player_cuts_it() {
    for cut in [false, true] {
        let d = Driver::new(all());
        let (g, _) = d.begin(json!({"user_text":"question"}));
        let (voice, item) = d.read(&g, "Alpha beta gamma delta.");
        d.finish(&voice, ResultPart::Pcm(vec![1; 12000]));
        d.send(report(&item, Heard::Queued));
        let failure = if cut {
            ResultPart::InvalidInput
        } else {
            ResultPart::Failed
        };
        let events = d.finish(&voice, failure);
        assert_eq!(
            done(&events, Status::SpeechFailed("inference_failed")),
            "Alpha"
        );
        let after = d.session.position();
        d.send(reply(json!({"after":after})));
        let (count, Work::Count(p)) = d.job() else {
            panic!()
        };
        assert_eq!(contents(&p), ["question", "Alpha"]);
        let events = d.send(report(&item, Heard::Samples(if cut { 0 } else { 12000 })));
        assert_eq!(count.cancelled(), cut);
        assert_eq!(after != d.session.position(), cut);
        if cut {
            assert_eq!(error(&events), ("stale_position", "after"));
        }
    }
}

#[test]
fn private_target_cancellation_preserves_queued_playback_and_the_saved_position() {
    let d = Driver::new(all());
    let item = played(&d, 48000);
    let before = d.session.position();
    let end = d.session.0.borrow().history.queued_until();
    d.submit(
        "aside",
        reply(json!({"conversation":"none","input":[user("secret")]})),
    );
    let (job, _) = d.generate();
    let events = d.send(Command::Cancel {
        target: Some(Target::Request("aside".into())),
        stopped: Some(true),
    });
    done(&events, Status::Cancelled);
    assert!(job.cancelled());
    assert_eq!(before, d.session.position());
    assert_eq!(end, d.session.0.borrow().history.queued_until());
    d.send(report(&item, Heard::Samples(48000)));
    d.insert("next");
    let (_, p) = d.begin(json!({}));
    assert_eq!(
        contents(&p),
        ["question", "Alpha beta gamma delta.", "next"]
    );
}

#[test]
fn a_supplied_line_is_guarded_and_its_cut_never_marks_an_earlier_user() {
    for frames in [0, 24000] {
        let d = Driver::new(all());
        d.insert("recorded");
        let after = d.session.position();
        let events = d.send(reply(
            json!({"say":"Alpha beta gamma delta.","after":after}),
        ));
        let item = one!(events,Output::Delta{item_id,..}=>item_id.clone());
        let (v, Work::Speak(..)) = d.job() else {
            panic!()
        };
        d.finish(&v, ResultPart::Pcm(vec![1; 48000]));
        done(&d.finish(&v, ResultPart::Spoken), Status::Completed);
        d.cancel();
        d.send(report(&item, Heard::Samples(frames)));
        d.insert("next");
        let (_, p) = d.begin(json!({}));
        assert_eq!(
            contents(&p),
            if frames == 0 {
                vec!["recorded", "next"]
            } else {
                vec!["recorded", "Alpha beta", "next"]
            }
        );
    }
}

#[test]
fn leading_symbols_survive_a_full_drain_without_invalidating_dependent_work() {
    let d = Driver::new(all());
    let (g, _) = d.begin(json!({"user_text":"question"}));
    let text = "😊\n\nHello.";
    assert!(d.finish(&g, ResultPart::Text("\n ".into())).is_empty());
    let events = d.finish(&g, ResultPart::Text(text.into()));
    let item = one!(events,Output::Delta{item_id,..}=>item_id.clone());
    d.finish(&g, ResultPart::Finished(Finish::Stop));
    let (voice, Work::Speak(_, _, speech)) = d.job() else {
        panic!()
    };
    assert_eq!(speech, "Hello.");
    d.finish(&voice, ResultPart::Pcm(vec![4; 24001]));
    assert_eq!(
        done(&d.finish(&voice, ResultPart::Spoken), Status::Completed),
        text
    );
    let before = d.session.position();
    let (dependent, _) = d.continuation();
    let events = d.send(report(&item, Heard::Samples(24001)));
    assert_eq!(one!(events,Output::Truncated{text,..}=>text.as_str()), text);
    assert_eq!(before, d.session.position());
    assert!(!dependent.cancelled());
}

#[test]
fn a_late_stop_on_one_item_does_not_mark_the_reply_it_invalidates() {
    for next in ["question", "retry", "announcement", "line"] {
        let d = Driver::with_stop_note();
        let first = played(&d, 48_000);
        let (job, _) = d.begin(json!({"user_text":"second"}));
        let announced = next == "retry" || next == "line";
        if announced {
            d.read(&job, "Not heard.");
        }
        d.send(Command::Playback {
            item_id: first,
            heard: Heard::Millis(0),
            stopped: Some(true),
        });
        if !announced {
            assert!(job.cancelled());
        }
        if next == "retry" {
            d.begin(json!({"output_modalities":["text"]}));
            done(&d.send(stop(true)), Status::Cancelled);
        } else if next != "question" {
            let line = if next == "line" {
                json!({"after":d.session.position(),"say":"Inventory full."})
            } else {
                json!({"conversation":"none","say":"Inventory full."})
            };
            created(&d.send(reply(line)));
            assert!(matches!(d.job().1, Work::Speak(..)));
            done(&d.send(stop(true)), Status::Cancelled);
        }
        let (_, prompt) = d.begin(json!({"user_text":"next"}));
        assert_eq!(contents(&prompt), ["question", STOP_NOTE, "second", "next"]);
    }
}

#[test]
fn cutting_an_old_answer_preserves_a_stop_on_the_current_question() {
    for stopped in [true, false] {
        let d = Driver::with_stop_note();
        let first = played(&d, 48_000);
        d.send(report(&first, Heard::Queued));
        d.insert("second");
        let (job, _) = d.begin(json!({}));
        d.send(Command::Playback {
            item_id: first,
            heard: Heard::Samples(24_000),
            stopped: Some(stopped),
        });
        assert!(job.cancelled());
        d.send(stop(stopped));
        let (_, prompt) = d.begin(json!({"user_text":"next"}));
        let messages = contents(&prompt);
        assert_eq!(messages[2], "second");
        assert_eq!(messages[3] == STOP_NOTE, stopped);
        assert_eq!(messages.last(), Some(&"next"));
    }
}

#[test]
fn a_later_stop_skips_drained_audio_but_reaches_the_device_queue() {
    for mode in ["completed", "failed", "queued"] {
        let d = Driver::with_stop_note();
        let (generation, _) = d.begin(json!({"user_text":"first"}));
        let (voice, item) = d.read(&generation, "Unfinished.");
        d.finish(&voice, ResultPart::Pcm(vec![1; 2400]));
        if mode == "failed" {
            let result = d.finish(&voice, ResultPart::Failed);
            assert_eq!(done(&result, Status::SpeechFailed("inference_failed")), "");
        } else {
            done(&d.finish(&voice, ResultPart::Spoken), Status::Completed);
        }
        if mode == "queued" {
            d.send(report(&item, Heard::Queued));
        }
        d.session
            .0
            .borrow_mut()
            .history
            .playback
            .get_mut(&item)
            .unwrap()
            .until = Some(Instant::now());

        let (job, _) = d.begin(json!({"user_text":"second"}));
        d.read(&job, "Never heard.");
        if mode == "failed" {
            d.send(stop(false));
        }
        d.send(stop(true));
        if mode != "failed" {
            d.send(report(&item, Heard::Millis(0)));
        }
        let (_, prompt) = d.begin(json!({"user_text":"next"}));
        let mut expected = vec!["first"];
        if mode == "queued" {
            expected.push(STOP_NOTE);
        }
        expected.extend(["second", STOP_NOTE, "next"]);
        assert_eq!(contents(&prompt), expected, "{mode}");
    }
}

#[test]
fn correcting_the_offset_of_an_explicit_stop_preserves_its_intent() {
    let d = Driver::with_stop_note();
    let item_id = played(&d, 48000);
    d.send(Command::Playback {
        item_id: item_id.clone(),
        heard: Heard::Millis(1000),
        stopped: Some(true),
    });
    d.send(report(&item_id, Heard::Millis(0)));
    let (_, prompt) = d.begin(json!({"user_text":"next"}));
    assert_eq!(contents(&prompt), ["question", STOP_NOTE, "next"]);
}

#[test]
fn stopping_before_or_after_final_device_offsets_marks_only_the_unheard_question() {
    for report_first in [true, false] {
        let d = Driver::with_stop_note();
        let first = played(&d, 48000);
        d.send(report(&first, Heard::Queued));
        let second = d.send(reply(
            json!({"say":"an announcement","after":d.session.position()}),
        ));
        let line = one!(second,Output::Delta{item_id,..}=>item_id.clone());
        let (voice, _) = d.job();
        d.finish(&voice, ResultPart::Pcm(vec![1; 24000]));
        d.send(report(&line, Heard::Queued));
        done(&d.finish(&voice, ResultPart::Spoken), Status::Completed);
        if !report_first {
            d.cancel();
        }
        for item_id in [first, line] {
            let events = d.send(Command::Playback {
                item_id,
                heard: Heard::Samples(0),
                stopped: Some(true),
            });
            one!(events,Output::Truncated{text,..}=>assert!(text.is_empty()));
        }
        if report_first {
            d.cancel();
        }
        d.insert("next");
        let (_, p) = d.begin(json!({}));
        assert_eq!(p.messages.len(), 3);
        assert_eq!(contents(&p)[1], STOP_NOTE);
    }
}

#[test]
fn cancelling_or_correcting_the_last_item_keeps_the_prior_playback_clock() {
    for live in [true, false] {
        let d = Driver::new(all());
        let first = played(&d, 96000);
        let end = d.session.0.borrow().history.playback[&first].until.unwrap();
        d.submit("private",reply(json!({"conversation":"none","input":[user("private")],"output_modalities":["audio"]})));
        let (g, _) = d.generate();
        let (voice, item) = d.read(&g, "aside");
        d.finish(&voice, ResultPart::Pcm(vec![1; 24000]));
        if live {
            d.send(Command::Cancel {
                target: Some(Target::Request("private".into())),
                stopped: Some(false),
            });
        } else {
            done(&d.finish(&voice, ResultPart::Spoken), Status::Completed);
            d.send(report(&item, Heard::Samples(0)));
        }
        let last = played(&d, 24000);
        assert_eq!(
            d.session.0.borrow().history.playback[&last].until,
            Some(end + Duration::from_secs(1))
        );
    }
}

#[test]
fn an_explicit_stop_after_a_detection_pause_before_pcm_marks_only_the_unheard_answer() {
    for (stop_all, mark) in [(true, true), (false, true), (false, false)] {
        let d = Driver::with_stop_note();
        let (g, _) = d.begin(json!({"user_text":"first"}));
        let (_, item) = d.read(&g, "Not yet heard.");
        d.session.0.borrow_mut().interrupt(None);
        done(&d.take(), Status::Cancelled);
        if stop_all {
            d.send(stop(true));
        } else {
            d.send(Command::Playback {
                item_id: item,
                heard: Heard::Millis(0),
                stopped: Some(mark),
            });
        }
        let (_, prompt) = d.begin(json!({"user_text":"next"}));
        let words = contents(&prompt);
        assert_eq!(words[1] == STOP_NOTE, mark);
        assert_eq!(words.last(), Some(&"next"));
    }
}

#[test]
fn every_announced_unplayed_item_accepts_its_own_late_zero() {
    let d = Driver::new(all());
    let mut items = Vec::new();
    for private in [false, true] {
        let (g, _) = d.begin(if private {
            json!({"conversation":"none","input":[user("aside")],"output_modalities":["audio"]})
        } else {
            json!({"user_text":"q"})
        });
        let (_, item) = d.read(&g, "cancel before sound");
        done(&d.cancel(), Status::Cancelled);
        items.push((item, private));
    }
    for (item, private) in items {
        assert_eq!(
            error(&d.send(report(&item, Heard::Millis(1)))).0,
            "item_not_found"
        );
        let events = d.send(report(&item, Heard::Millis(0)));
        one!(events,Output::Truncated{position,text,..}=> {
            assert_eq!(position.is_none(),private);
            assert!(text.is_empty());
        });
    }
}

#[test]
fn a_failed_or_incomplete_reply_keeps_the_first_sentences_lookahead() {
    for failure in [
        ResultPart::Failed,
        ResultPart::Spoken,
        ResultPart::Finished(Finish::Length),
    ] {
        let d = Driver::new(all());
        d.update(json!({"audio":{"output":{"format":{"rate":16000}}}}));
        let (g, _) = d.begin(json!({"user_text":"question"}));
        d.finish(&g, ResultPart::Text("First. Second".into()));
        let (first, _) = d.job();
        let mut frames = d.finish(&first, ResultPart::Pcm(vec![2; 24000]));
        frames.extend(d.finish(&first, ResultPart::Spoken));
        let expected = if matches!(failure, ResultPart::Finished(_)) {
            frames.extend(d.finish(&g, failure));
            Status::Incomplete
        } else {
            d.finish(&g, ResultPart::Finished(Finish::Stop));
            let (second, _) = d.job();
            frames.extend(d.finish(&second, failure));
            Status::SpeechFailed("inference_failed")
        };
        one!(frames,Output::Done{status,text,..}=>{
            assert_eq!(*status,expected);
            assert_eq!(text,"First.");
        });
        assert_eq!(
            frames
                .iter()
                .map(|e| match &e.kind {
                    Output::Audio { pcm, .. } => pcm.len(),
                    _ => 0,
                })
                .sum::<usize>(),
            16000
        );
    }
}

#[test]
fn sixteen_khz_sentence_boundaries_include_the_resampler_lookahead() {
    let d = Driver::new(all());
    d.update(json!({"audio":{"output":{"format":{"rate":16000}}}}));
    let (g, _) = d.begin(json!({"user_text":"question"}));
    let events = d.finish(&g, ResultPart::Text("First. Second.".into()));
    let item = one!(events,Output::Delta{item_id,..}=>item_id.clone());
    d.finish(&g, ResultPart::Finished(Finish::Stop));
    let mut total = 0;
    for expected in ["First.", "Second."] {
        let (voice, Work::Speak(_, _, text)) = d.job() else {
            panic!()
        };
        assert_eq!(text, expected);
        let mut frames = d.finish(&voice, ResultPart::Pcm(vec![2; 24000]));
        frames.extend(d.finish(&voice, ResultPart::Spoken));
        for event in frames {
            if let Output::Audio { rate, pcm, .. } = event.kind {
                assert_eq!(rate, 16000);
                total += pcm.len();
            }
        }
    }
    assert_eq!(total, 32000);
    for (ms, expected) in [(999, "First"), (1000, "First."), (2000, "First. Second.")] {
        let events = d.send(report(&item, Heard::Millis(ms)));
        assert_eq!(
            one!(events,Output::Truncated{text,..}=>text.as_str()),
            expected
        );
    }
}

#[test]
fn fragments_and_cancel_pass_queued_edits_and_history_keeps_the_heard_prefix() {
    for cancel in [false, true] {
        let d = Driver::new(all());
        d.insert("question");
        let line = d.open(Some(&d.session.position()));
        assert!(d.send(record("next")).is_empty());
        let queued = reply(json!({"conversation":"none","say":{"stream":true}}));
        assert!(d.submit("queued", queued).is_empty());

        let events = d.send(fragment(&line, Some("Alpha beta gamma delta. ")));
        let item = one!(events, Output::Announced { item_id, .. } => item_id.clone());
        d.speak(&d.voice().0, vec![1; 48000]);
        let (last, status) = if cancel {
            let target = Some(Target::Response(line.clone()));
            let stopped = Some(false);
            (Command::Cancel { target, stopped }, Status::Cancelled)
        } else {
            (fragment(&line, None), Status::Completed)
        };
        done(&d.send(last), status);

        let events = d.count(20);
        recorded(&events);
        let next = created(&events);
        d.send(fragment(&next, Some("Aside")));
        d.send(fragment(&next, None));
        let events = d.speak(&d.voice().0, vec![1; 2400]);
        assert_eq!(done(&events, Status::Completed), "Aside");

        d.send(report(&item, Heard::Samples(24000)));
        let (_, p) = d.begin(json!({}));
        assert_eq!(contents(&p), ["question", "Alpha beta", "next"]);
    }
}

#[test]
fn reporting_playback_cannot_hide_a_silent_second_passage() {
    let d = Driver::new(all());
    d.update(json!({"audio":{"output":{"format":{"rate":16000}}}}));
    let line = d.open(None);
    let events = d.send(fragment(&line, Some("First. Second.")));
    let item = one!(events, Output::Announced { item_id, .. } => item_id.clone());
    d.send(fragment(&line, None));
    d.speak(&d.voice().0, vec![1; 24000]);
    d.send(report(&item, Heard::Samples(100)));
    let events = d.finish(&d.voice().0, ResultPart::Spoken);
    done(&events, Status::SpeechFailed("inference_failed"));
}

#[test]
fn a_pause_between_fragments_keeps_sixteen_khz_audio_continuous() {
    let samples = |events: Vec<Event>| -> Vec<i16> {
        let pcm = events.into_iter().filter_map(|e| match e.kind {
            Output::Audio { pcm, .. } => Some(pcm),
            _ => None,
        });
        pcm.flatten().collect()
    };
    let d = Driver::new(all());
    d.update(json!({"audio":{"output":{"format":{"rate":16000}}}}));
    let pcm: Vec<i16> = (0..24000).map(|i| i % 50 * 400).collect();
    d.send(reply(json!({"conversation":"none","say":"First. Second."})));
    let (voice, _) = d.voice();
    let mut whole = d.finish(&voice, ResultPart::Pcm(pcm.clone()));
    whole.extend(d.speak(&voice, pcm.clone()));

    let line = d.open(None);
    let mut events = Vec::new();
    for text in ["First. ", "Second. "] {
        d.send(fragment(&line, Some(text)));
        events.extend(d.speak(&d.voice().0, pcm.clone()));
    }
    events.extend(d.send(fragment(&line, None)));
    assert_eq!(done(&events, Status::Completed), "First. Second. ");
    assert_eq!(samples(events), samples(whole));

    // The converter still holds this passage's tail when the player reports.
    let line = d.open(None);
    let events = d.send(fragment(&line, Some("Alpha. ")));
    let item = one!(events, Output::Announced { item_id, .. } => item_id.clone());
    d.speak(&d.voice().0, pcm);
    let events = d.send(report(&item, Heard::Samples(u64::MAX)));
    one!(events, Output::Truncated { text, .. } => assert_eq!(text, "Alpha."));
}

#[test]
fn cancelling_an_unread_end_excludes_the_resampler_tail() {
    let d = Driver::new(all());
    d.update(json!({"audio":{"output":{"format":{"rate":16000}}}}));
    let line = d.open(None);
    let events = d.send(fragment(&line, Some("Alpha. ")));
    let item = one!(events, Output::Announced { item_id, .. } => item_id.clone());
    let events = d.speak(&d.voice().0, vec![1; 24000]);
    let sent = one!(events, Output::Audio { pcm, .. } => pcm.len());
    assert!(sent < 16000);
    d.session.send(None, fragment(&line, None)).unwrap();
    let events = d.cancel();
    done(&events, Status::Cancelled);
    assert!(
        !events
            .iter()
            .any(|e| matches!(e.kind, Output::Audio { .. }))
    );
    let events = d.send(report(&item, Heard::Samples(sent as u64)));
    one!(events, Output::Truncated { text, audio_end_ms, .. } => {
        assert_eq!(text, "Alpha.");
        assert_eq!(*audio_end_ms, (sent as u64).div_ceil(16));
    });
}

#[test]
fn a_mid_passage_report_uses_the_real_duration_when_it_becomes_known() {
    let d = Driver::new(all());
    let line = "Alpha beta gamma delta.";
    let events = d.send(reply(json!({"say":line,"after":d.session.position()})));
    let item = one!(events, Output::Announced { item_id, .. } => item_id.clone());
    let (voice, _) = d.voice();
    d.finish(&voice, ResultPart::Pcm(vec![1; 48000]));
    d.send(report(&item, Heard::Millis(2000)));
    let events = d.speak(&voice, vec![1; 48000]);
    assert_eq!(done(&events, Status::Completed), "Alpha beta");
    let position = d.session.position();
    d.send(report(&item, Heard::Millis(2000)));
    assert_eq!(d.session.position(), position);
    let (_, p) = d.continuation();
    assert_eq!(contents(&p), ["Alpha beta"]);
}

#[test]
fn a_playback_report_freezes_the_words_without_moving_the_next_passage() {
    for more in [true, false] {
        let d = Driver::new(all());
        d.update(json!({"audio":{"output":{"format":{"rate":16000}}}}));
        let line = d.open(Some(&d.session.position()));
        let events = d.send(fragment(&line, Some("Alpha beta gamma delta. ")));
        let item = one!(events, Output::Announced { item_id, .. } => item_id.clone());
        d.speak(&d.voice().0, vec![1; if more { 24000 } else { 300 }]);
        let events = d.send(report(&item, Heard::Millis(u64::MAX)));
        let (heard, ms) = one!(events, Output::Truncated { text, audio_end_ms, .. } =>
            (text.clone(), *audio_end_ms));
        assert_eq!(heard, "Alpha beta gamma delta.");
        if more {
            d.send(fragment(
                &line,
                Some("I am here to tell you what happened today. "),
            ));
            d.speak(&d.voice().0, vec![1; 300]);
        }
        let events = d.send(fragment(&line, None));
        let answer = done(&events, Status::Completed);
        let position = d.session.position();
        let events = d.send(report(&item, Heard::Millis(ms)));
        one!(events, Output::Truncated { text, .. } => assert_eq!(text, &heard));
        assert_eq!(d.session.position(), position);
        if more {
            let events = d.send(report(&item, Heard::Millis(1000)));
            one!(events, Output::Truncated { text, .. } => assert_eq!(text, &heard));
        }
        assert_eq!(answer, heard);
        let (_, prompt) = d.continuation();
        assert_eq!(contents(&prompt), [heard.as_str()]);
    }
}

#[test]
fn a_drain_just_before_the_worker_finishes_keeps_the_last_word() {
    for (rate, text) in [
        (16000, "Please take your seat"),
        (24000, "Please take your seat "),
    ] {
        let d = Driver::new(all());
        d.update(json!({"audio":{"output":{"format":{"rate":rate}}}}));
        let line = d.open(Some(&d.session.position()));
        let events = d.send(fragment(&line, Some(text)));
        let item = one!(events, Output::Announced { item_id, .. } => item_id.clone());
        d.send(fragment(&line, None));
        let (voice, _) = d.voice();
        d.finish(&voice, ResultPart::Pcm(vec![1; 24000]));
        let events = d.send(report(&item, Heard::Millis(u64::MAX)));
        let ms = one!(events, Output::Truncated { audio_end_ms, .. } => *audio_end_ms);
        let events = d.finish(&voice, ResultPart::Spoken);
        assert_eq!(done(&events, Status::Completed), "Please take your seat");
        let position = d.session.position();
        d.send(report(&item, Heard::Millis(ms)));
        assert_eq!(d.session.position(), position);
    }
}
