use super::super::super::capture::CaptureError;
use super::super::super::capture::hold::Outcome;
use super::super::clock::{Anchor, DEVICE_SLACK};
use super::*;
use cpal::{SampleFormat, SupportedBufferSize, SupportedStreamConfig};

const SOURCE: u64 = 4;
const RATE: u32 = 16_000;
/// 20 milliseconds at 16 kHz.
const PACKET: usize = 320;

fn ms(value: u64) -> Duration {
    Duration::from_millis(value)
}

fn at(nanos: u64) -> StreamInstant {
    StreamInstant::from_nanos(nanos)
}

fn stamp(capture: StreamInstant, frames: usize) -> InputStreamTimestamp {
    InputStreamTimestamp {
        capture,
        callback: capture
            .checked_add(Duration::from_nanos(frames as u64 * 62_500))
            .unwrap(),
    }
}

/// PCM16 values as the microphone would deliver them, from sample `first`.
fn pcm(first: usize, frames: usize) -> Vec<i16> {
    (first..first + frames)
        .map(|i| (i % 200) as i16 + 1)
        .collect()
}

/// Writes 20-millisecond packets from `from` to `to` milliseconds. `skew`
/// reports each odd packet one 100-nanosecond grid step early.
fn record(capture: &Capture, from: u64, to: u64, skew: bool) {
    for k in from / 20..to / 20 {
        let nanos = k * 20_000_000 - if skew && k % 2 == 1 { 100 } else { 0 };
        let samples = pcm(k as usize * PACKET, PACKET);
        capture.write(&samples, stamp(at(nanos), PACKET));
    }
}

fn hold() -> Hold {
    let config =
        SupportedStreamConfig::new(1, RATE, SupportedBufferSize::Unknown, SampleFormat::F32);
    Hold::new(SOURCE, &config).unwrap()
}

impl Ring {
    /// Removes the oldest packet, copying its samples into `into`.
    fn take(&mut self, into: &mut Vec<f32>) -> Option<Slot> {
        let slot = self.copy(0, into)?;
        self.pop();
        Some(slot)
    }
}

fn seqs(capture: &Capture) -> Vec<u64> {
    capture.ring().slots.iter().map(|slot| slot.seq).collect()
}

#[test]
fn packets_are_downmixed_and_read_back_in_order() {
    let capture = Capture::new(RATE, 2).unwrap();
    capture.write(&[1_000_i16, 3_000, -2_000, 0], stamp(at(0), 2));
    capture.write(&[0.5_f32, 0.25], stamp(at(125_000), 1));
    let four = Capture::new(RATE, 4).unwrap();
    four.write(&[0.5_f32, 0.25, 0.0, -0.25], stamp(at(0), 1));

    let mut into = Vec::new();
    let mut ring = capture.ring();
    assert_eq!(ring.get(0).unwrap().1, at(125_000));
    assert_eq!(ring.take(&mut into).unwrap().seq, 0);
    assert_eq!(into, [2_000.0 / 32_768.0, -1_000.0 / 32_768.0]);
    assert_eq!(ring.take(&mut into).unwrap().stamp.capture, at(125_000));
    assert_eq!(into, [0.375]);
    assert!(ring.take(&mut into).is_none());
    four.ring().take(&mut into).unwrap();
    assert_eq!(into, [0.125]);
}

#[test]
fn a_full_ring_drops_its_oldest_packets_without_allocating() {
    let capture = Capture::new(RATE, 1).unwrap();
    let (length, slots) = {
        let ring = capture.ring();
        (ring.samples.len(), ring.slots.capacity())
    };
    record(&capture, 0, 4_000, false);
    // Two seconds stay: the last hundred packets, in order and wrapping.
    assert_eq!(seqs(&capture), (100..200).collect::<Vec<_>>());
    let mut ring = capture.ring();
    assert_eq!((ring.samples.len(), ring.slots.capacity()), (length, slots));
    let mut into = Vec::new();
    ring.take(&mut into).unwrap();
    assert_eq!(
        into,
        pcm(100 * PACKET, PACKET)
            .iter()
            .map(|&s| f32::from(s) / 32_768.0)
            .collect::<Vec<_>>()
    );
    drop(ring);

    // Many short packets are bounded by the slot count.
    let short = Capture::new(RATE, 1).unwrap();
    for k in 0..600 {
        short.write(&[1_i16], stamp(at(k * 62_500), 1));
    }
    assert_eq!(short.ring().slots.len(), SLOTS);
}

