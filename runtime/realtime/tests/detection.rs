use super::*;
use crate::models::catalog::{
    DETECTOR,
    onnx::{STATE_BYTES, WINDOW},
};

const STT: (&str, &str) = ("stt", "whisper-base");
const VAD: (&str, &str) = ("vad", "silero-vad:5");
const TURN: (&str, &str) = ("turn", "smart-turn:3.2");

#[test]
fn only_compatible_detectors_are_admitted_and_embedded_vad_needs_no_worker() {
    let baseline = Selection::resolve([STT]).unwrap();
    let embedded = Selection::resolve([STT, ("vad", DETECTOR)]).unwrap();
    let pair = Selection::resolve([STT, VAD, TURN]).unwrap();
    assert_eq!(baseline.models().count(), 1);
    assert_eq!(embedded.models().count(), 1);
    assert_eq!(embedded.required_memory(), baseline.required_memory());
    assert_eq!(pair.models().count(), 3);
    assert!(pair.required_memory() > baseline.required_memory());
    assert_eq!(pair.fields()["vad_backend"], "onnxruntime");
    assert_eq!(pair.fields()["turn_backend"], "onnxruntime");
    for (fields, code, key) in [
        (vec![STT, ("turn", VAD.1)], "unsupported_model", "turn"),
        (vec![STT, ("vad", TURN.1)], "unsupported_model", "vad"),
        (
            vec![STT, VAD, ("vad_backend", "earshot")],
            "unsupported_backend",
            "vad_backend",
        ),
        (
            vec![STT, ("turn_backend", "onnxruntime")],
            "invalid_request",
            "turn_backend",
        ),
        (vec![STT, TURN, TURN], "invalid_request", "turn"),
        (vec![VAD], "invalid_request", "vad"),
    ] {
        let err = Selection::resolve(fields).unwrap_err();
        assert_eq!((err.code, err.field), (code, key));
    }
}

fn stream() -> Driver {
    let d = Driver::new(Mode::Public, Selection::resolve([STT, VAD, TURN]).unwrap());
    d.update(json!({"audio":{"input":{"format":{"rate":16000},"turn_detection":{"silence_duration_ms":32}}}}));
    d
}

fn check(d: &Driver, expected: &str) -> (Job, Vec<u8>) {
    let (job, Work::Detect(binding, input)) = d.job() else {
        panic!("expected detector")
    };
    assert_eq!(binding.model, expected);
    (job, input)
}

#[test]
fn barge_in_preempts_queued_audio_while_the_reader_is_blocked() {
    let d = Driver::new(
        Mode::Public,
        Selection::resolve([
            STT,
            VAD,
            ("llm", "Qwen3.5-4B-Q4_K_M"),
            ("tts", "pocket-tts:english_2026-10"),
        ])
        .unwrap(),
    );
    d.update(json!({"audio":{"input":{"format":{"rate":16000},"turn_detection":{"interrupt_response":true}}}}));
    let (job, _) = d.begin(json!({}));
    let (voice, _) = d.read(&job, "Still speaking.");
    for _ in 0..64 {
        d.updates
            .send((voice.clone(), ResultPart::Pcm(vec![20; 1920])))
            .unwrap();
    }
    d.session.append(vec![0; WINDOW]).unwrap();
    let (quiet, _) = check(&d, VAD.1);
    d.session.send(user("queued")).unwrap();
    d.session.append(vec![1; WINDOW]).unwrap();
    d.scores
        .send((quiet, ResultPart::Scores(vec![0; STATE_BYTES], vec![0.])))
        .unwrap();
    assert!(d.session.poll(false).unwrap().is_none());
    let (vad, _) = check(&d, VAD.1);
    d.scores
        .send((vad, ResultPart::Scores(vec![0; STATE_BYTES], vec![0.9])))
        .unwrap();
    assert!(d.session.poll(false).unwrap().is_none());
    assert!(voice.load(Ordering::Acquire));
    let events = d.take();
    find(&events, "input_audio_buffer.speech_started");
    done(&events, "cancelled");
    assert!(events.iter().all(|e| e.pcm.is_none()));
    find(&d.count(20), "conversation.item.created");
    d.idle();
}

