//! Records what the default Windows output plays. The ignored tests need a real or virtual one,
//! and `.github/workflows/windows-sound.yml` runs them.

use super::RATE;
#[cfg(windows)]
use {
    super::{Endpoint, PlaybackError, Speaker},
    cpal::traits::{DeviceTrait, HostTrait, StreamTrait},
    std::{
        ptr::null_mut,
        sync::{Arc, Mutex},
        thread::sleep,
        time::{Duration, Instant},
    },
    windows_sys::{
        Win32::System::Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx},
        core::{GUID, HRESULT},
    },
};

/// Nothing louder counts as silence.
const SILENT: f32 = 0.001;
/// Sound may go on this many milliseconds after a stop: what Windows already has, the fade, and
/// the delay of a shared machine.
const END: usize = 150;
/// So many milliseconds of silence must be recorded after that. The burst of
/// https://github.com/runboubou/boubou/issues/1074 came after 30 to 55 ms.
const SILENCE: usize = 700;

/// A loud tone that reaches its peak in every millisecond.
pub(in crate::windows) fn tone(seconds: u32) -> Vec<i16> {
    let wave = |at| (std::f32::consts::TAU * at as f32 / 24.0).sin() * 0.3 * f32::from(i16::MAX);
    (0..seconds * RATE).map(|at| wave(at % 24) as i16).collect()
}

/// The loudest sample of each millisecond.
fn levels(heard: &[f32], rate: u32) -> Vec<f32> {
    let loudest = |ms: &[f32]| {
        ms.iter()
            .fold(0.0, |peak: f32, value| peak.max(value.abs()))
    };
    heard
        .chunks_exact(rate as usize / 1000)
        .map(loudest)
        .collect()
}

/// `levels` begins with a stop. Returns how many milliseconds later the sound ended for good.
fn ended(levels: &[f32]) -> Result<usize, String> {
    let quiet = |ms: &[f32]| ms.iter().all(|level| *level <= SILENT);
    let end = (levels.windows(5).position(quiet))
        .filter(|end| *end <= END)
        .ok_or_else(|| format!("The sound did not end within {END} ms after the stop."))?;
    let after = &levels[end..];
    if let Some(silence) = after.iter().position(|level| *level > SILENT) {
        let burst = after.iter().filter(|level| **level > SILENT).count();
        return Err(format!(
            "The sound ended {end} ms after the stop, but came back after {silence} ms of silence, for {burst} ms."
        ));
    }
    if after.len() < SILENCE {
        return Err(format!(
            "Only {} ms were recorded after the end.",
            after.len()
        ));
    }
    Ok(end)
}

#[test]
fn a_burst_after_a_stop_is_found() {
    let heard = |sound: &[(usize, f32)]| {
        let ms = |&(ms, level)| vec![level; ms * 48];
        ended(&levels(
            &sound.iter().flat_map(ms).collect::<Vec<_>>(),
            48_000,
        ))
    };
    assert_eq!(heard(&[(30, 0.3), (970, 0.0)]), Ok(30));
    for (sound, wrong) in [
        (&[(1_000, 0.3)][..], "did not end"),
        (
            &[(30, 0.3), (30, 0.0), (28, 0.3), (900, 0.0)],
            "after 30 ms of silence, for 28 ms",
        ),
        (
            &[(30, 0.3), (600, 0.0), (5, 0.01), (300, 0.0)],
            "after 600 ms of silence, for 5 ms",
        ),
        (&[(30, 0.3), (300, 0.0)], "Only 300 ms"),
    ] {
        let error = heard(sound).unwrap_err();
        assert!(error.contains(wrong), "{error}");
    }
    let tone: Vec<_> = tone(1)
        .iter()
        .map(|value| f32::from(*value) / 32_768.0)
        .collect();
    assert!(
        levels(&tone, RATE)
            .iter()
            .all(|level| (0.29..0.31).contains(level))
    );
}

/// Its recording only goes on while something plays, even if that is silence.
#[cfg(windows)]
pub(in crate::windows) struct Recorder {
    heard: Arc<Mutex<Vec<f32>>>,
    rate: u32,
    _stream: cpal::Stream,
}

#[cfg(windows)]
impl Recorder {
    pub(in crate::windows) fn open() -> Self {
        // CPAL's default handle can fail to activate again after the output is restored.
        let endpoint = Endpoint::resolve(cpal::default_host().default_output_device())
            .expect("a default sound output");
        let device = &endpoint.device;
        let mix = device.default_output_config().expect("its mix format");
        println!("Recording {:?} at {mix:?}", device.id());
        let channels = usize::from(mix.channels());
        let heard = Arc::<Mutex<Vec<f32>>>::default();
        let recording = heard.clone();
        // WASAPI records an output that is opened as an input.
        let stream = device
            .build_input_stream(
                mix.config(),
                move |pcm: &[f32], _: &cpal::InputCallbackInfo| {
                    (recording.lock().unwrap()).extend(pcm.iter().step_by(channels));
                },
                |error| println!("The recorder reports: {error}"),
                None,
            )
            .expect("a recorder of the output");
        stream.play().expect("a running recorder");
        assert!(
            endpoint.current(),
            "The default output changed while opening the recorder."
        );
        Self {
            heard,
            rate: mix.sample_rate(),
            _stream: stream,
        }
    }

    /// How much has been recorded.
    pub(in crate::windows) fn now(&self) -> usize {
        self.heard.lock().unwrap().len()
    }

