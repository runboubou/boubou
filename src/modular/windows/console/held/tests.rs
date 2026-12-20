use super::super::super::turn::{Conversation, FakeSink, Runner, Script};
use super::*;
use cpal::{SampleFormat, SupportedBufferSize, SupportedStreamConfig};
use serde_json::{Value, json};
use std::time::Duration;

const SOURCE: u64 = 7;
/// Samples per 20-millisecond packet at 16 kHz.
const PACKET: usize = 320;

fn ms(value: u64) -> Duration {
    Duration::from_millis(value)
}

/// `n` nonzero samples, as speech would be.
fn speech(n: usize) -> Vec<i16> {
    (0..n).map(|i| (i % 200) as i16 + 1).collect()
}

fn samples(duration: Duration) -> usize {
    (duration.as_micros() * 16 / 1_000) as usize
}

struct Rig {
    base: Instant,
    held: Held<Scripted>,
    talk: Conversation,
    runner: Script,
    sink: FakeSink,
}

fn rig() -> Rig {
    let base = Instant::now();
    let config =
        SupportedStreamConfig::new(1, 16_000, SupportedBufferSize::Unknown, SampleFormat::I16);
    let hold = Hold::new(SOURCE, &config).unwrap();
    Rig {
        base,
        held: Held::new(Scripted::new(base), hold, SOURCE),
        talk: Conversation::new(base),
        runner: Script::default(),
        sink: FakeSink {
            instant: true,
            ..FakeSink::default()
        },
    }
}

impl Rig {
    fn press(&mut self, at: u64) {
        let at = self.base + ms(at);
        self.held.hands.edges.push_back(Edge::Press(at));
    }

    fn release(&mut self, at: u64) {
        let at = self.base + ms(at);
        self.held.hands.edges.push_back(Edge::Release(at));
    }

    fn lose(&mut self) {
        self.held.hands.edges.push_back(Edge::Lost);
    }

    /// Captures `pcm` from `at` milliseconds in 20-millisecond packets.
    fn capture(&mut self, at: u64, pcm: &[i16]) {
        self.held.hands.capture(ms(at), pcm, PACKET);
    }

    fn tick(&mut self, at: u64) -> Option<Output> {
        let now = self.base + ms(at);
        self.held
            .tick(&mut self.talk, &mut self.runner, &mut self.sink, now)
            .unwrap()
    }

    /// Runs the conversation over scripted runner events.
    fn events(&mut self, events: &[Value], at: u64) {
        let now = self.base + ms(at);
        self.runner.events.extend(events.iter().cloned().map(Ok));
        while !self.runner.events.is_empty() {
            self.talk
                .poll(&mut self.runner, &mut self.sink, now)
                .unwrap();
        }
    }

    fn permit(&self) -> PressPermit {
        self.runner.expected.clone().unwrap()
    }
}

fn created(id: &str) -> Value {
    json!({"type":"response.created","response":{"id":id,"status":"in_progress"}})
}

fn done(id: &str, status: &str) -> Value {
    json!({"type":"response.done","response":{"id":id,"status":status}})
}

fn cancels(sent: &[Value]) -> usize {
    sent.iter()
        .filter(|event| **event == json!({"type":"response.cancel"}))
        .count()
}

#[test]
fn a_hold_is_sent_once_with_exactly_what_was_captured() {
    let mut rig = rig();
    let pcm = speech(samples(ms(500)));
    rig.press(0);
    assert_eq!(rig.tick(0), None);
    assert!(rig.held.busy());
    rig.capture(0, &pcm);
    rig.tick(300);
    assert!(rig.held.busy());
    assert!(rig.runner.recordings.is_empty());
    rig.release(500);
    rig.tick(500);
    assert_eq!(rig.runner.recordings, [pcm]);
    assert!(!rig.held.busy());
    assert!(rig.runner.expected.is_none());
    rig.tick(1_000);
    assert_eq!(rig.runner.recordings.len(), 1);
    assert!(rig.runner.sent.is_empty());
}

#[test]
fn a_release_queued_with_later_audio_still_ends_the_hold_where_the_key_went_up() {
    let mut rig = rig();
    let pcm = speech(samples(ms(560)));
    rig.press(0);
    rig.tick(0);
    rig.capture(0, &pcm);
    // The release and audio past it are both ready in the same tick.
    rig.release(500);
    rig.tick(560);
    assert_eq!(rig.runner.recordings, [pcm[..samples(ms(500))].to_vec()]);
}