#[test]
fn endpoint_waits_for_a_new_pause_after_an_unfinished_phrase() {
    let d = stream();
    d.session.append(vec![1; WINDOW - 1]).unwrap();
    d.idle();
    d.session.append(vec![2; 4 * WINDOW + 1]).unwrap();
    let (job, input) = check(&d, VAD.1);
    assert_eq!(input.len(), STATE_BYTES + 10 * WINDOW);
    assert_eq!(&input[..STATE_BYTES], &[0; STATE_BYTES]);
    let result = d.finish(
        &job,
        ResultPart::Scores(vec![1; STATE_BYTES], vec![0., 0.9, 0., 0., 0.]),
    );
    let start = find(&result, "input_audio_buffer.speech_started");
    assert_eq!(start["audio_start_ms"], 0);
    let (job, input) = check(&d, TURN.1);
    assert_eq!(input.len(), 6 * WINDOW);
    assert!(
        d.finish(&job, ResultPart::Scores(vec![], vec![0.5]))
            .is_empty()
    );
    d.idle();
    d.session.append(vec![3; 3 * WINDOW]).unwrap();
    let (job, input) = check(&d, VAD.1);
    assert_eq!(&input[..STATE_BYTES], &[1; STATE_BYTES]);
    assert!(
        d.finish(
            &job,
            ResultPart::Scores(vec![2; STATE_BYTES], vec![0., 0.9, 0.])
        )
        .is_empty()
    );
    let (job, input) = check(&d, TURN.1);
    assert_eq!(input.len(), 16 * WINDOW);
    let result = d.finish(&job, ResultPart::Scores(vec![], vec![0.9]));
    let end = find(&result, "input_audio_buffer.speech_stopped");
    assert_eq!(start["item_id"], end["item_id"]);
    assert_eq!(end["audio_end_ms"], 256);
    let (_, Work::Recognize(pcm, _)) = d.job() else {
        panic!("expected one transcription")
    };
    assert_eq!(pcm.len(), 8 * WINDOW);
    d.idle();
}

#[test]
fn switching_off_cannot_pass_a_queued_detector_update() {
    let d = stream();
    d.session.append(vec![1; WINDOW]).unwrap();
    let (job, _) = check(&d, VAD.1);
    for detection in [json!({"type":"server_vad","threshold":0.75}), Value::Null] {
        d.session.send(json!({"type":"session.update","session":{"audio":{"input":{"turn_detection":detection}}}})).unwrap();
    }
    let events = d.finish(&job, ResultPart::Scores(vec![0; STATE_BYTES], vec![0.]));
    let updates: Vec<_> = events
        .iter()
        .filter(|e| e.event["type"] == "session.updated")
        .map(|e| &e.event["session"]["audio"]["input"]["turn_detection"])
        .collect();
    assert_eq!(updates.len(), 2);
    assert_eq!(updates[0]["threshold"], 0.75);
    assert!(updates[1].is_null());
    d.session.append(vec![2; WINDOW]).unwrap();
    d.idle();
}

