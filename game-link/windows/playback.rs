//! Play replies as 24 kHz mono PCM16 on the default Windows output device.
//! CPAL 0.18.2 opens shared-mode WASAPI output with AUTOCONVERTPCM and
//! SRC_DEFAULT_QUALITY, so the audio engine converts the rate and channels to the
//! endpoint's mix format. The session volume and the default device stay unchanged.

use crate::playback::gaps::{Meter, fade};
use std::{
    collections::{TryReserveError, VecDeque},
    time::{Duration, Instant},
};
#[cfg(windows)]
use {
    crate::playback::gaps::{Stats, Tail},
    crate::windows::endpoint::{Endpoint, Watch},
    cpal::traits::{DeviceTrait, HostTrait, StreamTrait},
    std::sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
};

#[cfg(test)]
pub(in crate::windows) mod loopback;

const RATE: u32 = 24_000;
/// Speech waiting for the device, bounded like the Linux and macOS playback queues.
const MAX_QUEUED: usize = RATE as usize * 30;
/// The device asks for audio every 10 ms. Its buffer is filled each time and holds little more
/// than two of these periods, so after a longer wait it has run dry or stood still.
const LATE: Duration = Duration::from_millis(20);
/// On the Windows speaker and mic pair, the cut was still loud in capture
/// 150 ms after the last output callback. Allow for the device and acoustic tail.
const CAPTURE_TAIL: Duration = Duration::from_millis(180);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
// Linux tests build the queue without the Windows stream that reports device errors.
#[cfg_attr(not(windows), allow(dead_code))]
pub(in crate::windows) enum PlaybackError {
    /// The reply would exceed the 30-second queue. Nothing was queued.
    QueueFull,
    /// Memory for the 30-second queue could not be reserved.
    Storage,
    /// No default output device, or WASAPI refused the stream.
    OutputUnavailable,
    /// The device was removed, the default output changed or the stream stopped.
    OutputLost,
}

impl std::fmt::Display for PlaybackError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::QueueFull => "The reply overflowed the 30-second playback queue.",
            Self::Storage => "Cannot reserve memory for reply playback.",
            Self::OutputUnavailable => "No Windows audio output is available.",
            Self::OutputLost => "The Windows audio output was lost.",
        })
    }
}

impl std::error::Error for PlaybackError {}

/// Owns its storage up front, so neither the device callback nor the session
/// allocates while holding the lock.
struct Queue {
    samples: VecDeque<i16>,
    /// How many of them still fade out a stopped reply.
    fading: usize,
    /// How many samples the stops since the last `push` have dropped. Nobody heard them.
    dropped: usize,
    /// When the device last asked for audio.
    asked: Option<Instant>,
    /// Most recent callback with actual sound. Silence can continue during an open item.
    last_sound: Option<Instant>,
    /// The last device buffer ended on a nonzero sample.
    needs_fade: bool,
    /// It cannot know when WASAPI got audio too late: cpal 0.18.2 does not report that.
    meter: Meter,
}

impl Queue {
    fn new() -> Result<Self, TryReserveError> {
        let mut samples = VecDeque::new();
        samples.try_reserve_exact(MAX_QUEUED)?;
        Ok(Self {
            samples,
            fading: 0,
            dropped: 0,
            asked: None,
            last_sound: None,
            needs_fade: false,
            meter: Meter::default(),
        })
    }

    /// Queues all of `pcm` or none of it.
    fn push(&mut self, pcm: &[i16]) -> Result<(), PlaybackError> {
        if pcm.len() > MAX_QUEUED - self.samples.len() {
            return Err(PlaybackError::QueueFull);
        }
        self.samples.extend(pcm);
        self.dropped = 0;
        self.meter.push(pcm);
        Ok(())
    }

    fn clear(&mut self) {
        self.dropped += self.samples.len() - self.fading;
        // Do not start an unheard reply just to fade it out.
        if !self.needs_fade {
            self.samples.clear();
        }
        self.fading = fade(&mut self.samples);
        self.meter.clear();
    }

