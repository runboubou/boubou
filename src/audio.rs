#[cfg(target_os = "linux")]
pub mod devices;
#[cfg(any(target_os = "linux", test))]
mod linux;
#[cfg(any(target_os = "macos", test))]
pub(crate) mod macos_devices;
pub(crate) mod reference;
mod remote;

use crate::gaps::{Meter, Stats};
#[cfg(target_os = "macos")]
use anyhow::{Context, bail, ensure};
use anyhow::{Result, anyhow};
#[cfg(target_os = "macos")]
use sha2::{Digest, Sha256};
#[cfg(any(target_os = "macos", test))]
use std::sync::mpsc::Receiver;
#[cfg(target_os = "macos")]
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::AtomicBool,
        mpsc::{self, TrySendError},
    },
    thread::{self, JoinHandle},
};
use std::{
    io::Read,
    time::{Duration, Instant},
};

#[cfg(target_os = "linux")]
pub use linux::Audio;
pub use remote::Remote;

/// The devices of a local conversation. Without a choice, it uses the system's defaults.
#[derive(clap::Args, Default)]
pub struct Route {
    /// Listen to this microphone, named as in `boubou devices`, instead of the default one.
    #[cfg(target_os = "linux")]
    #[arg(long, value_name = "NAME", conflicts_with = "input")]
    microphone: Option<String>,
    /// Speak through this speaker, named as in `boubou devices`, instead of the default one.
    #[cfg(target_os = "linux")]
    #[arg(long, value_name = "NAME", conflicts_with = "input")]
    speaker: Option<String>,
}

impl Route {
    /// The chosen devices in words, or why they cannot be used. Nothing without a choice.
    pub fn check(&self) -> Result<Option<String>> {
        #[cfg(target_os = "linux")]
        if self.microphone.is_some() || self.speaker.is_some() {
            return devices::describe(self).map(Some);
        }
        Ok(None)
    }

    /// The options that repeat this choice.
    pub fn options(&self) -> String {
        #[cfg(target_os = "linux")]
        return [("microphone", &self.microphone), ("speaker", &self.speaker)]
            .into_iter()
            .filter_map(|(option, name)| {
                let name = name.as_ref()?;
                let name = shlex::try_quote(name).map_or(name.into(), |name| name.into_owned());
                Some(format!(" --{option} {name}"))
            })
            .collect();
        #[cfg(not(target_os = "linux"))]
        String::new()
    }
}

pub struct CapturedAudio {
    pub samples: Vec<i16>,
    pub captured_at: Instant,
    /// Speech from the person at the microphone rather than the reply's echo.
    pub near_end_speech: bool,
    /// The speaker history when this frame was captured, if this device can supply it.
    pub playback: Option<Box<reference::Reference>>,
}

pub enum CaptureFrame {
    /// 20 ms of mono PCM16 at 16 kHz, echo-cancelled on macOS.
    Samples(CapturedAudio),
    /// The local audio graph was replaced. Samples on either side are not contiguous.
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    Discontinuity,
    Error(String),
}

/// Frames that wait while the conversation is busy: five seconds. A slow moment, such as a first
/// start on a busy computer, is heard late; only a computer that stays behind fills the queue.
pub const CAPTURE_QUEUE: usize = 250;

/// What a conversation needs from the device that hears and speaks for it.
pub trait Device {
    /// Schedules PCM16 mono audio at 24 kHz.
    fn enqueue(&mut self, pcm: &[i16]) -> Result<()>;
    /// The reply that was scheduled last has no more audio. Changes nothing that plays.
    fn finish(&mut self) -> Result<()>;
    /// Discards scheduled audio that has not played yet. Returns how many samples that was.
    fn clear(&mut self) -> Result<usize>;
    fn pending_samples(&self) -> usize;
    /// What the replies' playback was like, one thing at a time.
    fn take_stats(&mut self) -> Option<Stats>;
    /// A route change can retire queued samples without playing them.
    fn take_discarded(&mut self) -> bool {
        false
    }
    /// Must be checked by the session loop even when the capture channel is full.
    fn check_error(&self) -> Result<()>;
}

/// Neural speech detection on an echo-cancelled microphone, in 16 ms windows.
#[derive(Default)]
struct Speech {
    detector: earshot::Detector,
    window: Vec<i16>,
}

impl Speech {
    /// The highest speech probability among windows completed by these samples.
    fn push(&mut self, pcm: &[i16]) -> f32 {
        let mut score = 0.0_f32;
        for &sample in pcm {
            self.window.push(sample);
            if self.window.len() == 256 {
                score = score.max(self.detector.predict_i16(&self.window));
                self.window.clear();
            }
        }
        score
    }
}