#[test]
fn clear_manual_commit_and_off_cancel_outstanding_checks_without_replaying_old_audio() {
    let d = stream();
    d.session.append(vec![1; WINDOW]).unwrap();
    let (old, _) = check(&d, VAD.1);
    find(
        &d.send(json!({"type":"input_audio_buffer.clear"})),
        "input_audio_buffer.cleared",
    );
    assert!(old.load(Ordering::Acquire));
    d.session.append(vec![2; 2 * WINDOW]).unwrap();
    let (job, input) = check(&d, VAD.1);
    assert_eq!(&input[..STATE_BYTES], &[0; STATE_BYTES]);
    assert!(d.finish(&old, ResultPart::Failed).is_empty());
    d.finish(&job, ResultPart::Scores(vec![1; STATE_BYTES], vec![1., 0.]));
    let (turn, _) = check(&d, TURN.1);
    d.session.append(vec![3; 150]).unwrap();
    find(
        &d.send(json!({"type":"input_audio_buffer.commit"})),
        "input_audio_buffer.committed",
    );
    assert!(turn.load(Ordering::Acquire));
    let (stt, Work::Recognize(pcm, _)) = d.job() else {
        panic!()
    };
    assert_eq!(&pcm[..2 * WINDOW], &[2; 2 * WINDOW]);
    assert_eq!(&pcm[2 * WINDOW..], &[3; 150]);
    assert!(
        d.finish(&turn, ResultPart::Scores(vec![], vec![1.]))
            .is_empty()
    );
    d.finish(&stt, ResultPart::Transcript("accepted".into()));
    d.session.append(vec![4; WINDOW]).unwrap();
    let (old, _) = check(&d, VAD.1);
    d.update(json!({"audio":{"input":{"turn_detection":null}}}));
    assert!(old.load(Ordering::Acquire));
    d.session.append(vec![5; WINDOW]).unwrap();
    assert!(
        d.finish(&old, ResultPart::Scores(vec![1; STATE_BYTES], vec![1.]))
            .is_empty()
    );
    d.idle();
    d.send(json!({"type":"input_audio_buffer.commit"}));
    let (_, Work::Recognize(pcm, _)) = d.job() else {
        panic!()
    };
    assert_eq!(pcm, [5; WINDOW]);
}

#[test]
fn a_stalled_detector_rejects_excess_audio_without_closing_or_accepting_the_tail() {
    let d = stream();
    d.session.append(vec![1; WINDOW]).unwrap();
    let (old, _) = check(&d, VAD.1);
    for _ in 0..100 {
        d.session.append(vec![2; 9600]).unwrap();
    }
    let events = d.take();
    assert_eq!(find(&events, "error")["error"]["code"], "audio_too_long");
    assert!(old.load(Ordering::Acquire));
    assert!(
        d.finish(&old, ResultPart::Scores(vec![1; STATE_BYTES], vec![1.]))
            .is_empty()
    );
    d.idle();
    find(
        &d.send(json!({"type":"input_audio_buffer.clear"})),
        "input_audio_buffer.cleared",
    );
    d.session.append(vec![3; WINDOW]).unwrap();
    let (_, input) = check(&d, VAD.1);
    assert_eq!(&input[..STATE_BYTES], &[0; STATE_BYTES]);
    assert_eq!(input.len(), STATE_BYTES + WINDOW * 2);
}

#[test]
fn an_endpoint_reserves_a_voiced_frame_in_the_selected_window() {
    let detection = |quiet: usize, pad: usize| json!({"audio":{"input":{"turn_detection":{"silence_duration_ms":quiet,"prefix_padding_ms":pad}}}});
    for (models, longest) in [
        (vec![STT, VAD], 29952),
        (vec![STT, VAD, TURN], 7968),
        (vec![STT, TURN], 7984),
    ] {
        let d = Driver::new(Mode::Public, Selection::resolve(models).unwrap());
        d.update(detection(longest, 16));
        for quiet in [longest + 1, usize::MAX] {
            let events = d.send(json!({"type":"session.update","session":detection(quiet,0)}));
            assert_eq!(
                find(&events, "error")["error"]["param"],
                "session.audio.input.turn_detection.silence_duration_ms"
            );
        }
        let session = d.update(json!({"audio":{"input":{"turn_detection":{"threshold":0.5}}}}));
        let current = &session["audio"]["input"]["turn_detection"];
        assert_eq!(current["silence_duration_ms"], longest);
        assert_eq!(current["prefix_padding_ms"], 16);
    }
}

