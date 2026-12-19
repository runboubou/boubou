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
