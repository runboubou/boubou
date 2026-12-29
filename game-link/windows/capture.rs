//! Convert typed CPAL packets in the WASAPI stream clock domain.
//! CPAL 0.18.2 does not expose WASAPI's timestamp-error or silent flags here.
//! The stream owner must separately report observable xruns and endpoint loss.

pub(super) mod hold;

use cpal::{FromSample, InputCallbackInfo, Sample, SampleFormat, SizedSample, StreamInstant};
use sonora_common_audio::audio_util::float_to_s16;
use sonora_common_audio::sinc_resampler::{SincResampler, SincResamplerCallback};

const OUTPUT_RATE: usize = 16_000;
const OUTPUT_FRAME: usize = 320;
const OUTPUT_BLOCK: usize = OUTPUT_RATE / 100;
const MAX_INPUT_BLOCK: usize = 960;
// Cap work per callback at one second of native audio.
const MAX_PACKET_SECONDS: usize = 1;
const NANOS_PER_SECOND: u128 = 1_000_000_000;
// WASAPI reports capture timestamps in 100 ns units. Device timestamp accuracy
// needs an independent bound.
const WASAPI_TICK_NS: u128 = 100;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum CaptureError {
    UnsupportedConfig,
    MalformedPacket,
    InvalidClock,
    Discontinuity,
    InvalidInterval,
    InputUnavailable,
    DrainExpired,
    StaleSource,
    #[cfg(test)]
    OutputRejected,
}

struct TimedPcm<'a> {
    captured_at: StreamInstant,
    samples: &'a [i16],
}

