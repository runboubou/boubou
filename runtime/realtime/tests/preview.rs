use super::*;
use crate::protocol::onnx::{ZIP_LEFT, ZIP_STRIDE, ZIP_WINDOW};

fn live() -> Driver {
    let d = Driver::new(
        Selection::resolve([
            ("stt", crate::models::ZIPFORMER),
            ("llm", "Qwen3.5-4B-Q4_K_M"),
        ])
        .unwrap(),
    );
    d.update(json!({"audio":{"input":{"format":{"rate":16000},"turn_detection":null}}}));
    d
}

fn step(d: &Driver) -> Job {
    assert!(d.session.poll(false).unwrap().is_none());
    let (job, Work::Advance { last: false, .. }) = d.job() else {
        panic!()
    };
    job
}

#[test]
fn a_slow_reader_gets_the_latest_draft_and_can_replace_it_with_empty_text() {
    let d = live();
    let before = d.session.position();
    d.append(vec![1; ZIP_WINDOW + 40 * ZIP_STRIDE]);
    for i in 0..40 {
        step(&d).send(ResultPart::Preview(i.to_string(), vec![1]));
    }
    let events = d.take();
    assert_eq!(events.len(), 1);
    let item = one!(events, Output::Interim { item_id, text } => {
        assert_eq!(text, "39");
        item_id.clone()
    });
    let events = d.finish(&step(&d), ResultPart::Preview(String::new(), vec![1]));
    one!(events, Output::Interim { item_id, text } => assert!(item_id == &item && text.is_empty()));
    assert_eq!(d.session.position(), before);
    let events = d.send(Command::Commit { after: None });
    assert_eq!(committed(&events), item);
    let (job, Work::Advance { last: true, .. }) = d.job() else {
        panic!()
    };
    let events = d.finish(&job, ResultPart::Failed);
    assert_eq!(transcription_failed(&events), "transcription_failed");
}

#[test]
fn a_refused_or_reset_input_retires_the_draft_and_ignores_late_work() {
    for command in [
        Command::Clear,
        Command::Invalid {
            field: "audio".into(),
            input: InvalidInput::Append,
        },
        Command::Commit {
            after: Some("stale".into()),
        },
        update(json!({"audio":{"input":{"format":{"rate":24000}}}})),
    ] {
        let d = live();
        d.append(vec![1; ZIP_WINDOW + ZIP_STRIDE]);
        let events = d.finish(&step(&d), ResultPart::Preview("draft".into(), vec![1]));
        let id = one!(events, Output::Interim { item_id, .. } => item_id.clone());
        let pending = step(&d);
        let events = d.send(command);
        one!(events, Output::Discarded { item_id } => assert_eq!(item_id, &id));
        assert!(pending.cancelled());
        assert!(
            d.finish(&pending, ResultPart::Preview("late".into(), vec![2]))
                .is_empty()
        );
        d.idle();
    }
}

#[test]
fn a_cancelled_or_refused_clip_releases_its_step_immediately() {
    for cause in ["cancel", "empty", "full"] {
        let d = live();
        let audio = vec![1; ZIP_WINDOW];
        d.session.preview_clip("clip", &audio);
        let first = step(&d);
        let pcm = if cause == "empty" {
            vec![]
        } else {
            audio.clone()
        };
        let bytes = if cause == "full" { 5 << 20 } else { 0 };
        d.session
            .send_sized(Some("clip".into()), Command::Transcribe(pcm), bytes)
            .unwrap();
        if cause == "cancel" {
            d.send(Command::Cancel {
                target: Some(Target::Request("clip".into())),
                stopped: None,
            });
        } else if cause == "empty" {
            d.finish(&first, ResultPart::Preview("old".into(), vec![1]));
        }
        assert!(first.cancelled(), "{cause}");
        d.session.preview_clip("next", &audio);
        let next = step(&d);
        d.update(json!({"audio":{"input":{"format":{"rate":24000}}}}));
        assert!(next.cancelled());
    }
}

