use super::super::super::turn::{Conversation, FakeSink, Output, Script};
use super::super::clock::DEVICE_SLACK;
use super::super::held::{Held, Voice};
use super::super::key::{Gate, Key, Link, POLL, Sample, link};
use super::*;
use cpal::{InputStreamTimestamp, SampleFormat, SupportedBufferSize, SupportedStreamConfig};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::time::Duration;

const SOURCE: u64 = 9;
const RATE: u32 = 16_000;
/// A 10-millisecond capture packet at 16 kHz.
const PACKET: usize = 160;
const STEP: Duration = Duration::from_millis(1);

fn ms(value: u64) -> Duration {
    Duration::from_millis(value)
}

/// The true state of the key and the console's focus at a time.
struct Hand {
    down: Duration,
    up: Duration,
    /// Focus is lost from this time on.
    unfocused: Option<Duration>,
}

impl Hand {
    fn hold(down: Duration, up: Duration) -> Self {
        Self {
            down,
            up,
            unfocused: None,
        }
    }

    fn at(&self, t: Duration) -> (bool, bool) {
        let eligible = self.unfocused.is_none_or(|from| t < from);
        (eligible, t >= self.down && t < self.up)
    }
}

/// `Held<Live>` with the key thread and the microphone simulated in steps of
/// one millisecond. Stream time is the time since `base`.
struct Bench {
    base: Instant,
    held: Held<Live>,
    talk: Conversation,
    runner: Script,
    sink: FakeSink,
    capture: Arc<Capture>,
    /// The key thread's end. `None` once the thread is gone.
    link: Option<Link>,
    gate: Gate,
    previous: Option<Instant>,
    /// Key messages with the time they reach the console.
    queued: VecDeque<(Duration, Key)>,
    /// How long key messages take to reach the console.
    delay: Duration,
    /// The capture time of the next packet.
    next: Duration,
    now: Duration,
    outputs: Vec<Output>,
    /// The microphone failed and delivers no more packets.
    failed: bool,
}

impl Bench {
    fn new(delay: Duration) -> Self {
        let base = Instant::now();
        let anchor = Anchor::sample(|| (base, StreamInstant::ZERO, base), 1, DEVICE_SLACK).unwrap();
        let capture = Arc::new(Capture::new(RATE, 1).unwrap());
        let (link, keys) = link();
        let live = Live::new(
            anchor,
            Arc::clone(&capture),
            keys,
            Feeder::new(RATE).unwrap(),
        );
        let config =
            SupportedStreamConfig::new(1, RATE, SupportedBufferSize::Unknown, SampleFormat::F32);
        Self {
            base,
            held: Held::new(live, Hold::new(SOURCE, &config).unwrap(), SOURCE),
            talk: Conversation::new(base),
            runner: Script::default(),
            sink: FakeSink {
                instant: true,
                ..FakeSink::default()
            },
            capture,
            link: Some(link),
            gate: Gate::new(),
            previous: None,
            queued: VecDeque::new(),
            delay,
            next: Duration::ZERO,
            now: Duration::ZERO,
            outputs: Vec::new(),
            failed: false,
        }
    }

    /// Sample `i` of the microphone: nonzero, as speech would be, and unique
    /// within any hold these tests check sample by sample.
    fn sample(i: usize) -> i16 {
        (i % 30_000) as i16 + 1
    }

    fn fail(&mut self) {
        self.capture.fail();
        self.failed = true;
    }

    /// The runner reports `events`, and the conversation reads them.
    fn events(&mut self, events: &[Value]) {
        let now = self.base + self.now;
        self.runner.events.extend(events.iter().cloned().map(Ok));
        while !self.runner.events.is_empty() {
            self.talk
                .poll(&mut self.runner, &mut self.sink, now)
                .unwrap();
        }
    }

    fn cancels(&self) -> usize {
        self.runner
            .sent
            .iter()
            .filter(|event| **event == json!({"type":"response.cancel"}))
            .count()
    }

    /// Runs until `until`. Each packet is delivered once its last sample is
    /// captured. The key is read every `POLL`, and its messages reach the
    /// console `delay` later. The console ticks every step.
    fn run(&mut self, hand: &Hand, until: Duration) {
        while self.now < until {
            self.now += STEP;
            let now = self.now;
            while !self.failed && self.next + ms(10) <= now {
                let first = self.next.as_micros() as usize * 16 / 1_000;
                let pcm: Vec<i16> = (first..first + PACKET).map(Self::sample).collect();
                let capture = StreamInstant::from_nanos(self.next.as_nanos() as u64);
                self.capture.write(
                    &pcm,
                    InputStreamTimestamp {
                        capture,
                        callback: capture.checked_add(ms(10)).unwrap(),
                    },
                );
                self.next += ms(10);
            }
            if now.as_millis().is_multiple_of(POLL.as_millis()) {
                let (eligible, down) = hand.at(now);
                let sample = Sample {
                    eligible,
                    away: !eligible,
                    down,
                    skipped: 0,
                    checking_release: false,
                    pending: None,
                    up: if eligible && !down {
                        super::super::key::Up::Clean(self.base + now)
                    } else {
                        super::super::key::Up::Unknown
                    },
                    before: self.base + now,
                    after: self.base + now + Duration::from_micros(20),
                };
                let (queued, at) = (&mut self.queued, now + self.delay);
                self.gate.step(sample, self.previous, &mut |key| {
                    queued.push_back((at, key));
                    true
                });
                self.previous = Some(sample.after);
            }
            while self.queued.front().is_some_and(|(at, _)| *at <= now) {
                let (_, key) = self.queued.pop_front().unwrap();
                if let Some(link) = &self.link {
                    assert!(link.send(key));
                }
            }
            let output = self
                .held
                .tick(
                    &mut self.talk,
                    &mut self.runner,
                    &mut self.sink,
                    self.base + now,
                )
                .unwrap();
            self.outputs.extend(output);
        }
    }