#[test]
fn packets_the_ring_cannot_keep_leave_a_hole() {
    let capture = Capture::new(RATE, 2).unwrap();
    capture.write(&[1_i16, 2], stamp(at(0), 1));
    capture.write(&[1_i16, 2, 3], stamp(at(62_500), 1));
    capture.write(
        &vec![0_i16; 2 * (RATE as usize + 1)],
        stamp(at(125_000), RATE as usize + 1),
    );
    capture.gap();
    capture.write(&[1_i16, 2], stamp(at(2_000_000_000), 1));
    assert_eq!(seqs(&capture), [0, 4]);
    // A sample the converter would refuse drops its whole packet.
    capture.write(&[0.5_f32, f32::NAN], stamp(at(2_000_062_500), 1));
    capture.write(&[1_i16, 2], stamp(at(2_000_125_000), 1));
    assert_eq!(seqs(&capture), [0, 4, 6]);
    assert!(!capture.dead());
    capture.fail();
    assert!(capture.dead());
}

/// A hold from `start` to `end` milliseconds of stream time, released with
/// the physical times one millisecond wider.
struct Take {
    base: Instant,
    hold: Hold,
    press: Press,
    feeder: Feeder,
}

fn begin(start: u64) -> Take {
    let base = Instant::now();
    let mut hold = hold();
    let press = Press::issue(1, SOURCE).unwrap();
    let begun = hold.begin(
        press,
        base + ms(start),
        at(start * 1_000_000),
        at((start + 30_000) * 1_000_000),
    );
    assert_eq!(begun, Ok(true));
    Take {
        base,
        hold,
        press,
        feeder: Feeder::new(RATE).unwrap(),
    }
}

impl Take {
    fn feed(&mut self, capture: &Capture, upto: Upto, now: u64) {
        let now = self.base + ms(now);
        self.feeder
            .feed(capture, &mut self.hold, self.press, upto, now);
    }

    fn release(&mut self, end: u64) {
        self.hold
            .release(self.press, self.base + ms(end), at(end * 1_000_000));
    }

    fn poll(&mut self, now: u64) -> Option<Vec<i16>> {
        match self.hold.poll(self.base + ms(now)) {
            Outcome::Recording(recording) => Some(recording.into_audio().1.to_vec()),
            Outcome::Pending => None,
            other => panic!("unexpected outcome {other:?}"),
        }
    }
}

#[test]
fn a_hold_gets_exactly_the_packets_between_its_edges() {
    let capture = Capture::new(RATE, 1).unwrap();
    record(&capture, 0, 1_500, false);
    let mut take = begin(1_000);
    take.release(1_400);
    take.feed(&capture, Upto::Any, 1_450);
    assert_eq!(take.poll(1_450), Some(pcm(16_000, 6_400)));
    // Packets from the release on stay for the next press.
    assert_eq!(
        capture.ring().get(0).unwrap().0.stamp.capture,
        at(1_400_000_000)
    );
}

#[test]
fn packets_past_the_gate_wait_for_the_key() {
    let capture = Capture::new(RATE, 1).unwrap();
    record(&capture, 0, 1_500, false);
    let mut take = begin(1_000);
    take.feed(&capture, Upto::Gate(at(1_200_000_000)), 1_300);
    // Packets up to 1.2 s were pushed, later ones wait.
    assert_eq!(capture.ring().get(0).unwrap().1, at(1_220_000_000));
    take.release(1_300);
    take.feed(&capture, Upto::Any, 1_310);
    assert_eq!(take.poll(1_310), Some(pcm(16_000, 4_800)));
}

#[test]
fn a_hole_inside_a_hold_loses_it_but_a_hole_before_it_does_not() {
    let capture = Capture::new(RATE, 1).unwrap();
    record(&capture, 0, 500, false);
    capture.gap();
    record(&capture, 500, 1_500, false);
    let mut take = begin(1_000);
    take.release(1_400);
    take.feed(&capture, Upto::Any, 1_450);
    assert_eq!(take.poll(1_450), Some(pcm(16_000, 6_400)));

    let capture = Capture::new(RATE, 1).unwrap();
    record(&capture, 0, 1_200, false);
    capture.gap();
    record(&capture, 1_200, 1_500, false);
    let mut take = begin(1_000);
    take.release(1_400);
    take.feed(&capture, Upto::Any, 1_450);
    assert_eq!(
        take.hold.poll(take.base + ms(1_450)),
        Outcome::Discarded(take.press, Some(CaptureError::InputUnavailable))
    );
}

