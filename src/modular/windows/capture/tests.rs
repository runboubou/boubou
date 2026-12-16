use super::*;
use cpal::{InputStreamTimestamp, SupportedBufferSize, SupportedStreamConfig};

pub(super) const SOURCE: u64 = 2;

pub(super) fn at(nanos: u64) -> StreamInstant {
    StreamInstant::from_nanos(nanos)
}

fn begin(configuration: SupportedStreamConfig) -> Converter {
    let mut converter = Converter::new(SOURCE, &configuration).unwrap();
    converter.begin(StreamInstant::ZERO, None).unwrap();
    converter
}

pub(super) fn config(rate: u32, channels: u16, format: SampleFormat) -> SupportedStreamConfig {
    SupportedStreamConfig::new(channels, rate, SupportedBufferSize::Unknown, format)
}

pub(super) fn callback(capture: u64, delay: u64) -> InputCallbackInfo {
    InputCallbackInfo::new(InputStreamTimestamp {
        capture: StreamInstant::from_nanos(capture),
        callback: StreamInstant::from_nanos(capture + delay),
    })
}

type Output = Vec<(StreamInstant, Vec<i16>)>;

pub(super) fn collect(
    output: &mut Output,
) -> impl FnMut(TimedPcm<'_>) -> Result<(), CaptureError> + '_ {
    |frame| {
        output.push((frame.captured_at, frame.samples.to_vec()));
        Ok(())
    }
}

fn convert<T: SizedSample>(channels: u16, input: &[T]) -> Output
where
    f64: FromSample<T>,
{
    let mut converter = begin(config(16_000, channels, T::FORMAT));
    let mut output = Vec::new();
    converter
        .push(SOURCE, input, &callback(0, 0), None, collect(&mut output))
        .unwrap();
    converter
        .finish(
            at(input.len() as u64 / u64::from(channels) * 62_500),
            collect(&mut output),
        )
        .unwrap();
    output
}

fn check_format<T: SizedSample>(low: T, zero: T, high: T, high_pcm: i16, opposite: i16)
where
    f64: FromSample<T>,
{
    assert!(convert(1, &[low, zero, high])[0].1 == [i16::MIN, 0, high_pcm]);
    assert!(convert(2, &[low, zero, low, high, zero, zero])[0].1 == [-16_384, opposite, 0]);
}

#[test]
fn accepts_all_wasapi_types_and_downmixes_in_float() {
    check_format(0_u8, 128, 255, 32_512, -128);
    check_format(i16::MIN, 0, i16::MAX, i16::MAX, -1);
    check_format(
        cpal::I24::new(-(1 << 23)).unwrap(),
        cpal::I24::new(0).unwrap(),
        cpal::I24::new((1 << 23) - 1).unwrap(),
        i16::MAX,
        0,
    );
    check_format(i32::MIN, 0, i32::MAX, i16::MAX, 0);
    check_format(i64::MIN, 0, i64::MAX, i16::MAX, 0);
    check_format(-2.0_f32, 0.0, 2.0, i16::MAX, 0);
    check_format(-f64::MAX, 0.0, f64::MAX, i16::MAX, 0);
}

#[test]
fn native_pcm16_round_trips_every_value() {
    let source: Vec<_> = (i16::MIN..=i16::MAX).collect();
    for block in source.chunks(16_000) {
        let output = convert(1, block);
        assert!(
            output
                .into_iter()
                .flat_map(|(_, data)| data)
                .eq(block.iter().copied())
        );
    }
}

#[test]
fn timestamps_follow_capture_across_packets() {
    let mut converter = begin(config(16_000, 1, SampleFormat::I16));
    let mut output = Vec::new();
    for (time, count, delay) in [(0, 319, 30_000_000), (19_937_500, 5, 400_000_000)] {
        assert_eq!(
            converter.push(
                SOURCE,
                &vec![1_i16; count],
                &callback(time, delay),
                None,
                collect(&mut output)
            ),
            Ok(StreamInstant::from_nanos(time + count as u64 * 62_500))
        );
    }
    converter
        .finish(at(324 * 62_500), collect(&mut output))
        .unwrap();
    assert_eq!(
        output
            .iter()
            .map(|(time, pcm)| (time.as_nanos(), pcm.len()))
            .collect::<Vec<_>>(),
        [(0, 320), (20_000_000, 4)]
    );
}

#[test]
fn rejects_unsupported_configuration_and_malformed_packets() {
    for configuration in [
        config(16_000, 0, SampleFormat::I16),
        config(16_000, 3, SampleFormat::I16),
        config(8_000, 1, SampleFormat::I16),
        config(16_000, 1, SampleFormat::U16),
    ] {
        assert!(matches!(
            Converter::new(SOURCE, &configuration),
            Err(CaptureError::UnsupportedConfig)
        ));
    }
    let mut converter = begin(config(16_000, 2, SampleFormat::F32));
    let info = callback(0, 0);
    for input in [
        &[][..],
        &[0.0][..],
        &[0.0, 0.0, 0.0],
        &[f32::NAN, 0.0],
        &[f32::INFINITY, 0.0],
        &[0.0, f32::NEG_INFINITY],
        &vec![0.0; 32_002],
    ] {
        converter.begin(StreamInstant::ZERO, None).unwrap();
        assert_eq!(
            converter.push(SOURCE, input, &info, None, |_| unreachable!()),
            Err(CaptureError::MalformedPacket)
        );
    }
    converter.begin(StreamInstant::ZERO, None).unwrap();
    assert_eq!(
        converter.push(SOURCE, &[0_i16; 2], &info, None, |_| unreachable!()),
        Err(CaptureError::MalformedPacket)
    );
}

#[test]
fn rejects_invalid_clock_and_discontinuity() {
    let mut converter = begin(config(16_000, 1, SampleFormat::I16));
    for next in [937_500, 1_000_000, 1_062_500, 1_187_500] {
        converter.begin(StreamInstant::ZERO, None).unwrap();
        converter
            .push(
                SOURCE,
                &[0_i16; 2],
                &callback(1_000_000, 0),
                None,
                |_| unreachable!(),
            )
            .unwrap();
        assert_eq!(
            converter.push(
                SOURCE,
                &[0_i16],
                &callback(next, 0),
                None,
                |_| unreachable!()
            ),
            Err(CaptureError::Discontinuity)
        );
    }
    let max = StreamInstant::new(u64::MAX, 999_999_999);
    for (capture, called) in [
        (max, max),
        (StreamInstant::from_nanos(1), StreamInstant::ZERO),
    ] {
        converter.begin(StreamInstant::ZERO, None).unwrap();
        let info = InputCallbackInfo::new(InputStreamTimestamp {
            capture,
            callback: called,
        });
        assert_eq!(
            converter.push(SOURCE, &[0_i16], &info, None, |_| unreachable!()),
            Err(CaptureError::InvalidClock)
        );
    }
}

#[test]
fn rejected_output_clears_buffered_audio() {
    let mut converter = begin(config(16_000, 1, SampleFormat::I16));
    assert_eq!(
        converter.push(SOURCE, &[1_i16; 321], &callback(0, 0), None, |_| Err(
            CaptureError::OutputRejected
        )),
        Err(CaptureError::OutputRejected)
    );
    assert_eq!(
        converter.finish(at(21_000_000), |_| unreachable!()),
        Err(CaptureError::InputUnavailable)
    );
}

const RATES: [usize; 4] = [16_000, 44_100, 48_000, 96_000];

pub(super) fn packet_time(source_index: usize, rate: usize) -> u64 {
    // Match the native QPC quantization before CPAL converts to nanoseconds.
    (source_index as u64 * 10_000_000 / rate as u64) * 100
}

fn convert_packets(rate: usize, source: &[f32], sizes: &[usize]) -> Output {
    let mut converter = begin(config(rate as u32, 1, SampleFormat::F32));
    let end = at((source.len() as u64 * 1_000_000_000).div_ceil(rate as u64));
    let mut output = Vec::new();
    let mut offset = 0;
    for &size in sizes.iter().cycle() {
        if offset == source.len() {
            break;
        }
        let next = (offset + size).min(source.len());
        converter
            .push(
                SOURCE,
                &source[offset..next],
                &callback(packet_time(offset, rate), 25_000_000),
                Some(end),
                collect(&mut output),
            )
            .unwrap();
        offset = next;
    }
    // A non-integral final sample period needs one more native frame to establish the
    // integer-nanosecond watermark. The end edge excludes this extra frame.
    converter
        .push(
            SOURCE,
            &[0.0_f32],
            &callback(packet_time(offset, rate), 25_000_000),
            None,
            collect(&mut output),
        )
        .unwrap();
    converter.finish(end, collect(&mut output)).unwrap();
    output
}

fn assert_timing(output: &Output, samples: usize) {
    assert_eq!(output.len(), samples.div_ceil(OUTPUT_FRAME));
    for (index, (time, pcm)) in output.iter().enumerate() {
        assert_eq!(time.as_nanos(), (index as u128) * 20_000_000);
        assert_eq!(
            pcm.len(),
            (samples - index * OUTPUT_FRAME).min(OUTPUT_FRAME)
        );
    }
}

#[test]
fn duration_and_timing_are_invariant_to_quantized_packet_partitions() {
    for rate in RATES {
        let block = rate / 100;
        for seconds in [1, 30] {
            let source: Vec<_> = (0..rate * seconds)
                .map(|index| (index % 127) as f32 / 64.0 - 1.0)
                .collect();
            let regular = convert_packets(rate, &source, &[rate]);
            let irregular = convert_packets(rate, &source, &[1, block - 2, 1, block + 1, 7, 3]);
            assert_timing(&regular, seconds * OUTPUT_RATE);
            assert!(regular == irregular);
            if seconds == 1 {
                assert!(regular == convert_packets(rate, &source, &[1]));
            }
        }
    }
}

#[test]
fn finishes_short_input_and_partial_frames_at_exact_duration() {
    for rate in RATES {
        let block = rate / 100;
        for frames in [
            1,
            5,
            block - 1,
            block,
            block + 1,
            2 * block - 1,
            2 * block + 7,
        ] {
            let output = convert_packets(rate, &vec![0.0; frames], &[block - 1, 1]);
            assert_timing(&output, frames * OUTPUT_RATE / rate);
            assert!(
                output
                    .iter()
                    .all(|(_, pcm)| pcm.iter().all(|&sample| sample == 0))
            );
        }
    }
}

#[test]
fn drains_nonzero_partial_input_like_explicit_silence() {
    let mut source = [0.0; 1_440];
    for (index, value) in [(0, 0.5), (480, -0.75), (958, 1.0)] {
        source[index] = value;
    }
    let padded = convert_packets(48_000, &source, &[480]);
    let partial = convert_packets(48_000, &source[..959], &[480]);
    assert_timing(&partial, 319);
    assert!(partial[0].1.as_slice() == &padded[0].1[..319]);
}

#[test]
fn impulses_align_with_the_source_clock_including_at_block_boundaries() {
    for rate in RATES {
        for milliseconds in [0, 10, 15, 20, 39] {
            let mut source = vec![0.0; rate / 20];
            source[milliseconds * rate / 1_000] = 0.75;
            let output = convert_packets(rate, &source, &[rate / 100 - 1, 2]);
            let peak = output
                .iter()
                .flat_map(|(_, data)| data)
                .enumerate()
                .max_by_key(|(_, sample)| sample.abs())
                .unwrap()
                .0;
            assert_eq!(peak, milliseconds * 16, "source rate {rate}");
        }
    }
}

fn tone(index: usize, frequency: usize, rate: usize) -> f32 {
    (std::f64::consts::TAU * (index * frequency) as f64 / rate as f64).sin() as f32 * 0.5
}

fn amplitude(samples: impl Iterator<Item = f32>, frequency: usize) -> f32 {
    let mut sin_sum = 0.0;
    let mut cos_sum = 0.0;
    let mut count = 0;
    for (index, sample) in samples.enumerate() {
        let phase = std::f64::consts::TAU * (index * frequency) as f64 / OUTPUT_RATE as f64;
        let (sin, cos) = phase.sin_cos();
        sin_sum += f64::from(sample) * sin;
        cos_sum += f64::from(sample) * cos;
        count += 1;
    }
    (2.0 * sin_sum.hypot(cos_sum) / f64::from(count)) as f32
}

#[test]
fn retains_speech_band_and_reduces_above_nyquist_aliases() {
    for rate in [44_100, 48_000, 96_000] {
        let speech: Vec<_> = (0..rate).map(|i| tone(i, 3_000, rate)).collect();
        let ultrasonic: Vec<_> = (0..rate).map(|i| tone(i, 12_000, rate)).collect();
        let speech_pcm = convert_packets(rate, &speech, &[rate]);
        let alias_pcm = convert_packets(rate, &ultrasonic, &[rate]);
        let interior =
            |output: Output| {
                output.into_iter().skip(1).take(48).flat_map(|(_, data)| {
                    data.into_iter().map(|sample| f32::from(sample) / 32_768.0)
                })
            };
        let naive = (320..15_680).map(|i| ultrasonic[i * rate / OUTPUT_RATE]);
        assert!(
            amplitude(interior(speech_pcm), 3_000) > 0.44,
            "source rate {rate}"
        );
        assert!(
            amplitude(interior(alias_pcm), 4_000) < 0.06,
            "source rate {rate}"
        );
        assert!(amplitude(naive, 4_000) > 0.35, "source rate {rate}");
    }
}

#[test]
fn clips_both_edges_before_filtering_even_with_late_delivery() {
    for (rate, start, first) in [(48_000, 3_000_000, 144), (44_100, 3_000_001, 133)] {
        let end = at(40_000_000);
        let last = rate * 40 / 1_000;
        let mut source = vec![0.25_f32; rate / 20];
        let configuration = config(rate as u32, 1, SampleFormat::F32);
        let mut converter = Converter::new(SOURCE, &configuration).unwrap();
        converter.begin(at(start), None).unwrap();
        let mut control = Vec::new();
        converter
            .push(
                SOURCE,
                &source,
                &callback(0, 0),
                Some(end),
                collect(&mut control),
            )
            .unwrap();
        converter.finish(end, collect(&mut control)).unwrap();

        // Change every excluded sample. In particular, non-finite values outside
        // the interval must never reach downmix or the sinc history.
        source[..first].fill(f32::NAN);
        source[last..].fill(-0.9);
        let mut result = Vec::new();
        converter.begin(at(start), None).unwrap();
        for (offset, input) in source.chunks(rate / 100 - 1).enumerate() {
            converter
                .push(
                    SOURCE,
                    input,
                    &callback(packet_time(offset * (rate / 100 - 1), rate), 70_000_000),
                    Some(end),
                    collect(&mut result),
                )
                .unwrap();
        }
        converter.finish(end, collect(&mut result)).unwrap();

        assert!(result == control);
        let first_time = first as u64 * 1_000_000_000 / rate as u64;
        assert_eq!(result[0].0, at(first_time));
        assert_eq!(result[1].0, at(first_time + 20_000_000));
        assert_eq!(
            result[1].1.len(),
            (last - first) * OUTPUT_RATE / rate - OUTPUT_FRAME
        );
    }
}

#[test]
fn owner_insets_uncertain_press_and_release_before_admission() {
    let mut converter = begin(config(16_000, 1, SampleFormat::I16));
    let source = [11_i16, 22, 33, 44];
    // The nominal edges coincide with sample boundaries. The second case uses a
    // synthetic uncertainty bound of 100 ns supplied by the stream owner.
    for (inset, first, expected) in [(0, 0, &source[..]), (100, 62_500, &source[1..3])] {
        let end = at(4 * 62_500 - inset);
        converter.begin(at(inset), None).unwrap();
        let mut output = Vec::new();
        converter
            .push(
                SOURCE,
                &source,
                &callback(0, 70_000_000),
                Some(end),
                collect(&mut output),
            )
            .unwrap();
        converter.finish(end, collect(&mut output)).unwrap();
        assert_eq!(output, [(at(first), expected.to_vec())]);
    }
}

#[test]
fn smoothing_never_admits_uncertain_edge_samples() {
    for rate in RATES {
        let frames = rate / 100;
        let mut converter = begin(config(rate as u32, 1, SampleFormat::F32));
        let mut packet = vec![0.0; frames + 1];
        for (capture, press, release, marker, clipped) in [
            (10_000_000, 10_000_000, 20_000_000, 0, false),
            (10_000_000, 10_000_000, 20_000_000, frames - 1, false),
            (10_000_100, 10_000_100, 20_000_100, 0, true),
            (9_999_900, 9_999_900, 19_999_900, frames - 1, true),
            (9_999_900, 10_000_000, 20_000_000, 0, true),
            (9_999_800, 9_999_900, 19_999_900, 0, true),
            (10_000_100, 10_000_000, 20_000_000, frames - 1, true),
            (10_000_200, 10_000_100, 20_000_100, frames - 1, true),
        ] {
            let end = at(release);
            converter.begin(at(press), None).unwrap();
            converter
                .push(
                    SOURCE,
                    &packet[..frames],
                    &callback(0, 0),
                    Some(end),
                    |_| unreachable!(),
                )
                .unwrap();
            // An excluded non-finite sample must never reach downmix.
            packet[marker] = if clipped { f32::NAN } else { 1.0 };
            let mut output = Vec::new();
            // The extra silent frame lets the adjusted watermark reach either release.
            converter
                .push(
                    SOURCE,
                    &packet,
                    &callback(capture, 40_000_000),
                    Some(end),
                    collect(&mut output),
                )
                .unwrap();
            converter.finish(end, collect(&mut output)).unwrap();
            packet[marker] = 0.0;
            let pcm = &output[0].1;
            assert_eq!(
                pcm.len(),
                (frames - usize::from(clipped)) * OUTPUT_RATE / rate
            );
            assert_eq!(pcm.iter().all(|&sample| sample == 0), clipped);
        }
    }
}

#[test]
fn reanchors_frame_times_to_bounded_device_clock_drift() {
    let mut converter = begin(config(48_000, 1, SampleFormat::I16));
    let mut output = Vec::new();
    let mut watermark = StreamInstant::ZERO;
    for block in 0..4 {
        watermark = converter
            .push(
                SOURCE,
                &[0_i16; 480],
                &callback(block * 10_001_000, 50_000_000),
                None,
                collect(&mut output),
            )
            .unwrap();
    }
    assert_eq!(watermark, at(40_002_900));
    let end = at(40_003_000);
    converter
        .push(
            SOURCE,
            &[0_i16; 480],
            &callback(40_004_000, 50_000_000),
            Some(end),
            collect(&mut output),
        )
        .unwrap();
    converter.finish(end, collect(&mut output)).unwrap();
    assert_eq!(output[0].0, StreamInstant::ZERO);
    assert_eq!(output[1].0, at(20_001_900));
    assert_eq!(output.len(), 2);
    assert!(output.iter().all(|(_, pcm)| pcm.len() == OUTPUT_FRAME));
}

#[test]
fn accepts_empty_taps_but_requires_a_watermark_for_nonempty_intervals() {
    let mut converter = begin(config(48_000, 1, SampleFormat::I16));
    converter.finish(at(0), |_| unreachable!()).unwrap();

    converter.begin(at(5), None).unwrap();
    converter
        .push(
            SOURCE,
            &[1_i16; 480],
            &callback(0, 0),
            Some(at(10)),
            |_| unreachable!(),
        )
        .unwrap();
    converter.finish(at(10), |_| unreachable!()).unwrap();

    converter.begin(at(0), None).unwrap();
    converter
        .push(
            SOURCE,
            &[1_i16; 480],
            &callback(0, 0),
            Some(at(9_000_000)),
            |_| unreachable!(),
        )
        .unwrap();
    assert_eq!(
        converter.finish(at(10_000_000), |_| unreachable!()),
        Err(CaptureError::InvalidInterval)
    );

    converter.begin(at(0), None).unwrap();
    converter
        .push(
            SOURCE,
            &[1_i16; 480],
            &callback(0, 0),
            None,
            |_| unreachable!(),
        )
        .unwrap();
    assert_eq!(
        converter.finish(at(10_000_001), |_| unreachable!()),
        Err(CaptureError::InputUnavailable)
    );
}

#[test]
fn late_release_invalidates_the_whole_interval() {
    let mut converter = begin(config(48_000, 1, SampleFormat::I16));
    for (capture, release, release_in_callback) in [
        (20_000_000, 29_999_999, false),
        (20_000_000, 29_999_999, true),
        // The owner confirms a nominal 30 ms release with a 100 ns inward bound.
        (20_000_000, 29_999_900, false),
        (20_000_000, 29_999_900, true),
        (20_000_100, 30_000_099, false),
        (20_000_200, 30_000_199, true),
        (19_999_900, 29_999_900, false),
    ] {
        let mut provisional = Vec::new();
        converter.begin(at(0), None).unwrap();
        converter
            .push(
                SOURCE,
                &[1_i16; 960],
                &callback(0, 0),
                None,
                collect(&mut provisional),
            )
            .unwrap();
        converter
            .push(
                SOURCE,
                &[1_i16; 480],
                &callback(capture, 0),
                None,
                collect(&mut provisional),
            )
            .unwrap();
        assert_eq!(provisional.len(), 1);
        let end = at(release);
        let result = if release_in_callback {
            converter
                .push(
                    SOURCE,
                    &[0_i16; 480],
                    &callback(capture + 10_000_000, 0),
                    Some(end),
                    |_| unreachable!(),
                )
                .map(|_| ())
        } else {
            converter.finish(end, |_| unreachable!())
        };
        assert_eq!(result, Err(CaptureError::InvalidInterval));
        assert_eq!(
            converter.finish(at(30_000_000), |_| unreachable!()),
            Err(CaptureError::InputUnavailable)
        );
    }
}

#[test]
fn discarded_filter_history_never_reaches_a_new_interval() {
    let rate = 48_000;
    let mut converter = begin(config(rate, 1, SampleFormat::F32));
    let fresh = convert_packets(rate as usize, &[0.2; 1_440], &[1_440]);
    for samples in [479, 480, 959, 960, 1_440] {
        converter.begin(at(0), None).unwrap();
        let mut provisional = Vec::new();
        converter
            .push(
                SOURCE,
                &vec![-1.0_f32; samples],
                &callback(0, 0),
                None,
                collect(&mut provisional),
            )
            .unwrap();
        if samples != 960 {
            converter.discard();
            assert_eq!(
                converter.finish(at(30_000_000), |_| unreachable!()),
                Err(CaptureError::InputUnavailable)
            );
        }

        converter.begin(at(0), None).unwrap();
        let mut output = Vec::new();
        converter
            .push(
                SOURCE,
                &[0.2_f32; 1_440],
                &callback(0, 0),
                None,
                collect(&mut output),
            )
            .unwrap();
        converter
            .finish(at(30_000_000), collect(&mut output))
            .unwrap();
        assert!(output == fresh);
    }
}

#[test]
fn input_loss_invalidates_current_source_and_ignores_old_source() {
    let configuration = config(48_000, 1, SampleFormat::I16);
    let mut converter = Converter::new(SOURCE, &configuration).unwrap();
    for before_first_packet in [true, false] {
        converter.begin(at(0), None).unwrap();
        if !before_first_packet {
            converter
                .push(
                    SOURCE,
                    &[1_i16; 480],
                    &callback(0, 0),
                    None,
                    |_| unreachable!(),
                )
                .unwrap();
        }
        // Model the owner receiving an Xrun or endpoint loss independently of data delivery.
        assert_eq!(converter.input_lost(SOURCE), CaptureError::InputUnavailable);
        assert_eq!(
            converter.push(
                SOURCE,
                &[1_i16; 480],
                &callback(0, 0),
                None,
                |_| unreachable!()
            ),
            Err(CaptureError::InputUnavailable)
        );
        assert_eq!(
            converter.finish(at(0), |_| unreachable!()),
            Err(CaptureError::InputUnavailable)
        );
    }

    converter.begin(at(0), None).unwrap();
    assert_eq!(converter.input_lost(SOURCE - 1), CaptureError::StaleSource);
    assert_eq!(
        converter.push(
            SOURCE - 1,
            &[1_i16; 480],
            &callback(0, 0),
            None,
            |_| unreachable!()
        ),
        Err(CaptureError::StaleSource)
    );
    let mut output = Vec::new();
    converter
        .push(
            SOURCE,
            &[0_i16; 480],
            &callback(0, 0),
            None,
            collect(&mut output),
        )
        .unwrap();
    converter
        .finish(at(10_000_000), collect(&mut output))
        .unwrap();
    assert_timing(&output, 160);
    assert!(output[0].1.iter().all(|&sample| sample == 0));
}

#[test]
fn full_and_disconnected_sinks_reject_the_interval_including_during_finish() {
    use std::sync::mpsc::sync_channel;

    let mut converter = begin(config(48_000, 1, SampleFormat::I16));
    for disconnected in [false, true] {
        converter.begin(at(0), None).unwrap();
        let (sender, receiver) = sync_channel(0);
        let _receiver = (!disconnected).then_some(receiver);
        converter
            .push(
                SOURCE,
                &[1_i16; 960],
                &callback(0, 0),
                None,
                |_| unreachable!(),
            )
            .unwrap();
        assert_eq!(
            converter.finish(at(20_000_000), |_| {
                sender
                    .try_send(())
                    .map_err(|_| CaptureError::OutputRejected)
            }),
            Err(CaptureError::OutputRejected)
        );
        assert_eq!(
            converter.finish(at(20_000_000), |_| unreachable!()),
            Err(CaptureError::InputUnavailable)
        );
    }
}

#[test]
fn silence_inside_an_interval_does_not_change_its_length() {
    let rate = 48_000;
    let mut source = vec![0.25; 4 * rate];
    source[rate..3 * rate].fill(0.0);
    let output = convert_packets(rate, &source, &[441, 7, 960]);
    assert_timing(&output, 4 * OUTPUT_RATE);
    assert!(output[0].1.iter().any(|&sample| sample != 0));
    assert!(
        output[51..149]
            .iter()
            .all(|(_, pcm)| pcm.iter().all(|&sample| sample == 0))
    );
    assert!(output[199].1.iter().any(|&sample| sample != 0));
}

#[test]
fn stereo_is_downmixed_before_rate_conversion() {
    for rate in RATES {
        let frames = rate / 20;
        let mut converter = begin(config(rate as u32, 2, SampleFormat::F32));
        let end = at(50_000_000);
        let mut output = Vec::new();
        converter
            .push(
                SOURCE,
                &[0.75_f32, -0.25].repeat(frames),
                &callback(0, 0),
                Some(end),
                collect(&mut output),
            )
            .unwrap();
        converter.finish(end, collect(&mut output)).unwrap();
        assert!(output == convert_packets(rate, &vec![0.25; frames], &[frames]));
    }
}

#[test]
fn ceiling_clips_without_confirming_the_release() {
    let mut converter = begin(config(16_000, 1, SampleFormat::I16));
    let ceiling = at(4 * 62_500);
    for (end, result) in [
        (at(3 * 62_500), Ok(())),
        (ceiling, Ok(())),
        (at(2 * 62_500), Err(CaptureError::InvalidInterval)),
        (at(5 * 62_500), Err(CaptureError::InvalidInterval)),
    ] {
        let mut output = Vec::new();
        converter.begin(at(0), Some(ceiling)).unwrap();
        converter
            .push(
                SOURCE,
                &[1_i16; 3],
                &callback(0, 0),
                None,
                collect(&mut output),
            )
            .unwrap();
        if end == ceiling {
            converter
                .push(
                    SOURCE,
                    &[2_i16, i16::MAX],
                    &callback(3 * 62_500, 0),
                    None,
                    collect(&mut output),
                )
                .unwrap();
        }
        assert_eq!(converter.finish(end, collect(&mut output)), result);
        match end {
            e if e == ceiling => assert_eq!(output, [(at(0), vec![1, 1, 1, 2])]),
            e if e == at(3 * 62_500) => assert_eq!(output, [(at(0), vec![1, 1, 1])]),
            _ => assert!(output.is_empty()),
        }
    }
    assert_eq!(
        converter.begin(ceiling, Some(at(0))),
        Err(CaptureError::InvalidInterval)
    );
}