    fn capture_after(&self) -> Option<Instant> {
        // A pending fade can still reach the next callback. A later callback
        // cuts the fade in supply.
        let fade = if self.fading > 0 {
            LATE
        } else {
            Duration::ZERO
        };
        Some(self.last_sound? + CAPTURE_TAIL + fade)
    }

    /// Drops what the device has not taken of a fade.
    fn cut(&mut self) {
        self.samples.drain(..std::mem::take(&mut self.fading));
    }

    /// The device asks for audio. After a hole, a fade would be a burst of a reply that has
    /// already ended.
    fn supply(&mut self, pcm: &mut [i16], now: Instant) {
        let last = self.asked.replace(now);
        if last.is_some_and(|last| now.saturating_duration_since(last) > LATE) {
            self.cut();
        }
        self.fill(pcm);
        if pcm.iter().any(|&sample| sample != 0) {
            self.last_sound = Some(now);
        }
    }

    /// Fills a device buffer, padding with silence once speech runs out.
    fn fill(&mut self, pcm: &mut [i16]) {
        let speech = pcm.len().min(self.samples.len());
        let fading = speech.min(self.fading);
        self.fading -= fading;
        self.meter.played(speech - fading, pcm.len() - speech);
        for sample in pcm.iter_mut() {
            *sample = self.samples.pop_front().unwrap_or(0);
        }
        self.needs_fade = pcm.last().is_some_and(|&sample| sample != 0);
    }
}

/// Underruns leave the stream playing. So would a refused real-time priority, but cpal 0.18.2
/// never reports that as `RealtimeDenied` on Windows. It asks for a high priority instead, and
/// if Windows refuses that too, it reports `BackendError`, which counts as a lost device.
fn fatal(kind: cpal::ErrorKind) -> bool {
    !matches!(
        kind,
        cpal::ErrorKind::Xrun | cpal::ErrorKind::RealtimeDenied
    )
}

/// Dropping it closes the stream, after the fade of a stop. Audio already handed to WASAPI, at most one
/// device buffer, still plays.
#[cfg(windows)]
pub(in crate::windows) struct Speaker {
    tail: Tail,
    _stream: cpal::Stream,
    _watch: Watch,
    queue: Arc<Mutex<Queue>>,
    lost: Arc<AtomicBool>,
}

#[cfg(windows)]
impl Speaker {
    pub(in crate::windows) fn open() -> Result<Self, PlaybackError> {
        let lost = Arc::new(AtomicBool::new(false));
        let watch =
            Watch::output(Arc::clone(&lost)).map_err(|_| PlaybackError::OutputUnavailable)?;
        let endpoint = Endpoint::resolve(cpal::default_host().default_output_device())
            .map_err(|_| PlaybackError::OutputUnavailable)?;
        let queue = Arc::new(Mutex::new(
            Queue::new().map_err(|_| PlaybackError::Storage)?,
        ));
        let (source, failed) = (Arc::clone(&queue), Arc::clone(&lost));
        let changed = Arc::clone(&lost);
        let stream = endpoint
            .device
            .build_output_stream(
                cpal::StreamConfig {
                    channels: 1,
                    sample_rate: RATE,
                    buffer_size: cpal::BufferSize::Default,
                },
                move |pcm: &mut [i16], _: &cpal::OutputCallbackInfo| match source.lock() {
                    Ok(mut queue) if !changed.load(Ordering::Acquire) => {
                        queue.supply(pcm, Instant::now())
                    }
                    _ => pcm.fill(0),
                },
                move |error: cpal::Error| {
                    if fatal(error.kind()) {
                        failed.store(true, Ordering::Release);
                    }
                },
                None,
            )
            .map_err(|_| PlaybackError::OutputUnavailable)?;
        if lost.load(Ordering::Acquire) || !endpoint.current() {
            return Err(PlaybackError::OutputLost);
        }
        stream
            .play()
            .map_err(|_| PlaybackError::OutputUnavailable)?;
        Ok(Self {
            tail: Tail::default(),
            _stream: stream,
            _watch: watch,
            queue,
            lost,
        })
    }