    /// Samples the hold kept, as indices into the microphone's stream.
    fn expected(down: Duration, up: Duration) -> std::ops::Range<usize> {
        let first = (down.as_micros() * 16 / 1_000) as usize;
        let last = (up.as_micros() * 16).div_ceil(1_000) as usize;
        first..last
    }
}

/// The recording is one contiguous run of the stream inside the true hold,
/// trimmed at each end by at most a key read and the clock's inset.
fn assert_inside(recording: &[i16], down: Duration, up: Duration) {
    let span = Bench::expected(down, up);
    let trim = 6 * RATE as usize / 1_000;
    // Samples repeat every 30,000, far more than any hold checked here.
    let value = recording[0] as usize - 1;
    let start = span.start - span.start % 30_000 + value;
    let end = start + recording.len();
    assert!(start >= span.start, "{start} before {}", span.start);
    assert!(
        start - span.start <= trim,
        "start trimmed by {}",
        start - span.start
    );
    assert!(end <= span.end, "{end} past {}", span.end);
    assert!(span.end - end <= trim, "end trimmed by {}", span.end - end);
    for (i, value) in recording.iter().enumerate() {
        assert_eq!(*value, Bench::sample(start + i), "sample {i}");
    }
}

#[test]
fn local_queued_press_starts_before_release_and_loss() {
    for loss in [false, true] {
        let mut bench = Bench::new(Duration::ZERO);
        let link = bench.link.as_ref().unwrap();
        assert!(link.send(Key::Edge(Edge::Press(bench.base + ms(100)))));
        assert!(link.send(Key::Edge(Edge::Release(bench.base + ms(400)))));
        if loss {
            assert!(link.send(Key::Edge(Edge::Lost)));
        }
        bench
            .held
            .tick(
                &mut bench.talk,
                &mut bench.runner,
                &mut bench.sink,
                bench.base + ms(400),
            )
            .unwrap();
        assert!(bench.runner.expected.is_some());
        if loss {
            assert!(bench.runner.expected.as_ref().unwrap().revoked());
        }
    }
}

fn created(id: &str) -> Value {
    json!({"type":"response.created","response":{"id":id,"status":"in_progress"}})
}

#[test]
fn a_hold_is_recorded_once_from_the_live_key_and_microphone() {
    let mut bench = Bench::new(Duration::ZERO);
    let hand = Hand::hold(ms(100), ms(600));
    bench.run(&hand, ms(800));
    assert_eq!(bench.runner.recordings.len(), 1);
    assert_inside(&bench.runner.recordings[0], ms(100), ms(600));
    assert!(!bench.held.busy());
}

#[test]
fn a_release_that_reaches_the_console_late_never_loses_the_hold() {
    // Key messages arrive 5 ms after the audio they describe. The release
    // takes each of 100 positions inside one 10 ms packet (#340).
    for k in 0..100 {
        let mut bench = Bench::new(ms(5));
        let up = ms(500) + Duration::from_micros(k * 100);
        let hand = Hand::hold(ms(100), up);
        bench.run(&hand, ms(700));
        assert_eq!(bench.runner.recordings.len(), 1, "release at {up:?}");
        assert_inside(&bench.runner.recordings[0], ms(100), up);
    }
}

#[test]
fn a_tap_seen_by_one_read_opens_a_hold_but_sends_nothing() {
    let mut bench = Bench::new(ms(5));
    // Only the read at 100 ms sees the key down.
    let hand = Hand::hold(ms(100), ms(103));
    bench.run(&hand, ms(400));
    assert!(bench.runner.expected.is_some());
    assert!(bench.runner.recordings.is_empty());
    assert!(!bench.held.busy());
}

