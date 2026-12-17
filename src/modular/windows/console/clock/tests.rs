use super::super::super::capture::CaptureError;
use super::super::super::capture::hold::{Hold, Outcome, Press};
use super::*;
use cpal::{SampleFormat, SupportedBufferSize, SupportedStreamConfig};

const SOURCE: u64 = 3;

fn us(value: u64) -> Duration {
    Duration::from_micros(value)
}

fn ms(value: u64) -> Duration {
    Duration::from_millis(value)
}

/// An anchor whose reads were `spread` wide, at stream time 1000 s.
fn anchor(base: Instant, spread: Duration) -> Anchor {
    Anchor::sample(
        || (base, StreamInstant::new(1_000, 0), base + spread),
        1,
        DEVICE_SLACK,
    )
    .unwrap()
}

fn hold() -> Hold {
    let config =
        SupportedStreamConfig::new(1, 48_000, SupportedBufferSize::Unknown, SampleFormat::F32);
    Hold::new(SOURCE, &config).unwrap()
}

#[test]
fn the_narrowest_read_anchors_and_wide_or_reversed_reads_do_not() {
    let base = Instant::now();
    let mut reads = [
        (base, StreamInstant::new(5, 0), base + us(200)),
        (base + us(10), StreamInstant::new(7, 0), base + us(40)),
        (base + us(5), StreamInstant::new(6, 0), base),
        (base, StreamInstant::new(8, 0), base + us(80)),
        (base, StreamInstant::new(9, 0), base + us(45)),
    ]
    .into_iter();
    let anchor = Anchor::sample(|| reads.next().unwrap(), 5, DEVICE_SLACK).unwrap();
    assert_eq!(anchor.stream, StreamInstant::new(7, 0));
    assert_eq!(anchor.instant, base + us(25));
    assert_eq!(anchor.slack(), us(15) + TICK + DEVICE_SLACK);

    let wide = Anchor::sample(
        || (base, StreamInstant::ZERO, base + us(51)),
        8,
        DEVICE_SLACK,
    );
    assert!(wide.is_none());
    let reversed = Anchor::sample(
        || (base + us(1), StreamInstant::ZERO, base),
        8,
        DEVICE_SLACK,
    );
    assert!(reversed.is_none());
}

#[test]
fn a_press_maps_to_an_inset_interval_the_hold_accepts() {
    let base = Instant::now();
    let anchor = anchor(base, us(20));
    let press = base + ms(250);
    let (start, ceiling) = anchor.interval(press).unwrap();
    assert_eq!(
        start,
        StreamInstant::new(1_000, 250_000_000 - 10_000)
            .checked_add(anchor.slack())
            .unwrap()
    );
    assert_eq!(
        ceiling.checked_duration_since(start),
        Some(MAX_HOLD - 2 * anchor.slack())
    );
    let mut hold = hold();
    let issued = Press::issue(1, SOURCE).unwrap();
    assert_eq!(hold.begin(issued, press, start, ceiling), Ok(true));
}

#[test]
fn a_mapped_span_is_never_longer_than_the_physical_hold() {
    let base = Instant::now();
    let anchor = anchor(base, us(30));
    let press = base + ms(5);
    let (start, ceiling) = anchor.interval(press).unwrap();
    for tenth in 0..=400 {
        let release = press + us(100 * tenth);
        let mut hold = hold();
        let issued = Press::issue(1, SOURCE).unwrap();
        assert_eq!(hold.begin(issued, press, start, ceiling), Ok(true));
        hold.release(issued, release, anchor.bound(release).unwrap());
        let outcome = hold.poll(release);
        if release - press >= 2 * anchor.slack() {
            assert_eq!(outcome, Outcome::Pending, "release {tenth}");
        } else {
            // A tap inside the uncertainty is dropped, never sent.
            assert_eq!(
                outcome,
                Outcome::Discarded(issued, Some(CaptureError::InvalidInterval)),
                "release {tenth}"
            );
        }
    }
}

#[test]
fn times_before_the_anchor_map_backwards_and_out_of_range_times_do_not_map() {
    let base = Instant::now() + ms(10);
    let anchor = anchor(base, Duration::ZERO);
    assert_eq!(
        anchor.bound(base - ms(4)),
        StreamInstant::new(999, 996_000_000).checked_sub(anchor.slack())
    );
    let early = Anchor::sample(
        || (base, StreamInstant::new(0, 500_000), base),
        1,
        DEVICE_SLACK,
    )
    .unwrap();
    assert_eq!(early.bound(base - ms(1)), None);
    assert_eq!(early.interval(base - ms(1)), None);
    let late = Anchor::sample(
        || (base, StreamInstant::new(u64::MAX, 0), base),
        1,
        DEVICE_SLACK,
    )
    .unwrap();
    assert_eq!(late.interval(base), None);
    assert_eq!(late.gate(base + Duration::from_secs(2)), None);
    // An allowance wider than half a hold leaves no interval.
    let loose = Anchor::sample(
        || (base, StreamInstant::new(1_000, 0), base),
        1,
        Duration::from_secs(16),
    )
    .unwrap();
    assert_eq!(loose.interval(base), None);
}

#[test]
fn the_gate_stays_below_every_later_release() {
    let base = Instant::now();
    let anchor = anchor(base, us(30));
    for through in (0..50).map(|step| base + us(37 * step)) {
        let gate = anchor.gate(through).unwrap();
        assert_eq!(
            anchor.bound(through).unwrap().checked_duration_since(gate),
            Some(2 * TICK)
        );
        for later in (0..50).map(|step| through + us(13 * step)) {
            assert!(gate < anchor.bound(later).unwrap());
        }
    }
}