#[derive(Clone, Copy)]
struct PacketTime {
    // Clock positions are nanoseconds multiplied by the source rate. One frame takes
    // exactly NANOS_PER_SECOND units, including at fractional-nanosecond periods.
    observed_start: u128,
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
            let expected = previous.observed_start + previous.frames as u128 * NANOS_PER_SECOND;
            // Allow up to 250 ppm between packets, capped at a quarter of a source
            // period so a missing or duplicated frame still invalidates continuity.
            let drift =
                (previous.frames as u128 * NANOS_PER_SECOND / 4_000).min(NANOS_PER_SECOND / 4);
            if observed <= previous.observed_start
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
        let duration = frames as u128 * NANOS_PER_SECOND;
        instant_at((start.max(observed) + duration).div_ceil(rate as u128))?;
        Ok(Self {
            observed_start: observed,
            start,
            end: start + duration,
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

struct Interval {
    start: StreamInstant,
    ceiling: Option<StreamInstant>,
    end: Option<StreamInstant>,
    accepted_through: u128,
}

impl Interval {
    fn set_end(&mut self, end: StreamInstant, rate: usize) -> Result<(), CaptureError> {
        if end < self.start
            || self.ceiling.is_some_and(|ceiling| end > ceiling)
            || self.end.is_some_and(|known| known != end)
            || end.as_nanos() * (rate as u128) < self.accepted_through
        {
            // Moving an edge behind admitted samples cannot undo their filter contribution.
            return Err(CaptureError::InvalidInterval);
        }
        self.end = Some(end);
        Ok(())
    }
}

struct Converter {
    source: u64,
    interval: Option<Interval>,
    rate: usize,
    channels: usize,
    format: SampleFormat,
    packet: Option<PacketTime>,
    resampler: Option<SincResampler>,
    input: [f32; MAX_INPUT_BLOCK],
    input_len: usize,
    accepted: u128,
    produced: u128,
    pending_time: Option<StreamInstant>,
    output: [i16; OUTPUT_FRAME],
    output_len: usize,
    output_time: StreamInstant,
}

impl Converter {
    /// The owner assigns a distinct source ID to each stream instance and tags callbacks with it.
    fn new(source: u64, config: &cpal::SupportedStreamConfig) -> Result<Self, CaptureError> {
        let rate = config.sample_rate() as usize;
        let channels = usize::from(config.channels());
        let format = config.sample_format();
        if !matches!(rate, OUTPUT_RATE | 44_100 | 48_000 | 96_000)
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
            source,
            interval: None,
            rate,
            channels,
            format,
            packet: None,
            resampler: (rate != OUTPUT_RATE)
                .then(|| SincResampler::new(rate as f64 / OUTPUT_RATE as f64, rate / 100)),
            input: [0.0; MAX_INPUT_BLOCK],
            input_len: 0,
            accepted: 0,
            produced: 0,
            pending_time: None,
            output: [0; OUTPUT_FRAME],
            output_len: 0,
            output_time: StreamInstant::ZERO,
        })
    }

    /// The owner supplies conservative press and release bounds in the stream clock.
    /// Move press later and release earlier to account for clock mapping, capture
    /// timestamp quantization and device timestamp uncertainty. The converter's
    /// packet continuity tolerance is separate from those bounds.
    /// If either bound cannot be established, call `discard` and drop all provisional PCM.
    fn begin(
        &mut self,
        start: StreamInstant,
        ceiling: Option<StreamInstant>,
    ) -> Result<(), CaptureError> {
        self.discard();
        if ceiling.is_some_and(|ceiling| ceiling < start) {
            return Err(CaptureError::InvalidInterval);
        }
        self.interval = Some(Interval {
            start,
            ceiling,
            end: None,
            accepted_through: 0,
        });
        Ok(())
    }

    /// Returns the exclusive capture watermark on the adjusted sample clock, rounded down.
    /// The nonblocking sink holds PCM locally until finish succeeds and drops provisional
    /// PCM on cancellation, input loss, a new begin, or an active interval error.
    /// Use the same conservative release bound here and in `finish` whenever it is known.
    /// Once supplied, the end is fixed. A late release before an admitted sample's end
    /// on either the reported or adjusted clock invalidates the interval.
    /// An unconfirmed interval is clipped at its ceiling. The owner bounds its sink.
    /// A callback tagged with a different source is ignored.
    fn push<T: SizedSample>(
        &mut self,
        source: u64,
        input: &[T],
        info: &InputCallbackInfo,
        end: Option<StreamInstant>,
        mut emit: impl FnMut(TimedPcm<'_>) -> Result<(), CaptureError>,
    ) -> Result<StreamInstant, CaptureError>
    where
        f64: FromSample<T>,
    {
        if source != self.source {
            return Err(CaptureError::StaleSource);
        }
        let result = self.push_packet(input, info, end, &mut emit);
        if result.is_err() {
            self.discard();
        }
        result
    }

    fn push_packet<T: SizedSample>(
        &mut self,
        input: &[T],
        info: &InputCallbackInfo,
        end: Option<StreamInstant>,
        emit: &mut impl FnMut(TimedPcm<'_>) -> Result<(), CaptureError>,
    ) -> Result<StreamInstant, CaptureError>
    where
        f64: FromSample<T>,
    {
        let interval = self
            .interval
            .as_mut()
            .ok_or(CaptureError::InputUnavailable)?;
        if let Some(end) = end {
            interval.set_end(end, self.rate)?;
        }
        let frames = input.len() / self.channels;
        if T::FORMAT != self.format
            || frames == 0
            || !input.len().is_multiple_of(self.channels)
            || frames > self.rate * MAX_PACKET_SECONDS
        {
            return Err(CaptureError::MalformedPacket);
        }
        let packet = PacketTime::new(self.packet, info, self.rate, frames)?;
        let scaled_rate = self.rate as u128;
        // A whole native frame must fit under both clocks before it enters the filter.
        // Keep the adjusted phase for timestamps and progress through the stream.
        let earliest_start = packet.start.min(packet.observed_start);
        let latest_start = packet.start.max(packet.observed_start);
        let first = ((interval.start.as_nanos() * scaled_rate)
            .saturating_sub(earliest_start)
            .div_ceil(NANOS_PER_SECOND))
        .min(frames as u128) as usize;
        let last = interval.end.or(interval.ceiling).map_or(frames, |edge| {
            ((edge.as_nanos() * scaled_rate).saturating_sub(latest_start) / NANOS_PER_SECOND)
                .min(frames as u128) as usize
        });
        let length = last.saturating_sub(first);
        if length != 0 {
            let latest_end = latest_start + last as u128 * NANOS_PER_SECOND;
            interval.accepted_through = interval.accepted_through.max(latest_end);
        }
        let admitted = &input[first * self.channels..(first + length) * self.channels];
        for (offset, frame) in admitted.chunks_exact(self.channels).enumerate() {
            if self.accepted.is_multiple_of((self.rate / 50) as u128) {
                // A 20 ms output frame starts on an exact native frame at all four rates.
                // Keep its source time until the filter has enough lookahead to emit it.
                debug_assert!(self.pending_time.is_none());
                self.pending_time = Some(packet.instant(first + offset, self.rate)?);
            }
            self.accept(mono(frame)?, emit)?;
        }
        self.packet = Some(packet);
        packet.watermark(self.rate)
    }

    fn accept(
        &mut self,
        normalized: f32,
        emit: &mut impl FnMut(TimedPcm<'_>) -> Result<(), CaptureError>,
    ) -> Result<(), CaptureError> {
        self.accepted += 1;
        let Some(resampler) = &self.resampler else {
            // Normalization by 32768 and conversion back are exact for native mono PCM16.
            return self.sample(normalized, emit);
        };
        self.input[self.input_len] = normalized;
        self.input_len += 1;
        if self.input_len == self.rate / 100 {
            let count = if self.produced == 0 {
                resampler.chunk_size()
            } else {
                OUTPUT_BLOCK
            };
            self.resample(count, emit)?;
        }
        Ok(())
    }

    fn resample(
        &mut self,
        count: usize,
        emit: &mut impl FnMut(TimedPcm<'_>) -> Result<(), CaptureError>,
    ) -> Result<(), CaptureError> {
        // At finish, one partial block plus pending lookahead may produce more than 160 samples.
        let mut output = [0.0; OUTPUT_FRAME];
        let mut source = PullInput(&self.input[..self.input_len]);
        self.resampler
            .as_mut()
            .expect("resampling requires a filter")
            .resample(count, &mut output, &mut source);
        self.input_len = 0;
        for &sample in &output[..count] {
            self.sample(sample, emit)?;
        }
        Ok(())
    }

    fn sample(
        &mut self,
        normalized: f32,
        emit: &mut impl FnMut(TimedPcm<'_>) -> Result<(), CaptureError>,
    ) -> Result<(), CaptureError> {
        if self.output_len == 0 {
            self.output_time = self
                .pending_time
                .take()
                .expect("output frame has a source time");
        }
        self.output[self.output_len] = float_to_s16(normalized);
        self.output_len += 1;
        self.produced += 1;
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

    /// Drain the filter only after capture reached the confirmed end of the interval.
    /// Use the conservative release bound described in `begin`. On error, drop all provisional PCM.
    fn finish(
        &mut self,
        end: StreamInstant,
        mut emit: impl FnMut(TimedPcm<'_>) -> Result<(), CaptureError>,
    ) -> Result<(), CaptureError> {
        let result = self.finish_interval(end, &mut emit);
        self.discard();
        result
    }

    fn finish_interval(
        &mut self,
        end: StreamInstant,
        emit: &mut impl FnMut(TimedPcm<'_>) -> Result<(), CaptureError>,
    ) -> Result<(), CaptureError> {
        let interval = self
            .interval
            .as_mut()
            .ok_or(CaptureError::InputUnavailable)?;
        interval.set_end(end, self.rate)?;
        if end != interval.start
            && !self
                .packet
                .is_some_and(|packet| packet.end >= end.as_nanos() * self.rate as u128)
        {
            return Err(CaptureError::InputUnavailable);
        }
        self.drain(emit)
    }

    fn confirm_end(&mut self, end: StreamInstant) -> Result<(), CaptureError> {
        self.interval
            .as_mut()
            .ok_or(CaptureError::InputUnavailable)?
            .set_end(end, self.rate)
    }

    /// A stream error arrives independently of the audio sink and can precede data delivery.
    #[cfg(test)]
    fn input_lost(&mut self, source: u64) -> CaptureError {
        if source != self.source {
            return CaptureError::StaleSource;
        }
        self.discard();
        CaptureError::InputUnavailable
    }

    fn drain(
        &mut self,
        emit: &mut impl FnMut(TimedPcm<'_>) -> Result<(), CaptureError>,
    ) -> Result<(), CaptureError> {
        let target = self.accepted * OUTPUT_RATE as u128 / self.rate as u128;
        let remaining = target - self.produced;
        if remaining != 0 {
            // The unproduced positions span at most a partial block plus filter lookahead.
            self.resample(remaining as usize, emit)?;
        }
        if self.output_len != 0 {
            self.emit(emit)?;
        }
        Ok(())
    }

    fn discard(&mut self) {
        self.interval = None;
        self.packet = None;
        if let Some(resampler) = &mut self.resampler {
            resampler.flush();
        }
        self.input.fill(0.0);
        self.input_len = 0;
        self.accepted = 0;
        self.produced = 0;
        self.pending_time = None;
        self.output_len = 0;
        self.output_time = StreamInstant::ZERO;
        self.output.fill(0);
    }
}

struct PullInput<'a>(&'a [f32]);

impl SincResamplerCallback for PullInput<'_> {
    fn run(&mut self, frames: usize, destination: &mut [f32]) {
        let count = frames.min(self.0.len());
        let (input, rest) = self.0.split_at(count);
        destination[..count].copy_from_slice(input);
        destination[count..frames].fill(0.0);
        self.0 = rest;
    }
}

pub(super) fn mono<T: SizedSample>(frame: &[T]) -> Result<f32, CaptureError>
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