#[test]
fn a_gap_retires_even_a_running_step_before_the_next_window() {
    for running in [false, true] {
        let d = live();
        d.session.preview_clip("clip", &vec![1; ZIP_WINDOW]);
        let first = step(&d);
        if !running {
            d.finish(&first, ResultPart::Preview("old".into(), vec![1]));
        }
        d.session.preview_clip("clip", &vec![2; ZIP_WINDOW]);
        assert!(first.cancelled());
        d.session.preview_clip("clip", &vec![2; ZIP_WINDOW]);
        let (_, Work::Advance { state, pcm, .. }) = d.job() else {
            panic!()
        };
        assert!(state.is_empty());
        assert_eq!(pcm, vec![2; ZIP_WINDOW]);
    }
}

#[test]
fn queued_speech_does_not_pause_captions_or_take_their_progress() {
    let models = [
        ("stt", crate::models::ZIPFORMER),
        ("tts", "pocket-tts:english_2026-10"),
    ];
    let d = Driver::new(Selection::resolve(models).unwrap());
    d.update(json!({"audio":{"input":{"format":{"rate":16000},"turn_detection":null}}}));
    let line = d.open(None);
    d.submit(
        "queued",
        reply(json!({"conversation":"none","say":"Later."})),
    );
    d.append(vec![1; ZIP_WINDOW]);
    let events = d.finish(&step(&d), ResultPart::Preview("draft".into(), vec![1]));
    let item = one!(events, Output::Interim { item_id, .. } => item_id.clone());
    d.send(Command::Commit { after: None });
    d.send(fragment(&line, Some("First.")));
    d.send(fragment(&line, None));
    let (voice, text) = d.voice();
    assert_eq!(text, "First.");
    let events = d.speak(&voice, vec![1; 2400]);
    assert_eq!(committed(&events), item);
    assert_eq!(d.voice().1, "Later.");
    let (
        job,
        Work::Advance {
            state, last: true, ..
        },
    ) = d.job()
    else {
        panic!()
    };
    assert_eq!(state, [1]);
    let events = d.finish(&job, ResultPart::Transcript("final".into(), None));
    assert_eq!(transcript(&events), item);
}

#[test]
fn a_clip_takes_the_next_slot_and_never_consumes_buffered_progress() {
    let d = live();
    d.append(vec![3; ZIP_WINDOW + ZIP_STRIDE]);
    let first = step(&d);
    d.submit("clip", Command::Transcribe(vec![4; 4000]));
    d.idle();
    first.send(ResultPart::Preview("draft".into(), vec![7]));
    d.session.poll(false).unwrap();
    let (clip, Work::Recognize(pcm, _)) = d.job() else {
        panic!()
    };
    assert_eq!(pcm, vec![4; 4000]);
    d.finish(&clip, ResultPart::Transcript("clip".into(), None));
    let (
        next,
        Work::Advance {
            state,
            pcm,
            last: false,
        },
    ) = d.job()
    else {
        panic!()
    };
    assert_eq!(state, [7]);
    assert_eq!(pcm, vec![3; ZIP_WINDOW + ZIP_LEFT]);
    d.finish(&next, ResultPart::Busy);
    d.send(Command::Commit { after: None });
    let (_, Work::Recognize(pcm, _)) = d.job() else {
        panic!()
    };
    assert_eq!(pcm, vec![3; ZIP_WINDOW + ZIP_STRIDE]);
}

#[test]
fn later_requests_cannot_displace_a_commit_waiting_for_its_last_step() {
    let d = live();
    d.append(vec![9; 320_000]);
    let slow = step(&d);
    d.send(record("first"));
    d.submit("turn", Command::Commit { after: None });
    for _ in 0..4 {
        d.session
            .send_sized(None, reply(json!({})), 900 << 10)
            .unwrap();
    }
    let events = d.count(20);
    let item = committed(&events);
    assert_eq!(
        error(&d.submit("turn", reply(json!({})))).0,
        "duplicate_request_id"
    );
    slow.send(ResultPart::Preview("late".into(), vec![8]));
    d.session.poll(false).unwrap();
    let (
        job,
        Work::Advance {
            pcm,
            state,
            last: true,
        },
    ) = d.job()
    else {
        panic!()
    };
    assert_eq!(pcm.len(), 320_000 - ZIP_STRIDE + ZIP_LEFT);
    assert_eq!(state, [8]);
    let events = d.finish(&job, ResultPart::Transcript("final".into(), None));
    assert_eq!(transcript(&events), item);
}
