use super::super::super::turn::{Conversation, FakeSink, Runner, Script};
use super::*;
use crate::shared::link::app::App;
use crate::trace;
use crate::windows::console::desktop_state::Showing;
use crate::windows::log::{Event, note, tests::logged};
use cpal::{SampleFormat, SupportedBufferSize, SupportedStreamConfig};
use serde_json::{Value, json};
use std::cell::Cell;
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

    /// The runner's reply `r`, until the speaker has played it.
    fn reply(&mut self, at: u64) {
        let audio =
            json!({"type":"response.output_audio.delta","response_id":"r","delta":"AQABAA=="});
        self.events(&[created("r"), audio, done("r", "completed")], at);
        let now = self.base + ms(at);
        self.talk.step(None, &mut self.sink, now).unwrap();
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

#[test]
fn observed_admission_requires_known_bounds_and_own_progress() {
    let base = Instant::now();
    let press = base + ms(500);
    let mut waiting = Waiting {
        press,
        earliest: Some(base),
        previous: None,
        release: None,
        required: Some(Requirement::Observed(press)),
        refusal: None,
    };
    assert!(waiting.covered(press, Some(press)));
    assert!(!waiting.covered(press, None));
    assert!(!waiting.covered(press - Duration::from_nanos(1), Some(press)));
    waiting.earliest = Some(base - Duration::from_nanos(1));
    assert!(!waiting.covered(press, Some(press)));
    waiting.earliest = None;
    assert!(!waiting.covered(press, Some(press)));
    waiting.required = Some(Requirement::Local);
    assert!(waiting.covered(press, Some(press)));
}

/// Records what the talk key tells its owner.
#[derive(Default)]
struct Log(Vec<&'static str>);

impl Talk for Log {
    fn required_through(
        &mut self,
        _: Option<Instant>,
        _: Instant,
        _: Option<Instant>,
    ) -> Option<Requirement> {
        Some(Requirement::Local)
    }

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

/// The reasons of the holds that sent nothing.
fn unsent_reasons(lines: &[String]) -> Vec<&str> {
    let reasons = lines
        .iter()
        .filter_map(|line| line.strip_prefix("hold.unsent reason="));
    reasons
        .map(|line| line.split(' ').next().unwrap())
        .collect()
}

#[test]
fn every_hold_that_sends_nothing_traces_one_reason() {
    type Script = fn(&mut Rig);
    let ends: [(Script, u64, &[&str]); 11] = [
        (|rig| rig.release(20), 200, &["DrainExpired"]),
        (
            |rig| {
                rig.capture(0, &speech(samples(ms(200))));
                rig.release(120);
            },
            200,
            &["Tap"],
        ),
        (
            |rig| {
                rig.capture(0, &vec![0; samples(ms(600))]);
                rig.release(600);
            },
            600,
            &["Silence"],
        ),
        (|rig| rig.release(600), 800, &["DrainExpired"]),
        (|rig| rig.lose(), 600, &["InputUnavailable"]),
        (
            |rig| {
                rig.capture(0, &speech(samples(ms(600))));
                rig.release(600);
                rig.permit().revoke();
            },
            600,
            &["Revoked"],
        ),
        (
            |rig| {
                rig.held.hands.unmapped = true;
                rig.release(600);
            },
            600,
            &["Cancelled"],
        ),
        (
            |rig| {
                rig.held.hands.unmapped = true;
                rig.press(600);
                rig.release(1_200);
            },
            1_200,
            &["Superseded", "NoClockOrMicrophone"],
        ),
        (
            |rig| {
                rig.press(600);
                rig.capture(600, &speech(samples(ms(200))));
                rig.release(800);
            },
            800,
            &["Superseded"],
        ),
        // The limit has sent the hold, and no release came before the next press.
        (
            |rig| {
                rig.capture(0, &speech(samples(ms(30_000))));
                rig.press(30_100);
                rig.release(30_800);
            },
            30_800,
            &["Refused"],
        ),
        // Nobody looked at the second press.
        (
            |rig| {
                rig.press(100);
                rig.release(200);
                rig.held.discard(rig.base + ms(200));
            },
            200,
            &["Interrupted", "Interrupted"],
        ),
    ];
    for (index, (script, until, reasons)) in ends.into_iter().enumerate() {
        let mut rig = rig();
        rig.press(0);
        let lines = trace::traced(|| {
            rig.tick(0);
            script(&mut rig);
            for at in (20..=until).step_by(20) {
                rig.tick(at);
            }
        });
        assert_eq!(unsent_reasons(&lines), reasons, "{index}: {lines:?}");
    }
    let mut rig = rig();
    rig.press(0);
    rig.capture(0, &speech(samples(ms(600))));
    rig.release(600);
    let lines = trace::traced(|| {
        rig.tick(600);
    });
    assert_eq!(rig.runner.recordings.len(), 1);
    assert_eq!(lines, [""; 0]);
}

#[test]
fn only_a_long_hold_that_sends_nothing_tells_the_person() {
    /// Ends the hold that began at 0, at about this time.
    type Script = fn(&mut Rig, u64);
    let ends: [(Script, bool); 9] = [
        // No audio, digital silence and a revoked permit.
        (|rig, at| rig.release(at), true),
        (
            |rig, at| {
                rig.capture(0, &vec![0; samples(ms(at))]);
                rig.release(at);
            },
            true,
        ),
        (
            |rig, at| {
                rig.capture(0, &speech(samples(ms(at))));
                rig.release(at);
                rig.permit().revoke();
            },
            true,
        ),
        // The clocks cannot be mapped at the release.
        (
            |rig, at| {
                rig.release(at);
                rig.held.hands.unmapped = true;
            },
            true,
        ),
        // Nor at a press, which then gets no hold.
        (
            |rig, at| {
                rig.held.hands.unmapped = true;
                rig.press(20);
                rig.release(at + 20);
            },
            true,
        ),
        // A newer press replaces the hold and is sent.
        (
            |rig, at| {
                rig.press(at);
                rig.capture(at, &speech(samples(ms(600))));
                rig.release(at + 600);
            },
            false,
        ),
        // The hold is sent.
        (
            |rig, at| {
                rig.capture(0, &speech(samples(ms(at))));
                rig.release(at);
            },
            false,
        ),
        // A game takes the runner, and the key goes up later.
        (
            |rig, at| {
                rig.held.discard(rig.base + ms(at));
                rig.release(at + 600);
            },
            false,
        ),
        // The limit sends the hold, and the next press comes without a release between.
        (
            |rig, at| {
                rig.capture(0, &speech(samples(ms(30_000))));
                rig.press(30_100);
                rig.release(30_100 + at);
            },
            true,
        ),
    ];
    for (index, (script, tells)) in ends.into_iter().enumerate() {
        for (length, long) in [(100, false), (480, false), (500, true)] {
            let mut rig = rig();
            rig.press(0);
            rig.tick(0);
            script(&mut rig, length);
            let mut told = Vec::new();
            for at in (20..=31_000).step_by(20) {
                rig.tick(at);
                told.extend(rig.talk.notice());
            }
            let expected: &[&str] = if tells && long { &[UNSENT] } else { &[] };
            assert_eq!(told, expected, "{index} {length}");
        }
    }
    // Lost input ends a hold, or a press without one, and a late release adds nothing.
    for unmapped in [false, true] {
        for (length, long) in [(480, false), (500, true)] {
            let mut rig = rig();
            rig.held.hands.unmapped = unmapped;
            rig.press(0);
            rig.tick(0);
            rig.lose();
            rig.tick(length);
            assert_eq!(rig.talk.notice(), long.then_some(UNSENT));
            rig.release(length + 100);
            rig.tick(length + 100);
            assert_eq!(rig.talk.notice(), None);
        }
    }
    // The same for a press that the limit refused.
    let mut rig = rig();
    rig.press(0);
    rig.capture(0, &speech(samples(ms(30_000))));
    for at in (0..=30_000).step_by(1_000) {
        rig.tick(at);
    }
    rig.press(30_100);
    rig.tick(30_100);
    rig.lose();
    rig.tick(30_600);
    assert_eq!(rig.talk.notice(), Some(UNSENT));
}

#[test]
fn a_gap_early_in_a_long_hold_tells_the_person_once() {
    /// Ends the press that began at 0 at this time.
    type End = fn(&mut Rig, u64);
    let ends: [End; 2] = [
        |rig, at| rig.release(at),
        |rig, at| {
            rig.tick(at - 20);
            rig.lose();
        },
    ];
    for end in ends {
        for gap in [200, 700] {
            for (length, long) in [(480, false), (500, true), (2_000, true)] {
                if length <= gap {
                    continue;
                }
                let mut rig = rig();
                rig.press(0);
                rig.capture(0, &speech(samples(ms(gap))));
                rig.capture(gap + 60, &speech(samples(ms(2_000))));
                let mut told = Vec::new();
                for at in (0..=3_000).step_by(20) {
                    if at == length {
                        end(&mut rig, at);
                    }
                    rig.tick(at);
                    told.extend(rig.talk.notice());
                }
                let expected: &[&str] = if long { &[UNSENT] } else { &[] };
                assert_eq!(told, expected, "{gap} {length}");
                assert!(rig.runner.recordings.is_empty());
            }
        }
    }
}

#[test]
fn observed_equal_to_press_does_not_take_local_immediate_path() {
    let mut rig = rig();
    let at = rig.base + ms(140);
    let mut talk = Seen {
        requirements: vec![(at, at)],
        ..Seen::default()
    };
    rig.press(140);
    rig.lose();
    rig.tick_with(&mut talk, 140);
    assert!(talk.log.0.is_empty());
    assert!(!rig.held.busy());
}

/// Lets only the presses in `seen` talk, as a game does that reports the key.
#[derive(Default)]
struct Seen {
    seen: Vec<Instant>,
    requirements: Vec<(Instant, Instant)>,
    /// Every press it was asked about, with the one before it.
    asked: Vec<(Instant, Option<Instant>)>,
    log: Log,
    /// A press cuts a reply off.
    cuts: bool,
    /// Why the game does not let a press talk, and how often that was asked.
    refusal: Option<Refusal>,
    explained: Cell<usize>,
}

impl Talk for Seen {
    fn required_through(
        &mut self,
        _: Option<Instant>,
        press: Instant,
        previous: Option<Instant>,
    ) -> Option<Requirement> {
        self.asked.push((press, previous));
        if let Some(index) = self.requirements.iter().position(|(at, _)| *at == press) {
            return Some(Requirement::Observed(self.requirements.remove(index).1));
        }
        self.seen.contains(&press).then_some(Requirement::Local)
    }

    fn refusal(&self, _: Option<Instant>, _: Instant, _: Option<Instant>) -> Option<Refusal> {
        self.explained.set(self.explained.get() + 1);
        self.refusal
    }

    fn press(&mut self, runner: &mut impl Runner, sink: &mut impl Sink) -> Result<bool> {
        self.log.press(runner, sink)?;
        Ok(self.cuts)
    }

    fn take_sent(&mut self, now: Instant) {
        self.log.take_sent(now);
    }

    fn release(&mut self) {
        self.log.release();
    }
}

impl Rig {
    fn tick_with(&mut self, talk: &mut Seen, at: u64) -> Option<Output> {
        let now = self.base + ms(at);
        self.held
            .tick(talk, &mut self.runner, &mut self.sink, now)
            .unwrap()
    }
}

#[test]
fn a_queued_release_limits_a_waiting_answer_before_it_can_cut() {
    for (now, required, starts) in [(409, 300, true), (410, 300, false), (409, 311, false)] {
        for replacement in [false, true] {
            let mut rig = rig();
            let mut talk = Seen {
                cuts: true,
                ..Seen::default()
            };
            rig.capture(0, &speech(samples(ms(500))));
            rig.press(140);
            rig.tick_with(&mut talk, 140);
            talk.requirements
                .push((rig.base + ms(140), rig.base + ms(required)));
            rig.release(310);
            if replacement {
                rig.press(345);
            }
            let output = rig.tick_with(&mut talk, now);
            assert_eq!(output == Some(Output::Interrupted), starts);
            assert_eq!(talk.log.0.contains(&"press"), starts);
            if starts {
                assert_eq!(
                    rig.runner.recordings,
                    [speech(samples(ms(500)))[samples(ms(140))..samples(ms(310))].to_vec()]
                );
            } else {
                assert!(rig.runner.recordings.is_empty());
            }
        }
    }
    let mut rig = rig();
    let mut talk = Seen {
        cuts: true,
        ..Seen::default()
    };
    rig.press(140);
    rig.tick_with(&mut talk, 140);
    talk.requirements
        .push((rig.base + ms(140), rig.base + ms(300)));
    rig.lose();
    assert_eq!(rig.tick_with(&mut talk, 400), None);
    assert!(!rig.held.busy());
}

#[test]
fn a_press_that_waits_does_nothing_until_it_may_talk_and_keeps_its_start() {
    // The answer comes during the hold, at its end, and just after the release.
    for answer in [140, 400, 480] {
        let mut rig = rig();
        let mut talk = Seen {
            cuts: true,
            ..Seen::default()
        };
        let pcm = speech(samples(ms(600)));
        rig.capture(0, &pcm);
        rig.press(100);
        rig.release(400);
        for at in (100..answer).step_by(20) {
            assert_eq!(rig.tick_with(&mut talk, at), None);
            assert!(rig.held.waiting() && !rig.held.busy());
        }
        assert!(talk.log.0.is_empty() && rig.runner.sent.is_empty());
        assert!(rig.runner.expected.is_none());
        talk.seen.push(rig.base + ms(100));
        assert_eq!(rig.tick_with(&mut talk, answer), Some(Output::Interrupted));
        assert!(!rig.held.waiting() && !rig.held.refused());
        for at in (answer..=600).step_by(20) {
            rig.tick_with(&mut talk, at);
        }
        assert_eq!(talk.log.0, ["press", "sent", "end"], "answered at {answer}");
        assert_eq!(
            rig.runner.recordings,
            [pcm[samples(ms(100))..samples(ms(400))].to_vec()]
        );
    }
}

#[test]
fn a_missed_press_traces_once_why_no_report_matched() {
    let late = Refusal::Report {
        lower: -5.6,
        upper: 20.0,
        previous: None,
        age: 461.4,
    };
    let missed = "key.missed reason=Unseen why=lower lower=-5.60ms upper=+20.00ms age=+461.40ms";
    let mut rig = rig();
    let mut talk = Seen {
        refusal: Some(Refusal::NoReport),
        ..Seen::default()
    };
    rig.press(100);
    let lines = trace::traced(|| {
        rig.tick_with(&mut talk, 100);
        talk.refusal = Some(late);
        rig.tick_with(&mut talk, 120);
        // The report has expired by the time the press is given up.
        talk.refusal = Some(Refusal::NoReport);
        for at in (140..=1_200).step_by(20) {
            rig.tick_with(&mut talk, at);
        }
    });
    assert_eq!(
        lines,
        [
            "hold.unsent reason=Unseen xruns=0 jumps=0 after=0ms",
            missed
        ]
    );

    // One that a report matches after all has no such line.
    rig.release(1_300);
    rig.press(1_400);
    let lines = trace::traced(|| {
        rig.tick_with(&mut talk, 1_400);
        talk.seen.push(rig.base + ms(1_400));
        rig.tick_with(&mut talk, 1_420);
        rig.release(1_430);
        rig.tick_with(&mut talk, 1_700);
    });
    assert!(!lines.is_empty());
    assert!(!lines.iter().any(|line| line.starts_with("key.missed")));

    // With the trace off, nobody asks why.
    let before = talk.explained.get();
    rig.press(1_800);
    rig.tick_with(&mut talk, 1_800);
    rig.tick_with(&mut talk, 2_800);
    assert!(rig.held.refused());
    assert_eq!(talk.explained.get(), before);
}

#[test]
fn a_press_that_never_may_talk_is_given_up() {
    // Still held, and released early.
    for (release, until) in [(None, 1_100), (Some(300), 400)] {
        let mut rig = rig();
        let mut talk = Seen::default();
        rig.press(100);
        if let Some(at) = release {
            rig.release(at);
        }
        rig.tick_with(&mut talk, 100);
        rig.tick_with(&mut talk, until - 1);
        assert!(rig.held.waiting() && !rig.held.refused());
        rig.tick_with(&mut talk, until);
        assert!(!rig.held.waiting() && rig.held.refused() && !rig.held.busy());
        // Too late.
        talk.seen.push(rig.base + ms(100));
        rig.tick_with(&mut talk, until + 20);
        assert!(talk.log.0.is_empty());
        // The next press works.
        let start = until + 100;
        talk.seen.push(rig.base + ms(start));
        rig.release(start - 20);
        rig.capture(start, &speech(samples(ms(200))));
        rig.press(start);
        rig.release(start + 200);
        for at in (start..=start + 200).step_by(20) {
            rig.tick_with(&mut talk, at);
        }
        assert!(!rig.held.refused());
        assert_eq!(rig.runner.recordings.len(), 1);
        assert_eq!(
            talk.asked.last().unwrap(),
            &(rig.base + ms(start), Some(rig.base + ms(100)))
        );
    }
}

#[test]
fn an_answer_that_comes_too_late_cuts_nothing_off() {
    // A slow pass: the key is still down, or went up too long ago.
    for (release, at) in [(None, 1_100), (Some(120), 220)] {
        let mut rig = rig();
        let mut talk = Seen::default();
        rig.press(100);
        if let Some(at) = release {
            rig.release(at);
        }
        rig.tick_with(&mut talk, 130);
        talk.seen.push(rig.base + ms(100));
        assert_eq!(rig.tick_with(&mut talk, at), None);
        // It was asked about, so its yes is used up. The player did press in the game.
        assert_eq!(talk.asked.len(), 2);
        assert!(!rig.held.waiting() && !rig.held.refused() && !rig.held.busy());
        assert!(talk.log.0.is_empty());
    }
}

#[test]
fn a_press_is_asked_about_before_a_newer_one_replaces_it() {
    let mut rig = rig();
    let mut talk = Seen::default();
    let pcm = speech(samples(ms(400)));
    rig.capture(0, &pcm);
    rig.press(100);
    rig.tick_with(&mut talk, 100);
    // Its answer, its release and the next press all come before the next pass.
    talk.seen.push(rig.base + ms(100));
    rig.release(300);
    rig.press(310);
    rig.tick_with(&mut talk, 320);
    assert_eq!(
        rig.runner.recordings,
        [pcm[samples(ms(100))..samples(ms(300))].to_vec()]
    );
    assert!(rig.held.waiting());
}

#[test]
fn an_earlier_recording_finishes_while_a_press_waits() {
    for lost in [false, true] {
        let mut rig = rig();
        let mut talk = Seen {
            seen: vec![rig.base],
            ..Seen::default()
        };
        rig.press(0);
        rig.release(200);
        rig.tick_with(&mut talk, 200);
        // Its last audio is still on the way when the key goes down again.
        rig.press(210);
        rig.tick_with(&mut talk, 210);
        assert!(rig.held.waiting() && rig.held.busy());
        if lost {
            rig.lose();
            rig.tick_with(&mut talk, 220);
            assert!(!rig.held.waiting() && !rig.held.refused());
        }
        let pcm = speech(samples(ms(200)));
        rig.capture(0, &pcm);
        rig.tick_with(&mut talk, 230);
        assert_eq!(rig.runner.recordings, [pcm]);
        assert_eq!(talk.log.0, ["press", "sent", "end"]);
        assert_eq!(rig.held.waiting(), !lost);
    }
}

#[test]
fn only_the_newest_press_waits() {
    let mut rig = rig();
    let mut talk = Seen::default();
    rig.press(100);
    rig.release(120);
    rig.press(140);
    rig.tick_with(&mut talk, 140);
    // The first one is over, so its answer comes too late.
    talk.seen.push(rig.base + ms(100));
    rig.tick_with(&mut talk, 160);
    assert!(rig.held.waiting() && talk.log.0.is_empty());
    talk.seen.push(rig.base + ms(140));
    rig.tick_with(&mut talk, 180);
    assert_eq!(talk.log.0, ["press"]);
    assert!(rig.held.busy());
}

#[test]
fn discarding_drops_a_press_that_waits() {
    let mut rig = rig();
    let mut talk = Seen::default();
    rig.press(100);
    rig.tick_with(&mut talk, 100);
    rig.held.discard(rig.base + ms(120));
    assert!(!rig.held.waiting() && !rig.held.refused());
    talk.seen.push(rig.base + ms(100));
    rig.tick_with(&mut talk, 140);
    assert!(talk.log.0.is_empty());
}

#[test]
fn the_log_times_a_reply_from_the_release_of_its_key() {
    let events = logged("timing", || {
        let mut rig = rig();
        let hold = |rig: &mut Rig, at| {
            rig.press(at);
            rig.tick(at);
            rig.capture(at, &speech(samples(ms(500))));
            rig.release(at + 500);
            rig.tick(at + 500);
        };
        hold(&mut rig, 0);
        rig.reply(1_300);
        // No hold asked for this one.
        rig.reply(5_000);
        // Nothing answers this hold, and the tap after it sends nothing.
        hold(&mut rig, 10_000);
        rig.press(15_000);
        rig.tick(15_000);
        rig.release(15_020);
        rig.tick(15_200);
        rig.reply(16_000);
        // Nothing answers this one either, and the reply is to the typed turn after it.
        hold(&mut rig, 20_000);
        rig.talk
            .step(None, &mut rig.sink, rig.base + ms(26_000))
            .unwrap();
        let typed = rig.base + ms(30_000);
        (rig.talk)
            .say(&mut rig.runner, &rig.sink, "Hi.", typed)
            .unwrap();
        rig.reply(31_000);
        hold(&mut rig, 60_000);
        rig.reply(61_300);
    });
    assert_eq!(events, ["first_audio_ms=800"; 2]);
}

#[test]
fn a_session_leaves_nothing_private_in_the_log() {
    let events = logged("private", || {
        let showing = Showing::new(Box::leak(Box::default()));
        let mut rig = rig();
        let app = App::Shared("com.example.marked");
        for _ in 0..3 {
            showing.tell(Some(app), None, &rig.sink);
        }
        rig.press(0);
        rig.tick(0);
        rig.capture(0, &speech(samples(ms(500))));
        rig.release(500);
        rig.tick(500);
        rig.events(
            &[
                json!({"type":"input_audio_buffer.speech_started","item_id":"i"}),
                json!({"type":"conversation.item.input_audio_transcription.completed",
                    "item_id":"i","transcript":"marked speech"}),
                created("t"),
                json!({"type":"response.output_audio_transcript.delta","response_id":"t",
                    "delta":"marked reply"}),
                done("t", "completed"),
            ],
            800,
        );
        rig.reply(900);
        let typed = rig.base + ms(2_000);
        (rig.talk)
            .say(&mut rig.runner, &rig.sink, "marked text", typed)
            .unwrap();
        rig.reply(2_500);
        drop(showing);
        let error = anyhow::anyhow!(r"Cannot open C:\Users\marked\runner with marked-secret");
        note(Event::Trouble(error.into()));
    });
    // This is the whole file.
    assert_eq!(
        events,
        [
            "phase=Preparing",
            "phase=Connected { sound: true }",
            "first_audio_ms=400",
            "phase=Released",
            "trouble=Failed",
        ]
    );
}
