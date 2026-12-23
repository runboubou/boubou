//! Linux audio through the default ALSA devices, which PipeWire or PulseAudio serve on
//! desktops and convert to these rates, or through devices that the run chose by name. Like
//! the macOS helper, it removes the reply's echo from the microphone with WebRTC AEC3 and
//! marks frames that contain the person's own speech, so a conversation can keep listening
//! while it speaks.

use super::CapturedAudio;
#[cfg(target_os = "linux")]
use super::{Device, Gate, Route, Speech, devices::Pinned, reference::Reference};
use crate::gaps::{Meter, fade};
use anyhow::{Result, bail};
use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
#[cfg(target_os = "linux")]
use {
    super::CaptureFrame,
    crate::gaps::{Stats, Tail},
    anyhow::Context,
    cpal::traits::{DeviceTrait, HostTrait, StreamTrait},
    std::{
        path::Path,
        sync::{
            Mutex,
            atomic::AtomicBool,
            mpsc::{self, Receiver, TrySendError},
        },
    },
};

const CAPTURE_RATE: u32 = 16_000;
const PLAYBACK_RATE: u32 = 24_000;
/// 20 ms at 16 kHz, the frame the conversation loop consumes.
const FRAME: usize = 320;
/// The echo canceller works on 10 ms chunks.
#[cfg(target_os = "linux")]
const RENDER_CHUNK: usize = PLAYBACK_RATE as usize / 100;
#[cfg(target_os = "linux")]
const CAPTURE_CHUNK: usize = CAPTURE_RATE as usize / 100;

/// Owns the microphone and speaker streams; dropping it closes both.
#[cfg(target_os = "linux")]
pub struct Audio {
    tail: Tail,
    _defaults: Vec<cpal::Stream>,
    chosen: Vec<Pinned>,
    playback: Arc<Mutex<Playback>>,
    error: Arc<Mutex<Option<String>>>,
}

#[cfg(target_os = "linux")]
impl Audio {
    /// Echo cancellation and speech detection always run; manual turns ignore the detector.
    pub fn start(
        _cache_dir: &Path,
        detect_voice: bool,
        route: &Route,
        stopped: &AtomicBool,
    ) -> Result<(Self, Receiver<CaptureFrame>)> {
        crate::check_cancel(stopped)?;
        let host = cpal::default_host();
        let error = Arc::new(Mutex::new(None));
        let report = |error: &Arc<Mutex<Option<String>>>, xruns: Arc<AtomicUsize>| {
            let error = Arc::clone(error);
            move |cause: cpal::Error| {
                // cpal recovers from underruns and overruns itself; anything else stops a stream.
                if matches!(cause.kind(), cpal::ErrorKind::Xrun) {
                    xruns.fetch_add(1, Ordering::Relaxed);
                } else {
                    fail(&error, format!("The audio device stopped: {cause}"));
                }
            }
        };
        // Both callbacks share the canceller: the speaker's output is its reference signal.
        let echo = Arc::new(Mutex::new(Echo::new(detect_voice)));
        let (sender, receiver) = mpsc::sync_channel(super::CAPTURE_QUEUE);
        let mut frames = Frames::default();
        let mut speech = Speech::default();
        let (cancelling, failure) = (Arc::clone(&echo), Arc::clone(&error));
        let mut heard = move |pcm: &[i16], first: Instant| {
            frames.push(pcm, first, |mut frame| {
                let mut echo = cancelling.lock().expect("echo canceller lock");
                if let Err(cause) = echo.cancel(&mut frame.samples) {
                    return fail(&failure, format!("Echo cancellation failed: {cause}"));
                }
                frame.near_end_speech = echo.gate.near_end(speech.push(&frame.samples));
                // A callback can queue several frames before the conversation runs.
                // Keep the matching reference with the frame and compare off the callback.
                if frame.near_end_speech && echo.gate.quiet < Gate::SETTLED {
                    frame.playback = echo.reference.clone();
                }
                drop(echo);
                if let Err(TrySendError::Full(_)) = sender.try_send(CaptureFrame::Samples(frame)) {
                    fail(
                        &failure,
                        "Microphone processing fell behind by more than five seconds; restart Boubou.".into(),
                    );
                }
            });
        };
        let gone = || {
            let error = Arc::clone(&error);
            move |message| fail(&error, message)
        };
        let (mut defaults, mut chosen) = (Vec::new(), Vec::new());
        if let Some(name) = &route.microphone {
            chosen.push(Pinned::record(name, CAPTURE_RATE, stopped, gone(), heard)?);
        } else {
            let input = host
                .default_input_device()
                .context("No microphone found. Connect one and check the sound settings.")?
                .build_input_stream(
                    config(CAPTURE_RATE),
                    move |pcm: &[i16], info: &cpal::InputCallbackInfo| {
                        let time = info.timestamp();
                        let first = Instant::now()
                            .checked_sub(time.callback.duration_since(time.capture))
                            .unwrap_or_else(Instant::now);
                        heard(pcm, first);
                    },
                    // Nobody reads how often the microphone's own buffer ran over.
                    report(&error, Arc::default()),
                    None,
                )
                .context("Cannot record 16 kHz mono audio from the default microphone")?;
            defaults.push((input, "Cannot start the microphone"));
        }
        let mut playback = Playback::new();
        // The sound server does not tell whether a chosen speaker ran dry.
        playback.meter.reports_xruns = route.speaker.is_none();
        let xruns = Arc::clone(&playback.xruns);
        let playback = Arc::new(Mutex::new(playback));
        let (queue, failure) = (Arc::clone(&playback), Arc::clone(&error));
        let fill = move |pcm: &mut [i16]| {
            queue.lock().expect("audio playback lock").fill(pcm);
            if let Err(cause) = echo.lock().expect("echo canceller lock").render(pcm) {
                fail(&failure, format!("Echo cancellation failed: {cause}"));
            }
        };
        if let Some(name) = &route.speaker {
            chosen.push(Pinned::play(name, PLAYBACK_RATE, stopped, gone(), fill)?);
        } else {
            let output = host
                .default_output_device()
                .context("No speaker found. Connect one and check the sound settings.")?
                .build_output_stream(
                    config(PLAYBACK_RATE),
                    move |pcm: &mut [i16], _: &cpal::OutputCallbackInfo| fill(pcm),
                    report(&error, xruns),
                    None,
                )
                .context("Cannot play 24 kHz mono audio on the default speaker")?;
            defaults.push((output, "Cannot start the speaker"));
        }
        for (stream, problem) in &defaults {
            stream.play().context(*problem)?;
        }
        let audio = Self {
            tail: Tail::default(),
            _defaults: defaults.into_iter().map(|(stream, _)| stream).collect(),
            chosen,
            playback,
            error,
        };
        Ok((audio, receiver))
    }
}

