use super::*;
use crate::{
    models::catalog::DETECTOR,
    protocol::onnx::{STATE_BYTES, WINDOW},
};

mod ordering;
mod rejection;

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
    let d = Driver::new(Selection::resolve([STT, VAD, TURN]).unwrap());
    d.update(json!({"audio":{"input":{"format":{"rate":16000},"turn_detection":{"silence_duration_ms":32}}}}));
    d
}

fn check(d: &Driver, expected: &str) -> (Job, Vec<u8>) {
    let (job, Work::Detect(binding, input)) = d.job() else {
        panic!("expected detector")
    };
    assert_eq!(binding.id(), expected);
    (job, input)
}

#[test]
fn voice_activity_does_not_cancel_an_independent_transcription() {
    let d = stream();
    d.submit("a", Command::Transcribe(vec![1; WINDOW]));
    let (a, Work::Recognize(..)) = d.job() else {
        panic!()
    };
    d.submit("b", Command::Transcribe(vec![2; WINDOW]));
    d.append(vec![3; WINDOW]);
    let (vad, _) = check(&d, VAD.1);
    started(&d.finish(&vad, ResultPart::Scores(vec![0; STATE_BYTES], vec![1.])));
    assert!(!a.cancelled());
    transcript(&d.finish(&a, ResultPart::Transcript("first".into(), None)));
    let (b, Work::Recognize(..)) = d.job() else {
        panic!()
    };
    d.cancel();
    assert!(b.cancelled());
}

#[test]
fn barge_in_preempts_queued_audio_while_the_reader_is_blocked() {
    let d = Driver::new(
        Selection::resolve([
            STT,
            VAD,
            ("llm", "Qwen3.5-4B-Q4_K_M"),
            ("tts", "pocket-tts:english_2026-10"),
        ])
        .unwrap(),
    );
    d.update(json!({"audio":{"input":{"format":{"rate":16000},"turn_detection":{"interrupt_response":true}}}}));
    let (job, _) = d.continuation();
    let (voice, _) = d.read(&job, "Still speaking.");
    for _ in 0..64 {
        voice.send(ResultPart::Pcm(vec![20; 1920]));
    }
    d.append(vec![0; WINDOW]);
    let (quiet, _) = check(&d, VAD.1);
    d.session.send(None, record("queued")).unwrap();
    d.append(vec![1; WINDOW]);
    quiet.send(ResultPart::Scores(vec![0; STATE_BYTES], vec![0.]));
    assert!(d.session.poll(false).unwrap().is_none());
    let (vad, _) = check(&d, VAD.1);
    vad.send(ResultPart::Scores(vec![0; STATE_BYTES], vec![0.9]));
    assert!(d.session.poll(false).unwrap().is_none());
    assert!(voice.cancelled());
    let events = d.take();
    started(&events);
    done(&events, Status::Cancelled);
    assert!(
        events
            .iter()
            .all(|e| !matches!(e.kind, Output::Audio { .. }))
    );
    recorded(&d.count(20));
    d.idle();
}

#[test]
fn endpoint_waits_for_a_new_pause_after_an_unfinished_phrase() {
    let d = stream();
    d.append(vec![1; WINDOW - 1]);
    d.idle();
    d.append(vec![2; 4 * WINDOW + 1]);
    let (job, input) = check(&d, VAD.1);
    assert_eq!(input.len(), STATE_BYTES + 10 * WINDOW);
    assert_eq!(&input[..STATE_BYTES], &[0; STATE_BYTES]);
    let result = d.finish(
        &job,
        ResultPart::Scores(vec![1; STATE_BYTES], vec![0., 0.9, 0., 0., 0.]),
    );
    let start = started(&result);
    assert_eq!(start.1, 0);
    let (job, input) = check(&d, TURN.1);
    assert_eq!(input.len(), 6 * WINDOW);
    assert!(
        d.finish(&job, ResultPart::Scores(vec![], vec![0.5]))
            .is_empty()
    );
    d.idle();
    d.append(vec![3; 3 * WINDOW]);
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
    let end = stopped(&result);
    assert_eq!(start.0, end.0);
    assert_eq!(end.1, 256);
    let (_, Work::Recognize(pcm, _)) = d.job() else {
        panic!("expected one transcription")
    };
    assert_eq!(pcm.len(), 8 * WINDOW);
    d.idle();
}