/// An echo canceller needs about a second of reply to find the echo path. Until two seconds of
/// audible reply have played, speech counts only after half a second without playback. Even then,
/// echo can leak through briefly as a reply starts or resumes, so speech over it must be clear.
/// Speech that began before the playback may go on for a moment, so that it can open its turn.
struct Gate {
    audible: u32,
    quiet: u32,
    /// For how many more microphone frames that speech counts.
    finishing: u32,
}

impl Gate {
    /// In 10 ms playback chunks.
    const CONVERGED: u32 = 200;
    const SETTLED: u32 = 50;
    /// Speech probabilities; echo leaks in a real room scored up to 0.75, people over 0.8.
    const SPEECH: f32 = 0.5;
    const OVER_REPLY: f32 = 0.8;
    /// In 20 ms microphone frames: as long as speech takes to open a turn.
    const FINISH: u32 = crate::voice::START_FRAMES as u32;

    /// Counts one 10 ms playback chunk.
    fn render(&mut self, audible: bool) {
        if audible {
            self.audible = self.audible.saturating_add(1);
            self.quiet = 0;
        } else {
            self.quiet = self.quiet.saturating_add(1);
        }
    }

    /// Decides on one microphone frame. The first one refused ends the speech.
    fn near_end(&mut self, score: f32) -> bool {
        let finishing = if score < Self::SPEECH {
            0
        } else if self.quiet >= Self::SETTLED {
            Self::FINISH + 1
        } else {
            self.finishing
        };
        self.finishing = finishing.saturating_sub(1);
        finishing > 0 || self.audible >= Self::CONVERGED && score >= Self::OVER_REPLY
    }
}

impl Default for Gate {
    fn default() -> Self {
        Self {
            audible: 0,
            quiet: Self::SETTLED,
            finishing: 0,
        }
    }
}

/// Owns the native audio process and its bounded capture and playback queues.
#[cfg(target_os = "macos")]
pub struct Audio {
    child: Child,
    input: ChildStdin,
    reader: Option<JoinHandle<()>>,
    playback: Arc<Mutex<Playback>>,
    /// The epoch of each applied clear, and the samples it dropped.
    cleared: Receiver<(u64, u64)>,
    error: Arc<Mutex<Option<String>>>,
}

/// The queue of a device that reports each buffer once it has finished.
#[derive(Default)]
struct Playback {
    epoch: u64,
    pending: usize,
    discarded: bool,
    /// Samples that a route change dropped. Nothing has played since.
    lost: usize,
    meter: Meter,
    pushed: Option<Instant>,
}

impl Playback {
    fn push(&mut self, pcm: &[i16], now: Instant) {
        // Audio queued in one go is one reserve. A device callback later, some of it has played.
        let callback = Duration::from_millis(10);
        if (self.pushed.replace(now)).is_some_and(|last| now.duration_since(last) >= callback) {
            self.meter.playing();
        }
        self.pending += pcm.len();
        self.meter.push(pcm);
    }

    fn acknowledge(&mut self, epoch: u64, count: usize) {
        if epoch == self.epoch {
            self.pending = self.pending.saturating_sub(count);
            self.lost = 0;
            self.meter.played(count, 0);
        }
    }

    /// The device found this many samples of silence before a buffer that has not finished.
    fn gap(&mut self, epoch: u64, samples: usize) {
        if epoch == self.epoch {
            self.meter.gap(samples);
        }
    }

    fn clear(&mut self) -> u64 {
        self.epoch = self.epoch.wrapping_add(1);
        self.pending = 0;
        self.discarded = false;
        self.lost = 0;
        self.meter.playing();
        self.meter.clear();
        self.epoch
    }
}

#[cfg(any(target_os = "macos", test))]
#[derive(Default)]
struct NativeCapture {
    speech: Option<Speech>,
    gate: Gate,
    played_remainder: u64,
}

#[cfg(any(target_os = "macos", test))]
impl NativeCapture {
    // Only completed playback contributes to convergence. Queued audio suppresses
    // the quiet path even before it starts playing or while output drains.
    fn played(&mut self, count: u64) {
        let samples = self.played_remainder + count;
        self.played_remainder = samples % 240;
        self.gate.audible = self.gate.audible.saturating_add((samples / 240) as u32);
    }

    fn near_end(&mut self, flags: u8, pcm: &[i16]) -> bool {
        const SPEECH_PRESENT: u8 = 1;
        const SPEECH_UNAVAILABLE: u8 = 2;
        const PLAYBACK_QUEUED: u8 = 4;
        if flags & PLAYBACK_QUEUED != 0 {
            self.gate.quiet = 0;
        } else {
            self.gate.render(false);
            self.gate.render(false);
        }
        if flags & SPEECH_UNAVAILABLE == 0 {
            self.speech = None;
            self.gate.finishing = 0;
            return flags & SPEECH_PRESENT != 0;
        }
        let score = self.speech.get_or_insert_with(Speech::default).push(pcm);
        self.gate.near_end(score)
    }