#[test]
fn audio_up_to_the_gate_never_passes_a_release_seen_later() {
    // An early-reported packet is admitted one grid step past its reported end.
    // Each gate lands exactly on the end of such a packet.
    for k in (11..27).step_by(2) {
        let base = Instant::now();
        let anchor = Anchor::sample(|| (base, at(0), base), 1, DEVICE_SLACK).unwrap();
        let capture = Capture::new(RATE, 1).unwrap();
        record(&capture, 0, 600, true);
        let press = base + ms(100);
        let (start, ceiling) = anchor.interval(press).unwrap();
        let mut hold = hold();
        let issued = Press::issue(1, SOURCE).unwrap();
        assert_eq!(hold.begin(issued, press, start, ceiling), Ok(true));
        let mut feeder = Feeder::new(RATE).unwrap();
        let through = base + ms((k + 1) * 20 + 1) + Duration::from_nanos(200);
        let gate = anchor.gate(through).unwrap();
        assert_eq!(gate, at((k + 1) * 20_000_000 - 100));
        feeder.feed(&capture, &mut hold, issued, Upto::Gate(gate), through);
        assert_eq!(capture.ring().get(0).unwrap().1, at((k + 2) * 20_000_000));
        // The release is observed only now, at the key time the gate allowed.
        hold.release(issued, through, anchor.bound(through).unwrap());
        feeder.feed(&capture, &mut hold, issued, Upto::Any, through);
        assert!(
            matches!(hold.poll(through), Outcome::Recording(_)),
            "packet {k}"
        );
    }
}

#[test]
fn a_packet_ends_after_its_last_frame_even_off_the_nanosecond_grid() {
    let capture = Capture::new(44_100, 1).unwrap();
    capture.write(&[1_i16], stamp(at(0), 1));
    // One frame at 44.1 kHz lasts 22,675.7 ns.
    assert_eq!(capture.ring().get(0).unwrap().1, at(22_676));
}

#[test]
fn a_packet_that_wraps_the_ring_reads_back_whole() {
    let capture = Capture::new(RATE, 1).unwrap();
    for k in 0..107 {
        capture.write(&pcm(k * 300, 300), stamp(at(k as u64 * 18_750_000), 300));
    }
    let mut ring = capture.ring();
    let mut into = Vec::new();
    let mut last = None;
    while let Some(slot) = ring.take(&mut into) {
        let expected: Vec<f32> = pcm(slot.seq as usize * 300, 300)
            .iter()
            .map(|&s| f32::from(s) / 32_768.0)
            .collect();
        assert_eq!(into, expected, "packet {}", slot.seq);
        last = Some(slot.seq);
    }
    assert_eq!(last, Some(106));
}

#[test]
fn a_hole_before_the_packet_that_opens_the_hold_is_harmless() {
    let capture = Capture::new(RATE, 1).unwrap();
    record(&capture, 0, 1_000, false);
    capture.gap();
    record(&capture, 1_000, 1_500, false);
    let mut take = begin(1_000);
    take.release(1_400);
    take.feed(&capture, Upto::Any, 1_450);
    assert_eq!(take.poll(1_450), Some(pcm(16_000, 6_400)));
}

#[test]
fn missing_opening_audio_loses_the_hold() {
    // The packet holding the hold's start was lost.
    let capture = Capture::new(RATE, 1).unwrap();
    record(&capture, 0, 1_000, false);
    capture.gap();
    record(&capture, 1_020, 1_500, false);
    let mut take = begin(1_010);
    take.release(1_400);
    take.feed(&capture, Upto::Any, 1_450);
    assert_eq!(
        take.hold.poll(take.base + ms(1_450)),
        Outcome::Discarded(take.press, Some(CaptureError::InputUnavailable))
    );

    // The ring no longer holds the hold's start.
    let capture = Capture::new(RATE, 1).unwrap();
    record(&capture, 0, 3_000, false);
    let mut take = begin(500);
    take.release(1_400);
    take.feed(&capture, Upto::Any, 1_450);
    assert_eq!(
        take.hold.poll(take.base + ms(1_450)),
        Outcome::Discarded(take.press, Some(CaptureError::InputUnavailable))
    );
}

#[test]
fn a_hole_after_the_release_is_harmless() {
    let capture = Capture::new(RATE, 1).unwrap();
    record(&capture, 0, 1_400, false);
    capture.gap();
    record(&capture, 1_420, 1_500, false);
    let mut take = begin(1_000);
    take.release(1_400);
    take.feed(&capture, Upto::Any, 1_450);
    assert_eq!(take.poll(1_450), Some(pcm(16_000, 6_400)));
}

#[test]
fn the_next_press_keeps_the_audio_after_a_release() {
    let capture = Capture::new(RATE, 1).unwrap();
    record(&capture, 0, 1_000, false);
    let mut first = begin(0);
    first.release(400);
    first.feed(&capture, Upto::Any, 450);
    assert!(first.poll(450).is_some());
    let mut next = begin(400);
    next.feeder = first.feeder;
    next.release(900);
    next.feed(&capture, Upto::Any, 950);
    assert_eq!(next.poll(950), Some(pcm(6_400, 8_000)));
}

