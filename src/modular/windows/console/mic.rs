//! The default Windows microphone for held turns (#181 §3.6). The stream opens
//! in the device's own format, and the audio thread hands each packet to the
//! capture ring, which downmixes it to mono. Capture without automatic format
//! conversion is all cpal offers, so only rates the converter takes are used.

use super::clock::Anchor;
use super::packets::Capture;
use cpal::{BufferSize, SampleFormat, StreamConfig, SupportedBufferSize, SupportedStreamConfig};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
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
    /// Windows keeps the microphone from desktop apps. Its settings say so, or it
    /// refused to open the microphone. One that opens anyway may deliver only silence.
    Denied,
    /// WASAPI refused the device or the stream for another reason.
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
        MicError::Denied => {
            "To talk, allow desktop apps to use your microphone in Windows \
             privacy settings. Typing still works."
        }
        MicError::Failed => {
            "The microphone did not open. Check that it is connected and that no \
             other app has exclusive use of it. Typing still works."
        }
    }
}

/// What the group policy `LetAppsAccessMicrophone` forces. Any other value leaves
/// the choice to the person.
const FORCE_ALLOW: u32 = 1;
const FORCE_DENY: u32 = 2;

/// Whether Windows keeps the microphone from desktop apps. They need every switch
/// in Windows Settings on, and the policy outranks the switches. Only an explicit
/// denial counts, so a setting that is missing or unknown denies nothing.
fn denies(policy: Option<u32>, switches: &[Option<String>]) -> bool {
    match policy {
        Some(FORCE_DENY) => true,
        Some(FORCE_ALLOW) => false,
        _ => switches.iter().flatten().any(|switch| switch == "Deny"),
    }
}

/// Runs `open` unless Windows keeps the microphone from desktop apps.
pub(in crate::windows) fn unless_denied<T>(
    denied: bool,
    open: impl FnOnce() -> Result<T, MicError>,
) -> Result<T, MicError> {
    if denied {
        Err(MicError::Denied)
    } else {
        open()
    }
}

/// Runs `work` on a thread of its own, since Windows can be slow to answer while
/// devices change. Each call returns what it found, or `None` while it runs. The call
/// after an answer starts it again.
#[cfg_attr(not(windows), allow(dead_code))]
pub(in crate::windows) fn aside(
    work: impl Fn() -> Result<(), MicError> + Clone + Send + 'static,
) -> impl FnMut() -> Option<Result<(), MicError>> {
    let mut thread: Option<JoinHandle<_>> = None;
    move || {
        if let Some(done) = thread.take_if(|thread| thread.is_finished()) {
            return Some(done.join().unwrap_or(Err(MicError::Failed)));
        }
        if thread.is_none() {
            let started = thread::Builder::new()
                .name("microphone check".into())
                .spawn(work.clone());
            let Ok(started) = started else {
                return Some(Err(MicError::Failed));
            };
            thread = Some(started);
        }
        None
    }
}

/// The line that `boubou run` adds when the privacy settings deny the microphone. It
/// opens the microphone anyway, because an old denial may stay behind in them (#579).
/// `failure` is the line that says why talking is off, which may already say the same.
pub(in crate::windows) fn warning(denied: bool, failure: Option<&str>) -> Option<&'static str> {
    let privacy = message(MicError::Denied);
    match failure {
        _ if !denied => None,
        None => Some(
            "Windows privacy settings deny desktop apps the microphone. \
             If BouBou cannot hear you, allow it there.",
        ),
        Some(line) if line == privacy => None,
        Some(_) => Some(privacy),
    }
}

/// What Windows returns for a microphone that its privacy settings deny.
const E_ACCESSDENIED: i32 = 0x8007_0005_u32 as i32;

/// Why cpal did not open the microphone. cpal 0.18.2 reports a refusal by Windows as a
/// general error, with the code only in its text, after words in the display language.
fn refusal(error: cpal::Error) -> MicError {
    let code = format!("(os error {E_ACCESSDENIED})");
    if error.kind() == cpal::ErrorKind::PermissionDenied || error.to_string().contains(&code) {
        MicError::Denied
    } else {
        MicError::Failed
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

/// The device's own format, with room for 200 milliseconds in WASAPI's buffer. Its
/// default can be as short as two packets, so a short delay of the capture thread
/// would lose audio and drop the hold. Packets still arrive as often.
#[cfg_attr(not(windows), allow(dead_code))]
fn stream_config(config: &SupportedStreamConfig) -> StreamConfig {
    StreamConfig {
        buffer_size: BufferSize::Fixed(config.sample_rate() / 5),
        ..config.config()
    }
}

/// The format the hold receives: mono `f32` at the device's rate.
pub(in crate::windows) fn hold_config(rate: u32) -> SupportedStreamConfig {
    SupportedStreamConfig::new(1, rate, SupportedBufferSize::Unknown, SampleFormat::F32)
}

/// What a stream error does to the capture.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Reaction {
    /// Audio was dropped: leave a hole. `Feeder` decides what it does to a hold.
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
    /// `open` for the desktop app, which must not try a microphone that Windows
    /// denies.
    pub(in crate::windows) fn open_unless_denied() -> Result<Self, MicError> {
        unless_denied(consent::denied(), Self::open)
    }

    /// Whether `open_unless_denied` could work. Reads the default device and its
    /// format, and opens no stream.
    pub(in crate::windows) fn check() -> Result<(), MicError> {
        unless_denied(consent::denied(), || Self::find().map(|_| ()))
    }

    fn find() -> Result<(cpal::Device, SupportedStreamConfig), MicError> {
        let device = cpal::default_host()
            .default_input_device()
            .ok_or(MicError::NoDevice)?;
        let config = device.default_input_config().map_err(refusal)?;
        if supported(&config) {
            Ok((device, config))
        } else {
            Err(MicError::Unsupported)
        }
    }

    pub(in crate::windows) fn open() -> Result<Self, MicError> {
        let (device, config) = Self::find()?;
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
        .map_err(refusal)?;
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
        stream_config(config),
        move |pcm: &[T], info: &InputCallbackInfo| packets.write(pcm, info.timestamp()),
        move |error: cpal::Error| match reaction(error.kind()) {
            Reaction::Gap => errors.gap(),
            Reaction::Ignore => {}
            Reaction::Fail => errors.fail(),
        },
        None,
    )
}

#[cfg(windows)]
pub(in crate::windows) mod consent;

#[cfg(test)]
mod tests;