    fn route_changed(&mut self, payload: &[u8], playback: &mut Playback) -> Result<CaptureFrame> {
        let (epoch, count) = playback_event(payload)?;
        let lost = playback.lost + count as usize;
        playback.acknowledge(epoch, count as usize);
        if epoch == playback.epoch {
            playback.discarded |= count > 0;
            playback.lost = lost;
        }
        *self = Self::default();
        Ok(CaptureFrame::Discontinuity)
    }
}

#[cfg(any(target_os = "macos", test))]
fn playback_event(payload: &[u8]) -> Result<(u64, u64)> {
    gap_event(payload).and_then(|(epoch, count)| {
        if count > 24_000 * 30 {
            return Err(anyhow!(
                "The audio helper returned an invalid playback event"
            ));
        }
        Ok((epoch, count))
    })
}

/// The samples that a clear dropped, as the device itself counted them. `queued` includes all of a
/// buffer that is playing, so it is only the answer if the device's own does not come at once.
#[cfg(any(target_os = "macos", test))]
fn unplayed(cleared: &Receiver<(u64, u64)>, epoch: u64, queued: usize) -> usize {
    let until = Instant::now() + Duration::from_millis(50);
    while queued > 0
        && let Ok((applied, samples)) =
            cleared.recv_timeout(until.saturating_duration_since(Instant::now()))
    {
        if applied == epoch {
            return samples as usize;
        }
    }
    queued
}

/// Silence inside a reply can last longer than the queue.
#[cfg(any(target_os = "macos", test))]
fn gap_event(payload: &[u8]) -> Result<(u64, u64)> {
    match (payload.as_chunks::<8>().0, payload.len()) {
        (&[epoch, count], 16) => Ok((u64::from_le_bytes(epoch), u64::from_le_bytes(count))),
        _ => Err(anyhow!(
            "The audio helper returned an invalid playback event"
        )),
    }
}

#[cfg(target_os = "macos")]
fn prepare_helper(cache_dir: &Path) -> Result<PathBuf> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let bytes = include_bytes!(concat!(env!("OUT_DIR"), "/boubou-audio"));
    let digest = Sha256::digest(bytes);
    let hash = crate::assets::hex(&digest);
    let directory = cache_dir.join("native").join(&hash[..16]);
    fs::create_dir_all(&directory).context("Could not create the native audio cache")?;
    let executable = directory.join("boubou-audio");
    if !executable.exists() {
        let temporary = directory.join(format!("audio-{}.part", std::process::id()));
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o700)
            .open(&temporary)
            .context("Could not extract the native audio helper")?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&temporary, &executable)?;
    }
    let actual = fs::read(&executable).context("Could not read the native audio helper")?;
    if Sha256::digest(&actual) != digest {
        bail!(
            "The cached native audio helper is damaged. Remove {} and retry.",
            directory.display()
        );
    }
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700))?;
    Ok(executable)
}

#[cfg(target_os = "macos")]
impl Audio {
    pub fn start(
        cache_dir: &Path,
        detect_voice: bool,
        _route: &Route,
        stopped: &AtomicBool,
    ) -> Result<(Self, Receiver<CaptureFrame>)> {
        crate::check_cancel(stopped)?;
        let clock = HostClock::new()?;
        let mut command = Command::new(prepare_helper(cache_dir)?);
        if !detect_voice {
            command.arg("--manual");
        }
        let child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .context("Could not start native audio")?;
        Self::from_child(child, clock, stopped)
    }