    pub(in crate::windows) fn enqueue(&mut self, pcm: &[i16]) -> Result<(), PlaybackError> {
        self.check()?;
        self.lock()?.push(pcm)
    }

    pub(in crate::windows) fn finish(&mut self) -> Result<(), PlaybackError> {
        self.lock()?.meter.finish();
        Ok(())
    }

    pub(in crate::windows) fn take_stats(&mut self) -> Option<Stats> {
        self.lock().ok()?.meter.take()
    }

    /// Discards queued speech that has not reached the device, but for a short fade.
    pub(in crate::windows) fn clear(&mut self) -> Result<(), PlaybackError> {
        let mut queue = self.lock()?;
        queue.clear();
        let fades = queue.fading > 0;
        drop(queue);
        if fades {
            self.tail.begin();
        }
        Ok(())
    }

    /// How much speech the stops since the last `enqueue` have discarded. The fade counts, but not
    /// what WASAPI already had: a little more than 20 ms, which may still play.
    pub(in crate::windows) fn take_dropped(&mut self) -> Option<usize> {
        Some(std::mem::take(&mut self.lock().ok()?.dropped))
    }

    pub(in crate::windows) fn capture_after(&self) -> Option<Instant> {
        self.lock().ok()?.capture_after()
    }

    /// Samples waiting for the device, excluding its current buffer.
    pub(in crate::windows) fn pending_samples(&self) -> Result<usize, PlaybackError> {
        let queue = self.lock()?;
        Ok(queue.samples.len() - queue.fading)
    }

    /// The session checks this while it waits, since a lost stream stops calling back. A stream
    /// that plays on after the default output has changed counts as lost too.
    pub(in crate::windows) fn check(&self) -> Result<(), PlaybackError> {
        if self.lost.load(Ordering::Acquire) || self.queue.is_poisoned() {
            return Err(PlaybackError::OutputLost);
        }
        Ok(())
    }

    fn lock(&self) -> Result<MutexGuard<'_, Queue>, PlaybackError> {
        self.queue.lock().map_err(|_| PlaybackError::OutputLost)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::playback::gaps::Stats;

    #[test]
    fn queued_speech_plays_in_order_then_silence() {
        let mut queue = Queue::new().unwrap();
        queue.push(&[1, 2, 3]).unwrap();
        queue.push(&[4]).unwrap();
        let mut device = [9; 3];
        queue.fill(&mut device);
        assert_eq!((device, queue.samples.len()), ([1, 2, 3], 1));
        let mut device = [9; 3];
        queue.fill(&mut device);
        assert_eq!(device, [4, 0, 0]);
        assert!(queue.samples.is_empty());
    }

    #[test]
    fn a_stop_fades_out_and_leaves_the_next_reply_whole() {
        let mut queue = Queue::new().unwrap();
        queue.push(&[1_000; 4_800]).unwrap();
        queue.fill(&mut [0; 480]);
        queue.clear();
        assert_eq!(queue.samples.len(), 120);
        assert_eq!(queue.fading, 120, "none of it waits to be played");
        // The next reply is there before the fade has played.
        let mut device = [9; 100];
        queue.fill(&mut device);
        assert!(device.is_sorted_by(|a, b| a >= b) && device[0] > 990);
        queue.push(&[7; 100]).unwrap();
        assert_eq!(queue.samples.len() - queue.fading, 100);
        let mut device = [9; 480];
        queue.fill(&mut device[..20]);
        let stats = std::iter::from_fn(|| queue.meter.take());
        assert_eq!(stats.count(), 2, "only the stopped reply has played");
        queue.fill(&mut device[20..]);
        assert!(device[..20].is_sorted_by(|a, b| a >= b));
        assert_eq!(device[19..], [vec![0], vec![7; 100], vec![0; 360]].concat());
        assert_eq!((queue.samples.len(), queue.fading), (0, 0));
        queue.meter.finish();
        let stats: Vec<_> = std::iter::from_fn(|| queue.meter.take()).collect();
        let Stats::Reply(next) = stats[1] else {
            panic!("the next reply has ended");
        };
        assert_eq!((stats.len(), next.gaps, next.low), (2, 0, 100));
    }