#[cfg(target_os = "linux")]
impl Device for Audio {
    fn enqueue(&mut self, pcm: &[i16]) -> Result<()> {
        self.check_error()?;
        self.playback.lock().expect("audio playback lock").push(pcm)
    }

    fn finish(&mut self) -> Result<()> {
        let mut playback = self.playback.lock().expect("audio playback lock");
        playback.meter.finish();
        Ok(())
    }

    /// The device plays out at most its current buffer and the fade.
    fn clear(&mut self) -> Result<usize> {
        let mut playback = self.playback.lock().expect("audio playback lock");
        let unplayed = playback.samples.len() - playback.fading;
        playback.clear();
        if playback.fading > 0 {
            self.tail.begin();
        }
        Ok(unplayed)
    }

    fn pending_samples(&self) -> usize {
        let playback = self.playback.lock().expect("audio playback lock");
        playback.samples.len() - playback.fading
    }

    fn take_stats(&mut self) -> Option<Stats> {
        let mut playback = self.playback.lock().expect("audio playback lock");
        playback.meter.take()
    }

    fn check_error(&self) -> Result<()> {
        if let Some(message) = self.error.lock().expect("audio error lock").as_ref() {
            bail!("{message}");
        }
        self.chosen.iter().try_for_each(Pinned::check)
    }
}

/// Asks for 20 ms periods so the canceller sees speaker and microphone audio interleaved.
/// PipeWire's default periods deliver both in 100 ms bursts, more jitter than AEC3 tolerates.
#[cfg(target_os = "linux")]
fn config(sample_rate: u32) -> cpal::StreamConfig {
    cpal::StreamConfig {
        channels: 1,
        sample_rate,
        buffer_size: cpal::BufferSize::Fixed(sample_rate / 50),
    }
}

#[cfg(target_os = "linux")]
fn fail(error: &Mutex<Option<String>>, message: String) {
    error
        .lock()
        .expect("audio error lock")
        .get_or_insert(message);
}

/// WebRTC AEC3, noise suppression and a high-pass filter, fed with what the speaker plays.
#[cfg(target_os = "linux")]
struct Echo {
    canceller: sonora::AudioProcessing,
    rendered: Vec<i16>,
    gate: Gate,
    reference: Option<Box<Reference>>,
}