    #[cfg(target_os = "macos")]
    fn from_child(
        mut child: Child,
        clock: HostClock,
        stopped: &AtomicBool,
    ) -> Result<(Self, Receiver<CaptureFrame>)> {
        let mut output = child.stdout.take().expect("piped stdout");
        let input = child.stdin.take().expect("piped stdin");
        let playback = Arc::new(Mutex::new(Playback::default()));
        let error = Arc::new(Mutex::new(None));
        let (sender, receiver) = mpsc::sync_channel(CAPTURE_QUEUE);
        let (ready_sender, ready) = mpsc::sync_channel(1);
        let (clears, cleared) = mpsc::channel();
        let progress = Arc::clone(&playback);
        let failure = Arc::clone(&error);
        let mut audio = Self {
            child,
            input,
            reader: None,
            playback,
            cleared,
            error,
        };
        audio.reader = Some(thread::spawn(move || {
            let result = (|| -> Result<()> {
                let (kind, payload) =
                    read_packet(&mut output).context("Native audio exited before starting")?;
                if kind == 4 {
                    bail!("{}", String::from_utf8_lossy(&payload));
                }
                ensure!(
                    kind == 1 && payload.is_empty(),
                    "The native audio helper returned an invalid startup event"
                );
                ready_sender
                    .send(())
                    .map_err(|_| anyhow!("Audio startup cancelled"))?;
                let mut capture = NativeCapture::default();
                loop {
                    let (kind, payload) = read_packet(&mut output)?;
                    match kind {
                        2 | 6 => {
                            let frame = if kind == 2 {
                                CaptureFrame::Samples(clock.decode(&payload, &mut capture)?)
                            } else {
                                let mut state = progress.lock().expect("audio playback lock");
                                capture.route_changed(&payload, &mut state)?
                            };
                            match sender.try_send(frame) {
                                Ok(()) => {}
                                Err(TrySendError::Disconnected(_)) => return Ok(()),
                                Err(TrySendError::Full(_)) => bail!(
                                    "Microphone processing fell behind by more than five seconds; restart Boubou."
                                ),
                            }
                        }
                        3 => {
                            let (epoch, count) = playback_event(&payload)?;
                            let mut state = progress.lock().expect("audio playback lock");
                            state.acknowledge(epoch, count as usize);
                            capture.played(count);
                        }
                        4 => bail!("{}", String::from_utf8_lossy(&payload)),
                        5 => {
                            let (epoch, samples) = playback_event(&payload)?;
                            crate::trace(
                                "playback.clear.applied",
                                format_args!("epoch={epoch} unplayed={samples}"),
                            );
                            let _ = clears.send((epoch, samples));
                        }
                        8 => {
                            let (epoch, samples) = gap_event(&payload)?;
                            let mut state = progress.lock().expect("audio playback lock");
                            state.gap(epoch, samples as usize);
                        }
                        _ => bail!("The audio helper returned an unknown event"),
                    }
                }
            })();
            if let Err(reason) = result {
                let message = format!("Native audio stopped: {reason:#}");
                *failure.lock().expect("audio error lock") = Some(message.clone());
                let _ = sender.try_send(CaptureFrame::Error(message));
            }
        }));
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            crate::check_cancel(stopped)?;
            audio.check_error()?;
            ensure!(
                Instant::now() < deadline,
                "Microphone setup timed out. Check microphone permission and the selected audio devices."
            );
            match ready.recv_timeout(Duration::from_millis(20)) {
                Ok(()) => return Ok((audio, receiver)),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    audio.check_error()?;
                    bail!("Native audio exited before starting");
                }
            }
        }
    }

    fn command(&mut self, kind: u8, payload: &[u8]) -> Result<()> {
        self.input.write_all(&[kind])?;
        self.input
            .write_all(&(payload.len() as u32).to_le_bytes())?;
        self.input.write_all(payload)?;
        self.input.flush()?;
        Ok(())
    }
}

#[cfg(target_os = "macos")]
impl Device for Audio {
    /// Playback progress comes from the device.
    fn enqueue(&mut self, pcm: &[i16]) -> Result<()> {
        self.check_error()?;
        if pcm.is_empty() {
            return Ok(());
        }
        let mut state = self.playback.lock().expect("audio playback lock");
        if state.pending + pcm.len() > 24_000 * 30 {
            bail!(
                "The response exceeded the 30-second playback queue. Interrupt it and try a shorter question."
            );
        }
        state.push(pcm, Instant::now());
        let epoch = state.epoch;
        drop(state);
        let mut payload = Vec::with_capacity(8 + pcm.len() * 2);
        payload.extend_from_slice(&epoch.to_le_bytes());
        for sample in pcm {
            payload.extend_from_slice(&sample.to_le_bytes());
        }
        self.command(1, &payload)
            .context("Could not send speech to the audio device")
    }

    fn finish(&mut self) -> Result<()> {
        let mut state = self.playback.lock().expect("audio playback lock");
        state.meter.finish();
        let epoch = state.epoch;
        drop(state);
        self.command(4, &epoch.to_le_bytes())
            .context("Could not end the speech at the audio device")
    }

    /// Also stops the currently playing native buffer.
    fn clear(&mut self) -> Result<usize> {
        let mut state = self.playback.lock().expect("audio playback lock");
        let (queued, lost) = (state.pending, state.lost);
        let epoch = state.clear();
        drop(state);
        crate::trace("playback.clear.send", format_args!("epoch={epoch}"));
        self.command(2, &epoch.to_le_bytes())
            .context("Could not interrupt audio playback")?;
        crate::trace("playback.clear.sent", format_args!("epoch={epoch}"));
        Ok(lost + unplayed(&self.cleared, epoch, queued))
    }