#[test]
fn failed_or_rejected_detection_reports_the_stage_and_never_switches() {
    let d = stream();
    for settings in [
        json!({"audio":{"input":{"turn_detection":{"silence_duration_ms":16}}}}),
        json!({"vad":DETECTOR}),
        json!({"turn_backend":"earshot"}),
    ] {
        find(
            &d.send(json!({"type":"session.update","session":settings})),
            "error",
        );
    }
    d.session.append(vec![1; WINDOW]).unwrap();
    let (job, _) = check(&d, VAD.1);
    let failure = d.finish(&job, ResultPart::Failed);
    let error = &find(&failure, "error")["error"];
    assert_eq!(error["code"], "inference_failed");
    assert_eq!(error["param"], "vad");
    d.idle();
    d.session.append(vec![2; WINDOW]).unwrap();
    let (_, input) = check(&d, VAD.1);
    assert_eq!(&input[..STATE_BYTES], &[0; STATE_BYTES]);
}

#[test]
fn manual_controls_cancel_detection_even_when_text_splits_the_pending_samples() {
    for clear in [false, true] {
        let d = Driver::new(
            Mode::Public,
            Selection::resolve([STT, VAD, ("llm", "Qwen3.5-4B-Q4_K_M")]).unwrap(),
        );
        d.update(json!({"audio":{"input":{"format":{"rate":16000}}}}));
        d.session.append(vec![1; WINDOW]).unwrap();
        let (old, _) = check(&d, VAD.1);
        d.send(user("earlier"));
        d.session.append(vec![2; WINDOW]).unwrap();
        let action = if clear {
            "input_audio_buffer.clear"
        } else {
            "input_audio_buffer.commit"
        };
        let receipt = d.send(json!({"type":action}));
        assert!(old.load(Ordering::Acquire));
        d.count(15);
        if clear {
            find(&receipt, "input_audio_buffer.cleared");
            d.session.append(vec![3; WINDOW]).unwrap();
            let (vad, _) = check(&d, VAD.1);
            d.send(json!({"type":"input_audio_buffer.commit"}));
            assert!(vad.load(Ordering::Acquire));
        }
        let (_, Work::Recognize(pcm, _)) = d.job() else {
            panic!()
        };
        if clear {
            assert_eq!(pcm, [3; WINDOW]);
        } else {
            assert_eq!(pcm, [[1; WINDOW], [2; WINDOW]].concat());
        }
        d.idle();
    }
}

#[test]
fn text_between_detector_batches_is_ordered_before_the_second_capture() {
    for success in [false, true] {
        let models = Selection::resolve([STT, VAD, ("llm", "Qwen3.5-4B-Q4_K_M")]).unwrap();
        let d = Driver::new(Mode::Public, models);
        d.update(json!({"audio":{"input":{"format":{"rate":16000},"turn_detection":{"create_response":false,"interrupt_response":false,"silence_duration_ms":32}}}}));
        d.session.append(vec![0; WINDOW]).unwrap();
        let (silence, _) = check(&d, VAD.1);
        d.send(user("earlier"));
        d.session.append(vec![1; WINDOW * 2]).unwrap();
        d.send(json!({"type":"response.create"}));
        d.finish(&silence, ResultPart::Scores(vec![0; STATE_BYTES], vec![0.]));
        let (next, _) = check(&d, VAD.1);
        if success {
            d.finish(
                &next,
                ResultPart::Scores(vec![0; STATE_BYTES], vec![1., 0.]),
            );
        } else {
            find(&d.finish(&next, ResultPart::Failed), "error");
        }
        let events = d.count(18);
        find(&events, "conversation.item.created");
        if success {
            let (stt, Work::Recognize(..)) = d.job() else {
                panic!()
            };
            d.finish(&stt, ResultPart::Transcript("later".into()));
            let (_, p) = d.generate();
            assert_eq!(contents(&p), ["earlier", "later"]);
        } else {
            assert_eq!(
                find(&events, "error")["error"]["code"],
                "input_audio_transcription_failed"
            );
            d.idle();
        }
    }
}

