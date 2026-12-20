use super::super::super::capture::hold::Hold;
use super::*;

fn device(rate: u32, channels: u16, format: SampleFormat) -> SupportedStreamConfig {
    SupportedStreamConfig::new(channels, rate, SupportedBufferSize::Unknown, format)
}

#[test]
fn a_device_is_used_exactly_when_its_hold_can_be_built() {
    for rate in [
        8_000, 16_000, 22_050, 32_000, 44_100, 48_000, 88_200, 96_000, 192_000,
    ] {
        let accepted = supported(&device(rate, 2, SampleFormat::F32));
        assert_eq!(
            accepted,
            Hold::new(1, &hold_config(rate)).is_ok(),
            "{rate} Hz"
        );
        assert_eq!(
            accepted,
            matches!(rate, 16_000 | 44_100 | 48_000 | 96_000),
            "{rate} Hz"
        );
    }
}

#[test]
fn any_channel_count_is_downmixed_but_none_is_refused() {
    for channels in [1, 2, 4, 8] {
        assert!(supported(&device(48_000, channels, SampleFormat::I16)));
    }
    assert!(!supported(&device(48_000, 0, SampleFormat::I16)));
}

#[test]
fn only_formats_the_converter_reads_are_used() {
    for format in [
        SampleFormat::U8,
        SampleFormat::I16,
        SampleFormat::I24,
        SampleFormat::I32,
        SampleFormat::I64,
        SampleFormat::F32,
        SampleFormat::F64,
    ] {
        assert!(supported(&device(48_000, 2, format)), "{format:?}");
    }
    for format in [SampleFormat::I8, SampleFormat::U16, SampleFormat::U32] {
        assert!(!supported(&device(48_000, 2, format)), "{format:?}");
    }
}

#[test]
fn the_hold_takes_mono_f32_at_the_device_rate() {
    let config = hold_config(44_100);
    assert_eq!(config.channels(), 1);
    assert_eq!(config.sample_rate(), 44_100);
    assert_eq!(config.sample_format(), SampleFormat::F32);
}

#[test]
fn every_failure_says_that_typing_still_works() {
    for error in [
        MicError::NoDevice,
        MicError::Unsupported,
        MicError::Storage,
        MicError::Clock,
        MicError::Denied,
        MicError::Failed,
    ] {
        let line = message(error);
        assert!(line.ends_with(". Typing still works."), "{line}");
        assert!(!line.contains("  ") && !line.contains('\n'), "{line}");
    }
}

fn switches(values: [Option<&str>; 3]) -> [Option<String>; 3] {
    values.map(|value| value.map(String::from))
}

#[test]
fn only_a_switch_that_says_deny_denies() {
    for at in 0..3 {
        let mut values = [Some("Allow"); 3];
        values[at] = Some("Deny");
        assert!(denies(None, &switches(values)), "switch {at}");
        // The others do not have to be there.
        let mut values = [None; 3];
        values[at] = Some("Deny");
        assert!(denies(None, &switches(values)), "switch {at}");
        for other in [None, Some(""), Some("Prompt"), Some("deny"), Some("Denied")] {
            values[at] = other;
            assert!(!denies(None, &switches(values)), "{other:?}");
        }
    }
}

#[test]
fn the_group_policy_outranks_the_switches() {
    let (on, off) = (switches([Some("Allow"); 3]), switches([Some("Deny"); 3]));
    assert!(denies(Some(2), &on));
    assert!(!denies(Some(1), &off));
    // "User in control", and numbers that mean nothing.
    for policy in [0, 3, u32::MAX] {
        assert!(!denies(Some(policy), &on), "{policy}");
        assert!(denies(Some(policy), &off), "{policy}");
    }
}

#[test]
fn a_denied_microphone_is_not_opened() {
    let denied = unless_denied::<()>(true, || panic!("opened"));
    assert_eq!(denied, Err(MicError::Denied));
    assert_eq!(unless_denied(false, || Ok("open")), Ok("open"));
    let failed = unless_denied::<()>(false, || Err(MicError::NoDevice));
    assert_eq!(failed, Err(MicError::NoDevice));
}

