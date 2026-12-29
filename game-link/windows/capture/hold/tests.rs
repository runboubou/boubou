use super::super::tests::{SOURCE, at, callback, collect, config, packet_time};
use super::*;
use crate::windows::turn::{Holds, Script};
use boubou_runtime::audio::MAX_TURN_SAMPLES;

const PRESS: Press = Press {
    owner: 1,
    source: SOURCE,
    sequence: 1,
};

const CEILING_NS: u64 = 30_000_000_000;
const NATIVE_PERIOD: u64 = 62_500;

fn ms(value: u64) -> Duration {
    Duration::from_millis(value)
}

fn hold(rate: u32) -> Hold {
    Hold::new(SOURCE, &config(rate, 1, SampleFormat::I16)).unwrap()
}

#[test]
fn releases_once_after_capture_reaches_both_edges() {
    let now = Instant::now();
    let mut hold = hold(16_000);
    let start = at(62_500);
    let end = at(4 * 62_500);
    assert_eq!(hold.begin(PRESS, now, start, at(30_000_000_000)), Ok(true));
    hold.release(PRESS, now + ms(1), end);
    assert_eq!(hold.poll(now + ms(40)), Outcome::Pending);
    hold.push(
        PRESS,
        &[99_i16, 1, 2, 3, 99],
        &callback(0, 40_000_000),
        now + ms(40),
    );
    assert_eq!(
        hold.poll(now + ms(40)),
        Outcome::Recording(Recording {
            press: PRESS,
            start,
            end,
            samples: &[1, 2, 3],
            frame_times: &[start],
            reason: EndReason::Released,
            capacity_limited: false,
        })
    );
    hold.release(PRESS, now + ms(1), end);
    assert_eq!(hold.poll(now + ms(40)), Outcome::Pending);
}

#[test]
fn cancellation_and_loss_clear_provisional_audio_for_reuse() {
    let now = Instant::now();
    let mut hold = hold(16_000);
    let start = at(0);
    let end = at(20_000_000);
    let ceiling = at(30_000_000_000);
    let samples_ptr = hold.storage.samples.as_ptr();
    let times_ptr = hold.storage.frame_times.as_ptr();

    assert_eq!(hold.begin(PRESS, now, start, ceiling), Ok(true));
    hold.push(PRESS, &[99_i16; 320], &callback(0, 0), now);
    hold.cancel(PRESS);
    assert_eq!(hold.poll(now), Outcome::Discarded(PRESS, None));
    assert_eq!(hold.begin(PRESS, now, start, ceiling), Ok(false));

    let next = Press {
        sequence: 2,
        ..PRESS
    };
    assert_eq!(hold.begin(next, now, start, ceiling), Ok(true));
    hold.input_lost(next);
    assert_eq!(
        hold.poll(now),
        Outcome::Discarded(next, Some(CaptureError::InputUnavailable))
    );

    let next = Press {
        sequence: 3,
        ..PRESS
    };
    assert_eq!(hold.begin(next, now, start, ceiling), Ok(true));
    hold.push(next, &[7_i16; 320], &callback(0, 0), now);
    assert_eq!(hold.poll(now), Outcome::Pending);
    hold.release(next, now + ms(20), end);
    assert!(
        matches!(hold.poll(now + ms(20)), Outcome::Recording(recording) if recording.samples == [7; 320])
    );
    assert_eq!(hold.storage.samples.as_ptr(), samples_ptr);
    assert_eq!(hold.storage.frame_times.as_ptr(), times_ptr);
}

#[test]
fn rejects_late_reversed_and_contradictory_release() {
    let base = Instant::now();
    for (event_time, end_ns) in [
        (base, 40_000_000),          // Original event precedes the press.
        (base + ms(41), 19_999_999), // Behind already admitted native audio.
        (base + ms(41), 1),          // Before the conservative start.
    ] {
        let start = at(2);
        let mut hold = hold(48_000);
        hold.begin(PRESS, base + ms(1), start, at(CEILING_NS))
            .unwrap();
        hold.push(PRESS, &[12_i16; 1_920], &callback(0, 0), base + ms(40));
        assert_eq!(hold.storage.samples.len(), OUTPUT_FRAME);
        hold.release(PRESS, event_time, at(end_ns));
        assert_eq!(
            hold.poll(base + ms(41)),
            Outcome::Discarded(PRESS, Some(CaptureError::InvalidInterval))
        );
        assert!(hold.storage.samples.is_empty());
    }
    for (second_at, second_bound) in [
        (base + MAX_HOLD + ms(1), at(CEILING_NS + 1)),
        (base + MAX_HOLD, at(CEILING_NS + 2)),
    ] {
        let mut hold = hold(16_000);
        hold.begin(PRESS, base, at(0), at(CEILING_NS)).unwrap();
        hold.release(PRESS, base + MAX_HOLD, at(CEILING_NS + 1));
        assert_eq!(hold.poll(base + MAX_HOLD), Outcome::Pending);
        hold.release(PRESS, second_at, second_bound);
        assert_eq!(
            hold.poll(base + MAX_HOLD + ms(1)),
            Outcome::Discarded(PRESS, Some(CaptureError::InvalidInterval))
        );
    }
}