#[test]
fn a_hole_between_holds_does_not_lose_the_next_one() {
    let capture = Capture::new(RATE, 1).unwrap();
    record(&capture, 0, 500, false);
    let mut first = begin(0);
    first.release(400);
    first.feed(&capture, Upto::Any, 450);
    assert!(first.poll(450).is_some());
    capture.gap();
    record(&capture, 500, 1_000, false);
    // The same feeder serves the next press.
    let mut next = begin(500);
    next.feeder = first.feeder;
    next.release(900);
    next.feed(&capture, Upto::Any, 950);
    assert_eq!(next.poll(950), Some(pcm(8_000, 6_400)));
}

#[test]
fn a_gap_in_idle_audio_before_the_hold_is_skipped() {
    // Pushing the stale packets around the gap would break their continuity.
    let capture = Capture::new(RATE, 1).unwrap();
    record(&capture, 0, 500, false);
    capture.gap();
    record(&capture, 520, 1_500, false);
    let mut take = begin(1_000);
    take.release(1_400);
    take.feed(&capture, Upto::Any, 1_450);
    assert_eq!(take.poll(1_450), Some(pcm(16_000, 6_400)));
}

#[test]
fn a_late_report_at_the_start_still_follows_the_packet_before() {
    let capture = Capture::new(RATE, 1).unwrap();
    record(&capture, 0, 980, false);
    capture.write(
        &pcm(49 * PACKET, PACKET),
        stamp(at(980_000_000 - 100), PACKET),
    );
    capture.write(
        &pcm(50 * PACKET, PACKET),
        stamp(at(1_000_000_000 + 100), PACKET),
    );
    record(&capture, 1_020, 1_500, false);
    let mut take = begin(1_000);
    take.release(1_400);
    take.feed(&capture, Upto::Any, 1_450);
    assert!(take.poll(1_450).is_some());
}

#[test]
fn a_press_inside_the_packet_that_ended_the_last_hold_keeps_its_opening() {
    let capture = Capture::new(RATE, 1).unwrap();
    record(&capture, 0, 1_000, false);
    let mut first = begin(0);
    first.release(410);
    first.feed(&capture, Upto::Any, 450);
    assert_eq!(first.poll(450), Some(pcm(0, 6_560)));
    // The packet from 400 to 420 also serves the next press.
    assert_eq!(
        capture.ring().get(0).unwrap().0.stamp.capture,
        at(400_000_000)
    );
    let mut next = begin(415);
    next.feeder = first.feeder;
    next.release(900);
    next.feed(&capture, Upto::Any, 950);
    assert_eq!(next.poll(950), Some(pcm(6_640, 7_760)));
}

/// Writes 20-millisecond packets from `from` to `to` milliseconds, each
/// reported one 100-nanosecond grid step early.
fn record_early(capture: &Capture, from: u64, to: u64) {
    for k in from / 20..to / 20 {
        let samples = pcm(k as usize * PACKET, PACKET);
        capture.write(&samples, stamp(at(k * 20_000_000 - 100), PACKET));
    }
}

#[test]
fn a_release_just_past_an_early_packet_still_completes() {
    // A hold that opens on an early packet ends one grid step short of the
    // packet before the release. The packet at the release closes it.
    let capture = Capture::new(RATE, 1).unwrap();
    record(&capture, 0, 20, false);
    record_early(&capture, 20, 1_400);
    record(&capture, 1_400, 1_500, false);
    let mut first = begin(1_000);
    first.release(1_400);
    first.feed(&capture, Upto::Any, 1_450);
    // The first frame sits one grid step before the start.
    assert_eq!(first.poll(1_450), Some(pcm(16_001, 6_399)));
    // The closing packet stays for the next press.
    assert_eq!(
        capture.ring().get(0).unwrap().0.stamp.capture,
        at(1_400_000_000)
    );

    // The same feeder closes the next hold the same way.
    record(&capture, 1_500, 2_000, false);
    record_early(&capture, 2_000, 2_400);
    record(&capture, 2_400, 2_500, false);
    let mut next = begin(2_000);
    next.feeder = first.feeder;
    next.release(2_400);
    next.feed(&capture, Upto::Any, 2_450);
    assert!(next.poll(2_450).is_some());
}

#[test]
fn audio_after_a_hold_that_reached_its_end_cannot_spoil_it() {
    let capture = Capture::new(RATE, 1).unwrap();
    record(&capture, 0, 1_420, false);
    // The packet after the release jumps its clock without a reported xrun.
    capture.write(&pcm(71 * PACKET, PACKET), stamp(at(1_421_000_000), PACKET));
    let mut take = begin(1_000);
    take.release(1_410);
    take.feed(&capture, Upto::Any, 1_450);
    assert_eq!(take.poll(1_450), Some(pcm(16_000, 6_560)));

    // A release on a packet boundary is reached by the packet before it.
    let capture = Capture::new(RATE, 1).unwrap();
    record(&capture, 0, 1_400, false);
    capture.write(&pcm(70 * PACKET, PACKET), stamp(at(1_401_000_000), PACKET));
    let mut take = begin(1_000);
    take.release(1_400);
    take.feed(&capture, Upto::Any, 1_450);
    assert_eq!(take.poll(1_450), Some(pcm(16_000, 6_400)));
}