    #[test]
    fn only_delivered_sound_delays_the_microphone() {
        let mut queue = Queue::new().unwrap();
        let at = Instant::now();
        queue.push(&[0; 240]).unwrap();
        queue.supply(&mut [0; 240], at);
        queue.push(&[500; 240]).unwrap();
        assert_eq!(queue.capture_after(), None);
        queue.clear();
        let mut device = [9; 240];
        queue.supply(&mut device, at + Duration::from_millis(5));
        assert_eq!(device, [0; 240]);
        assert_eq!(queue.capture_after(), None);
        queue.push(&[500; 240]).unwrap();
        let sound = at + Duration::from_millis(10);
        queue.supply(&mut [0; 240], sound);
        assert_eq!(queue.capture_after(), Some(sound + CAPTURE_TAIL));
        // The item remains open in a gap until a much later press interrupts it.
        queue.supply(&mut [0; 240], sound + Duration::from_secs(1));
        queue.clear();
        assert_eq!(queue.capture_after(), Some(sound + CAPTURE_TAIL));
    }

    #[test]
    fn a_stop_counts_what_the_device_never_got_and_the_fade_once() {
        let mut queue = Queue::new().unwrap();
        let start = Instant::now();
        queue.push(&[1_000; 4_800]).unwrap();
        queue.supply(&mut [0; 480], start);
        queue.clear();
        assert_eq!(queue.dropped, 4_320);
        assert_eq!(queue.capture_after(), Some(start + CAPTURE_TAIL + LATE));
        // A second stop comes before the fade has played, and then the fade is cut.
        queue.supply(&mut [0; 100], start + Duration::from_millis(10));
        queue.clear();
        queue.supply(&mut [0; 100], start + Duration::from_millis(60));
        queue.clear();
        assert_eq!((queue.dropped, queue.samples.len()), (4_320, 0));
        // What an unasked count was about is over once more speech plays.
        queue.push(&[7; 100]).unwrap();
        queue.clear();
        assert_eq!(queue.dropped, 100);
        // The device had all of it.
        queue.push(&[7; 100]).unwrap();
        queue.fill(&mut [0; 240]);
        queue.clear();
        assert_eq!(queue.dropped, 0);
    }

    #[test]
    fn nothing_of_a_stopped_reply_plays_after_a_hole() {
        // The device asks this long after the last time. The stop came 1 ms after that.
        for (wait, faded) in [(10, true), (20, true), (21, false), (55, false)] {
            let mut queue = Queue::new().unwrap();
            let start = Instant::now();
            queue.push(&[1_000; 4_800]).unwrap();
            queue.supply(&mut [0; 528], start);
            queue.clear();
            // A new reply behind the fade plays whole, whenever the device takes it.
            queue.push(&[7; 100]).unwrap();
            let mut device = [9; 528];
            queue.supply(&mut device, start + Duration::from_millis(wait));
            let next = if faded { 120 } else { 0 };
            assert!(device[..next].is_sorted_by(|a, b| a >= b));
            assert_eq!(device[..next].first().is_some_and(|&s| s > 990), faded);
            assert_eq!(device[next..next + 100], [7; 100], "{wait} ms");
            assert_eq!(device[next + 100..], vec![0; 428 - next]);
            assert_eq!((queue.samples.len(), queue.fading), (0, 0));
            assert!(matches!(queue.meter.take(), Some(Stats::First)));
            assert!(matches!(queue.meter.take(), Some(Stats::Reply(_))));
        }

        // The rest of a fade goes the same way, and speech that is not stopped never does.
        let mut queue = Queue::new().unwrap();
        let start = Instant::now();
        queue.push(&[1_000; 4_800]).unwrap();
        queue.supply(&mut [0; 240], start);
        queue.clear();
        queue.supply(&mut [0; 100], start + Duration::from_millis(5));
        let mut device = [9; 240];
        queue.supply(&mut device, start + Duration::from_millis(60));
        assert_eq!(device, [0; 240]);
        queue.push(&[1_000; 240]).unwrap();
        queue.supply(&mut device, start + Duration::from_millis(120));
        assert_eq!(device, [1_000; 240]);
    }