#[test]
fn press_identity_survives_repeat_replacement_and_same_stream_stale_work() {
    let base = Instant::now();
    let mut hold = hold(16_000);
    let next = Press {
        sequence: 3,
        ..PRESS
    };
    let successor = Press {
        sequence: 2,
        ..PRESS
    };
    let other_owner = Press {
        owner: 2,
        sequence: 4,
        ..PRESS
    };
    let ceiling = at(CEILING_NS);
    hold.begin(PRESS, base, at(0), ceiling).unwrap();
    hold.push(PRESS, &[1_i16; 320], &callback(0, 0), base + ms(20));
    assert_eq!(
        hold.begin(PRESS, base + ms(20), at(100), ceiling),
        Ok(false)
    );
    assert_eq!(
        hold.begin(successor, base + ms(20), at(0), ceiling),
        Ok(true)
    );
    hold.input_lost(PRESS);
    hold.release(successor, base + ms(25), at(5_000_000));
    hold.release(successor, base + ms(25), at(5_000_000));
    assert_eq!(hold.poll(base + ms(25)), Outcome::Pending);
    assert_eq!(hold.begin(next, base + ms(26), at(0), ceiling), Ok(true));
    assert_eq!(
        hold.begin(other_owner, base + ms(27), at(0), ceiling),
        Ok(true)
    );
    for stale in [
        PRESS,
        successor,
        next,
        Press {
            source: 3,
            ..other_owner
        },
    ] {
        hold.push(stale, &[] as &[i16], &callback(0, 0), base + ms(1000));
        hold.release(stale, base, at(0));
        hold.cancel(stale);
        hold.input_lost(stale);
        assert_eq!(hold.begin(stale, base + ms(27), at(0), ceiling), Ok(false));
    }
    let fresh = Press {
        sequence: 5,
        ..other_owner
    };
    assert_eq!(
        hold.begin(Press { source: 3, ..fresh }, base + ms(28), at(0), ceiling),
        Ok(false)
    );
    hold.release(other_owner, base + ms(47), at(20_000_000));
    hold.push(other_owner, &[2_i16; 320], &callback(0, 0), base + ms(47));
    assert!(matches!(
        hold.poll(base + ms(47)),
        Outcome::Recording(recording) if recording.press == other_owner && recording.samples == [2; 320]
    ));
    assert_eq!(hold.begin(fresh, base + ms(48), at(0), ceiling), Ok(true));
}

#[test]
fn clock_poll_expires_missing_or_stalled_capture_even_without_another_packet() {
    let base = Instant::now();
    let ceiling = at(CEILING_NS);
    for release in [None, Some(base + ms(20))] {
        let expiry = release.unwrap_or(base + MAX_HOLD) + DRAIN_WAIT;
        let mut hold = hold(16_000);
        hold.begin(PRESS, base, at(0), ceiling).unwrap();
        if let Some(release) = release {
            hold.release(PRESS, release, at(20_000_000));
        }
        assert_eq!(hold.poll(expiry - ms(2)), Outcome::Pending);
        hold.push(PRESS, &[7_i16; 319], &callback(0, 0), expiry - ms(1));
        assert_eq!(hold.poll(expiry - ms(1)), Outcome::Pending);
        assert_eq!(
            hold.poll(expiry),
            Outcome::Discarded(PRESS, Some(CaptureError::DrainExpired))
        );
        assert_eq!(hold.poll(expiry + ms(1)), Outcome::Pending);
    }

    let mut hold = hold(16_000);
    hold.begin(PRESS, base, at(0), ceiling).unwrap();
    assert_eq!(
        hold.poll(base + MAX_HOLD + DRAIN_WAIT),
        Outcome::Discarded(PRESS, Some(CaptureError::DrainExpired))
    );
}

