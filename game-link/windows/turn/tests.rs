use super::{
    FakeSink, device,
    queue::{AHEAD, CHUNK, Queue},
};
use crate::link::{DeliveryStatus, Playback};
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
        talk.push("a", vec![1; count]);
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

fn cut_at(item: &str, ms: u64) -> Playback {
    Playback {
        item: item.into(),
        samples: ms * 24,
        rate: 24_000,
        status: DeliveryStatus::Interrupted,
    }
}

#[test]
fn a_stop_reports_the_played_prefix_and_every_unplayed_item() {
    let mut queue = Queue::default();
    let mut sink = FakeSink::default();
    queue.push("a", vec![1; AHEAD + CHUNK]);
    queue.finish();
    queue.push("b", vec![2; CHUNK]);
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
fn a_text_only_reply_reports_why_it_was_silent() {
    let mut queue = Queue::default();
    let mut sink = device::only(None);
    queue.push("a", vec![1; 4800]);
    queue.finish();
    queue.refill(&mut sink, Instant::now()).unwrap();
    assert_eq!(
        queue.take_due(),
        [Playback {
            status: DeliveryStatus::TextOnly,
            ..cut_at("a", 0)
        }]
    );
    assert!(queue.clear(&mut sink).unwrap().is_empty());
}

#[test]
fn first_audio_is_timed_once_from_the_latest_release() {
    use crate::windows::log::{self, tests::logged};
    let events = logged("first-audio", || {
        let mut queue = Queue::default();
        let mut sink = FakeSink {
            play_on_look: true,
            ..FakeSink::default()
        };
        let start = Instant::now();
        let mut play = |request, alone, ms| {
            log::audio(request, alone);
            queue.push("a", vec![1000; 4800]);
            queue.finish();
            for offset in [ms, ms + 100] {
                queue
                    .refill(&mut sink, start + Duration::from_millis(offset))
                    .unwrap();
            }
            assert_eq!(queue.take_due().len(), 1);
        };
        log::released(Some(start));
        play(1, true, 0);
        log::answering(1);
        play(1, false, 150);
        log::answering(2);
        play(2, true, 300);
        play(3, true, 700);
    });
    assert_eq!(events, ["first_audio_ms=400"]);
}

#[cfg(windows)]
#[test]
#[ignore = "needs a sound output"]
fn a_real_output_is_silent_after_a_press() {
    use crate::{
        link::{DesktopKeyFixture, Host},
        windows::playback::loopback::{Recorder, tone},
    };
    let recorder = Recorder::open();
    for _ in 0..4 {
        let start = recorder.now();
        DesktopKeyFixture::speaking(tone(10), |game, live| {
            let began = Instant::now();
            while began.elapsed() < Duration::from_millis(500) {
                assert!(live.check().unwrap().is_empty());
                std::thread::sleep(Duration::from_millis(10));
            }
            let stop = recorder.now();
            assert!(game.accept_press(live).unwrap());
            assert!(!live.playing());
            std::thread::sleep(Duration::from_secs(1));
            assert!(live.check().unwrap().is_empty());
            recorder.stopped(start, stop);
        });
    }
}