    /// Requires that a `tone` queued at `start` was heard until `stop`, and nothing after its fade.
    pub(in crate::windows) fn stopped(&self, start: usize, stop: usize) {
        let heard = self.heard.lock().unwrap().clone();
        let before = levels(&heard[start..stop], self.rate);
        let after = levels(&heard[stop..], self.rate);
        let began = before.iter().position(|level| *level > SILENT);
        let last = &before[before.len().saturating_sub(50)..];
        let level = last.iter().copied().fold(0.0, f32::max);
        let end = ended(&after);
        println!(
            "First sound (ms): {began:?}, level at the stop: {level:.3}, end after the stop (ms): {end:?}"
        );
        assert!(level > 0.1, "The reply was not heard before the stop.");
        end.unwrap();
    }
}

#[cfg(windows)]
fn play_and_stop(recorder: &Recorder, speaker: &mut Speaker) {
    let start = recorder.now();
    speaker.enqueue(&tone(10)).unwrap();
    sleep(Duration::from_millis(500));
    let stop = recorder.now();
    speaker.clear().unwrap();
    sleep(Duration::from_secs(1));
    speaker.check().unwrap();
    recorder.stopped(start, stop);
}

#[cfg(windows)]
#[test]
#[ignore = "needs a sound output"]
fn a_real_output_is_silent_after_a_stop_and_plays_the_next_reply() {
    let recorder = Recorder::open();
    let mut speaker = Speaker::open().unwrap();
    sleep(Duration::from_millis(500));
    let before = levels(&recorder.heard.lock().unwrap(), recorder.rate);
    assert!(!before.is_empty(), "Nothing was recorded.");
    assert!(
        before.iter().all(|level| *level <= SILENT),
        "Something else plays."
    );
    for _ in 0..10 {
        play_and_stop(&recorder, &mut speaker);
    }
}

/// Shows or hides a sound output, as the Sound control panel does to enable or disable it.
#[cfg(windows)]
fn show(id: &[u16], visible: bool) -> HRESULT {
    const CLIENT: GUID = GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);
    const POLICY: GUID = GUID::from_u128(0xf8679f50_850a_41cf_9c72_430f290290c8);
    /// The undocumented `IPolicyConfig`, the same since Windows 7.
    #[repr(C)]
    struct Methods {
        others: [usize; 14],
        set_endpoint_visibility: unsafe extern "system" fn(*mut Policy, *const u16, i32) -> HRESULT,
    }
    #[repr(C)]
    struct Policy(*const Methods);

    let mut policy: *mut Policy = null_mut();
    // SAFETY: `id` ends with a zero and outlives the call. The object is leaked, so it stays valid.
    unsafe {
        // Fails harmlessly on a thread that has COM already.
        CoInitializeEx(null_mut(), COINIT_MULTITHREADED as u32);
        let made = CoCreateInstance(
            &CLIENT,
            null_mut(),
            CLSCTX_ALL,
            &POLICY,
            (&raw mut policy).cast(),
        );
        if made < 0 {
            return made;
        }
        ((*(*policy).0).set_endpoint_visibility)(policy, id.as_ptr(), visible.into())
    }
}

/// The default output is hidden until this is dropped.
#[cfg(windows)]
struct Hidden(Vec<u16>);

#[cfg(windows)]
impl Hidden {
    fn new() -> Self {
        let device = cpal::default_host().default_output_device().unwrap();
        let id = device.id().unwrap();
        let hidden = Self(id.id().encode_utf16().chain([0]).collect());
        let result = show(&hidden.0, false);
        assert!(result >= 0, "Cannot hide the output: {result:#x}");
        hidden
    }
}

#[cfg(windows)]
impl Drop for Hidden {
    fn drop(&mut self) {
        println!("Showing the output again: {:#x}", show(&self.0, true));
    }
}

/// Hides the output, because Windows keeps a disabled or removed one while a stream plays on it.
#[cfg(windows)]
#[test]
#[ignore = "needs a sound output, and no second one"]
fn a_real_output_that_goes_away_is_reported_and_opens_again() {
    let recorder = Recorder::open();
    let mut speaker = Speaker::open().unwrap();
    speaker.enqueue(&tone(10)).unwrap();
    sleep(Duration::from_millis(500));
    let level =
        (levels(&recorder.heard.lock().unwrap(), recorder.rate).into_iter()).fold(0.0, f32::max);
    assert!(level > 0.1, "The reply was not heard.");
    speaker.check().unwrap();

    let start = Instant::now();
    let hidden = Hidden::new();
    while speaker.check().is_ok() {
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "The loss was not reported."
        );
        sleep(Duration::from_millis(1));
    }
    println!("Reported after {} ms", start.elapsed().as_millis());
    assert_eq!(speaker.enqueue(&[0]), Err(PlaybackError::OutputLost));
    assert_eq!(
        Speaker::open().err(),
        Some(PlaybackError::OutputUnavailable)
    );
    drop((speaker, recorder));

    let start = Instant::now();
    drop(hidden);
    let mut speaker = loop {
        let opened = Speaker::open().and_then(|speaker| {
            // Windows may announce the new default output only now, and then this stream is lost.
            sleep(Duration::from_millis(200));
            speaker.check().map(|()| speaker)
        });
        match opened {
            Ok(speaker) => break speaker,
            Err(error) if start.elapsed() > Duration::from_secs(10) => panic!("{error}"),
            Err(_) => sleep(Duration::from_millis(10)),
        }
    };
    println!("Opened again after {} ms", start.elapsed().as_millis());
    play_and_stop(&Recorder::open(), &mut speaker);
}