#[test]
fn expiry_is_checked_before_accepting_a_packet_or_exposing_completed_audio() {
    let base = Instant::now();
    for (packet_ms, poll_ms) in [(119, 119), (119, 120), (120, 120), (121, 121)] {
        let mut hold = hold(16_000);
        hold.begin(PRESS, base, at(0), at(CEILING_NS)).unwrap();
        hold.release(PRESS, base + ms(20), at(20_000_000));
        hold.push(PRESS, &[7_i16; 320], &callback(0, 0), base + ms(packet_ms));
        match hold.poll(base + ms(poll_ms)) {
            Outcome::Recording(recording) if poll_ms < 120 => {
                assert_eq!(recording.samples, [7; 320])
            }
            Outcome::Discarded(PRESS, Some(CaptureError::DrainExpired)) if poll_ms >= 120 => {}
            outcome => panic!("unexpected outcome at {packet_ms}/{poll_ms}: {outcome:?}"),
        }
    }

    // A queued break preserves its original expiry even after an intervening poll.
    for malformed in [false, true] {
        let mut hold = hold(16_000);
        hold.begin(PRESS, base, at(0), at(CEILING_NS)).unwrap();
        assert_eq!(hold.poll(base + ms(119)), Outcome::Pending);
        hold.release(PRESS, base + ms(20), at(20_000_000));
        if malformed {
            hold.push(PRESS, &[] as &[i16], &callback(0, 0), base + ms(120));
        }
        assert_eq!(
            hold.poll(base + ms(120)),
            Outcome::Discarded(PRESS, Some(CaptureError::DrainExpired))
        );
    }
}

#[test]
fn limit_needs_owner_confirmation_and_matching_release_before_the_next_press() {
    let base = Instant::now();
    let deadline = base + MAX_HOLD;
    let mut hold = hold(16_000);
    let next = Press {
        sequence: 2,
        ..PRESS
    };
    // A conservative start near the deadline makes a short fixture for the limit.
    let start = CEILING_NS - 2 * NATIVE_PERIOD;
    let ceiling = at(CEILING_NS);
    hold.begin(PRESS, base, at(start), ceiling).unwrap();
    hold.push(
        PRESS,
        &[7_i16, 8, 99],
        &callback(start, 0),
        deadline - ms(1),
    );
    assert_eq!(hold.poll(deadline - ms(1)), Outcome::Pending);
    assert_eq!(
        hold.poll(deadline),
        Outcome::Recording(Recording {
            press: PRESS,
            start: at(start),
            end: ceiling,
            samples: &[7, 8],
            frame_times: &[at(start)],
            reason: EndReason::Limit,
            capacity_limited: false,
        })
    );
    for stale in [next, Press { source: 3, ..PRESS }] {
        hold.release(stale, deadline, ceiling);
        hold.cancel(stale);
        hold.input_lost(stale);
    }
    assert_eq!(
        hold.begin(next, deadline + ms(1), ceiling, ceiling),
        Ok(false)
    );
    // Even an earlier queued break with a bound before the start re-arms.
    hold.release(PRESS, deadline - ms(1), at(start - 1));
    assert_eq!(hold.poll(deadline + ms(1)), Outcome::Pending);
    assert_eq!(
        hold.begin(next, deadline + ms(1), ceiling, ceiling),
        Ok(false)
    );
    let fresh = Press {
        sequence: 3,
        ..PRESS
    };
    assert_eq!(
        hold.begin(fresh, deadline + ms(1), ceiling, ceiling),
        Ok(true)
    );
}

#[test]
fn late_invalidation_leaves_automatically_completed_press_awaiting_release() {
    let base = Instant::now();
    let deadline = base + MAX_HOLD;
    let start = CEILING_NS - 2 * NATIVE_PERIOD;
    let ceiling = at(CEILING_NS);
    for invalidate in [Hold::cancel, Hold::input_lost] {
        for (sample, fresh_owner) in [(0_i16, PRESS.owner), (7, PRESS.owner), (7, 2)] {
            let mut capture = hold(16_000);
            assert_eq!(capture.begin(PRESS, base, at(start), ceiling), Ok(true));
            capture.push(PRESS, &[sample; 2], &callback(start, 0), deadline);
            if sample == 0 {
                assert_eq!(
                    capture.poll(deadline),
                    Outcome::Empty(PRESS, EndReason::Limit)
                );
            } else {
                assert!(matches!(
                    capture.poll(deadline),
                    Outcome::Recording(recording)
                        if recording.press == PRESS && recording.reason == EndReason::Limit
                ));
            }

            invalidate(&mut capture, PRESS);
            assert_eq!(capture.poll(deadline), Outcome::Pending);
            let next = Press {
                sequence: 2,
                ..PRESS
            };
            assert_eq!(capture.begin(next, deadline, ceiling, ceiling), Ok(false));
            if fresh_owner == PRESS.owner {
                capture.release(PRESS, deadline, ceiling);
            }
            let fresh = Press {
                owner: fresh_owner,
                sequence: 3,
                ..PRESS
            };
            assert_eq!(capture.begin(fresh, deadline, ceiling, ceiling), Ok(true));
        }
    }
}

