use super::super::tests::{SOURCE, at, callback, config};
use super::*;

const PRESS: Press = Press {
    owner: 1,
    source: SOURCE,
    sequence: 1,
};

fn hold(rate: u32) -> Hold {
    Hold::new(SOURCE, &config(rate, 1, SampleFormat::I16)).unwrap_or_else(|error| match error {
        SetupError::Config(error) => panic!("configure hold: {error:?}"),
        SetupError::Storage(error) => panic!("reserve hold storage: {error}"),
    })
}

#[test]
fn releases_once_after_capture_reaches_both_edges() {
    let now = Instant::now();
    let mut hold = hold(16_000);
    let start = at(62_500);
    let end = at(4 * 62_500);
    assert_eq!(hold.begin(PRESS, now, start, at(30_000_000_000)), Ok(true));
    hold.release(PRESS, now, end);
    assert_eq!(hold.poll(), Outcome::Pending);
    hold.push(PRESS, &[99_i16, 1, 2, 3, 99], &callback(0, 40_000_000));
    assert_eq!(
        hold.poll(),
        Outcome::Recording(Recording {
            press: PRESS,
            start,
            end,
            samples: &[1, 2, 3],
            frame_times: &[start],
            capacity_limited: false,
        })
    );
    hold.release(PRESS, now, end);
    assert_eq!(hold.poll(), Outcome::Pending);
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
    hold.push(PRESS, &[99_i16; 320], &callback(0, 40_000_000));
    hold.cancel(PRESS);
    assert_eq!(hold.poll(), Outcome::Discarded(PRESS, None));
    assert_eq!(hold.begin(PRESS, now, start, ceiling), Ok(false));

    let next = Press {
        sequence: 2,
        ..PRESS
    };
    assert_eq!(hold.begin(next, now, start, ceiling), Ok(true));
    hold.input_lost(next);
    assert_eq!(
        hold.poll(),
        Outcome::Discarded(next, Some(CaptureError::InputUnavailable))
    );

    let next = Press {
        sequence: 3,
        ..PRESS
    };
    assert_eq!(hold.begin(next, now, start, ceiling), Ok(true));
    hold.push(next, &[7_i16; 320], &callback(0, 40_000_000));
    assert_eq!(hold.poll(), Outcome::Pending);
    hold.release(next, now, end);
    assert!(matches!(hold.poll(), Outcome::Recording(recording) if recording.samples == [7; 320]));
    assert_eq!(hold.storage.samples.as_ptr(), samples_ptr);
    assert_eq!(hold.storage.frame_times.as_ptr(), times_ptr);
}