#[test]
fn a_pause_inside_a_hold_stays_in_one_recording() {
    let mut rig = rig();
    let mut pcm = speech(samples(ms(1_000)));
    pcm.extend(vec![0; samples(ms(2_000))]);
    pcm.extend(speech(samples(ms(1_000))));
    rig.press(0);
    rig.tick(0);
    rig.capture(0, &pcm);
    for at in (100..4_000).step_by(100) {
        rig.tick(at);
    }
    rig.release(4_000);
    rig.tick(4_000);
    assert_eq!(rig.runner.recordings, [pcm]);
}

#[test]
fn a_tap_or_digital_silence_sends_nothing() {
    let mut rig = rig();
    // A tap without captured audio waits briefly for audio, then is dropped.
    rig.press(0);
    rig.tick(0);
    rig.release(20);
    rig.tick(20);
    assert!(rig.held.busy());
    rig.tick(200);
    assert!(!rig.held.busy());
    let tap = rig.permit();
    assert!(tap.revoked());

    rig.press(300);
    rig.tick(300);
    rig.capture(300, &vec![0; samples(ms(300))]);
    rig.release(600);
    rig.tick(600);
    assert!(!rig.held.busy());
    assert!(rig.permit().revoked());
    assert!(rig.runner.recordings.is_empty());
    assert!(rig.runner.sent.is_empty());
}

#[test]
fn the_limit_sends_the_hold_and_the_next_press_needs_its_release() {
    let mut rig = rig();
    let pcm = speech(samples(ms(30_000)));
    rig.press(0);
    rig.tick(0);
    rig.capture(0, &pcm);
    for at in (1_000..30_000).step_by(1_000) {
        rig.tick(at);
        assert!(rig.held.busy());
    }
    rig.tick(30_000);
    assert_eq!(rig.runner.recordings, [pcm]);
    assert!(!rig.held.busy());
    // The key is still down. Its reply plays.
    rig.events(&[created("a")], 30_000);
    assert_eq!(cancels(&rig.runner.sent), 0);

    // A press before the release is refused, and the release re-arms the key.
    // Until then it still cancels replies, so typed input waits.
    rig.press(30_100);
    rig.tick(30_100);
    assert!(rig.held.busy());
    assert!(rig.runner.expected.is_none());
    rig.release(30_200);
    rig.tick(30_200);
    assert!(!rig.held.busy());
    rig.press(30_300);
    rig.tick(30_300);
    assert!(rig.held.busy());
}

#[test]
fn lost_input_discards_the_hold_and_a_fresh_press_works() {
    let mut rig = rig();
    rig.press(0);
    rig.tick(0);
    rig.capture(0, &speech(samples(ms(200))));
    rig.tick(200);
    let lost = rig.permit();
    rig.lose();
    rig.tick(200);
    assert!(!rig.held.busy());
    assert!(lost.revoked());
    // The release of the lost press does nothing.
    rig.release(300);
    rig.tick(300);
    assert!(!rig.held.busy());

    let pcm = speech(samples(ms(200)));
    rig.press(400);
    rig.tick(400);
    rig.capture(400, &pcm);
    rig.release(600);
    rig.tick(600);
    assert_eq!(rig.runner.recordings, [pcm]);
}

#[test]
fn lost_input_after_the_limit_re_arms_the_key() {
    let mut rig = rig();
    rig.press(0);
    rig.tick(0);
    rig.capture(0, &speech(samples(ms(30_000))));
    for at in (1_000..=30_000).step_by(1_000) {
        rig.tick(at);
    }
    assert_eq!(rig.runner.recordings.len(), 1);
    rig.lose();
    rig.tick(30_100);
    rig.press(30_200);
    rig.tick(30_200);
    assert!(rig.held.busy());
}

#[test]
fn a_press_without_a_clock_mapping_interrupts_but_holds_nothing() {
    let mut rig = rig();
    rig.events(&[created("a")], 0);
    rig.held.hands.unmapped = true;
    rig.press(10);
    assert_eq!(rig.tick(10), Some(Output::Interrupted));
    assert_eq!(cancels(&rig.runner.sent), 1);
    // Typed input waits, because its reply would be cancelled too.
    assert!(rig.held.busy());
    assert!(rig.runner.expected.is_none());
    // Its release lets the next reply play.
    rig.release(20);
    rig.tick(20);
    assert!(!rig.held.busy());
    rig.events(&[done("a", "cancelled"), created("b")], 30);
    assert_eq!(cancels(&rig.runner.sent), 1);
}