#[test]
fn later_audio_cannot_hide_withdrawn_tools_from_an_automatic_reply() {
    for (speech, committed) in [(false, false), (true, false), (true, true)] {
        let models = Selection::resolve([STT, VAD, ("llm", "Qwen3.5-4B-Q4_K_M")]).unwrap();
        let d = Driver::new(Mode::Public, models);
        d.update(
        json!({"tools":[{"type":"function","name":"move"}],"tool_choice":"required",
        "audio":{"input":{"format":{"rate":16000},"turn_detection":{"silence_duration_ms":32,"interrupt_response":false}}}}),
    );
        d.session.append(vec![1; WINDOW * 2]).unwrap();
        let (utterance, _) = check(&d, VAD.1);
        d.finish(
            &utterance,
            ResultPart::Scores(vec![0; STATE_BYTES], vec![1., 0.]),
        );
        let (stt, Work::Recognize(..)) = d.job() else {
            panic!()
        };
        d.session.append(vec![0; WINDOW * 2]).unwrap();
        let (pending, _) = check(&d, VAD.1);
        let scores =
            || ResultPart::Scores(vec![0; STATE_BYTES], vec![if speech { 1. } else { 0. }, 0.]);
        if committed {
            find(
                &d.finish(&pending, scores()),
                "input_audio_buffer.committed",
            );
        }
        d.send(json!({"type":"session.update","session":{"tools":[],"tool_choice":"none"}}));
        d.finish(&stt, ResultPart::Transcript("next".into()));
        if !committed {
            d.finish(&pending, scores());
        }
        find(&d.count(13), "session.updated");
        let (_, p) = d.generate();
        assert!(p.tools.is_empty());
        assert_eq!(p.tool_choice, "none");
        assert_eq!(contents(&p), ["next"]);
        if speech {
            assert!(matches!(d.job().1, Work::Recognize(..)));
        }
        d.idle();
    }
}

#[test]
fn a_late_transcript_cannot_answer_for_a_newer_failed_capture() {
    for failure in ["input_audio_transcription_failed", "audio_too_long"] {
        let models = Selection::resolve([STT, VAD, ("llm", "Qwen3.5-4B-Q4_K_M")]).unwrap();
        let d = Driver::new(Mode::Public, models);
        d.update(json!({"tools":[{"type":"function","name":"move"}],"tool_choice":"required",
            "audio":{"input":{"format":{"rate":16000},"turn_detection":{"create_response":false,"silence_duration_ms":32}}}}));
        d.session.append(vec![1; WINDOW * 2]).unwrap();
        let (first, _) = check(&d, VAD.1);
        d.finish(
            &first,
            ResultPart::Scores(vec![0; STATE_BYTES], vec![1., 0.]),
        );
        let (stt, Work::Recognize(..)) = d.job() else {
            panic!()
        };

        d.session.append(vec![2; WINDOW]).unwrap();
        let (start, _) = check(&d, VAD.1);
        d.finish(&start, ResultPart::Scores(vec![0; STATE_BYTES], vec![1.]));
        d.session.append(vec![2; WINDOW]).unwrap();
        let (end, _) = check(&d, VAD.1);
        d.send(json!({"type":"response.create","event_id":"second"}));
        let failed = if failure == "audio_too_long" {
            d.session
                .append(vec![2; crate::audio::MAX_TURN_SAMPLES + 1])
                .unwrap();
            d.take()
        } else {
            d.finish(&end, ResultPart::Failed)
        };
        find(&failed, "error");
        let result = d.finish(&stt, ResultPart::Transcript("first".into()));
        find(
            &result,
            "conversation.item.input_audio_transcription.completed",
        );
        let error = &find(&result, "error")["error"];
        assert_eq!(error["code"], failure);
        assert_eq!(error["event_id"], "second");
        d.idle();
        d.insert("fresh");
        let (_, prompt) = d.begin(json!({}));
        assert_eq!(contents(&prompt), ["first", "fresh"]);
    }
}