    #[test]
    fn the_device_callback_counts_gaps_and_the_reserve() {
        for (reserve, expected) in [
            (0, "gaps=1 gap_ms=50 longest_ms=50 low_ms=0"),
            (300, "gaps=0 gap_ms=0 longest_ms=0 low_ms=250"),
        ] {
            let mut queue = Queue::new().unwrap();
            let play = |queue: &mut Queue, ms: usize| {
                for _ in 0..ms / 10 {
                    queue.fill(&mut [0; 240]);
                }
            };
            play(&mut queue, 200);
            queue.push(&vec![1; (100 + reserve) * 24]).unwrap();
            play(&mut queue, 150);
            assert_eq!(queue.meter.take(), Some(Stats::First));
            queue.push(&[1; 100 * 24]).unwrap();
            queue.meter.finish();
            play(&mut queue, 600);
            let Some(Stats::Reply(reply)) = queue.meter.take() else {
                panic!("the reply has ended");
            };
            assert_eq!(reply.to_string(), expected);
            assert_eq!(queue.meter.take(), None);

            // A stop drops the rest and ends the reply.
            queue.push(&[1; 100 * 24]).unwrap();
            play(&mut queue, 20);
            queue.clear();
            play(&mut queue, 100);
            assert!(queue.samples.is_empty());
            assert_eq!(queue.meter.take(), Some(Stats::First));
            let Some(Stats::Reply(reply)) = queue.meter.take() else {
                panic!("the reply was stopped");
            };
            assert_eq!(reply.to_string(), "gaps=0 gap_ms=0 longest_ms=0 low_ms=100");
        }
    }

    #[test]
    fn a_reply_past_thirty_seconds_is_refused_whole() {
        let mut queue = Queue::new().unwrap();
        let capacity = queue.samples.capacity();
        queue.push(&vec![1; MAX_QUEUED - 2]).unwrap();
        assert_eq!(queue.push(&[2; 3]), Err(PlaybackError::QueueFull));
        assert_eq!(queue.samples.len(), MAX_QUEUED - 2);
        queue.push(&[3; 2]).unwrap();
        assert_eq!(queue.push(&[4]), Err(PlaybackError::QueueFull));
        // A full queue never reallocates under the device callback's lock.
        assert_eq!(queue.samples.capacity(), capacity);
        let mut device = vec![0; MAX_QUEUED];
        queue.fill(&mut device);
        assert_eq!(&device[MAX_QUEUED - 3..], [1, 3, 3]);
        queue.push(&[5]).unwrap();
    }

    #[test]
    fn only_underruns_and_priority_refusals_keep_the_stream() {
        use cpal::ErrorKind::*;
        assert!(!fatal(Xrun));
        assert!(!fatal(RealtimeDenied));
        for kind in [
            DeviceNotAvailable,
            DeviceChanged,
            StreamInvalidated,
            HostUnavailable,
            PermissionDenied,
            UnsupportedConfig,
            ResourceExhausted,
        ] {
            assert!(fatal(kind), "{kind:?}");
        }
    }
}