#[test]
fn limit_drains_and_a_coincident_release_keeps_its_earlier_safe_bound() {
    let base = Instant::now();
    let deadline = base + MAX_HOLD;
    for release_at in [None, Some(deadline - ms(1)), Some(deadline)] {
        let mut hold = hold(16_000);
        let start = CEILING_NS - 2 * NATIVE_PERIOD;
        let ceiling = at(CEILING_NS);
        hold.begin(PRESS, base, at(start), ceiling).unwrap();
        if let Some(release_at) = release_at {
            hold.release(PRESS, release_at, at(start + NATIVE_PERIOD));
        }
        assert_eq!(hold.poll(deadline), Outcome::Pending);
        hold.push(
            PRESS,
            &[7_i16, 8, 99],
            &callback(start, 0),
            deadline + ms(1),
        );
        let Outcome::Recording(recording) = hold.poll(deadline + ms(1)) else {
            panic!("capture did not finish through the limit");
        };
        assert_eq!(
            recording.samples,
            if release_at.is_some() {
                &[7][..]
            } else {
                &[7, 8]
            }
        );
        assert_eq!(
            recording.reason,
            if release_at == Some(deadline - ms(1)) {
                EndReason::Released
            } else {
                EndReason::Limit
            }
        );
    }
}

#[test]
fn queued_press_and_release_keep_original_times_across_polls() {
    let base = Instant::now();
    let mut hold = hold(16_000);
    assert_eq!(hold.poll(base + ms(10)), Outcome::Pending);
    assert_eq!(
        hold.begin(PRESS, base + ms(5), at(0), at(CEILING_NS)),
        Ok(true)
    );
    assert_eq!(hold.poll(base + ms(30)), Outcome::Pending);
    hold.release(PRESS, base + ms(25), at(20_000_000));
    let mut packet = [7_i16; 321];
    packet[320] = 99;
    hold.push(PRESS, &packet, &callback(0, 0), base + ms(31));
    assert!(matches!(
        hold.poll(base + ms(31)),
        Outcome::Recording(recording) if recording.samples == [7; 320]
    ));
    hold.release(PRESS, base + ms(25), at(20_000_000));
    assert_eq!(hold.poll(base + ms(32)), Outcome::Pending);
}

#[test]
fn rejects_processing_before_a_poll_push_or_applied_release() {
    let base = Instant::now();
    for (reverse_push, applied_release) in [(true, false), (false, false), (false, true)] {
        let mut capture = hold(16_000);
        capture.begin(PRESS, base, at(0), at(CEILING_NS)).unwrap();
        capture.push(PRESS, &[7_i16; 320], &callback(0, 0), base + ms(18));
        let outcome = if reverse_push {
            assert_eq!(capture.poll(base + ms(20)), Outcome::Pending);
            capture.push(PRESS, &[8_i16], &callback(20_000_000, 0), base + ms(19));
            capture.poll(base + ms(21))
        } else {
            if applied_release {
                capture.release(PRESS, base + ms(20), at(20_000_000));
            } else {
                capture.push(PRESS, &[8_i16], &callback(20_000_000, 0), base + ms(20));
            }
            capture.poll(base + ms(19))
        };
        assert_eq!(
            outcome,
            Outcome::Discarded(PRESS, Some(CaptureError::InvalidClock))
        );
    }

    let mut capture = hold(16_000);
    assert_eq!(capture.poll(base + ms(20)), Outcome::Pending);
    capture.begin(PRESS, base, at(0), at(CEILING_NS)).unwrap();
    assert_eq!(
        capture.poll(base + ms(19)),
        Outcome::Discarded(PRESS, Some(CaptureError::InvalidClock))
    );
}

#[test]
fn rejects_first_processing_tick_before_the_press() {
    let base = Instant::now();
    for push_first in [false, true] {
        let mut capture = hold(16_000);
        assert_eq!(
            capture.begin(PRESS, base + ms(1), at(0), at(CEILING_NS)),
            Ok(true)
        );
        if push_first {
            capture.push(PRESS, &[7_i16; 320], &callback(0, 0), base);
        }
        let poll_at = if push_first { base + ms(20) } else { base };
        assert_eq!(
            capture.poll(poll_at),
            Outcome::Discarded(PRESS, Some(CaptureError::InvalidClock))
        );
    }
}

