//! PCM is native in both directions. Only the transport converts to wire bytes.
use super::{Settings, settings::Detection};
use crate::audio::{MAX_TURN_SAMPLES, MIN_TURN_SAMPLES, Resampler};

pub(super) const FRAME: usize = 256;

#[derive(Default)]
pub(super) struct Downsample(Option<Resampler>);
impl Downsample {
    pub fn push(&mut self, pcm: Vec<i16>, convert: bool) -> Vec<i16> {
        if !convert {
            return pcm;
        }
        let floats: Vec<_> = pcm.into_iter().map(|s| f32::from(s) / 32768.).collect();
        let mut out = Vec::new();
        self.0
            .get_or_insert_with(|| Resampler::new(24000))
            .push(&floats, &mut out);
        out
    }

    pub fn finish(&mut self) -> Vec<i16> {
        let mut out = Vec::new();
        if let Some(rate) = self.0.take() {
            rate.finish(&mut out);
        }
        out
    }
}

pub(super) enum Boundary {
    Start(u64),
    End(u64, Vec<i16>),
    Overflow(u64),
}

#[derive(Default)]
pub(super) struct Buffer {
    convert: Downsample,
    detector: earshot::Detector,
    tail: Vec<i16>,
    samples: Vec<i16>,
    active: bool,
    quiet: usize,
    elapsed: u64,
    overflow: bool,
}

impl Buffer {
    pub fn append(&mut self, pcm: Vec<i16>, config: &Settings) -> Vec<Boundary> {
        let mut events = Vec::new();
        if let Some(vad) = &config.detect {
            let mut framed = std::mem::take(&mut self.tail);
            framed.extend(self.convert.push(pcm, config.input_rate == 24000));
            let (frames, tail) = framed.as_chunks::<FRAME>();
            for frame in frames {
                self.frame(frame, vad, &mut events);
            }
            self.tail.extend_from_slice(tail);
        } else if !self.overflow {
            // At 24 kHz the converter retains a tail until commit. Apply
            // the duration limit to input before that lookahead.
            self.elapsed += pcm.len() as u64;
            if self.elapsed > MAX_TURN_SAMPLES as u64 * u64::from(config.input_rate) / 16000 {
                self.overflow = true;
                self.samples.clear();
                events.push(Boundary::Overflow(0));
            } else {
                self.samples
                    .extend(self.convert.push(pcm, config.input_rate == 24000));
            }
        }
        events
    }

    pub fn trim_idle(&mut self, vad: &Detection) {
        if !self.active {
            let excess = self
                .samples
                .len()
                .saturating_sub(vad.prefix_padding_ms * 16);
            self.samples.drain(..excess);
        }
    }

    fn frame(&mut self, frame: &[i16; FRAME], vad: &Detection, events: &mut Vec<Boundary>) {
        let voiced = self.detector.predict_i16(frame) >= vad.threshold;
        if voiced && !self.active {
            self.active = true;
            events.push(Boundary::Start(
                (self.elapsed - self.samples.len() as u64) / 16,
            ));
        }
        self.elapsed += FRAME as u64;
        self.samples.extend_from_slice(frame);
        if !self.active {
            self.trim_idle(vad);
            return;
        }
        self.quiet = if voiced { 0 } else { self.quiet + FRAME };
        if self.samples.len() > MAX_TURN_SAMPLES {
            if !self.overflow {
                events.push(Boundary::Overflow(self.elapsed / 16));
            }
            self.samples.clear();
            self.overflow = true;
        }
        if self.quiet >= vad.silence_duration_ms * 16 {
            if !self.overflow {
                events.push(Boundary::End(
                    self.elapsed / 16,
                    std::mem::take(&mut self.samples),
                ));
            }
            self.samples.clear();
            self.active = false;
            self.overflow = false;
        }
    }

    pub fn commit(&mut self) -> Result<Vec<i16>, &'static str> {
        let mut input = std::mem::take(self);
        input.samples.append(&mut input.tail);
        input.samples.extend(input.convert.finish());
        if input.overflow || input.samples.len() > MAX_TURN_SAMPLES {
            Err("audio_too_long")
        } else if input.samples.len() < MIN_TURN_SAMPLES {
            Err("input_audio_buffer_commit_empty")
        } else {
            Ok(input.samples)
        }
    }
}
