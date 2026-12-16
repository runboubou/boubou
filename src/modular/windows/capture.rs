//! Convert typed CPAL packets in the WASAPI stream clock domain.

use cpal::{FromSample, InputCallbackInfo, Sample, SampleFormat, SizedSample, StreamInstant};
use sonora_common_audio::audio_util::float_to_s16;

const OUTPUT_RATE: usize = 16_000;
const OUTPUT_FRAME: usize = 320;
// Cap work per callback at one second of native audio.
const MAX_PACKET_SECONDS: usize = 1;
const NANOS_PER_SECOND: u128 = 1_000_000_000;
const WASAPI_TICK_NS: u128 = 100;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CaptureError {
    UnsupportedConfig,
    MalformedPacket,
    InvalidClock,
    Discontinuity,
    OutputRejected,
}

struct TimedPcm<'a> {
    captured_at: StreamInstant,
    samples: &'a [i16],
}

#[derive(Clone, Copy)]
struct PacketTime {
    observed: StreamInstant,
    // These are nanoseconds multiplied by the source rate. One frame then takes exactly
    // NANOS_PER_SECOND units, including at rates with fractional-nanosecond periods.
    start: u128,
    end: u128,
    frames: usize,
}

impl PacketTime {
    fn new(
        previous: Option<Self>,
        info: &InputCallbackInfo,
        rate: usize,
        frames: usize,
    ) -> Result<Self, CaptureError> {
        let stamp = info.timestamp();
        if stamp
            .callback
            .checked_duration_since(stamp.capture)
            .is_none()
        {
            return Err(CaptureError::InvalidClock);
        }
        let observed = stamp.capture.as_nanos() * rate as u128;
        let quantization = WASAPI_TICK_NS * rate as u128;
        let start = if let Some(previous) = previous {
            let expected = previous.observed.as_nanos() * rate as u128
                + previous.frames as u128 * NANOS_PER_SECOND;
            // Allow up to 250 ppm between packets, capped at a quarter of a source
            // period so a missing or duplicated frame still invalidates continuity.
            let drift =
                (previous.frames as u128 * NANOS_PER_SECOND / 4_000).min(NANOS_PER_SECOND / 4);
            if stamp.capture <= previous.observed
                || observed.abs_diff(expected) > quantization + drift
            {
                return Err(CaptureError::Discontinuity);
            }

            // Keep the exact fractional phase across quantized packet boundaries.
            // If the device skews away from the nominal clock, follow it to within
            // one WASAPI tick without accumulating rounding error on every packet.
            previous.end.clamp(
                observed.saturating_sub(quantization),
                observed + quantization,
            )
        } else {
            observed
        };
        let end = start + frames as u128 * NANOS_PER_SECOND;
        instant_at(end.div_ceil(rate as u128))?;
        Ok(Self {
            observed: stamp.capture,
            start,
            end,
            frames,
        })
    }

    fn instant(self, offset: usize, rate: usize) -> Result<StreamInstant, CaptureError> {
        instant_at((self.start + offset as u128 * NANOS_PER_SECOND) / rate as u128)
    }

    fn watermark(self, rate: usize) -> Result<StreamInstant, CaptureError> {
        instant_at(self.end / rate as u128)
    }
}

fn instant_at(nanos: u128) -> Result<StreamInstant, CaptureError> {
    let seconds =
        u64::try_from(nanos / NANOS_PER_SECOND).map_err(|_| CaptureError::InvalidClock)?;
    Ok(StreamInstant::new(
        seconds,
        (nanos % NANOS_PER_SECOND) as u32,
    ))
}

struct Converter {
    rate: usize,
    channels: usize,
    format: SampleFormat,
    packet: Option<PacketTime>,
    output: [i16; OUTPUT_FRAME],
    output_len: usize,
    output_time: StreamInstant,
}

