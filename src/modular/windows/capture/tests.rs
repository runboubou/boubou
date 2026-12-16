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