#[test]
fn audio_that_jumps_back_after_a_complete_hold_cannot_spoil_it() {
    let capture = Capture::new(RATE, 1).unwrap();
    record(&capture, 0, 1_400, false);
    capture.write(&pcm(70 * PACKET, PACKET), stamp(at(1_390_000_000), PACKET));
    let mut take = begin(1_000);
    take.release(1_400);
    take.feed(&capture, Upto::Any, 1_450);
    assert_eq!(take.poll(1_450), Some(pcm(16_000, 6_400)));

    // An xrun after the end, then a packet reported a grid step early.
    let capture = Capture::new(RATE, 1).unwrap();
    record(&capture, 0, 1_400, false);
    capture.gap();
    capture.write(
        &pcm(70 * PACKET, PACKET),
        stamp(at(1_400_000_000 - 100), PACKET),
    );
    let mut take = begin(1_000);
    take.release(1_400);
    take.feed(&capture, Upto::Any, 1_450);
    assert_eq!(take.poll(1_450), Some(pcm(16_000, 6_400)));
}

#[test]
fn a_hole_where_the_closing_packet_belongs_loses_the_hold() {
    let capture = Capture::new(RATE, 1).unwrap();
    record(&capture, 0, 20, false);
    record_early(&capture, 20, 1_400);
    capture.gap();
    record(&capture, 1_400, 1_500, false);
    let mut take = begin(1_000);
    take.release(1_400);
    take.feed(&capture, Upto::Any, 1_450);
    assert_eq!(
        take.hold.poll(take.base + ms(1_450)),
        Outcome::Discarded(take.press, Some(CaptureError::InputUnavailable))
    );
}

/// A hold whose press opened the stream.
fn begin_and_open(start: u64) -> Take {
    let mut take = begin(start);
    take.feeder.opened_by_press = true;
    take
}

#[test]
fn a_press_that_opened_the_stream_starts_at_its_first_packet() {
    let capture = Capture::new(RATE, 1).unwrap();
    record(&capture, 520, 1_500, false);
    let mut take = begin_and_open(300);
    take.release(1_400);
    take.feed(&capture, Upto::Any, 1_450);
    assert_eq!(take.poll(1_450), Some(pcm(8_320, 14_080)));

    // A stream that was open before the press has lost that audio.
    let capture = Capture::new(RATE, 1).unwrap();
    record(&capture, 520, 1_500, false);
    let mut take = begin(300);
    take.release(1_400);
    take.feed(&capture, Upto::Any, 1_450);
    assert_eq!(
        take.hold.poll(take.base + ms(1_450)),
        Outcome::Discarded(take.press, Some(CaptureError::InputUnavailable))
    );
}

#[test]
fn a_gap_while_the_stream_opens_does_not_lose_the_press_that_opened_it() {
    // A reported gap, a time that jumps ahead, and both, as the stream settles.
    for (reported, jump) in [(true, 0), (false, 100), (true, 100)] {
        let capture = Capture::new(RATE, 1).unwrap();
        record(&capture, 1_000, 1_040, false);
        if reported {
            capture.gap();
        }
        record(&capture, 1_040 + jump, 1_060 + jump, false);
        if reported && jump != 0 {
            // SoundWire had a gap and a jump on one open.
            record(&capture, 1_200, 1_220, false);
        }
        record(&capture, 1_220, 1_500, false);
        let mut take = begin_and_open(900);
        take.release(1_400);
        take.feed(&capture, Upto::Any, 1_450);
        let taken = take.poll(1_450).expect("the hold goes on");
        // It ends where the key went up, and holds only audio without a gap.
        assert_eq!(taken.last(), pcm(0, 1_400 * 16).last());
        assert!(taken.len() >= 180 * 16, "{}", taken.len());
        let from = 1_400 * 16 - taken.len();
        assert_eq!(taken, pcm(from, taken.len()), "{reported} {jump}");
    }
}

#[test]
fn a_second_press_while_the_stream_opens_goes_on_after_a_gap_too() {
    let capture = Capture::new(RATE, 1).unwrap();
    record(&capture, 1_000, 1_200, false);
    let mut first = begin_and_open(900);
    first.release(1_180);
    first.feed(&capture, Upto::Any, 1_200);
    assert_eq!(first.poll(1_200), Some(pcm(16_000, 180 * 16)));
    capture.gap();
    record(&capture, 1_240, 1_500, false);
    let mut second = begin(1_210);
    second.feeder = first.feeder;
    second.release(1_400);
    second.feed(&capture, Upto::Any, 1_450);
    assert_eq!(second.poll(1_450), Some(pcm(1_240 * 16, 160 * 16)));
}

