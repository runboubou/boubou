use super::*;

fn second_refusal_awaiting_receipt() -> Game {
    let give = &[("c1", "give_item", r#"{"item":"axe"}"#)];
    let again = &[("c2", "give_item", r#"{"item":"axe"}"#)];
    let replies = vec![
        Reply {
            tools: ALL,
            text: "",
            calls: give,
        },
        Reply {
            tools: ALL,
            text: "",
            calls: again,
        },
    ];
    let mut game = Game::new(talk(), replies);
    game.status(0, false);
    game.turn("g1", 1, "Give me the axe.");
    assert!(
        game.runner.events[0]["response"]["metadata"]
            .get("boubou_correction")
            .is_none()
    );
    game.step(100);
    game.send(
        json!({"t": "result", "call": "c1", "status": "refused", "reason": "She has no axe."}),
    );
    assert_eq!(
        game.runner.events[0]["response"]["metadata"]["boubou_correction"],
        "1"
    );
    game.step(100);
    game.append(
        json!({"t": "result", "call": "c2", "status": "refused", "reason": "She has no axe."}),
    );
    game.link.read(&game.file, game.now);
    game.link.tick(game.now);
    game.runner.take(&mut game.link);
    assert_eq!(game.says(), ["I can't do that right now."]);
    assert!(
        game.runner.readings.is_empty(),
        "wait for the result receipt"
    );
    game
}

#[test]
fn a_second_refusal_ends_the_turn_with_a_refused_line() {
    let mut game = second_refusal_awaiting_receipt();
    game.step(0);
    game.step(0);
    assert_eq!(game.runner.readings, ["I can't do that right now."]);
    assert_eq!(game.runner.played, [vec![1, -2]]);
    assert_eq!(game.runner.responses, 2);
    let outputs = [
        ("c1", "refused: She has no axe."),
        ("c2", "refused: She has no axe."),
    ];
    assert_eq!(
        game.runner.outputs,
        outputs.map(|(c, o)| (c.to_owned(), o.to_owned()))
    );
}

#[test]
fn a_reading_waiting_for_a_result_receipt_can_be_interrupted_or_abandoned() {
    for stop in ["hold", "generation", "missing"] {
        let mut game = second_refusal_awaiting_receipt();
        match stop {
            "hold" => {
                game.link.speech(game.now);
                game.link.spoken(game.now);
                game.step(2_001);
            }
            "generation" => game.before_events(json!({"t":"cancel","gen":2})),
            _ => {
                game.runner.events.clear();
                game.ask("a");
                for _ in 0..10 {
                    game.status(1, false);
                    game.step(1_000);
                }
                assert!(game.link.session().is_none());
            }
        }
        game.step(0);
        assert_eq!(game.runner.responses, 2);
        assert!(game.runner.readings.is_empty() && game.runner.played.is_empty());
    }
}

#[test]
fn each_fallback_rotates_once_and_only_its_audio_reaches_the_player() {
    let mut hello = vectors("valid.json")[0].clone();
    let lines = [
        "  Again? Ça va.\n",
        "No.",
        "What?",
        "Can't.",
        "  Again? Ça va.\n",
    ];
    hello["fallback"] = json!({"no_answer": [lines[0], lines[2]], "refused": [lines[1], lines[3]]});
    let mut game = Game::with_hello(talk(), vec![], hello);
    for (i, line) in lines.iter().enumerate() {
        let turn = format!("g{}", i + 1);
        let generation = (i + 1) as u64;
        if i % 2 == 0 {
            game.runner.replies.push_back(Reply {
                tools: ALL,
                ..text_reply("Partial.")
            });
            game.turn(&turn, generation, "Hello?");
            game.runner.events.back_mut().unwrap()["response"]["status"] = json!("failed");
        } else {
            for calls in [&[("a", "missing", "{}")], &[("b", "missing", "{}")]] {
                game.runner.replies.push_back(Reply {
                    tools: ALL,
                    text: "",
                    calls,
                });
            }
            game.turn(&turn, generation, "Try it.");
            game.step(0);
        }
        game.step(0);
        let say = game.mail().pop().unwrap();
        assert_eq!(say["turn"], turn);
        assert_eq!(say["gen"], generation);
        assert_eq!(say["text"], *line);
        assert_eq!(say["final"], true);
        let stale = game.runner.events.clone();
        game.link
            .runner_event(&game.runner.events.pop_front().unwrap(), game.now);
        let id = game.runner.active.as_ref().unwrap();
        for kind in [
            "response.output_audio_transcript.delta",
            "response.output_text.delta",
            "response.function_call_arguments.done",
        ] {
            let extra = json!({"type":kind,"response_id":id,"delta":"Discard.",
                "call_id":"c","name":"follow","arguments":"{}"});
            game.link.runner_event(&extra, game.now);
        }
        game.step(0);
        for event in stale {
            assert!(game.link.runner_event(&event, game.now).is_none());
        }
        assert_eq!(game.mail().pop().unwrap(), say);
    }
    assert_eq!(game.runner.readings, lines);
    assert_eq!(game.runner.played, vec![vec![1, -2]; lines.len()]);
    assert_eq!(game.runner.responses, 7);
    assert_eq!(game.runner.outputs.len(), 4);
    assert!(game.runner.asides.is_empty());
}

fn reading() -> Game {
    let mut game = failed_turn();
    game.runner.take(&mut game.link);
    assert_eq!(game.runner.readings, ["Say that again?"]);
    game
}

#[test]
fn a_later_failure_without_audio_does_not_cut_off_the_previous_reading() {
    let mut game = reading();
    game.link.out.silence = false;
    game.step(0);
    assert_eq!(game.runner.played, [vec![1, -2]]);
    // The device is still playing the first line when another reply fails.
    game.runner.replies.push_back(text_reply(""));
    game.send(json!({"t":"turn","id":"g2","gen":2,"input":"Hi","state":{},"offered":[]}));
    // The turn itself stops playback; the failure must not do so again.
    assert!(std::mem::take(&mut game.link.out.silence));
    game.runner.events.back_mut().unwrap()["response"]["status"] = json!("failed");
    game.step(0);
    assert!(!game.link.out.silence);
    assert_eq!(game.runner.readings.len(), 2);
    notes(&mut game);
    // The second synthesis fails before its first sample.
    game.runner.events.remove(1);
    game.runner.events.back_mut().unwrap()["response"]["status"] = json!("failed");
    game.step(0);
    assert!(!game.link.out.silence);
    assert_eq!(game.runner.played, [vec![1, -2]]);
    assert_eq!(game.says().len(), 2);
    assert_eq!(notes(&mut game), [LOST]);
}

#[test]
fn a_failed_reading_keeps_the_subtitle_and_releases_waiting_work_once() {
    for status in ["failed", "cancelled", "rejected", "timeout"] {
        let mut game = reading();
        let say = game.mail().pop().unwrap();
        let created = game.runner.events.pop_front().unwrap();
        let audio = game.runner.events.pop_front().unwrap();
        let mut end = game.runner.events.pop_front().unwrap();
        game.runner
            .replies
            .extend([text_reply("Welcome."), text_reply("23")]);
        if status != "rejected" {
            game.link.runner_event(&created, game.now);
            assert_eq!(game.link.runner_event(&audio, game.now), Some(vec![1, -2]));
        }
        if status == "timeout" {
            for _ in 0..29 {
                game.status(1, false);
                game.step(1_000);
            }
            // Neither empty nor truncated PCM can keep a stalled reading alive.
            for delta in ["", "AA==", "AAAB"] {
                let mut invalid = audio.clone();
                invalid["delta"] = json!(delta);
                assert!(game.link.runner_event(&invalid, game.now).is_none());
            }
        }
        game.before_events(ask("a"));
        game.before_events(json!({"t":"event","id":"g2","gen":1,"kind":"arrival","facts":{}}));
        assert_eq!(game.runner.responses, 1);
        game.link.out.silence = false;
        if status == "timeout" {
            game.now += Duration::from_secs(1);
            assert!(game.link.runner_event(&audio, game.now).is_none());
            game.runner.take(&mut game.link);
            assert_eq!(game.runner.cancels, 1);
            game.link.tick(game.now);
            assert!(game.link.out.runner.is_empty(), "wait for cancellation");
        } else {
            game.runner.active = None;
            end["response"]["status"] = json!(status);
            if status == "rejected" {
                end = json!({"type":"error","error":{"message":"Private failure.",
                    "event_id":created["response"]["metadata"]["boubou_request"]}});
            }
            game.link.runner_event(&end, game.now);
        }
        assert_eq!(game.link.out.silence, status != "rejected");
        for _ in 0..3 {
            game.step(0);
            assert!(game.link.runner_event(&audio, game.now).is_none());
        }
        assert!(game.mail().contains(&say));
        assert_eq!(game.says(), ["Say that again?", "Welcome."]);
        assert_eq!(
            game.answers(),
            [json!({"id":"a","status":"done","text":"23"})]
        );
        assert_eq!(game.runner.readings.len(), 1);
        assert_eq!(game.runner.responses, 3);
        assert!(game.runner.played.is_empty());
        assert!(
            game.link
                .out
                .log
                .iter()
                .all(|l| !l.contains("Private failure."))
        );
    }
}

#[test]
fn a_new_hold_generation_or_epoch_stops_a_reading_and_drops_late_pcm() {
    for stop in ["hold", "cancel", "epoch"] {
        let mut game = reading();
        let stale = game.runner.events.clone();
        if stop != "cancel" {
            game.link.runner_event(&stale[0], game.now);
            assert_eq!(
                game.link.runner_event(&stale[1], game.now),
                Some(vec![1, -2])
            );
        }
        game.before_events(ask("a"));
        game.link.out.silence = false;
        match stop {
            "hold" => game.link.speech(game.now),
            "cancel" => game.before_events(json!({"t":"cancel","gen":2})),
            _ => {
                game.runner.restart();
                let mut hello = vectors("valid.json")[0].clone();
                hello["e"] = json!("p8d2w6mf");
                game.file = format!("{hello}\n");
                game.step(0);
            }
        }
        assert!(game.link.out.silence);
        game.runner.take(&mut game.link);
        game.step(0);
        for event in stale {
            assert!(game.link.runner_event(&event, game.now).is_none());
        }
        assert_eq!(game.runner.cancels, u32::from(stop != "epoch"));
        if stop != "epoch" {
            assert_eq!(game.answers(), [json!({"id":"a","status":"cancelled"})]);
        }
        assert_eq!(game.runner.readings.len(), 1);
        assert!(game.runner.played.is_empty());
    }
}