    fn pending_samples(&self) -> usize {
        self.playback.lock().expect("audio playback lock").pending
    }

    fn take_stats(&mut self) -> Option<Stats> {
        let mut state = self.playback.lock().expect("audio playback lock");
        state.meter.take()
    }

    fn take_discarded(&mut self) -> bool {
        std::mem::take(&mut self.playback.lock().expect("audio playback lock").discarded)
    }

    fn check_error(&self) -> Result<()> {
        if let Some(message) = self.error.lock().expect("audio error lock").as_ref() {
            bail!("{message}");
        }
        Ok(())
    }
}

#[cfg(target_os = "macos")]
impl Drop for Audio {
    fn drop(&mut self) {
        // Normal shutdown lets the native process remove its HAL listener.
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            let fd = self.input.as_raw_fd();
            // An unhealthy helper may stop reading. Do not block cleanup on a full pipe.
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            if flags >= 0
                && unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == 0
            {
                let _ = self.command(3, &[]);
            }
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
                _ => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    break;
                }
            }
        }
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

#[cfg(target_os = "macos")]
#[repr(C)]
struct HostClock {
    numer: u32,
    denom: u32,
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn mach_absolute_time() -> u64;
    fn mach_timebase_info(info: *mut HostClock) -> i32;
}

#[cfg(target_os = "macos")]
impl HostClock {
    fn new() -> Result<Self> {
        let mut clock = Self { numer: 0, denom: 0 };
        // The native helper uses AVAudioTime.hostTime, the same Mach host clock.
        if unsafe { mach_timebase_info(&mut clock) } != 0 || clock.denom == 0 {
            bail!("Cannot read the macOS audio clock");
        }
        Ok(clock)
    }

    fn decode(&self, payload: &[u8], capture: &mut NativeCapture) -> Result<CapturedAudio> {
        if payload.len() != 649 || payload[8] > 7 {
            bail!("The audio helper returned an invalid timestamped capture frame");
        }
        let ticks = u64::from_le_bytes(payload[..8].try_into().expect("eight bytes"));
        let age_ticks = unsafe { mach_absolute_time() }.saturating_sub(ticks);
        let nanos = (age_ticks as u128 * self.numer as u128 / self.denom as u128)
            .min(u64::MAX as u128) as u64;
        let captured_at = Instant::now()
            .checked_sub(Duration::from_nanos(nanos))
            .context("Invalid microphone timestamp")?;
        let samples: Vec<_> = payload[9..]
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(i16::from_le_bytes)
            .collect();
        let near_end_speech = capture.near_end(payload[8], &samples);
        Ok(CapturedAudio {
            samples,
            captured_at,
            near_end_speech,
            playback: None,
        })
    }
}

const MAX_NATIVE_EVENT: usize = 65_536;

fn packet_header(header: &[u8; 5]) -> Result<(u8, usize)> {
    let length = u32::from_le_bytes(header[1..].try_into().expect("four bytes")) as usize;
    if length > MAX_NATIVE_EVENT {
        return Err(anyhow!("Native audio event exceeds the protocol limit"));
    }
    Ok((header[0], length))
}