#[test]
fn a_time_that_jumps_back_while_the_stream_opens_does_not_lose_the_press() {
    let capture = Capture::new(RATE, 1).unwrap();
    // The first packet is stamped 200 ms late.
    capture.write(&pcm(0, PACKET), stamp(at(1_200_000_000), PACKET));
    record(&capture, 1_020, 1_500, false);
    let mut take = begin_and_open(900);
    take.feed(&capture, Upto::Gate(at(1_300_000_000)), 1_310);
    take.release(1_400);
    take.feed(&capture, Upto::Any, 1_450);
    assert_eq!(take.poll(1_450), Some(pcm(1_020 * 16, 380 * 16)));
}

#[test]
fn a_gap_after_the_release_was_applied_keeps_the_release() {
    let capture = Capture::new(RATE, 1).unwrap();
    record(&capture, 1_000, 1_100, false);
    let mut take = begin_and_open(900);
    take.release(1_290);
    take.feed(&capture, Upto::Any, 1_295);
    capture.gap();
    record(&capture, 1_120, 1_300, false);
    take.feed(&capture, Upto::Any, 1_300);
    assert_eq!(take.poll(1_300), Some(pcm(1_120 * 16, 170 * 16)));
}

#[test]
fn a_later_gap_still_loses_the_press_that_opened_the_stream() {
    let lost = |take: &mut Take| {
        assert_eq!(
            take.hold.poll(take.base + ms(1_950)),
            Outcome::Discarded(take.press, Some(CaptureError::InputUnavailable))
        );
    };
    for (gap, kept) in [(1_500, true), (1_520, false)] {
        let capture = Capture::new(RATE, 1).unwrap();
        record(&capture, 1_000, gap, false);
        capture.gap();
        record(&capture, gap + 20, 2_000, false);
        let mut take = begin_and_open(900);
        take.release(1_900);
        take.feed(&capture, Upto::Any, 1_950);
        if kept {
            let from = (gap as usize + 20) * 16;
            assert_eq!(take.poll(1_950), Some(pcm(from, 1_900 * 16 - from)));
        } else {
            lost(&mut take);
        }
    }
    // A gap that swallows the release.
    let capture = Capture::new(RATE, 1).unwrap();
    record(&capture, 1_000, 1_100, false);
    capture.gap();
    record(&capture, 1_920, 2_000, false);
    let mut take = begin_and_open(900);
    take.release(1_900);
    take.feed(&capture, Upto::Any, 1_950);
    lost(&mut take);
    // A stream that was already open gets no such grace.
    let capture = Capture::new(RATE, 1).unwrap();
    record(&capture, 0, 100, false);
    capture.gap();
    record(&capture, 120, 400, false);
    let mut take = begin(50);
    take.release(300);
    take.feed(&capture, Upto::Any, 320);
    assert_eq!(
        take.hold.poll(take.base + ms(320)),
        Outcome::Discarded(take.press, Some(CaptureError::InputUnavailable))
    );
}

#[test]
fn only_the_first_packet_kept_may_start_after_the_press() {
    // An xrun and a malformed packet before it do not count.
    let capture = Capture::new(RATE, 1).unwrap();
    capture.gap();
    capture.write(&[0.5_f32, f32::NAN], stamp(at(500_000_000), 2));
    record(&capture, 520, 1_500, false);
    let mut take = begin_and_open(300);
    take.release(1_400);
    take.feed(&capture, Upto::Any, 1_450);
    assert_eq!(take.poll(1_450), Some(pcm(8_320, 14_080)));

    let lost = |capture: &Capture, start: u64| {
        let mut take = begin_and_open(start);
        take.release(1_400);
        take.feed(capture, Upto::Any, 1_450);
        assert_eq!(
            take.hold.poll(take.base + ms(1_450)),
            Outcome::Discarded(take.press, Some(CaptureError::InputUnavailable))
        );
    };
    // A hole where a later hold starts.
    let capture = Capture::new(RATE, 1).unwrap();
    record(&capture, 0, 1_000, false);
    capture.gap();
    record(&capture, 1_020, 1_500, false);
    lost(&capture, 1_010);
    // The ring no longer holds the hold's start.
    let capture = Capture::new(RATE, 1).unwrap();
    record(&capture, 0, 3_000, false);
    lost(&capture, 500);
}

/// Real drivers stamp packets unevenly, while no audio is missing. Ten-millisecond
/// packets at 48 kHz, each reported late by the next of `late`, in nanoseconds.
fn uneven(late: &[u64]) -> Capture {
    let capture = Capture::new(48_000, 1).unwrap();
    for k in 0..150 {
        let nanos = 1_000_000_000 + k * 10_000_000 + late[k as usize % late.len()];
        let callback = at(1_000_000_000 + (k + 1) * 10_000_000);
        let stamp = InputStreamTimestamp {
            capture: at(nanos),
            callback,
        };
        capture.write(&[1_000_i16; 480], stamp);
    }
    capture
}

