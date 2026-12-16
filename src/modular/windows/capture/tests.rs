use super::*;
use cpal::{InputStreamTimestamp, SupportedBufferSize, SupportedStreamConfig};

fn config(rate: u32, channels: u16, format: SampleFormat) -> SupportedStreamConfig {
    SupportedStreamConfig::new(channels, rate, SupportedBufferSize::Unknown, format)
}

fn callback(capture: u64, delay: u64) -> InputCallbackInfo {
    InputCallbackInfo::new(InputStreamTimestamp {
        capture: StreamInstant::from_nanos(capture),
        callback: StreamInstant::from_nanos(capture + delay),
    })
}

type Output = Vec<(StreamInstant, Vec<i16>)>;

fn collect(output: &mut Output) -> impl FnMut(TimedPcm<'_>) -> Result<(), CaptureError> + '_ {
    |frame| {
        output.push((frame.captured_at, frame.samples.to_vec()));
        Ok(())
    }
}

fn convert<T: SizedSample>(channels: u16, input: &[T]) -> Output
where
    f64: FromSample<T>,
{
    let mut converter = Converter::new(&config(16_000, channels, T::FORMAT)).unwrap();
    let mut output = Vec::new();
    converter
        .push(input, &callback(0, 0), collect(&mut output))
        .unwrap();
    converter.finish(collect(&mut output)).unwrap();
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
    let mut converter = Converter::new(&config(16_000, 1, SampleFormat::I16)).unwrap();
    let mut output = Vec::new();
    for (time, count, delay) in [(0, 319, 30_000_000), (19_937_500, 5, 400_000_000)] {
        assert_eq!(
            converter.push(
                &vec![1_i16; count],
                &callback(time, delay),
                collect(&mut output)
            ),
            Ok(StreamInstant::from_nanos(time + count as u64 * 62_500))
        );
    }
    converter.finish(collect(&mut output)).unwrap();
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
            Converter::new(&configuration),
            Err(CaptureError::UnsupportedConfig)
        ));
    }
    let mut converter = Converter::new(&config(16_000, 2, SampleFormat::F32)).unwrap();
    let info = callback(0, 0);
    for input in [
        &[][..],
        &[0.0][..],
        &[f32::NAN, 0.0],
        &[f32::INFINITY, 0.0],
        &[0.0, f32::NEG_INFINITY],
        &vec![0.0; 32_002],
    ] {
        assert_eq!(
            converter.push(input, &info, |_| unreachable!()),
            Err(CaptureError::MalformedPacket)
        );
    }
    assert_eq!(
        converter.push(&[0_i16; 2], &info, |_| unreachable!()),
        Err(CaptureError::MalformedPacket)
    );
}

#[test]
fn rejects_invalid_clock_and_discontinuity() {
    let mut converter = Converter::new(&config(16_000, 1, SampleFormat::I16)).unwrap();
    for next in [937_500, 1_000_000, 1_062_500, 1_187_500] {
        converter
            .push(&[0_i16; 2], &callback(1_000_000, 0), |_| unreachable!())
            .unwrap();
        assert_eq!(
            converter.push(&[0_i16], &callback(next, 0), |_| unreachable!()),
            Err(CaptureError::Discontinuity)
        );
    }
    let max = StreamInstant::new(u64::MAX, 999_999_999);
    for (capture, called) in [
        (max, max),
        (StreamInstant::from_nanos(1), StreamInstant::ZERO),
    ] {
        let info = InputCallbackInfo::new(InputStreamTimestamp {
            capture,
            callback: called,
        });
        assert_eq!(
            converter.push(&[0_i16], &info, |_| unreachable!()),
            Err(CaptureError::InvalidClock)
        );
    }
}

#[test]
fn rejected_output_clears_buffered_audio() {
    let mut converter = Converter::new(&config(16_000, 1, SampleFormat::I16)).unwrap();
    assert_eq!(
        converter.push(&[1_i16; 321], &callback(0, 0), |_| Err(
            CaptureError::OutputRejected
        )),
        Err(CaptureError::OutputRejected)
    );
    converter.finish(|_| unreachable!()).unwrap();
}

const RATES: [usize; 4] = [16_000, 44_100, 48_000, 96_000];

fn packet_time(source_index: usize, rate: usize) -> u64 {
    // Match the native QPC quantization before CPAL converts to nanoseconds.
    (source_index as u64 * 10_000_000 / rate as u64) * 100
}

fn convert_packets(rate: usize, source: &[f32], sizes: &[usize]) -> Output {
    let mut converter = Converter::new(&config(rate as u32, 1, SampleFormat::F32)).unwrap();
    let mut output = Vec::new();
    let mut offset = 0;
    for &size in sizes.iter().cycle() {
        if offset == source.len() {
            break;
        }
        let end = (offset + size).min(source.len());
        converter
            .push(
                &source[offset..end],
                &callback(packet_time(offset, rate), 25_000_000),
                collect(&mut output),
            )
            .unwrap();
        offset = end;
    }
    converter.finish(collect(&mut output)).unwrap();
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