#[test]
fn fresh_press_supersedes_an_unpolled_discard() {
    let base = Instant::now();
    let mut capture = hold(16_000);
    let next = Press {
        sequence: 2,
        ..PRESS
    };
    capture.begin(PRESS, base, at(0), at(CEILING_NS)).unwrap();
    capture.cancel(PRESS);
    assert_eq!(capture.begin(PRESS, base, at(0), at(CEILING_NS)), Ok(false));
    assert_eq!(
        capture.begin(next, base + ms(1), at(0), at(CEILING_NS)),
        Ok(true)
    );
    assert_eq!(capture.poll(base + ms(1)), Outcome::Pending);
    capture.release(next, base + ms(1), at(0));
    assert_eq!(
        capture.poll(base + ms(1)),
        Outcome::Empty(next, EndReason::Released)
    );
}

#[test]
fn rejects_mapped_spans_longer_than_the_physical_hold() {
    let base = Instant::now();
    let stream_start = 1_000_000_000;
    let start = at(stream_start);
    let mut capture = hold(16_000);
    for (sequence, overrun) in [(1, 1), (2, 10_000_000)] {
        let press = Press { sequence, ..PRESS };
        assert_eq!(
            capture.begin(press, base, start, at(stream_start + CEILING_NS + overrun)),
            Err(CaptureError::InvalidInterval)
        );
        capture.push(
            press,
            &[99_i16; 160],
            &callback(stream_start + CEILING_NS, 0),
            base + MAX_HOLD,
        );
        assert_eq!(capture.poll(base + MAX_HOLD), Outcome::Pending);
    }

    let mut capture = hold(16_000);
    let mut packet = [99_i16; 320];
    packet[..80].fill(0);
    for (sequence, physical_ms, mapped_ns) in [
        (1, 0, 20_000_000),
        (2, 5, 20_000_000),
        (3, 5, 5_000_001),
        (4, 5, 4_937_500),
    ] {
        let press = Press { sequence, ..PRESS };
        let started_at = base + ms(30 * sequence);
        let end = at(stream_start + mapped_ns);
        capture
            .begin(press, started_at, start, at(stream_start + CEILING_NS))
            .unwrap();
        capture.release(press, started_at + ms(physical_ms), end);
        if sequence == 4 {
            packet[..79].fill(7);
            packet[79] = 99;
        }
        capture.push(
            press,
            &packet,
            &callback(stream_start, 0),
            started_at + ms(20),
        );
        let outcome = capture.poll(started_at + ms(20));
        if sequence == 4 {
            assert_eq!(
                outcome,
                Outcome::Recording(Recording {
                    press,
                    start,
                    end,
                    samples: &[7; 79],
                    frame_times: &[start],
                    reason: EndReason::Released,
                    capacity_limited: false,
                })
            );
        } else {
            assert_eq!(
                outcome,
                Outcome::Discarded(press, Some(CaptureError::InvalidInterval))
            );
        }
    }
}

#[test]
fn queued_cancel_or_loss_wins_even_with_a_ready_watermark() {
    let base = Instant::now();
    for lost in [false, true] {
        let mut hold = hold(16_000);
        hold.begin(PRESS, base, at(0), at(CEILING_NS)).unwrap();
        hold.release(PRESS, base + ms(20), at(20_000_000));
        hold.push(PRESS, &[7_i16; 320], &callback(0, 0), base + ms(21));
        if lost {
            hold.input_lost(PRESS);
        } else {
            hold.cancel(PRESS);
        }
        assert_eq!(
            hold.poll(base + ms(21)),
            Outcome::Discarded(PRESS, lost.then_some(CaptureError::InputUnavailable))
        );
    }
}

