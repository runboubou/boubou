use crate::speaker::audio_context;
use anyhow::{Context, Result, ensure};
use maudio::{
    audio::sample_rate::SampleRate,
    device::{
        Device, DeviceOps,
        device_builder::{DeviceBuilder, DeviceBuilderOps},
    },
};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver},
    },
    time::{Duration, Instant},
};

pub(super) struct Microphone {
    device: Device<i16>,
    frames: Receiver<Vec<i16>>,
    overflow: Arc<AtomicBool>,
    last: Instant,
}

impl Microphone {
    pub fn open(check: &dyn Fn() -> Result<()>) -> Result<Self> {
        check()?;
        #[cfg(target_os = "macos")]
        permission(check)?;
        let context = audio_context()?;
        // Never let the audio callback block or queue a long, stale question.
        let (send, frames) = mpsc::sync_channel(50);
        let overflow = Arc::new(AtomicBool::new(false));
        let lost = overflow.clone();
        let mut device = DeviceBuilder::capture()
            .i16()
            .context(&context)
            .sample_rate(SampleRate::Sr24000)
            .capture_channels(1)
            .period_size_millis(20)
            .with_callback(move |_, input| {
                if send.try_send(input.to_vec()).is_err() {
                    lost.store(true, Ordering::Relaxed);
                }
            })
            .context(
                "Cannot open the microphone. Check the input device and microphone permission",
            )?;
        device
            .device_start()
            .context("Cannot start the microphone")?;
        Ok(Self {
            device,
            frames,
            overflow,
            last: Instant::now(),
        })
    }

    pub fn next(&mut self) -> Result<Option<Vec<i16>>> {
        ensure!(self.device.is_started(), "Microphone stopped");
        ensure!(
            !self.overflow.load(Ordering::Relaxed),
            "Microphone audio was lost. Restart the conversation"
        );
        if let Ok(frame) = self.frames.try_recv() {
            self.last = Instant::now();
            return Ok(Some(frame));
        }
        ensure!(
            self.last.elapsed() < Duration::from_secs(5),
            "No input from the microphone. Check the device and microphone permission"
        );
        Ok(None)
    }
}

// Core Audio can deliver silence when the responsible terminal lacks permission.
#[cfg(target_os = "macos")]
fn permission(check: &dyn Fn() -> Result<()>) -> Result<()> {
    use objc2_av_foundation::{AVAuthorizationStatus as Status, AVCaptureDevice, AVMediaTypeAudio};
    // SAFETY: AVMediaTypeAudio is the framework's audio constant. The copied
    // block owns its sender and can run on any dispatch queue.
    let audio = unsafe { AVMediaTypeAudio }.context("Audio capture is unavailable")?;
    let status = unsafe { AVCaptureDevice::authorizationStatusForMediaType(audio) };
    let granted = if status == Status::NotDetermined {
        let (tx, rx) = mpsc::channel();
        let callback = block2::RcBlock::new(move |allowed: objc2::runtime::Bool| {
            let _ = tx.send(allowed.as_bool());
        });
        unsafe { AVCaptureDevice::requestAccessForMediaType_completionHandler(audio, &callback) };
        loop {
            check()?;
            match rx.recv_timeout(Duration::from_millis(50)) {
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if crossterm::terminal::is_raw_mode_enabled()?
                        && super::terminal::key(Duration::ZERO)?
                            == Some(crossterm::event::KeyCode::Esc)
                    {
                        return Err(boubou_runtime::Cancelled.into());
                    }
                }
                result => break result?,
            }
        }
    } else {
        status == Status::Authorized
    };
    ensure!(
        granted,
        "Allow microphone access for your terminal in System Settings > Privacy & Security > Microphone"
    );
    Ok(())
}