impl Converter {
    fn new(config: &cpal::SupportedStreamConfig) -> Result<Self, CaptureError> {
        let rate = config.sample_rate() as usize;
        let channels = usize::from(config.channels());
        let format = config.sample_format();
        if rate != OUTPUT_RATE
            || !matches!(channels, 1 | 2)
            || !matches!(
                format,
                SampleFormat::U8
                    | SampleFormat::I16
                    | SampleFormat::I24
                    | SampleFormat::I32
                    | SampleFormat::I64
                    | SampleFormat::F32
                    | SampleFormat::F64
            )
        {
            return Err(CaptureError::UnsupportedConfig);
        }
        Ok(Self {
            rate,
            channels,
            format,
            packet: None,
            output: [0; OUTPUT_FRAME],
            output_len: 0,
            output_time: StreamInstant::ZERO,
        })
    }

    /// The sink holds provisional audio locally and must discard it on any error.
    fn push<T: SizedSample>(
        &mut self,
        input: &[T],
        info: &InputCallbackInfo,
        mut emit: impl FnMut(TimedPcm<'_>) -> Result<(), CaptureError>,
    ) -> Result<StreamInstant, CaptureError>
    where
        f64: FromSample<T>,
    {
        let result = self.push_packet(input, info, &mut emit);
        if result.is_err() {
            self.reset();
        }
        result
    }

    fn push_packet<T: SizedSample>(
        &mut self,
        input: &[T],
        info: &InputCallbackInfo,
        emit: &mut impl FnMut(TimedPcm<'_>) -> Result<(), CaptureError>,
    ) -> Result<StreamInstant, CaptureError>
    where
        f64: FromSample<T>,
    {
        let frames = input.len() / self.channels;
        if T::FORMAT != self.format
            || frames == 0
            || !input.len().is_multiple_of(self.channels)
            || frames > self.rate * MAX_PACKET_SECONDS
        {
            return Err(CaptureError::MalformedPacket);
        }
        let packet = PacketTime::new(self.packet, info, self.rate, frames)?;
        for (index, frame) in input.chunks_exact(self.channels).enumerate() {
            if self.output_len == 0 {
                self.output_time = packet.instant(index, self.rate)?;
            }
            self.sample(mono(frame)?, emit)?;
        }
        self.packet = Some(packet);
        packet.watermark(self.rate)
    }

    fn sample(
        &mut self,
        normalized: f32,
        emit: &mut impl FnMut(TimedPcm<'_>) -> Result<(), CaptureError>,
    ) -> Result<(), CaptureError> {
        self.output[self.output_len] = float_to_s16(normalized);
        self.output_len += 1;
        if self.output_len == OUTPUT_FRAME {
            self.emit(emit)?;
        }
        Ok(())
    }

    fn emit(
        &mut self,
        emit: &mut impl FnMut(TimedPcm<'_>) -> Result<(), CaptureError>,
    ) -> Result<(), CaptureError> {
        emit(TimedPcm {
            captured_at: self.output_time,
            samples: &self.output[..self.output_len],
        })?;
        self.output_len = 0;
        Ok(())
    }

    fn finish(
        &mut self,
        mut emit: impl FnMut(TimedPcm<'_>) -> Result<(), CaptureError>,
    ) -> Result<(), CaptureError> {
        let result = if self.output_len == 0 {
            Ok(())
        } else {
            self.emit(&mut emit)
        };
        self.reset();
        result
    }

    fn reset(&mut self) {
        self.packet = None;
        self.output_len = 0;
        self.output_time = StreamInstant::ZERO;
        self.output.fill(0);
    }
}

fn mono<T: SizedSample>(frame: &[T]) -> Result<f32, CaptureError>
where
    f64: FromSample<T>,
{
    let mut sum = 0.0;
    for &sample in frame {
        let normalized = f64::from_sample(sample);
        if !normalized.is_finite() {
            return Err(CaptureError::MalformedPacket);
        }
        sum += normalized.clamp(-1.0, 1.0);
    }
    Ok((sum / frame.len() as f64) as f32)
}

#[cfg(test)]
mod tests;