#[test]
fn keeps_short_and_fractional_tails_with_original_frame_times() {
    let base = Instant::now();
    for (rate, frames) in [
        (16_000, 1),
        (16_000, 319),
        (16_000, 320),
        (16_000, 321),
        (44_100, 440),
        (44_100, 883),
    ] {
        let config = config(rate, 1, SampleFormat::I16);
        let mut hold = Hold::new(SOURCE, &config).unwrap();
        let start = at(0);
        let end = at((frames as u64 * 1_000_000_000).div_ceil(u64::from(rate)));
        let released = base + Duration::from_nanos(end.as_nanos() as u64);
        hold.begin(PRESS, base, start, at(CEILING_NS)).unwrap();
        hold.release(PRESS, released, end);
        let mut packet = vec![900_i16; frames];
        packet.push(i16::MAX);
        let info = callback(0, 40_000_000);
        hold.push(PRESS, &packet, &info, base + ms(40));

        let mut reference = Converter::new(SOURCE, &config).unwrap();
        let mut expected = Vec::new();
        reference.begin(start, None).unwrap();
        reference
            .push(SOURCE, &packet, &info, Some(end), collect(&mut expected))
            .unwrap();
        reference.finish(end, collect(&mut expected)).unwrap();
        let Outcome::Recording(recording) = hold.poll(base + ms(40)) else {
            panic!("missing short recording at {rate} Hz, {frames} native frames");
        };
        assert_eq!(
            recording.samples.len(),
            frames * OUTPUT_RATE / rate as usize
        );
        assert!(
            recording
                .samples
                .iter()
                .copied()
                .eq(expected.iter().flat_map(|(_, pcm)| pcm.iter().copied()))
        );
        assert!(
            recording
                .frame_times
                .iter()
                .copied()
                .eq(expected.iter().map(|(time, _)| *time))
        );
    }
}

#[test]
fn empty_taps_and_digital_silence_return_no_pcm_but_keep_interior_silence() {
    let base = Instant::now();
    for (rate, end_ns, input) in [
        (16_000, 0, &[] as &[i16]),            // Equal edges, no callback.
        (16_000, NATIVE_PERIOD - 1, &[7][..]), // No whole native frame.
        (44_100, 23_000, &[7, 7][..]),         // One whole native frame but no converted sample.
        (16_000, 10 * NATIVE_PERIOD, &[0; 10][..]),
    ] {
        let mut hold = hold(rate);
        hold.begin(PRESS, base, at(0), at(CEILING_NS)).unwrap();
        hold.release(PRESS, base + Duration::from_nanos(end_ns), at(end_ns));
        if !input.is_empty() {
            hold.push(PRESS, input, &callback(0, 0), base + ms(1));
        }
        assert_eq!(
            hold.poll(base + ms(1)),
            Outcome::Empty(PRESS, EndReason::Released)
        );
        assert_eq!(hold.poll(base + ms(1)), Outcome::Pending);
    }

    let mut hold = hold(16_000);
    let regions = [11_i16, 0, 0, -13];
    let mut expected = Vec::new();
    hold.begin(PRESS, base, at(0), at(CEILING_NS)).unwrap();
    for (index, sample) in regions.into_iter().enumerate() {
        let packet = [sample; OUTPUT_RATE];
        expected.extend_from_slice(&packet);
        hold.push(
            PRESS,
            &packet,
            &callback(index as u64 * 1_000_000_000, 1_000_000_000),
            base + ms((index as u64 + 1) * 1000),
        );
    }
    assert_eq!(hold.poll(base + ms(4000)), Outcome::Pending);
    hold.release(PRESS, base + ms(4000), at(4_000_000_000));
    let Outcome::Recording(recording) = hold.poll(base + ms(4000)) else {
        panic!("lost a recording containing a two-second pause");
    };
    assert_eq!(recording.samples, expected);
    assert!(
        recording
            .frame_times
            .iter()
            .copied()
            .eq((0..200).map(|index| at(index * 20_000_000)))
    );
}

#[test]
fn malformed_packets_and_discontinuity_discard_filter_history_and_pcm() {
    let base = Instant::now();
    let config = config(48_000, 1, SampleFormat::F32);
    let mut hold = Hold::new(SOURCE, &config).unwrap();
    for (sequence, expected, bad_packet, info) in [
        (
            1,
            CaptureError::MalformedPacket,
            &[f32::NAN][..],
            callback(40_000_000, 0),
        ),
        (
            2,
            CaptureError::Discontinuity,
            &[1.0_f32][..],
            callback(41_000_000, 0),
        ),
        (
            3,
            CaptureError::InvalidClock,
            &[1.0_f32][..],
            InputCallbackInfo::new(cpal::InputStreamTimestamp {
                capture: at(40_000_000),
                callback: at(39_999_999),
            }),
        ),
    ] {
        let press = Press { sequence, ..PRESS };
        let started_at = base + ms(100 * sequence);
        hold.begin(press, started_at, at(0), at(CEILING_NS))
            .unwrap();
        hold.push(
            press,
            &[1.0_f32; 1920],
            &callback(0, 0),
            started_at + ms(40),
        );
        assert_eq!(hold.storage.samples.len(), OUTPUT_FRAME);
        hold.push(press, bad_packet, &info, started_at + ms(41));
        assert_eq!(
            hold.poll(started_at + ms(41)),
            Outcome::Discarded(press, Some(expected))
        );
        assert!(hold.storage.samples.is_empty());
    }
    let final_press = Press {
        sequence: 4,
        ..PRESS
    };
    let start = at(packet_time(3, 48_000));
    let end = at(packet_time(975, 48_000));
    let info = callback(0, 40_000_000);
    let mut packet = [0.125_f32; 1000];
    packet[2] = f32::NAN;
    packet[975] = f32::NAN;
    hold.begin(final_press, base + ms(400), start, at(CEILING_NS))
        .unwrap();
    hold.release(final_press, base + ms(421), end);
    hold.push(final_press, &packet, &info, base + ms(440));

    let mut reference = Converter::new(SOURCE, &config).unwrap();
    let mut expected = Vec::new();
    reference.begin(start, None).unwrap();
    reference
        .push(SOURCE, &packet, &info, Some(end), collect(&mut expected))
        .unwrap();
    reference.finish(end, collect(&mut expected)).unwrap();
    let Outcome::Recording(recording) = hold.poll(base + ms(440)) else {
        panic!("fresh hold failed after discarding earlier packets");
    };
    assert_eq!(recording.samples.len(), 324);
    assert!(
        recording
            .samples
            .iter()
            .copied()
            .eq(expected.into_iter().flat_map(|(_, pcm)| pcm))
    );
}