#[cfg(target_os = "linux")]
impl Echo {
    fn new(detect_voice: bool) -> Self {
        let config = sonora::Config {
            echo_canceller: Some(Default::default()),
            noise_suppression: Some(Default::default()),
            high_pass_filter: Some(Default::default()),
            ..Default::default()
        };
        Self {
            canceller: sonora::AudioProcessing::builder()
                .config(config)
                .capture_config(sonora::StreamConfig::new(CAPTURE_RATE, 1))
                .render_config(sonora::StreamConfig::new(PLAYBACK_RATE, 1))
                .build(),
            rendered: Vec::with_capacity(RENDER_CHUNK),
            gate: Gate::default(),
            reference: detect_voice.then(|| Box::new(Reference::new())),
        }
    }

    /// Gives the canceller the speaker's output in 10 ms chunks.
    fn render(&mut self, pcm: &[i16]) -> Result<()> {
        let mut processed = [0; RENDER_CHUNK];
        for &sample in pcm {
            self.rendered.push(sample);
            if self.rendered.len() == RENDER_CHUNK {
                if let Some(reference) = &mut self.reference {
                    reference.render(&self.rendered);
                }
                self.gate
                    .render(self.rendered.iter().any(|&sample| sample != 0));
                self.canceller
                    .process_render_i16(&self.rendered, &mut processed)?;
                self.rendered.clear();
            }
        }
        Ok(())
    }

    /// Removes the speaker's echo from a 20 ms microphone frame in place.
    fn cancel(&mut self, frame: &mut [i16]) -> Result<()> {
        for chunk in frame.as_chunks_mut::<CAPTURE_CHUNK>().0 {
            let input = *chunk;
            self.canceller.process_capture_i16(&input, chunk)?;
        }
        Ok(())
    }
}

/// Splits microphone callbacks into 20 ms frames, each timed by its first sample.
#[derive(Default)]
struct Frames {
    samples: Vec<i16>,
    started: Option<Instant>,
}

impl Frames {
    fn push(&mut self, pcm: &[i16], first: Instant, mut emit: impl FnMut(CapturedAudio)) {
        for (index, &sample) in pcm.iter().enumerate() {
            let started = *self.started.get_or_insert_with(|| {
                first + Duration::from_nanos(index as u64 * 1_000_000_000 / u64::from(CAPTURE_RATE))
            });
            self.samples.push(sample);
            if self.samples.len() == FRAME {
                self.started = None;
                emit(CapturedAudio {
                    samples: std::mem::take(&mut self.samples),
                    captured_at: started,
                    near_end_speech: false,
                    playback: None,
                });
            }
        }
    }
}

/// Speech waiting for the speaker, bounded like the macOS playback queue.
const MAX_QUEUED: usize = PLAYBACK_RATE as usize * 30;

/// Its storage is reserved up front, so the device callback never waits for it to grow.
struct Playback {
    samples: VecDeque<i16>,
    /// How many of them still fade out a stopped reply.
    fading: usize,
    meter: Meter,
    /// Underruns that the device reported since the last callback.
    xruns: Arc<AtomicUsize>,
}

impl Playback {
    fn new() -> Self {
        Self {
            samples: VecDeque::with_capacity(MAX_QUEUED),
            fading: 0,
            meter: Meter::default(),
            xruns: Arc::default(),
        }
    }

    fn push(&mut self, pcm: &[i16]) -> Result<()> {
        if self.samples.len() + pcm.len() > MAX_QUEUED {
            bail!(
                "The response exceeded the 30-second playback queue. Interrupt it and try a shorter question."
            );
        }
        self.samples.extend(pcm);
        self.meter.push(pcm);
        Ok(())
    }

    fn clear(&mut self) {
        self.fading = fade(&mut self.samples);
        self.meter.clear();
    }