#[test]
fn a_release_without_a_clock_mapping_cancels_the_hold() {
    let mut rig = rig();
    rig.press(0);
    rig.tick(0);
    rig.capture(0, &speech(samples(ms(200))));
    rig.held.hands.unmapped = true;
    rig.release(200);
    rig.tick(200);
    assert!(!rig.held.busy());
    assert!(rig.permit().revoked());
    assert!(rig.runner.recordings.is_empty());
}

#[test]
fn a_permit_revoked_before_delivery_sends_nothing() {
    let mut rig = rig();
    rig.press(0);
    rig.tick(0);
    rig.capture(0, &speech(samples(ms(200))));
    rig.permit().revoke();
    rig.release(200);
    rig.tick(200);
    assert!(!rig.held.busy());
    // The recording reached the runner, which refused it.
    assert!(rig.runner.expected.is_none());
    assert!(rig.runner.recordings.is_empty());
}

#[test]
fn a_press_without_a_release_supersedes_the_open_hold() {
    let mut rig = rig();
    rig.press(0);
    rig.tick(0);
    rig.capture(0, &speech(samples(ms(200))));
    rig.tick(200);
    let first = rig.permit();
    let pcm = speech(samples(ms(200)));
    rig.press(200);
    rig.tick(200);
    assert!(first.revoked());
    rig.capture(200, &pcm);
    rig.release(400);
    rig.tick(400);
    assert_eq!(rig.runner.recordings, [pcm]);
}

#[test]
fn replies_are_cancelled_until_the_hold_is_sent() {
    let mut rig = rig();
    rig.press(0);
    rig.tick(0);
    rig.capture(0, &speech(samples(ms(150))));
    rig.release(200);
    rig.tick(200);
    assert!(rig.held.busy());
    // A reply to an earlier turn starts after the release but before the send.
    rig.events(&[created("a")], 210);
    assert_eq!(cancels(&rig.runner.sent), 1);
    rig.capture(150, &speech(samples(ms(50))));
    rig.tick(220);
    assert_eq!(rig.runner.recordings.len(), 1);
    rig.events(&[done("a", "cancelled"), created("b")], 250);
    assert_eq!(cancels(&rig.runner.sent), 1);
}

#[test]
fn a_press_without_a_clock_mapping_still_ends_the_open_hold() {
    let mut rig = rig();
    rig.press(0);
    rig.tick(0);
    rig.capture(0, &speech(samples(ms(400))));
    rig.tick(200);
    let open = rig.permit();
    rig.held.hands.unmapped = true;
    rig.press(200);
    rig.tick(200);
    assert!(open.revoked());
    // Typed input waits for the release, because its reply would be cut off.
    assert!(rig.held.busy());
    rig.held.hands.unmapped = false;
    rig.release(400);
    rig.tick(400);
    assert!(!rig.held.busy());
    assert!(rig.runner.recordings.is_empty());
}

#[test]
fn lost_input_after_a_refused_press_lets_replies_play() {
    let mut rig = rig();
    rig.press(0);
    rig.tick(0);
    rig.capture(0, &speech(samples(ms(30_000))));
    for at in (1_000..=30_000).step_by(1_000) {
        rig.tick(at);
    }
    // A press the limit refused still holds replies back, until the input is lost.
    rig.press(30_100);
    rig.tick(30_100);
    rig.lose();
    rig.tick(30_200);
    rig.events(&[created("a")], 30_300);
    assert_eq!(cancels(&rig.runner.sent), 0);
}

#[test]
fn lost_input_after_a_press_without_a_hold_lets_replies_play() {
    let mut rig = rig();
    rig.held.hands.unmapped = true;
    rig.press(0);
    rig.tick(0);
    rig.lose();
    rig.tick(100);
    rig.events(&[created("a")], 200);
    assert_eq!(cancels(&rig.runner.sent), 0);
}

#[test]
fn an_edge_stamped_after_the_tick_waits_for_a_later_tick() {
    let mut rig = rig();
    rig.press(100);
    rig.tick(50);
    assert!(!rig.held.busy());
    rig.tick(100);
    assert!(rig.held.busy());
}

