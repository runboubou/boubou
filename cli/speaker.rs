//! Feed native playback with the Runtime's 24 kHz mono samples.
use anyhow::{Context, Result, ensure};
use maudio::{
    audio::sample_rate::SampleRate,
    backend::Backend,
    context::ContextBuilder,
    device::{
        Device, DeviceOps,
        device_builder::{DeviceBuilder, DeviceBuilderOps},
    },
};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

pub const RATE: u32 = 24_000;

pub struct Speaker {
    device: Device<i16>,
    queue: Arc<Mutex<Queue>>,
}

#[derive(Default)]
struct Queue {
    pcm: VecDeque<i16>,
    // Allow the three default miniaudio periods to drain after the final sample.
    periods: [usize; 3],
}

impl Queue {
    fn render(&mut self, output: &mut [i16]) {
        let n = output.len().min(self.pcm.len());
        for (sample, value) in output[..n].iter_mut().zip(self.pcm.drain(..n)) {
            *sample = value;
        }
        output[n..].fill(0);
        self.periods = [self.periods[1], self.periods[2], n];
    }

    fn pending(&self) -> usize {
        self.pcm.len() + self.periods.iter().sum::<usize>()
    }
}

pub(crate) fn audio_context() -> Result<maudio::context::Context> {
    // A null device would silently discard speech on a headless host.
    ContextBuilder::new()
        .preferred_backends([
            Backend::CoreAudio,
            Backend::Wasapi,
            Backend::PulseAudio,
            Backend::Alsa,
        ])
        .build()
        .context("No audio device available")
}

impl Speaker {
    /// Discard the unplayed tail and return its estimated length in samples.
    pub fn clear(&self) -> usize {
        std::mem::take(&mut *self.queue.lock().unwrap()).pending()
    }

    pub fn open() -> Result<Self> {
        let context = audio_context()?;
        let queue = Arc::new(Mutex::new(Queue::default()));
        let source = queue.clone();
        let mut device = DeviceBuilder::playback()
            .i16()
            .context(&context)
            .playback_channels(1)
            .sample_rate(SampleRate::Sr24000)
            .period_size_millis(10)
            .with_callback(move |_, pcm| {
                if let Ok(mut queue) = source.try_lock() {
                    queue.render(pcm);
                } else {
                    pcm.fill(0);
                }
            })
            .context("Cannot open the audio output")?;
        device.device_start().context("Cannot start playback")?;
        Ok(Self { device, queue })
    }

    pub fn push(&self, samples: impl IntoIterator<Item = i16>) {
        self.queue.lock().unwrap().pcm.extend(samples);
    }

    pub fn pending(&self) -> Result<usize> {
        ensure!(self.device.is_started(), "Audio output stopped");
        Ok(self.queue.lock().unwrap().pending())
    }

    pub fn wait(&self, limit: usize, check: &dyn Fn() -> Result<()>) -> Result<()> {
        let mut last = usize::MAX;
        let mut since = Instant::now();
        loop {
            check()?;
            let pending = self.pending()?;
            if pending <= limit {
                return Ok(());
            }
            if pending < last {
                last = pending;
                since = Instant::now();
            }
            ensure!(
                since.elapsed() < Duration::from_secs(5),
                "Audio output stalled"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playback_preserves_order_and_waits_for_the_last_partial_period() {
        let mut queue = Queue::default();
        queue.pcm.extend([1, 2, 3]);
        let mut out = [0; 2];
        queue.render(&mut out);
        assert_eq!(out, [1, 2]);
        queue.render(&mut out);
        assert_eq!(out, [3, 0]);
        assert_eq!(queue.pending(), 3);
        queue.render(&mut out);
        assert_eq!(out, [0, 0]);
        assert_eq!(queue.pending(), 3);
        queue.render(&mut out);
        assert_eq!(queue.pending(), 1);
        queue.render(&mut out);
        assert_eq!(queue.pending(), 0);
    }
}