    /// Fills a device buffer, padding with silence once speech runs out.
    fn fill(&mut self, pcm: &mut [i16]) {
        let xruns = self.xruns.swap(0, Ordering::Relaxed);
        self.meter.underran(xruns);
        if xruns > 0 {
            // After a hole, a fade would be a burst of a reply that has already ended.
            self.samples.drain(..std::mem::take(&mut self.fading));
        }
        let speech = pcm.len().min(self.samples.len());
        let fading = speech.min(self.fading);
        self.fading -= fading;
        self.meter.played(speech - fading, pcm.len() - speech);
        for sample in pcm {
            *sample = self.samples.pop_front().unwrap_or(0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gaps::Stats;

    #[test]
    fn callbacks_become_20_ms_frames_timed_by_their_first_sample() {
        let mut frames = Frames::default();
        let mut captured = Vec::new();
        let start = Instant::now();
        frames.push(&[1; 100], start, |frame| captured.push(frame));
        assert!(captured.is_empty());
        let later = start + Duration::from_millis(30);
        frames.push(&[2; 600], later, |frame| captured.push(frame));
        frames.push(&[3; 260], later + Duration::from_millis(40), |frame| {
            captured.push(frame)
        });
        assert_eq!(captured.len(), 3);
        assert_eq!(captured[0].samples, [vec![1; 100], vec![2; 220]].concat());
        assert_eq!(captured[0].captured_at, start);
        // Later frames start 220 and 540 samples into the second callback.
        assert_eq!(
            captured[1].captured_at,
            later + Duration::from_micros(13_750)
        );
        assert_eq!(
            captured[2].captured_at,
            later + Duration::from_micros(33_750)
        );
        assert_eq!(captured[2].samples, [vec![2; 60], vec![3; 260]].concat());
        assert!(captured.iter().all(|frame| frame.samples.len() == FRAME));
    }

    #[test]
    fn playback_drains_in_order_pads_silence_and_stays_bounded() {
        let mut playback = Playback::new();
        playback.push(&[1, 2, 3]).unwrap();
        let mut device = [9; 2];
        playback.fill(&mut device);
        assert_eq!((device, playback.samples.len()), ([1, 2], 1));
        let mut device = [9; 3];
        playback.fill(&mut device);
        assert_eq!(device, [3, 0, 0]);
        let capacity = playback.samples.capacity();
        playback.push(&vec![1; 24_000 * 30]).unwrap();
        assert!(
            playback
                .push(&[1])
                .unwrap_err()
                .to_string()
                .contains("30-second playback queue")
        );
        // A full queue never reallocates under the device callback's lock.
        assert_eq!(playback.samples.capacity(), capacity);
    }

    #[test]
    fn a_stop_fades_out_and_leaves_the_next_reply_whole() {
        let mut playback = Playback::new();
        playback.push(&[1_000; 4_800]).unwrap();
        playback.fill(&mut [0; 480]);
        playback.clear();
        assert_eq!(playback.samples.len(), 240);
        assert_eq!(playback.fading, 240, "none of it waits to be played");
        // The next reply is there before the fade has played.
        let mut device = [9; 100];
        playback.fill(&mut device);
        assert!(device.is_sorted_by(|a, b| a >= b) && device[0] > 990);
        playback.push(&[7; 100]).unwrap();
        assert_eq!(playback.samples.len() - playback.fading, 100);
        let mut device = [9; 480];
        playback.fill(&mut device[..140]);
        let stats = std::iter::from_fn(|| playback.meter.take());
        assert_eq!(stats.count(), 2, "only the stopped reply has played");
        playback.fill(&mut device[140..]);
        assert!(device[..140].is_sorted_by(|a, b| a >= b));
        assert_eq!(
            device[139..],
            [vec![0], vec![7; 100], vec![0; 240]].concat()
        );
        assert_eq!((playback.samples.len(), playback.fading), (0, 0));
        playback.meter.finish();
        let stats: Vec<_> = std::iter::from_fn(|| playback.meter.take()).collect();
        let Stats::Reply(next) = stats[1] else {
            panic!("the next reply has ended");
        };
        assert_eq!((stats.len(), next.gaps, next.low), (2, 0, 100));
    }

    #[test]
    fn nothing_of_a_stopped_reply_plays_after_an_underrun() {
        for underran in [false, true] {
            let mut playback = Playback::new();
            playback.push(&[1_000; 4_800]).unwrap();
            playback.fill(&mut [0; 480]);
            playback.clear();
            playback.push(&[7; 100]).unwrap();
            playback.xruns.store(underran.into(), Ordering::Relaxed);
            let mut device = [9; 480];
            playback.fill(&mut device);
            let next = if underran { 0 } else { 240 };
            assert_eq!(device[0] > 990, !underran);
            assert_eq!(device[next..], [vec![7; 100], vec![0; 380 - next]].concat());
            assert_eq!((playback.samples.len(), playback.fading), (0, 0));
        }
    }

    #[test]
    fn the_device_callback_counts_gaps_the_reserve_and_underruns() {
        for (reserve, expected) in [
            (0, "gaps=1 gap_ms=60 longest_ms=60 low_ms=0 device_xruns=1"),
            (
                300,
                "gaps=0 gap_ms=0 longest_ms=0 low_ms=240 device_xruns=1",
            ),
        ] {
            let mut playback = Playback::new();
            playback.meter.reports_xruns = true;
            // 20 ms periods, as `config` asks for.
            let play = |playback: &mut Playback, ms: usize| {
                for _ in 0..ms / 20 {
                    playback.fill(&mut [0; 480]);
                }
            };
            play(&mut playback, 200);
            playback.push(&vec![1; (100 + reserve) * 24]).unwrap();
            play(&mut playback, 160);
            assert_eq!(playback.meter.take(), Some(Stats::First));
            playback.xruns.fetch_add(1, Ordering::Relaxed);
            playback.push(&[1; 100 * 24]).unwrap();
            playback.meter.finish();
            play(&mut playback, 600);
            let Some(Stats::Reply(reply)) = playback.meter.take() else {
                panic!("the reply has ended");
            };
            assert_eq!(reply.to_string(), expected);
            assert_eq!(playback.meter.take(), None);

            // A stop drops the rest and ends the reply.
            playback.push(&[1; 100 * 24]).unwrap();
            play(&mut playback, 20);
            playback.clear();
            play(&mut playback, 100);
            assert!(playback.samples.is_empty());
            assert_eq!(playback.meter.take(), Some(Stats::First));
            let Some(Stats::Reply(reply)) = playback.meter.take() else {
                panic!("the reply was stopped");
            };
            assert_eq!(
                reply.to_string(),
                "gaps=0 gap_ms=0 longest_ms=0 low_ms=100 device_xruns=0"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_canceller_removes_delayed_playback_and_keeps_quieter_double_talk() {
        // Twenty unrelated tones across the speech band, evaluated at both device rates.
        let mut seed = 7_u64;
        let mut random = || {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (seed >> 11) as f64 / (1_u64 << 53) as f64
        };
        let tones: Vec<(f64, f64)> = (0..20)
            .map(|_| (200.0 + random() * 3200.0, random() * std::f64::consts::TAU))
            .collect();
        let signal = |seconds: f64, gain: f64| {
            let value: f64 = tones
                .iter()
                .map(|(hz, phase)| (seconds * hz * std::f64::consts::TAU + phase).sin())
                .sum();
            (value * gain * 300.0) as i16
        };
        let energy = |pcm: &[i16]| pcm.iter().map(|&s| f64::from(s).powi(2)).sum::<f64>();
        let mut echo = Echo::new(true);
        let (mut before, mut after) = (0.0, 0.0);
        // Five seconds in 20 ms device periods; the microphone hears half the speaker 40 ms later.
        for step in 0..250 {
            let speaker: Vec<i16> = (0..2 * RENDER_CHUNK)
                .map(|n| signal((step * 2 * RENDER_CHUNK + n) as f64 / 24_000.0, 1.0))
                .collect();
            echo.render(&speaker).unwrap();
            let mut microphone: Vec<i16> = (0..FRAME)
                .map(|n| signal((step * FRAME + n) as f64 / 16_000.0 - 0.04, 0.5))
                .collect();
            let heard = energy(&microphone);
            echo.cancel(&mut microphone).unwrap();
            if step >= 200 {
                before += heard;
                after += energy(&microphone);
            }
        }
        assert!(echo.gate.audible >= Gate::CONVERGED);
        assert!(
            after * 100.0 < before,
            "only {:.1} dB of echo removed",
            10.0 * (before / after).log10()
        );

        // Add independent sound 6 dB below the speaker echo. The microphone
        // still resembles the reply, but its cancelled signal must not.
        let mut raw = VecDeque::new();
        let mut clean = VecDeque::new();
        for step in 250..250 + crate::voice::START_FRAMES {
            let speaker: Vec<_> = (0..2 * RENDER_CHUNK)
                .map(|n| signal((step * 2 * RENDER_CHUNK + n) as f64 / 24_000.0, 1.0))
                .collect();
            echo.render(&speaker).unwrap();
            let mut mic: Vec<_> = (0..FRAME)
                .map(|n| {
                    let t = (step * FRAME + n) as f64 / 16_000.0;
                    signal(t - 0.04, 0.5) + signal(t * 0.77, 0.25)
                })
                .collect();
            raw.push_back(mic.clone());
            echo.cancel(&mut mic).unwrap();
            clean.push_back(mic);
        }
        let reference = echo.reference.unwrap();
        assert!(reference.echo_frames(&raw) > 0);
        assert_eq!(reference.echo_frames(&clean), 0);
    }
}
