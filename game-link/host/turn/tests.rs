use super::{
    FakeSink, device,
    queue::{AHEAD, CHUNK, Queue},
};
use crate::gaps::HEARD;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

#[test]
fn an_end_marker_is_no_unplayed_audio() {
    let mut queue = Queue::default();
    let mut sink = FakeSink::default();
    queue.finish();
    assert!(queue.idle(&sink).unwrap());
    assert!(queue.clear(&mut sink).unwrap().is_empty());
}

#[test]
fn a_reply_waits_for_a_reserve_its_end_or_half_a_second_without_speech() {
    let start = Instant::now();
    let at = |ms| start + Duration::from_millis(ms);
    let mut talk = Queue::default();
    let mut sink = FakeSink::default();
    let speech = |talk: &mut Queue, sink: &mut FakeSink, count, ms| {
        talk.push(vec![1; count], Some("a"));
        talk.refill(sink, at(ms)).unwrap();
        sink.pending
    };
    assert_eq!(speech(&mut talk, &mut sink, 2_879, 0), 0);
    assert!(!talk.idle(&sink).unwrap(), "held speech is not idle");
    assert_eq!(speech(&mut talk, &mut sink, 1, 10), 2_880);
    // It goes on without a reserve until the speaker runs dry.
    sink.pending = 1;
    assert_eq!(speech(&mut talk, &mut sink, 10, 20), 11);
    sink.pending = 0;
    assert_eq!(speech(&mut talk, &mut sink, 100, 30), 0);
    assert_eq!(speech(&mut talk, &mut sink, 100, 500), 0);
    talk.refill(&mut sink, at(999)).unwrap();
    assert_eq!(sink.pending, 0);
    talk.refill(&mut sink, at(1_000)).unwrap();
    assert_eq!(sink.pending, 200);
    // A key press drops held speech.
    sink.pending = 0;
    assert_eq!(speech(&mut talk, &mut sink, 100, 1_100), 0);
    talk.clear(&mut sink).unwrap();
    assert!(talk.idle(&sink).unwrap());
    assert_eq!(speech(&mut talk, &mut sink, 100, 1_700), 0);
    talk.finish();
    talk.refill(&mut sink, at(1_700)).unwrap();
    assert_eq!(sink.pending, 100);
}

/// What tells the runner how much of an item was heard.
fn cut_at(item: &str, ms: usize) -> Value {
    json!({"type":"conversation.item.truncate","event_id":HEARD,"item_id":item,
        "content_index":0,"audio_end_ms":ms})
}

#[test]
fn a_stop_reports_the_played_prefix_and_every_unplayed_item() {
    let mut queue = Queue::default();
    let mut sink = FakeSink::default();
    queue.push(vec![1; AHEAD + CHUNK], Some("a"));
    queue.push(vec![2; CHUNK], Some("b"));
    queue.finish();
    queue.refill(&mut sink, Instant::now()).unwrap();
    assert!(queue.full());
    assert_eq!(sink.pending, AHEAD);
    assert!(sink.writes.iter().all(|&n| n <= CHUNK));
    sink.pending -= 2400;
    assert_eq!(
        queue.clear(&mut sink).unwrap(),
        [cut_at("a", 100), cut_at("b", 0)]
    );
    assert!(queue.clear(&mut sink).unwrap().is_empty());
    assert!(queue.idle(&sink).unwrap());
    assert!(!queue.full());
}

#[test]
fn a_text_only_reply_cannot_report_a_playback_position() {
    let mut queue = Queue::default();
    let mut sink = device::only(None);
    queue.push(vec![1; 4800], Some("a"));
    queue.refill(&mut sink, Instant::now()).unwrap();
    assert!(queue.clear(&mut sink).unwrap().is_empty());
}

#[test]
fn first_audio_is_timed_once_from_the_latest_release() {
    use crate::host::log::{released, tests::logged};
    let events = logged("first-audio", || {
        let mut queue = Queue::default();
        let mut sink = FakeSink {
            instant: true,
            ..FakeSink::default()
        };
        let start = Instant::now();
        released(Some(start));
        for offset in [400, 800] {
            queue.push(vec![1000; 4800], Some("a"));
            queue.finish();
            for _ in 0..2 {
                queue
                    .refill(&mut sink, start + Duration::from_millis(offset))
                    .unwrap();
            }
        }
    });
    assert_eq!(events, ["first_audio_ms=400"]);
}

#[cfg(windows)]
#[test]
#[ignore = "needs a sound output"]
fn a_real_output_is_silent_after_a_press() {
    use super::{Script, Talk};
    use crate::host::playback::{
        Speaker,
        loopback::{Recorder, tone},
    };
    use crate::link::DesktopKeyFixture;
    let recorder = Recorder::open();
    for _ in 0..4 {
        let mut fixture = DesktopKeyFixture::new();
        let mut speaker = Speaker::open().unwrap();
        let mut queue = Queue::default();
        let start = recorder.now();
        queue.push(tone(10), Some("said"));
        queue.refill(&mut speaker, Instant::now()).unwrap();
        std::thread::sleep(Duration::from_millis(500));
        let stop = recorder.now();
        let mut runner = Script::default();
        fixture.game.press(&mut runner, &mut speaker).unwrap();
        assert!(
            runner
                .sent
                .iter()
                .any(|event| event["type"] == "response.cancel")
        );
        let correction = queue.clear(&mut speaker).unwrap();
        assert_eq!(correction.len(), 1);
        std::thread::sleep(Duration::from_secs(1));
        speaker.check().unwrap();
        recorder.stopped(start, stop);
    }
}