#[test]
fn uneven_timestamps_do_not_lose_a_hold() {
    for late in [
        &[0, 20_000, 5_000][..],
        &[0, 400_000, 100_000, 900_000],
        // Wine's clock, which reports a packet up to 13 ms off.
        &[0, 13_000_000, 2_000_000, 7_000_000],
    ] {
        let capture = uneven(late);
        let config =
            SupportedStreamConfig::new(1, 48_000, SupportedBufferSize::Unknown, SampleFormat::F32);
        let base = Instant::now();
        let mut hold = Hold::new(SOURCE, &config).unwrap();
        let press = Press::issue(1, SOURCE).unwrap();
        let begun = hold.begin(
            press,
            base + ms(1_500),
            at(1_500_000_000),
            at(31_500_000_000),
        );
        assert_eq!(begun, Ok(true));
        let mut feeder = Feeder::new(48_000).unwrap();
        let gate = Upto::Gate(at(1_900_000_000));
        feeder.feed(&capture, &mut hold, press, gate, base + ms(1_950));
        hold.release(press, base + ms(2_000), at(2_000_000_000));
        feeder.feed(&capture, &mut hold, press, Upto::Any, base + ms(2_010));
        match hold.poll(base + ms(2_010)) {
            // Uneven stamps may trim a frame at an edge, and never add one.
            Outcome::Recording(recording) => {
                let samples = recording.samples();
                assert!((7_990..=8_000).contains(&samples), "{late:?}: {samples}");
            }
            other => panic!("{late:?}: {other:?}"),
        };
    }
}

/// The capture times of 48 kHz packets of 10 milliseconds, as the ring keeps them.
fn kept(stamps: impl IntoIterator<Item = u64>) -> Vec<(u64, u64)> {
    let mut ring = Ring::new(48_000, 1).unwrap();
    let mut seq = 0;
    let mut kept = Vec::new();
    for nanos in stamps {
        if !ring.write(seq, &[0_i16; 480], stamp(at(nanos), 480)) {
            seq += 1;
            assert!(ring.write(seq, &[0_i16; 480], stamp(at(nanos), 480)));
        }
        let capture = ring.slots.back().unwrap().stamp.capture;
        kept.push((seq, capture.as_nanos() as u64));
        seq += 1;
    }
    kept
}

#[test]
fn even_stamps_stay_and_a_drifting_device_is_followed() {
    let even = (0..100).map(|k| k * 10_000_000);
    assert!(kept(even.clone()).into_iter().map(|(_, at)| at).eq(even));
    // A device clock 200 ppm off for 30 seconds, which adds up to 6 ms.
    for packet in [9_998_000, 10_002_000] {
        for (k, (seq, at)) in kept((0..3_000).map(|k| k * packet)).into_iter().enumerate() {
            assert_eq!(seq, k as u64);
            assert!(at.abs_diff(k as u64 * packet) <= 1, "{k}: {at}");
        }
    }
}

#[test]
fn a_stamp_that_jumps_leaves_a_hole() {
    // 20 ms off is uneven, and one step more is missing audio.
    let one = |off: u64| kept([0, 10_000_000, 20_000_000 + off]);
    assert_eq!(one(20_000_000)[2], (2, 20_002_500));
    assert_eq!(one(20_000_100)[2], (3, 40_000_100));
    // So is a clock that goes back.
    assert_eq!(kept([100_000_000, 80_000_000])[1], (2, 80_000_000));
}

#[test]
fn one_bad_first_time_does_not_shift_a_later_hold() {
    for first in [987_000_000, 1_013_000_000] {
        let capture = Capture::new(RATE, 1).unwrap();
        for k in 50..100 {
            let nanos = if k == 50 { first } else { k * 20_000_000 };
            // Each sample says when it was captured, in 16ths of a millisecond.
            let samples: Vec<i16> = (k as i16 * 320..).take(PACKET).collect();
            capture.write(&samples, stamp(at(nanos), PACKET));
        }
        let mut take = begin(1_500);
        take.feed(&capture, Upto::Gate(at(1_700_000_000)), 1_750);
        take.release(1_800);
        take.feed(&capture, Upto::Any, 1_850);
        let taken = take.poll(1_850).unwrap();
        // Half a millisecond is 8 samples. The clock moved less than that while the
        // ring filled.
        assert!(taken[0].abs_diff(24_000) <= 8, "{first}: {}", taken[0]);
        let last = taken[taken.len() - 1];
        assert!(last.abs_diff(28_799) <= 8, "{first}: {last}");
    }
}