#[test]
fn a_restarted_hold_keeps_nothing_from_before() {
    let now = Instant::now();
    for rate in [16_000, 48_000] {
        // Loud audio before the gap ends inside a block of the filter.
        let part = rate as usize / 1_000 * 37;
        let rest = vec![0_i16; rate as usize / 10];
        let gap = callback(60_000_000, 0);
        let end = at(140_000_000);
        for released in [false, true] {
            let mut hold = hold(rate);
            hold.begin(PRESS, now, at(0), at(CEILING_NS)).unwrap();
            hold.push(
                PRESS,
                &vec![30_000_i16; part],
                &callback(0, 0),
                now + ms(37),
            );
            if released {
                hold.release(PRESS, now + ms(141), end);
            }
            hold.restart(PRESS);
            if !released {
                hold.release(PRESS, now + ms(141), end);
            }
            hold.push(PRESS, &rest, &gap, now + ms(160));
            // Only silence is left, and no sound of the filter's earlier input.
            assert_eq!(
                hold.poll(now + ms(160)),
                Outcome::Empty(PRESS, EndReason::Released),
                "{rate}"
            );
        }
    }
}

#[test]
fn preserves_the_bounded_prefix_when_push_or_finish_runs_out_of_storage() {
    let base = Instant::now();
    let mut hold = hold(16_000);
    let pointer = hold.storage.samples.as_ptr();
    let time_pointer = hold.storage.frame_times.as_ptr();
    let sample_capacity = hold.storage.samples.capacity();
    let time_capacity = hold.storage.frame_times.capacity();
    for (index, (extra, cancel)) in [(0, false), (1, false), (64, false), (65, true)]
        .into_iter()
        .enumerate()
    {
        let press = Press {
            sequence: index as u64 + 1,
            ..PRESS
        };
        let started_at = base + ms(index as u64 * 31_000);
        let deadline = started_at + MAX_HOLD;
        let end = at(CEILING_NS);
        hold.begin(press, started_at, at(0), end).unwrap();
        // Advance the packet clock by 100 ns less than nominal for enough
        // intervals to admit exactly the requested surplus within 30 seconds.
        let compressed_intervals =
            ((MAX_SAMPLES - 30 * OUTPUT_RATE + extra) as u64) * (NATIVE_PERIOD / 100) + 1;
        let capture_at =
            |packet: u64| packet * 2 * NATIVE_PERIOD - packet.min(compressed_intervals) * 100;
        for packet in 0.. {
            let capture = capture_at(packet);
            let input = if packet < (MAX_SAMPLES / 2) as u64 {
                [11_i16, 13]
            } else {
                [99_i16; 2]
            };
            hold.push(
                press,
                &input,
                &callback(capture, 2 * NATIVE_PERIOD),
                started_at + Duration::from_nanos(capture + 2 * NATIVE_PERIOD),
            );
            if capture + 2 * NATIVE_PERIOD >= CEILING_NS {
                break;
            }
        }
        assert_eq!(hold.converter.accepted, (MAX_SAMPLES + extra) as u128);
        assert_eq!(hold.storage.capacity_limited, extra >= 64);
        if cancel {
            hold.cancel(press);
            assert_eq!(
                hold.poll(deadline + ms(21)),
                Outcome::Discarded(press, None)
            );
        } else {
            let Outcome::Recording(recording) = hold.poll(deadline + ms(21)) else {
                panic!("storage saturation lost the complete recording");
            };
            assert_eq!(recording.samples.len(), MAX_SAMPLES);
            assert_eq!(recording.frame_times.len(), MAX_FRAMES);
            assert_eq!(recording.end, end);
            assert_eq!(recording.reason, EndReason::Limit);
            let (pairs, remainder) = recording.samples.as_chunks::<2>();
            assert!(remainder.is_empty());
            assert!(pairs.iter().all(|pair| *pair == [11, 13]));
            assert!(
                recording
                    .frame_times
                    .iter()
                    .copied()
                    .eq(std::iter::once(at(0)).chain(
                        (1..MAX_FRAMES).map(|frame| {
                            at(capture_at((frame * OUTPUT_FRAME / 2) as u64) + 100)
                        })
                    ))
            );
            assert_eq!(recording.capacity_limited, extra != 0);
            hold.release(press, deadline + ms(22), end);
        }
        assert_eq!(hold.poll(deadline + ms(22)), Outcome::Pending);
        assert_eq!(hold.storage.samples.as_ptr(), pointer);
        assert_eq!(hold.storage.frame_times.as_ptr(), time_pointer);
        assert_eq!(hold.storage.samples.capacity(), sample_capacity);
        assert_eq!(hold.storage.frame_times.capacity(), time_capacity);
    }
}