#[test]
fn discarding_drops_the_hold_and_a_fresh_press_works() {
    let mut rig = rig();
    rig.press(0);
    rig.tick(0);
    rig.capture(0, &speech(samples(ms(200))));
    rig.tick(200);
    assert!(rig.held.busy());
    let permit = rig.permit();
    rig.held.discard(rig.base + ms(200));
    assert!(!rig.held.busy() && permit.revoked());
    // The key goes up and the audio of the dropped hold arrives later.
    rig.release(250);
    rig.tick(300);
    // Both edges of a press that nobody looked at are dropped too.
    rig.press(310);
    rig.release(390);
    rig.held.discard(rig.base + ms(390));
    assert!(rig.held.hands.edges.is_empty());
    assert!(rig.runner.recordings.is_empty());

    let pcm = speech(samples(ms(200)));
    rig.press(400);
    rig.tick(400);
    rig.capture(400, &pcm);
    rig.release(600);
    rig.tick(600);
    assert_eq!(rig.runner.recordings, [pcm]);
}

#[test]
fn discarding_after_the_limit_re_arms_the_key() {
    let mut rig = rig();
    rig.press(0);
    rig.tick(0);
    rig.capture(0, &speech(samples(ms(30_000))));
    for at in (1_000..=30_000).step_by(1_000) {
        rig.tick(at);
    }
    assert_eq!(rig.runner.recordings.len(), 1);
    rig.held.discard(rig.base + ms(31_000));
    rig.press(31_100);
    rig.tick(31_100);
    assert!(rig.held.busy() && rig.runner.expected.is_some());
}

/// Records what the talk key tells its owner.
#[derive(Default)]
struct Log(Vec<&'static str>);

impl Talk for Log {
    fn press(&mut self, _: &mut impl Runner, _: &mut impl Sink) -> Result<bool> {
        self.0.push("press");
        Ok(false)
    }

    fn take_sent(&mut self, _: Instant) {
        self.0.push("sent");
    }

    fn release(&mut self) {
        self.0.push("end");
    }
}

#[test]
fn every_press_ends_whether_or_not_its_recording_is_sent() {
    let run = |script: fn(&mut Rig), until: u64| {
        let mut rig = rig();
        script(&mut rig);
        let mut log = Log::default();
        for at in (0..=until).step_by(20) {
            let now = rig.base + ms(at);
            rig.held
                .tick(&mut log, &mut rig.runner, &mut rig.sink, now)
                .unwrap();
        }
        assert!(!rig.held.busy());
        log.0
    };
    let take = |rig: &mut Rig| {
        rig.press(0);
        rig.capture(0, &speech(samples(ms(200))));
        rig.release(200);
    };
    assert_eq!(run(take, 200), ["press", "sent", "end"]);
    let tap = |rig: &mut Rig| {
        rig.press(0);
        rig.release(20);
    };
    assert_eq!(run(tap, 200), ["press", "end"]);
    // The microphone hears the room during a tap.
    let noisy = |rig: &mut Rig| {
        rig.press(0);
        rig.capture(0, &speech(samples(ms(300))));
        rig.release(120);
    };
    assert_eq!(run(noisy, 300), ["press", "end"]);
    let silence = |rig: &mut Rig| {
        rig.press(0);
        rig.capture(0, &vec![0; samples(ms(300))]);
        rig.release(300);
    };
    assert_eq!(run(silence, 300), ["press", "end"]);
    // The key goes up after the loss, which ends the press again.
    let lost = |rig: &mut Rig| {
        rig.press(0);
        rig.lose();
        rig.release(300);
    };
    assert_eq!(run(lost, 300), ["press", "end", "end"]);
    let unmapped = |rig: &mut Rig| {
        rig.held.hands.unmapped = true;
        rig.press(0);
        rig.release(20);
    };
    assert_eq!(run(unmapped, 20), ["press", "end"]);
    // A second press before the first has drained.
    let again = |rig: &mut Rig| {
        rig.press(0);
        rig.release(20);
        rig.press(40);
        rig.capture(40, &speech(samples(ms(200))));
        rig.release(240);
    };
    assert_eq!(run(again, 240), ["press", "press", "sent", "end"]);
    let limit = |rig: &mut Rig| {
        rig.press(0);
        rig.capture(0, &speech(samples(ms(30_000))));
        rig.release(30_100);
    };
    assert_eq!(run(limit, 30_200), ["press", "sent", "end", "end"]);
}

#[test]
fn the_trace_names_why_a_hold_sent_nothing() {
    use super::super::super::capture::CaptureError;
    let press = Press::issue(1, 1).unwrap();
    for (outcome, reason) in [
        (Outcome::Pending, None),
        (Outcome::Empty(press), Some("Silence")),
        (Outcome::Discarded(press, None), Some("Cancelled")),
        (
            Outcome::Discarded(press, Some(CaptureError::Discontinuity)),
            Some("Discontinuity"),
        ),
    ] {
        assert_eq!(unsent(&outcome).as_deref(), reason);
    }
}