fn read_packet(reader: &mut impl Read) -> Result<(u8, Vec<u8>)> {
    let mut header = [0; 5];
    reader.read_exact(&mut header)?;
    let (kind, length) = packet_header(&header)?;
    let mut payload = vec![0; length];
    reader.read_exact(&mut payload)?;
    Ok((kind, payload))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn cancelling_before_audio_ready_reaps_the_owned_helper() {
        let child = Command::new("sleep")
            .arg("30")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let pid = child.id();
        let stopped = Arc::new(AtomicBool::new(false));
        let signal = stopped.clone();
        let worker = thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            signal.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        let began = Instant::now();
        let error = Audio::from_child(child, HostClock::new().unwrap(), &stopped)
            .err()
            .expect("Startup must be cancelled");
        worker.join().unwrap();
        assert!(error.is::<crate::Cancelled>());
        assert!(began.elapsed() < Duration::from_secs(5));
        assert_eq!(
            unsafe { libc::kill(pid as i32, 0) },
            -1,
            "Owned helper is still alive"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "Uses the real output device with silence; does not open the microphone"]
    fn cancelled_playback_does_not_overflow_capture_events() {
        let executable = std::path::PathBuf::from(env!("OUT_DIR"))
            .join(format!("audio-cancel-test-{}", std::process::id()));
        let compiled = Command::new("clang")
            .args([
                "-O2",
                "-fobjc-arc",
                "-mmacosx-version-min=13.0",
                "-framework",
                "AVFoundation",
                "-framework",
                "Foundation",
                "-framework",
                "CoreAudio",
            ])
            .arg(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("native/audio_tests.m"))
            .arg("-o")
            .arg(&executable)
            .output()
            .unwrap();
        assert!(
            compiled.status.success(),
            "{}",
            String::from_utf8_lossy(&compiled.stderr)
        );
        let result = Command::new(&executable).output();
        let _ = fs::remove_file(executable);
        let result = result.unwrap();
        eprintln!("{}", String::from_utf8_lossy(&result.stderr));
        assert!(
            result.status.success(),
            "Native cancellation regression failed"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "Plays a supplied model reply on real speakers and checks microphone VAD"]
    fn speaker_echo_probe() {
        use std::time::{Duration, Instant};
        let path = std::env::var_os("BOUBOU_SPEAKER_TEST_WAV")
            .expect("Set BOUBOU_SPEAKER_TEST_WAV to a PCM16 mono 24kHz model reply");
        let mut wav = hound::WavReader::open(path).unwrap();
        assert_eq!(wav.spec().channels, 1);
        assert_eq!(wav.spec().sample_rate, 24_000);
        let pcm: Vec<i16> = wav
            .samples()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        let cache = dirs::cache_dir().unwrap().join("boubou");
        let (mut audio, captured) =
            Audio::start(&cache, true, &Route::default(), &AtomicBool::new(false)).unwrap();
        let mut voice = crate::voice::Voice::new();
        let mut frames = 0;
        let mut starts = 0;
        let mut peak_rms = 0.0_f64;
        let mut flagged_frames = 0;
        let mut flagged_energy = 0.0_f64;
        let warmup = Instant::now() + Duration::from_secs(1);
        while Instant::now() < warmup {
            if let Ok(CaptureFrame::Samples(frame)) =
                captured.recv_timeout(Duration::from_millis(100))
            {
                let _ = voice.push(frame.samples, frame.near_end_speech).unwrap();
            }
        }
        audio.enqueue(&pcm).unwrap();
        let deadline = Instant::now() + Duration::from_secs_f64(pcm.len() as f64 / 24_000.0 + 2.0);
        while Instant::now() < deadline {
            audio.check_error().unwrap();
            match captured.recv_timeout(Duration::from_millis(100)) {
                Ok(CaptureFrame::Samples(frame)) => {
                    frames += 1;
                    assert!(frame.captured_at.elapsed() < Duration::from_millis(500));
                    let rms = (frame
                        .samples
                        .iter()
                        .map(|&s| (s as f64 / 32768.0).powi(2))
                        .sum::<f64>()
                        / frame.samples.len() as f64)
                        .sqrt();
                    peak_rms = peak_rms.max(rms);
                    if frame.near_end_speech {
                        flagged_frames += 1;
                        flagged_energy += rms * rms;
                    }
                    if matches!(
                        voice.push(frame.samples, frame.near_end_speech).unwrap(),
                        Some(crate::voice::Segment::Start(_))
                    ) {
                        starts += 1;
                    }
                }
                Ok(CaptureFrame::Discontinuity) => panic!("Audio route changed during probe"),
                Ok(CaptureFrame::Error(e)) => panic!("{e}"),
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => panic!("Microphone disconnected"),
            }
        }
        assert_eq!(
            audio.pending_samples(),
            0,
            "Test speech did not finish playing"
        );
        audio.clear().unwrap();
        eprintln!(
            "SPEAKER_ECHO frames={frames} false_turn_starts={starts} peak_capture_rms={peak_rms:.5} flagged_frames={flagged_frames} flagged_rms={:.5}",
            (flagged_energy / f64::from(flagged_frames.max(1))).sqrt()
        );
        assert!(frames > 100);
        assert_eq!(starts, 0, "Speaker playback triggered a false user turn");
    }

    #[test]
    fn an_interrupted_buffer_cannot_retire_new_playback() {
        let mut playback = Playback {
            pending: 2400,
            ..Playback::default()
        };
        let epoch = playback.clear();
        assert_eq!(playback.pending, 0);
        playback.pending = 480;
        playback.acknowledge(0, 2400);
        assert_eq!(playback.pending, 480);
        playback.acknowledge(epoch, 320);
        assert_eq!(playback.pending, 160);
        playback.acknowledge(epoch, 320);
        assert_eq!(playback.pending, 0);
    }

    #[test]
    fn a_stop_counts_what_the_device_dropped_or_else_what_was_queued() {
        let (applied, cleared) = std::sync::mpsc::channel();
        // An answer that came too late for the stop before this one.
        applied.send((1, 9)).unwrap();
        applied.send((2, 700)).unwrap();
        assert_eq!(unplayed(&cleared, 2, 2_400), 700);

        for (queued, ms) in [(2_400, 50), (0, 0)] {
            let began = Instant::now();
            assert_eq!(unplayed(&cleared, 3, queued), queued);
            assert!(began.elapsed() >= Duration::from_millis(ms));
            assert!(queued > 0 || began.elapsed() < Duration::from_millis(50));
        }

        // A helper that is gone does not hold up the stop.
        drop(applied);
        let began = Instant::now();
        assert_eq!(unplayed(&cleared, 4, 2_400), 2_400);
        assert!(began.elapsed() < Duration::from_millis(50));
    }

    #[test]
    fn speech_interrupts_playback_only_once_cancelled_and_clear() {
        let mut gate = Gate::default();
        assert!(gate.near_end(0.6), "nothing has played yet");
        assert!(!gate.near_end(0.4));
        for _ in 0..10 {
            gate.render(true);
        }
        assert!(
            !gate.near_end(0.95),
            "the first reply's echo is not cancelled yet"
        );
        for _ in 0..Gate::SETTLED {
            gate.render(false);
        }
        assert!(
            gate.near_end(0.6),
            "a turn may start once playback has stopped"
        );
        assert!(!gate.near_end(0.4));
        for _ in 0..Gate::CONVERGED {
            gate.render(true);
        }
        assert!(
            !gate.near_end(0.75),
            "a leak of echo does not interrupt playback"
        );
        assert!(
            gate.near_end(0.9),
            "after convergence, clear speech interrupts playback"
        );
    }

    #[test]
    fn only_speech_from_before_the_playback_goes_on_and_not_for_long() {
        // Whether each frame counts, for these scores after the first sound.
        let heard = |before: &[f32], after: &[f32]| {
            let mut gate = Gate::default();
            for &score in before {
                gate.near_end(score);
            }
            (after.iter())
                .map(|&score| {
                    gate.render(true);
                    gate.render(true);
                    gate.near_end(score)
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            heard(&[0.6], &[0.6; 7]),
            [true, true, true, true, true, false, false]
        );
        assert_eq!(heard(&[0.6], &[0.5, 0.4, 0.9]), [true, false, false]);
        assert_eq!(heard(&[0.6, 0.4], &[0.9; 2]), [false; 2]);
        assert_eq!(heard(&[], &[0.9; 2]), [false; 2]);
    }

    #[test]
    fn speech_that_began_before_the_reply_opens_its_turn() {
        use crate::voice::{FRAME, START_FRAMES, Segment, Voice};
        // Speech without a pause, of which so many frames come before the first sound.
        for before in 0..START_FRAMES {
            let (mut gate, mut voice) = (Gate::default(), Voice::new());
            let mut opened = None;
            for frame in 0..50 {
                if frame >= before {
                    gate.render(true);
                    gate.render(true);
                }
                let pcm = vec![frame as i16; FRAME];
                if let Some(Segment::Start(pcm)) = voice.push(pcm, gate.near_end(0.9)).unwrap() {
                    opened = Some((frame + 1, pcm[0], pcm.len()));
                }
            }
            let whole = (START_FRAMES, 0, START_FRAMES * FRAME);
            assert_eq!(opened, (before > 0).then_some(whole), "{before}");
        }
    }

    #[test]
    fn unavailable_system_vad_uses_echo_gated_pcm_instead() {
        let mut capture = NativeCapture::default();
        let silence = [0; 320];
        assert!(
            capture.near_end(1, &silence),
            "a system decision takes precedence"
        );
        assert!(capture.gate.near_end(0.6));
        assert!(capture.near_end(5, &silence));
        assert!(
            !capture.gate.near_end(0.9),
            "a system decision ends the speech that the fallback heard"
        );
        capture = NativeCapture::default();
        assert!(
            !capture.near_end(3, &silence),
            "a stale system speech flag must not turn silent fallback PCM into speech"
        );
        for _ in 0..100 {
            assert!(!capture.near_end(6, &silence));
        }
        assert!(
            !capture.gate.near_end(0.99),
            "queued playback alone cannot establish convergence"
        );
        capture.played(47_999);
        assert!(!capture.gate.near_end(0.99), "not yet two seconds played");
        capture.played(1);
        assert!(capture.gate.near_end(0.99));
        assert!(
            !capture.gate.near_end(0.75),
            "echo is below the overlap threshold"
        );
    }

    #[test]
    fn a_route_boundary_retires_only_discarded_samples_and_resets_the_gate() {
        let mut capture = NativeCapture::default();
        capture.played(48_000);
        assert!(!capture.near_end(6, &[0; 320]));
        assert!(capture.gate.near_end(0.9));

        let mut playback = Playback {
            epoch: 7,
            pending: 960,
            ..Playback::default()
        };
        let mut event = [0; 16];
        event[..8].copy_from_slice(&7_u64.to_le_bytes());
        event[8..].copy_from_slice(&480_u64.to_le_bytes());
        assert!(matches!(
            capture.route_changed(&event, &mut playback).unwrap(),
            CaptureFrame::Discontinuity
        ));
        assert_eq!(playback.pending, 480, "new playback must remain pending");
        assert!(playback.discarded);
        assert_eq!(playback.lost, 480, "nobody heard what the old route held");
        playback.acknowledge(7, 240);
        assert_eq!(playback.lost, 0, "what plays later moves the position on");
        capture.route_changed(&event, &mut playback).unwrap();
        capture.near_end(6, &[0; 320]);
        assert!(
            !capture.gate.near_end(0.9),
            "the new echo path has not converged"
        );

        let epoch = playback.clear();
        playback.pending = 240;
        capture.route_changed(&event, &mut playback).unwrap();
        assert!(!playback.discarded);
        assert_eq!(playback.lost, 0);
        assert_eq!(
            playback.pending, 240,
            "a late route event cannot retire a newer epoch"
        );
        playback.acknowledge(epoch, 240);
        assert_eq!(playback.pending, 0);
    }

    #[test]
    fn a_device_that_reports_whole_buffers_counts_its_own_gaps() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut playback = Playback::default();
        let reply = |stats| match stats {
            Some(Stats::Reply(reply)) => reply.to_string(),
            stats => panic!("unexpected {stats:?}"),
        };
        for _ in 0..3 {
            playback.push(&[1; 2_400], start);
        }
        assert_eq!(playback.meter.take(), None);
        // Half of the first buffer has played by now, which the device has not told yet.
        playback.push(&[1; 2_400], at(50));
        playback.acknowledge(0, 7_200);
        assert_eq!(playback.meter.take(), Some(Stats::First));
        playback.acknowledge(0, 2_400);
        playback.meter.finish();
        assert_eq!(
            reply(playback.meter.take()),
            "gaps=0 gap_ms=0 longest_ms=0 low_ms=300"
        );

        // The gap is known before the buffer after it has finished, or even the one before it.
        playback.push(&[1; 2_400], at(1_000));
        playback.push(&[1; 2_400], at(1_350));
        playback.gap(0, 6_000);
        playback.gap(7, 6_000);
        playback.meter.finish();
        playback.push(&[1; 2_400], at(1_360));
        playback.acknowledge(0, 4_800);
        assert_eq!(playback.meter.take(), Some(Stats::First));
        assert_eq!(
            reply(playback.meter.take()),
            "gaps=1 gap_ms=250 longest_ms=250 low_ms=0"
        );

        // A stop ends a reply whose first buffer has not finished, and a late gap is not the
        // next one's.
        let stopped = playback.epoch;
        playback.clear();
        assert_eq!(
            reply(playback.meter.take()),
            "gaps=0 gap_ms=0 longest_ms=0 low_ms=100"
        );
        playback.push(&[1; 2_400], at(1_400));
        playback.gap(stopped, 2_400);
        playback.acknowledge(playback.epoch, 2_400);
        playback.meter.finish();
        assert_eq!(playback.meter.take(), Some(Stats::First));
        assert_eq!(
            reply(playback.meter.take()),
            "gaps=0 gap_ms=0 longest_ms=0 low_ms=100"
        );
    }

    #[test]
    fn a_gap_can_be_longer_than_the_playback_queue() {
        let mut event = [0; 16];
        event[..8].copy_from_slice(&7_u64.to_le_bytes());
        event[8..].copy_from_slice(&(24_000 * 31_u64).to_le_bytes());
        assert_eq!(gap_event(&event).unwrap(), (7, 24_000 * 31));
        assert!(playback_event(&event).is_err());
        assert!(gap_event(&event[..15]).is_err());
    }

    #[test]
    fn rejects_truncated_or_oversized_native_events() {
        assert!(read_packet(&mut &[2, 4, 0, 0, 0, 1][..]).is_err());
        assert!(read_packet(&mut &[2, 0, 0, 2, 0][..]).is_err());
        let (kind, data) = read_packet(&mut &[4, 3, 0, 0, 0, b'b', b'a', b'd'][..]).unwrap();
        assert_eq!((kind, data), (4, b"bad".to_vec()));
    }
}