#[test]
fn thirty_second_limit_preserves_converter_output_under_bounded_drift() {
    let base = Instant::now();
    for rate in [16_000_u32, 44_100, 48_000, 96_000] {
        let config = config(rate, 1, SampleFormat::I16);
        for (step, count) in [
            (9_997_500, 480_119),
            (10_000_000, 480_000),
            (10_002_500, if rate == 44_100 { 479_879 } else { 479_880 }),
        ] {
            let mut reference = Converter::new(SOURCE, &config).unwrap();
            let mut hold = Hold::new(SOURCE, &config).unwrap();
            let end = at(CEILING_NS);
            reference.begin(at(0), None).unwrap();
            hold.begin(PRESS, base, at(0), end).unwrap();
            let clean = vec![900_i16; rate as usize / 100];
            let mut marked = clean.clone();
            let mut expected = Vec::new();
            for index in 0..=CEILING_NS / step {
                let capture = index * step;
                let info = callback(capture, 10_000_000);
                let mut packet = clean.as_slice();
                if capture + 10_000_000 > CEILING_NS {
                    for (offset, sample) in marked.iter_mut().enumerate() {
                        let time = capture + offset as u64 * 1_000_000_000 / u64::from(rate);
                        *sample = if time >= CEILING_NS { i16::MIN } else { 900 };
                    }
                    packet = &marked;
                }
                hold.push(
                    PRESS,
                    packet,
                    &info,
                    base + Duration::from_nanos(capture + 10_000_000),
                );
                reference
                    .push(SOURCE, &clean, &info, Some(end), collect(&mut expected))
                    .unwrap();
            }
            reference.finish(end, collect(&mut expected)).unwrap();
            let Outcome::Recording(recording) = hold.poll(base + MAX_HOLD + ms(10)) else {
                panic!("missing recording at {rate} Hz with packet step {step}");
            };
            assert_eq!(recording.reason, EndReason::Limit);
            assert!(!recording.capacity_limited);
            assert_eq!(recording.samples.len(), count);
            assert_eq!(recording.frame_times.len(), count.div_ceil(OUTPUT_FRAME));
            let (last_time, last_pcm) = expected.last().unwrap();
            assert_eq!(recording.frame_times.last(), Some(last_time));
            assert_eq!(last_pcm.len(), (count - 1) % OUTPUT_FRAME + 1);
            assert!(recording.samples.iter().any(|&sample| sample > 500));
            assert!(
                recording
                    .samples
                    .iter()
                    .copied()
                    .eq(expected.iter().flat_map(|(_, pcm)| pcm.iter().copied()))
            );
            assert!(
                recording
                    .frame_times
                    .iter()
                    .copied()
                    .eq(expected.iter().map(|(time, _)| *time))
            );

            let mut runner = Script {
                expected: Some(PressPermit::new(PRESS)),
                ..Script::default()
            };
            let prefix = &recording.samples[..count.min(MAX_TURN_SAMPLES)];
            runner.send_recording(recording, || Some(PRESS)).unwrap();
            assert_eq!(runner.recordings[0].len(), prefix.len());
            assert!(runner.recordings[0] == prefix);
        }
    }
}