#[test]
fn a_denial_in_the_settings_is_named_once_and_hides_no_other_failure() {
    let privacy = message(MicError::Denied);
    // The microphone opened anyway, so it may be possible to talk.
    let opened = warning(true, None).unwrap();
    assert!(opened.contains("privacy settings"), "{opened}");
    assert_ne!(opened, privacy);
    // It did not, and that line already says so.
    assert_eq!(warning(true, Some(privacy)), None);
    for error in [
        MicError::NoDevice,
        MicError::Unsupported,
        MicError::Storage,
        MicError::Clock,
        MicError::Failed,
    ] {
        assert_eq!(warning(true, Some(message(error))), Some(privacy));
        assert_eq!(warning(false, Some(message(error))), None);
    }
    assert_eq!(warning(false, None), None);
}

#[test]
fn a_refusal_by_windows_is_a_denial_in_any_display_language() {
    use cpal::{Error, ErrorKind};
    for text in [
        "Failed to initialize audio client: Access is denied. (os error -2147024891)",
        "Failed to initialize audio client: Zugriff verweigert (os error -2147024891)",
    ] {
        let error = Error::with_message(ErrorKind::BackendError, text);
        assert_eq!(refusal(error), MicError::Denied, "{text}");
    }
    // The kind that cpal documents for it, which WASAPI errors do not get yet.
    assert_eq!(
        refusal(ErrorKind::PermissionDenied.into()),
        MicError::Denied
    );
}

#[test]
fn every_other_failure_to_open_keeps_its_message() {
    use cpal::ErrorKind::*;
    for (kind, code) in [
        // Another app has exclusive use of the microphone.
        (DeviceBusy, 0x8889_000A_u32),
        (DeviceNotAvailable, 0x8889_0004),
        // General errors, like a refusal: E_FAIL and E_OUTOFMEMORY.
        (BackendError, 0x8000_4005),
        (BackendError, 0x8007_000E),
        // Access to something else, such as the audio thread.
        (ResourceExhausted, 5),
    ] {
        let text = std::io::Error::from_raw_os_error(code as i32).to_string();
        let error = cpal::Error::with_message(kind, text);
        assert_eq!(refusal(error), MicError::Failed, "{code:#x}");
    }
}

/// cpal keeps the code only in its text, so an upgrade could lose it.
#[cfg(windows)]
#[test]
fn cpal_still_passes_on_the_code_of_a_refusal() {
    use ::windows::core::{Error, HRESULT};
    use windows_sys::Win32::Foundation::{E_ACCESSDENIED, E_FAIL};
    let opened = |code| refusal(Error::from_hresult(HRESULT(code)).into());
    assert_eq!(opened(E_ACCESSDENIED), MicError::Denied);
    assert_eq!(opened(E_FAIL), MicError::Failed);
}

#[test]
fn only_dropped_audio_and_refused_priority_keep_the_stream() {
    use cpal::ErrorKind::*;
    assert_eq!(reaction(Xrun), Reaction::Gap);
    assert_eq!(reaction(RealtimeDenied), Reaction::Ignore);
    for kind in [
        DeviceNotAvailable,
        DeviceBusy,
        StreamInvalidated,
        BackendError,
        PermissionDenied,
        Other,
    ] {
        assert_eq!(reaction(kind), Reaction::Fail, "{kind:?}");
    }
}

#[test]
fn the_stream_keeps_the_device_format_and_has_room_for_a_fifth_of_a_second() {
    for (rate, frames) in [(16_000, 3_200), (44_100, 8_820), (48_000, 9_600)] {
        let config = stream_config(&device(rate, 2, SampleFormat::I16));
        assert_eq!((config.channels, config.sample_rate), (2, rate));
        assert_eq!(config.buffer_size, BufferSize::Fixed(frames));
    }
}

#[test]
fn a_slow_check_holds_nobody_up_and_runs_once_at_a_time() {
    use std::sync::{Mutex, mpsc};
    let (answer, answers) = mpsc::channel();
    let answers = Arc::new(Mutex::new(answers));
    let mut check = aside(move || answers.lock().unwrap().recv().unwrap());
    for found in [Err(MicError::NoDevice), Ok(())] {
        // It waits for an answer, but these calls do not.
        assert_eq!((check(), check()), (None, None));
        answer.send(found).unwrap();
        let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let got = loop {
            if let Some(got) = check() {
                break got;
            }
            assert!(std::time::Instant::now() < end, "no answer");
            thread::yield_now();
        };
        assert_eq!(got, found);
    }
    // A bug in it is a failure too.
    let mut check = aside(|| panic!("a bug"));
    while check() != Some(Err(MicError::Failed)) {
        thread::yield_now();
    }
}
