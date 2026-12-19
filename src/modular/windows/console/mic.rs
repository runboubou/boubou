//! The default Windows microphone for held turns (#181 §3.6). The stream opens
//! in the device's own format, and the audio thread hands each packet to the
//! capture ring, which downmixes it to mono. Capture without automatic format
//! conversion is all cpal offers, so only rates the converter takes are used.

use super::clock::Anchor;
use super::packets::Capture;
use cpal::{SampleFormat, SupportedBufferSize, SupportedStreamConfig};
use std::sync::Arc;
#[cfg(windows)]
use {
    super::super::capture::hold::next_identity,
    super::clock::DEVICE_SLACK,
    cpal::traits::{DeviceTrait, HostTrait, StreamTrait},
    cpal::{FromSample, InputCallbackInfo, SizedSample},
    std::time::Instant,
};

/// Paired clock reads tried when anchoring the stream to `Instant`.
#[cfg(windows)]
const ANCHOR_TRIES: usize = 32;

/// Why the microphone did not open.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
// Tests build the pure parts without a device, so nothing opens a stream.
#[cfg_attr(any(not(windows), test), allow(dead_code))]
pub(in crate::windows) enum MicError {
    /// No default input device.
    NoDevice,
    /// The device's rate or sample format is one the converter does not take.
    Unsupported,
    /// Memory for the capture ring could not be reserved.
    Storage,
    /// The stream clock could not be anchored to `Instant`.
    Clock,
    /// WASAPI refused the device or the stream. Microphone privacy settings
    /// usually do not show up here: a denied app gets a stream of silence.
    Failed,
}

/// One line for the player. Typing works without a microphone.
pub(in crate::windows) fn message(error: MicError) -> &'static str {
    match error {
        MicError::NoDevice => "No microphone found. Typing still works.",
        MicError::Unsupported => {
            "The microphone's format is not supported. Set it to 48000 Hz in \
             Windows sound settings to talk. Typing still works."
        }
        MicError::Storage => "Cannot reserve memory for the microphone. Typing still works.",
        MicError::Clock => "The microphone's clock cannot be read. Typing still works.",
        MicError::Failed => {
            "The microphone did not open. Check that it is connected and that no \
             other app has exclusive use of it. Typing still works."
        }
    }
}

/// Whether the converter takes the device's audio. The ring downmixes any
/// channel count.
pub(in crate::windows) fn supported(config: &SupportedStreamConfig) -> bool {
    matches!(config.sample_rate(), 16_000 | 44_100 | 48_000 | 96_000)
        && config.channels() > 0
        && matches!(
            config.sample_format(),
            SampleFormat::U8
                | SampleFormat::I16
                | SampleFormat::I24
                | SampleFormat::I32
                | SampleFormat::I64
                | SampleFormat::F32
                | SampleFormat::F64
        )
}

/// The format the hold receives: mono `f32` at the device's rate.
pub(in crate::windows) fn hold_config(rate: u32) -> SupportedStreamConfig {
    SupportedStreamConfig::new(1, rate, SupportedBufferSize::Unknown, SampleFormat::F32)
}

/// What a stream error does to the capture.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Reaction {
    /// Audio was dropped: leave a hole so a hold spanning it is lost.
    Gap,
    /// The stream keeps running as it was.
    Ignore,
    /// The stream has stopped for good. A change of default input device
    /// reports this too: cpal keeps capturing the old device but never
    /// rebinds, so the capture counts as lost until the microphone reopens.
    Fail,
}

fn reaction(kind: cpal::ErrorKind) -> Reaction {
    match kind {
        cpal::ErrorKind::Xrun => Reaction::Gap,
        cpal::ErrorKind::RealtimeDenied => Reaction::Ignore,
        _ => Reaction::Fail,
    }
}

/// An open microphone. Tests put a fake in place of the stream.
pub(in crate::windows) struct Microphone<S = cpal::Stream> {
    /// Captures until dropped.
    pub(in crate::windows) stream: S,
    pub(in crate::windows) capture: Arc<Capture>,
    pub(in crate::windows) anchor: Anchor,
    pub(in crate::windows) rate: u32,
    /// Tags this stream's holds.
    pub(in crate::windows) source: u64,
}

#[cfg(windows)]
impl Microphone {
    pub(in crate::windows) fn open() -> Result<Self, MicError> {
        let device = cpal::default_host()
            .default_input_device()
            .ok_or(MicError::NoDevice)?;
        let config = device
            .default_input_config()
            .map_err(|_| MicError::Failed)?;
        if !supported(&config) {
            return Err(MicError::Unsupported);
        }
        let rate = config.sample_rate();
        let capture =
            Arc::new(Capture::new(rate, config.channels()).map_err(|_| MicError::Storage)?);
        let stream = match config.sample_format() {
            SampleFormat::U8 => build::<u8>(&device, &config, &capture),
            SampleFormat::I16 => build::<i16>(&device, &config, &capture),
            SampleFormat::I24 => build::<cpal::I24>(&device, &config, &capture),
            SampleFormat::I32 => build::<i32>(&device, &config, &capture),
            SampleFormat::I64 => build::<i64>(&device, &config, &capture),
            SampleFormat::F32 => build::<f32>(&device, &config, &capture),
            SampleFormat::F64 => build::<f64>(&device, &config, &capture),
            _ => return Err(MicError::Unsupported),
        }
        .map_err(|_| MicError::Failed)?;
        stream.play().map_err(|_| MicError::Failed)?;
        let anchor = Anchor::sample(
            || (Instant::now(), stream.now(), Instant::now()),
            ANCHOR_TRIES,
            DEVICE_SLACK,
        )
        .ok_or(MicError::Clock)?;
        Ok(Self {
            stream,
            capture,
            anchor,
            rate,
            source: next_identity().map_err(|_| MicError::Failed)?,
        })
    }
}

#[cfg(windows)]
fn build<T>(
    device: &cpal::Device,
    config: &SupportedStreamConfig,
    capture: &Arc<Capture>,
) -> Result<cpal::Stream, cpal::Error>
where
    T: SizedSample + Send + 'static,
    f64: FromSample<T>,
{
    let (packets, errors) = (Arc::clone(capture), Arc::clone(capture));
    device.build_input_stream(
        config.config(),
        move |pcm: &[T], info: &InputCallbackInfo| packets.write(pcm, info.timestamp()),
        move |error: cpal::Error| match reaction(error.kind()) {
            Reaction::Gap => errors.gap(),
            Reaction::Ignore => {}
            Reaction::Fail => errors.fail(),
        },
        None,
    )
}

#[cfg(test)]
mod tests;
