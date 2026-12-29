//! On Windows CPAL 0.18.2 can repeatedly fail to activate a default device
//! after a route change (RustAudio/cpal#1402). Resolve its ID before asking
//! for a format or stream. Concrete devices need their own default monitor.
use cpal::{
    Device, DeviceId, Error, ErrorKind,
    traits::{DeviceTrait, HostTrait},
};
use std::sync::{
    Arc, Mutex, PoisonError,
    atomic::{AtomicBool, Ordering},
};
use windows::{
    Foundation::TypedEventHandler,
    Media::Devices::{
        AudioDeviceRole, DefaultAudioCaptureDeviceChangedEventArgs as Input,
        DefaultAudioRenderDeviceChangedEventArgs as Output, MediaDevice,
    },
    core::{HRESULT, IInspectable},
};
use windows_sys::Win32::System::Com::CoIncrementMTAUsage;

// windows-rs caches the MediaDevice and AppCapability factories for the process.
// If the last audio thread shuts COM down, a later open can call a stale factory.
pub(super) fn keep_com_alive() -> windows::core::Result<()> {
    static READY: Mutex<bool> = Mutex::new(false);
    let mut ready = READY.lock().unwrap_or_else(PoisonError::into_inner);
    if !*ready {
        let mut cookie = std::ptr::null_mut();
        // SAFETY: the out pointer is valid. Keep this single reference for the
        // lifetime of the process, just like the cached factories.
        unsafe { HRESULT(CoIncrementMTAUsage(&mut cookie)).ok()? };
        *ready = true;
    }
    Ok(())
}

pub(super) struct Endpoint {
    pub device: Device,
    default: Device,
    id: DeviceId,
}

impl Endpoint {
    pub fn resolve(default: Option<Device>) -> Result<Self, Error> {
        let default = default.ok_or(ErrorKind::DeviceNotAvailable)?;
        let id = default.id()?;
        let device = cpal::default_host()
            .device_by_id(&id)
            .ok_or(ErrorKind::DeviceNotAvailable)?;
        Ok(Self {
            device,
            default,
            id,
        })
    }

    // The default handle follows changes. The concrete stream stays on its original endpoint.
    pub fn current(&self) -> bool {
        self.default.id().is_ok_and(|id| id == self.id)
    }
}

// Subscribe before resolving the default. A switch away and back still retires this stream.
pub(super) enum Watch {
    Input(i64),
    Output(i64),
}

fn changed(lost: &AtomicBool, role: windows::core::Result<AudioDeviceRole>) {
    if !matches!(role, Ok(AudioDeviceRole::Communications)) {
        lost.store(true, Ordering::Release);
    }
}

impl Watch {
    pub fn input(lost: Arc<AtomicBool>) -> windows::core::Result<Self> {
        keep_com_alive()?;
        let handler = TypedEventHandler::<IInspectable, Input>::new(move |_, args| {
            changed(&lost, args.ok().and_then(Input::Role));
            Ok(())
        });
        MediaDevice::DefaultAudioCaptureDeviceChanged(&handler).map(Self::Input)
    }

    pub fn output(lost: Arc<AtomicBool>) -> windows::core::Result<Self> {
        keep_com_alive()?;
        let handler = TypedEventHandler::<IInspectable, Output>::new(move |_, args| {
            changed(&lost, args.ok().and_then(Output::Role));
            Ok(())
        });
        MediaDevice::DefaultAudioRenderDeviceChanged(&handler).map(Self::Output)
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        let _ = match *self {
            Self::Input(id) => MediaDevice::RemoveDefaultAudioCaptureDeviceChanged(id),
            Self::Output(id) => MediaDevice::RemoveDefaultAudioRenderDeviceChanged(id),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_default_change_sticks_but_a_communications_change_is_ignored() {
        let lost = AtomicBool::new(false);
        changed(&lost, Ok(AudioDeviceRole::Communications));
        assert!(!lost.load(Ordering::Acquire));
        changed(&lost, Ok(AudioDeviceRole::Default));
        changed(&lost, Ok(AudioDeviceRole::Communications));
        assert!(lost.load(Ordering::Acquire));
        let unknown = AtomicBool::new(false);
        changed(
            &unknown,
            Err(windows::core::Error::from_hresult(windows::core::HRESULT(
                -1,
            ))),
        );
        assert!(unknown.load(Ordering::Acquire));
    }

    #[test]
    fn default_watches_can_reopen_after_the_first_audio_thread_exits() {
        for _ in 0..2 {
            std::thread::spawn(|| {
                // CPAL initializes COM for this thread and releases it at thread exit.
                let _ = cpal::default_host().default_output_device();
                let _output = Watch::output(Arc::default()).unwrap();
                let _input = Watch::input(Arc::default()).unwrap();
            })
            .join()
            .unwrap();
        }
    }

    #[test]
    #[ignore = "requires stable Windows input and output endpoints"]
    fn streams_use_the_concrete_endpoints_of_both_defaults() {
        let host = cpal::default_host();
        for default in [host.default_input_device(), host.default_output_device()] {
            let selected = Endpoint::resolve(default).unwrap();
            assert!(selected.current());
            assert!(selected.device.id().unwrap() == selected.id);
            // WASAPI distinguishes symbolic and concrete devices even when their IDs match.
            assert!(selected.device != selected.default);
        }
    }
}