#[test]
fn switching_off_cannot_pass_a_queued_detector_update() {
    let d = stream();
    d.append(vec![1; WINDOW]);
    let (job, _) = check(&d, VAD.1);
    for detection in [json!({"type":"server_vad","threshold":0.75}), Value::Null] {
        d.session
            .send(
                None,
                update(json!({"audio":{"input":{"turn_detection":detection}}})),
            )
            .unwrap();
    }
    let events = d.finish(&job, ResultPart::Scores(vec![0; STATE_BYTES], vec![0.]));
    let updates: Vec<_> = events
        .iter()
        .filter_map(|e| match &e.kind {
            Output::Updated(s) => Some(json!(s)["audio"]["input"]["turn_detection"].take()),
            _ => None,
        })
        .collect();
    assert_eq!(updates.len(), 2);
    assert_eq!(updates[0]["threshold"], 0.75);
    assert!(updates[1].is_null());
    d.append(vec![2; WINDOW]);
    d.idle();
}

#[test]
fn clear_manual_commit_and_off_cancel_outstanding_checks_without_replaying_old_audio() {
    let d = stream();
    d.append(vec![1; WINDOW]);
    let (old, _) = check(&d, VAD.1);
    cleared(&d.send(Command::Clear));
    assert!(old.cancelled());
    d.append(vec![2; 2 * WINDOW]);
    let (job, input) = check(&d, VAD.1);
    assert_eq!(&input[..STATE_BYTES], &[0; STATE_BYTES]);
    assert!(d.finish(&old, ResultPart::Failed).is_empty());
    d.finish(&job, ResultPart::Scores(vec![1; STATE_BYTES], vec![1., 0.]));
    let (turn, _) = check(&d, TURN.1);
    d.append(vec![3; 150]);
    committed(&d.send(Command::Commit { after: None }));
    assert!(turn.cancelled());
    let (stt, Work::Recognize(pcm, _)) = d.job() else {
        panic!()
    };
    assert_eq!(&pcm[..2 * WINDOW], &[2; 2 * WINDOW]);
    assert_eq!(&pcm[2 * WINDOW..], &[3; 150]);
    assert!(
        d.finish(&turn, ResultPart::Scores(vec![], vec![1.]))
            .is_empty()
    );
    d.finish(&stt, ResultPart::Transcript("accepted".into(), None));
    d.append(vec![4; WINDOW]);
    let (old, _) = check(&d, VAD.1);
    d.update(json!({"audio":{"input":{"turn_detection":null}}}));
    assert!(old.cancelled());
    d.append(vec![5; WINDOW]);
    assert!(
        d.finish(&old, ResultPart::Scores(vec![1; STATE_BYTES], vec![1.]))
            .is_empty()
    );
    d.idle();
    d.send(Command::Commit { after: None });
    let (_, Work::Recognize(pcm, _)) = d.job() else {
        panic!()
    };
    assert_eq!(pcm, [5; WINDOW]);
}