#[test]
fn losing_focus_mid_hold_discards_it_and_the_next_press_records() {
    let mut bench = Bench::new(ms(5));
    let mut hand = Hand::hold(ms(100), ms(600));
    hand.unfocused = Some(ms(300));
    bench.run(&hand, ms(700));
    assert!(bench.runner.recordings.is_empty());
    assert!(!bench.held.busy());
    // Focus comes back with the key up, and a fresh press records.
    let hand = Hand::hold(ms(800), ms(1_200));
    bench.run(&hand, ms(1_400));
    assert_eq!(bench.runner.recordings.len(), 1);
    assert_inside(&bench.runner.recordings[0], ms(800), ms(1_200));
}

#[test]
fn a_failed_microphone_discards_the_hold_and_opens_no_more() {
    let mut bench = Bench::new(ms(5));
    let hand = Hand::hold(ms(100), ms(600));
    bench.run(&hand, ms(300));
    assert!(bench.held.busy());
    assert_eq!(bench.held.notice(), None);
    bench.fail();
    // The hold needs audio past the failure, so it goes at once.
    bench.run(&hand, ms(320));
    assert!(!bench.held.busy());
    bench.run(&hand, ms(700));
    assert!(bench.runner.recordings.is_empty());
    // The player is told once.
    assert!(bench.held.notice().is_some());
    assert_eq!(bench.held.notice(), None);
    // The key still reaches the conversation, but opens no hold.
    let first = bench.runner.expected.as_ref().map(|permit| permit.press());
    let hand = Hand::hold(ms(800), ms(1_200));
    bench.run(&hand, ms(1_000));
    // Typed input waits, because a reply asked for now would be cut off.
    assert!(bench.held.busy());
    assert_eq!(
        bench.runner.expected.as_ref().map(|permit| permit.press()),
        first
    );
    // A reply that starts while the key is down is cut off.
    bench.events(&[created("a")]);
    assert_eq!(bench.cancels(), 1);
    // After the release, replies play again.
    bench.run(&hand, ms(1_400));
    assert!(!bench.held.busy());
    bench.events(&[created("b")]);
    assert_eq!(bench.cancels(), 1);
    assert!(bench.runner.recordings.is_empty());
}

#[test]
fn a_hold_the_microphone_captured_before_failing_is_still_sent() {
    // The release reaches the console 20 ms late, after the microphone fails.
    let mut bench = Bench::new(ms(20));
    let hand = Hand::hold(ms(100), ms(600));
    bench.run(&hand, ms(612));
    assert!(bench.held.busy());
    bench.fail();
    bench.run(&hand, ms(700));
    assert_eq!(bench.runner.recordings.len(), 1);
    assert_inside(&bench.runner.recordings[0], ms(100), ms(600));
}

#[test]
fn a_hold_that_reaches_the_limit_is_sent_and_the_key_must_go_up() {
    let mut bench = Bench::new(ms(5));
    let hand = Hand::hold(ms(100), ms(31_000));
    bench.run(&hand, ms(30_500));
    assert_eq!(bench.runner.recordings.len(), 1);
    let recording = &bench.runner.recordings[0];
    // Thirty seconds less the clock's insets at each end.
    let full = 30 * RATE as usize;
    assert!(recording.len() <= full && recording.len() + 64 >= full);
    assert!(!bench.held.busy());
    // No second hold while the key stays down; the release re-arms it.
    bench.run(&hand, ms(31_500));
    assert_eq!(bench.runner.recordings.len(), 1);
    let hand = Hand::hold(ms(32_000), ms(32_400));
    bench.run(&hand, ms(32_600));
    assert_eq!(bench.runner.recordings.len(), 2);
}

#[test]
fn a_key_thread_gone_mid_hold_discards_it() {
    let mut bench = Bench::new(ms(5));
    let hand = Hand::hold(ms(100), ms(600));
    bench.run(&hand, ms(300));
    assert!(bench.held.busy());
    bench.link = None;
    bench.queued.clear();
    bench.run(&hand, ms(500));
    assert!(bench.runner.recordings.is_empty());
    assert!(!bench.held.busy());
}

#[test]
fn a_long_hold_without_a_microphone_says_to_restart() {
    let mut bench = Bench::new(ms(5));
    bench.run(&Hand::hold(ms(100), ms(1_000)), ms(700));
    bench.fail();
    bench.run(&Hand::hold(ms(100), ms(1_000)), ms(1_100));
    // This hold has the microphone's own notice.
    assert_eq!(bench.held.notice(), Some(STOPPED));
    assert_eq!(bench.talk.notice(), None);
    bench.run(&Hand::hold(ms(1_200), ms(1_300)), ms(1_400));
    assert_eq!(bench.talk.notice(), None);
    bench.run(&Hand::hold(ms(1_500), ms(2_100)), ms(2_200));
    assert_eq!(bench.talk.notice(), Some(STOPPED));
    assert_eq!(bench.held.notice(), None);
}

#[test]
fn a_failed_microphone_counts_as_stopped() {
    let mut bench = Bench::new(ms(0));
    assert!(!Voice::stopped(&bench.held));
    bench.fail();
    assert!(Voice::stopped(&bench.held));
    assert!(!Voice::stopped(&None::<Held<Live>>));
}
