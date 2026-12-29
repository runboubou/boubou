//! The default Windows microphone for held turns (#181 §3.6). The stream opens
//! in the device's own format, and the audio thread hands each packet to the
//! capture ring, which downmixes it to mono. Capture without automatic format
//! conversion is all cpal offers, so only rates the converter takes are used.

use super::clock::Anchor;
use super::desktop_status::VoiceOff;
use super::packets::Capture;
use cpal::{BufferSize, SampleFormat, StreamConfig, SupportedBufferSize, SupportedStreamConfig};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
#[cfg(windows)]
use {
    super::super::{
        capture::hold::next_identity,
        endpoint::{Endpoint, Watch, keep_com_alive},
    },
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

impl From<MicError> for VoiceOff {
    fn from(error: MicError) -> Self {
        match error {
            MicError::Denied => Self::Denied,
            MicError::NoDevice => Self::Missing,
            MicError::Unsupported => Self::Format,
            MicError::Failed => Self::Unopened,
            MicError::Storage | MicError::Clock => Self::Failed,
        }
    }
}

/// Whether Windows keeps the microphone from this program, by its settings or a group
/// policy. Asks on every call, and neither opens the microphone nor shows a prompt. A
/// missing answer denies nothing: opening the microphone tells.
#[cfg(windows)]
pub(in crate::windows) fn denied() -> bool {
    use windows::Security::Authorization::AppCapabilityAccess::{
        AppCapability, AppCapabilityAccessStatus as Access,
    };
    keep_com_alive()
        .and_then(|()| AppCapability::Create(&"microphone".into()))
        .and_then(|microphone| microphone.CheckAccess())
        .is_ok_and(|access| matches!(access, Access::DeniedBySystem | Access::DeniedByUser))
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
    /// The stream has stopped for good. Default changes are watched separately.
    Fail,
}

fn reaction(kind: cpal::ErrorKind) -> Reaction {
    match kind {
        cpal::ErrorKind::Xrun => Reaction::Gap,
        cpal::ErrorKind::RealtimeDenied => Reaction::Ignore,
        _ => Reaction::Fail,
    }
}

/// WASAPI opens a paused stream. Only its original, still eligible press can start it.
pub(in crate::windows) enum Opening<S> {
    #[cfg(test)]
    Ready(Microphone<S>),
    Worker(
        JoinHandle<Result<Microphone<S>, MicError>>,
        fn(&S) -> Result<(), MicError>,
    ),
}

impl<S> Opening<S> {
    pub(super) fn ready(&self) -> bool {
        match self {
            #[cfg(test)]
            Self::Ready(_) => true,
            Self::Worker(job, _) => job.is_finished(),
        }
    }

    pub(super) fn start(self) -> Result<Microphone<S>, MicError> {
        match self {
            #[cfg(test)]
            Self::Ready(mic) => Ok(mic),
            Self::Worker(job, play) => {
                let mic = job.join().map_err(|_| MicError::Failed)??;
                if mic.capture.dead() {
                    return Err(MicError::NoDevice);
                }
                play(&mic.stream)?;
                Ok(mic)
            }
        }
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
    /// Whether `open` could work. Reads the default device and its format, and opens no
    /// stream.
    pub(in crate::windows) fn check() -> Result<(), MicError> {
        unless_denied(denied(), || Self::find().map(|_| ()))
    }

    fn find() -> Result<(Endpoint, SupportedStreamConfig), MicError> {
        let default = cpal::default_host().default_input_device();
        let endpoint = Endpoint::resolve(default).map_err(|e| match e.kind() {
            cpal::ErrorKind::DeviceNotAvailable => MicError::NoDevice,
            _ => refusal(e),
        })?;
        let config = endpoint.device.default_input_config().map_err(refusal)?;
        if supported(&config) {
            Ok((endpoint, config))
        } else {
            Err(MicError::Unsupported)
        }
    }

    pub(in crate::windows) fn open() -> Result<Opening<cpal::Stream>, MicError> {
        let job = thread::Builder::new()
            .name("microphone open".into())
            .spawn(Self::prepare)
            .map_err(|_| MicError::Failed)?;
        Ok(Opening::Worker(job, |stream| {
            stream.play().map_err(refusal)
        }))
    }

    fn prepare() -> Result<Self, MicError> {
        if denied() {
            return Err(MicError::Denied);
        }
        let lost = Arc::default();
        let watch = Watch::input(Arc::clone(&lost)).map_err(|_| MicError::Failed)?;
        let (endpoint, config) = Self::find()?;
        let rate = config.sample_rate();
        let capture = Arc::new(
            Capture::monitored(rate, config.channels(), lost, Some(watch))
                .map_err(|_| MicError::Storage)?,
        );
        let device = &endpoint.device;
        let stream = match config.sample_format() {
            SampleFormat::U8 => build::<u8>(device, &config, &capture),
            SampleFormat::I16 => build::<i16>(device, &config, &capture),
            SampleFormat::I24 => build::<cpal::I24>(device, &config, &capture),
            SampleFormat::I32 => build::<i32>(device, &config, &capture),
            SampleFormat::I64 => build::<i64>(device, &config, &capture),
            SampleFormat::F32 => build::<f32>(device, &config, &capture),
            SampleFormat::F64 => build::<f64>(device, &config, &capture),
            _ => return Err(MicError::Unsupported),
        }
        .map_err(refusal)?;
        // Access can change while WASAPI builds the stream. Keep this check
        // off the mailbox thread too.
        if denied() {
            return Err(MicError::Denied);
        }
        if capture.dead() || !endpoint.current() {
            return Err(MicError::NoDevice);
        }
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

#[cfg(test)]
mod tests;