#[test]
fn a_hole_keeps_the_packets_before_it_where_they_were() {
    let capture = Capture::new(RATE, 1).unwrap();
    record(&capture, 0, 100, false);
    capture.gap();
    for (k, late) in [(5, 9_000_000), (6, 0), (7, 0)] {
        capture.write(&pcm(0, PACKET), stamp(at(k * 20_000_000 + late), PACKET));
    }
    let mut ring = capture.ring();
    ring.align();
    let starts: Vec<u64> = (0..8)
        .map(|index| ring.get(index).unwrap().0.stamp.capture.as_nanos() as u64)
        .collect();
    assert_eq!(starts[..5], [0, 20, 40, 60, 80].map(|ms| ms * 1_000_000));
    // The clock has followed the later times by 5 microseconds a packet.
    for (k, start) in (5..).zip(&starts[5..]) {
        assert!(start.abs_diff(k * 20_000_000) <= 10_000, "{k}: {start}");
    }
}

#[test]
fn a_quick_second_press_keeps_the_clock() {
    for late in [0, 13_000_000] {
        let capture = Capture::new(RATE, 1).unwrap();
        let write = |from: u64, to: u64, late: u64| {
            for k in from..to {
                // Each sample says when it was captured, in 16ths of a millisecond.
                let samples: Vec<i16> = (k as i16 * 320..).take(PACKET).collect();
                capture.write(&samples, stamp(at(k * 20_000_000 + late), PACKET));
            }
        };
        // The first hold takes every packet with an even time.
        write(0, 50, 0);
        let mut first = begin(500);
        first.feed(&capture, Upto::Gate(at(900_000_000)), 950);
        first.release(1_000);
        first.feed(&capture, Upto::Any, 1_000);
        assert!(first.poll(1_000).is_some());
        // The second press finds only the two that follow.
        write(50, 52, late);
        let mut second = begin(1_010);
        second.feed(&capture, Upto::Gate(at(1_035_000_000)), 1_040);
        write(52, 70, 0);
        second.release(1_300);
        second.feed(&capture, Upto::Any, 1_350);
        let taken = second.poll(1_350).unwrap();
        assert!(taken[0].abs_diff(16_160) <= 8, "{late}: {}", taken[0]);
        let last = taken[taken.len() - 1];
        assert!(last.abs_diff(20_799) <= 8, "{late}: {last}");
    }
}

#[test]
fn reported_gaps_and_jumps_are_counted_apart() {
    let capture = Capture::new(RATE, 1).unwrap();
    record(&capture, 0, 40, false);
    assert_eq!(capture.losses(), Losses::default());
    capture.gap();
    capture.gap();
    // After a reported gap, a later time is no jump.
    record(&capture, 100, 120, false);
    record(&capture, 160, 180, false);
    // The end of the stream is neither.
    capture.fail();
    // The last was the jump, after three packets.
    let losses = Losses {
        xruns: 2,
        jumps: 1,
        after: 60,
    };
    assert_eq!(capture.losses(), losses);
    capture.gap();
    assert_eq!(capture.losses().after, 80);
}

#[test]
fn the_microphone_is_steady_after_audio_without_a_gap() {
    // From before the audio, so that a slow test does not look like a stall.
    let now = Instant::now();
    let capture = Capture::new(RATE, 1).unwrap();
    assert!(!capture.steady(now));
    record(&capture, 0, 180, false);
    assert!(!capture.steady(now));
    record(&capture, 180, 200, false);
    assert!(capture.steady(now));
    // A gap, reported or not, starts over.
    capture.gap();
    assert!(!capture.steady(now));
    record(&capture, 260, 440, false);
    assert!(!capture.steady(now));
    record(&capture, 440, 460, false);
    assert!(capture.steady(now));
    record(&capture, 520, 540, false);
    assert!(!capture.steady(now));
    record(&capture, 540, 720, false);
    assert!(capture.steady(now));
    capture.fail();
    assert!(!capture.steady(now));
}

#[test]
fn a_microphone_that_keeps_losing_audio_is_not_steady() {
    let now = Instant::now();
    // Where AirPods lost audio (#707).
    let capture = Capture::new(RATE, 1).unwrap();
    let mut from = 0;
    for gap in [60, 180, 300, 420, 540] {
        for at in (from..gap).step_by(20) {
            record(&capture, at, at + 20, false);
            assert!(!capture.steady(now), "{at}");
        }
        capture.gap();
        from = gap + 20;
    }
    record(&capture, from, from + 200, false);
    assert!(capture.steady(now));
}

#[test]
fn a_microphone_that_goes_quiet_without_an_error_is_not_steady() {
    let now = Instant::now();
    let capture = Capture::new(RATE, 1).unwrap();
    record(&capture, 0, 400, false);
    assert!(capture.steady(now));
    assert!(!capture.steady(Instant::now() + STALLED));
    // A packet that cannot be kept is a gap too.
    capture.write(&[f32::NAN], stamp(at(400_000_000), 1));
    assert!(!capture.steady(now));
}