#[test]
fn a_stalled_detector_rejects_excess_audio_without_closing_or_accepting_the_tail() {
    let d = stream();
    d.append(vec![1; WINDOW]);
    let (old, _) = check(&d, VAD.1);
    for _ in 0..100 {
        d.append(vec![2; 9600]);
    }
    let events = d.take();
    assert_eq!(error(&events).0, "audio_too_long");
    assert!(old.cancelled());
    assert!(
        d.finish(&old, ResultPart::Scores(vec![1; STATE_BYTES], vec![1.]))
            .is_empty()
    );
    d.idle();
    cleared(&d.send(Command::Clear));
    d.append(vec![3; WINDOW]);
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
        let d = Driver::new(Selection::resolve(models).unwrap());
        d.update(detection(longest, 16));
        for quiet in [longest + 1, usize::MAX] {
            let events = d.send(update(detection(quiet, 0)));
            assert_eq!(
                error(&events).1,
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
        match Update::try_from(settings) {
            Err(field) => assert_eq!(field, "selection"),
            Ok(edit) => {
                error(&d.send(Command::Update(edit)));
            }
        }
    }
    d.append(vec![1; WINDOW]);
    let (job, _) = check(&d, VAD.1);
    let failure = d.finish(&job, ResultPart::Failed);
    assert_eq!(error(&failure), ("inference_failed", "vad"));
    d.idle();
    d.append(vec![2; WINDOW]);
    let (_, input) = check(&d, VAD.1);
    assert_eq!(&input[..STATE_BYTES], &[0; STATE_BYTES]);
}

#[test]
fn manual_controls_cancel_detection_even_when_text_splits_the_pending_samples() {
    for clear in [false, true] {
        let d = Driver::new(Selection::resolve([STT, VAD, ("llm", "Qwen3.5-4B-Q4_K_M")]).unwrap());
        d.update(json!({"audio":{"input":{"format":{"rate":16000}}}}));
        d.append(vec![1; WINDOW]);
        let (old, _) = check(&d, VAD.1);
        d.send(record("earlier"));
        d.append(vec![2; WINDOW]);
        let receipt = d.send(if clear {
            Command::Clear
        } else {
            Command::Commit { after: None }
        });
        assert!(old.cancelled());
        d.count(15);
        if clear {
            cleared(&receipt);
            d.append(vec![3; WINDOW]);
            let (vad, _) = check(&d, VAD.1);
            d.send(Command::Commit { after: None });
            assert!(vad.cancelled());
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
        let d = Driver::new(models);
        d.update(json!({"audio":{"input":{"format":{"rate":16000},"turn_detection":{"create_response":false,"interrupt_response":false,"silence_duration_ms":32}}}}));
        d.append(vec![0; WINDOW]);
        let (silence, _) = check(&d, VAD.1);
        d.send(record("earlier"));
        d.append(vec![1; WINDOW * 2]);
        d.send(reply(json!({})));
        d.finish(&silence, ResultPart::Scores(vec![0; STATE_BYTES], vec![0.]));
        let (next, _) = check(&d, VAD.1);
        if success {
            d.finish(
                &next,
                ResultPart::Scores(vec![0; STATE_BYTES], vec![1., 0.]),
            );
        } else {
            error(&d.finish(&next, ResultPart::Failed));
        }
        let events = d.count(18);
        recorded(&events);
        if success {
            let (stt, Work::Recognize(..)) = d.job() else {
                panic!()
            };
            d.finish(&stt, ResultPart::Transcript("later".into(), None));
            let (_, p) = d.generate();
            assert_eq!(contents(&p), ["earlier", "later"]);
        } else {
            assert_eq!(error(&events).0, "input_audio_transcription_failed");
            d.idle();
        }
    }
}

#[test]
fn a_late_transcript_cannot_answer_for_a_newer_failed_capture() {
    for failure in ["input_audio_transcription_failed", "audio_too_long"] {
        let models = Selection::resolve([STT, VAD, ("llm", "Qwen3.5-4B-Q4_K_M")]).unwrap();
        let d = Driver::new(models);
        d.update(json!({"tools":[{"type":"function","name":"move"}],"tool_choice":"required",
            "audio":{"input":{"format":{"rate":16000},"turn_detection":{"create_response":false,"silence_duration_ms":32}}}}));
        d.append(vec![1; WINDOW * 2]);
        let (first, _) = check(&d, VAD.1);
        d.finish(
            &first,
            ResultPart::Scores(vec![0; STATE_BYTES], vec![1., 0.]),
        );
        let (stt, Work::Recognize(..)) = d.job() else {
            panic!()
        };

        d.append(vec![2; WINDOW]);
        let (start, _) = check(&d, VAD.1);
        d.finish(&start, ResultPart::Scores(vec![0; STATE_BYTES], vec![1.]));
        d.append(vec![2; WINDOW]);
        let (end, _) = check(&d, VAD.1);
        d.submit("second", reply(json!({})));
        let failed = if failure == "audio_too_long" {
            d.append(vec![2; crate::audio::MAX_TURN_SAMPLES + 1]);
            d.take()
        } else {
            d.finish(&end, ResultPart::Failed)
        };
        error(&failed);
        let result = d.finish(&stt, ResultPart::Transcript("first".into(), None));
        transcript(&result);
        assert_eq!(error(&result).0, failure);
        assert_eq!(result.last().unwrap().request.as_deref(), Some("second"));
        d.idle();
        d.insert("fresh");
        let (_, prompt) = d.begin(json!({}));
        assert_eq!(contents(&prompt), ["first", "fresh"]);
    }
}

fn hear(d: &Driver, pcm: &[i16], scores: &[f32]) -> Vec<Event> {
    d.append(pcm.to_vec());
    let score = |batch: &[f32]| {
        let (job, _) = check(d, VAD.1);
        d.idle(); // Unscored audio must not reach the recognizer.
        d.finish(&job, ResultPart::Scores(vec![0; STATE_BYTES], batch.into()))
    };
    scores.chunks(8).flat_map(score).collect()
}

fn advance(d: &Driver, expected: &[i16], from: &[u8], end: bool) -> Job {
    let (job, Work::Advance { pcm, state, last }) = d.job() else {
        panic!()
    };
    assert!(pcm == expected && state == from && last == end);
    job
}

#[test]
fn a_detected_turn_finishes_its_draft_before_the_next_and_a_cutoff_discards_it() {
    let stt = ("stt", crate::models::ZIPFORMER);
    let models = Selection::resolve([stt, VAD, TURN, ("llm", "Qwen3.5-4B-Q4_K_M")]).unwrap();
    let d = Driver::new(models);
    d.update(json!({"audio":{"input":{"format":{"rate":16000},"turn_detection":{"silence_duration_ms":32,"prefix_padding_ms":480,"interrupt_response":false}}}}));
    let pcm: Vec<_> = (0..56 * WINDOW).map(|i| i as i16).collect();
    let at = |from, to| &pcm[from * WINDOW..to * WINDOW];
    let preview = |text: &str, state| ResultPart::Preview(text.into(), vec![state]);
    let complete = |p| d.finish(&check(&d, TURN.1).0, ResultPart::Scores(vec![], vec![p]));
    // The idle pre-roll already fills a step, but nobody has spoken.
    assert!(hear(&d, at(0, 20), &[0.; 20]).is_empty());
    d.idle();
    let id = started(&hear(&d, at(20, 21), &[1.])).0;
    let turn = at(5, 31);
    let events = d.finish(&advance(&d, &turn[..7320], &[], false), preview("ONE", 1));
    one!(events, Output::Interim { item_id, text } => assert_eq!((item_id, &**text), (&id, "ONE")));
    hear(&d, at(21, 22), &[0.]);
    assert!(complete(0.5).is_empty());
    hear(&d, at(22, 30), &[1.; 8]);
    let step = advance(&d, &turn[5000..12440], &[1], false);
    // One batch ends this turn and starts the next while a step is running.
    hear(&d, at(30, 32), &[0., 1.]);
    let events = complete(0.9);
    assert_eq!((&stopped(&events).0, &committed(&events)), (&id, &id));
    let next = started(&events).0;
    assert!(d.finish(&step, preview("LATE", 2)).is_empty());
    let last = advance(&d, &turn[10120..], &[2], true);
    assert!(hear(&d, at(32, 46), &[1.; 14]).is_empty());
    d.idle();
    let events = d.finish(&last, ResultPart::Transcript("DONE".into(), None));
    assert_eq!(transcript(&events), id);
    created(&d.count(20));
    let step = advance(&d, &at(31, 46)[..7320], &[], false);
    assert!(matches!(d.job().1, Work::Generate(_)));
    d.finish(&step, preview("NEXT", 3));
    hear(&d, at(46, 56), &[1.; 10]);
    let step = advance(&d, &at(31, 56)[5000..12440], &[3], false);
    let events = hear(&d, &[0; 913 * WINDOW], &[1.; 913]);
    assert_eq!(error(&events).0, "audio_too_long");
    assert_eq!(stopped(&events).0, next);
    one!(events, Output::Discarded { item_id } => assert_eq!(item_id, &next));
    assert!(step.cancelled());
}
