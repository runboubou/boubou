//! PCM is native in both directions. Only the transport converts to wire bytes.
use super::{Selection, Settings, settings::Detection};
use crate::{
    audio::{MAX_TURN_SAMPLES, MIN_TURN_SAMPLES, Resampler},
    models::catalog::{Bound, Detector, EARSHOT},
};
use std::collections::VecDeque;

// A pending format change can select either 16 or 24 kHz.
pub(super) const MAX_QUEUED: usize = MAX_TURN_SAMPLES * 3 / 2;

pub(super) fn frame_size(selection: &Selection) -> usize {
    selection.vad.as_deref().unwrap_or(&EARSHOT).window_samples
}

/// A clip has its own converter. Sharing the stream's filter would leak
/// samples across two independent recordings.
pub(super) fn clip(pcm: Vec<i16>, rate: u32) -> Result<Vec<i16>, &'static str> {
    let frames = |samples| samples * rate as usize / 16_000;
    if pcm.len() < frames(MIN_TURN_SAMPLES) {
        return Err("input_audio_buffer_commit_empty");
    }
    if pcm.len() > frames(MAX_TURN_SAMPLES) {
        return Err("audio_too_long");
    }
    let mut converter = Downsample::default();
    let mut samples = converter.push(pcm, rate == 24_000);
    samples.extend(converter.finish());
    Ok(samples)
}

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

    // The converter retains lookahead between sentences. The next
    // sentence starts after those frames, even though they have not left yet.
    pub fn boundary(&self, delivered: usize) -> usize {
        self.0
            .as_ref()
            .map_or(delivered, |r| r.target_len() as usize)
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
    Check(Bound<Detector>, Vec<u8>),
    Start(u64),
    End(u64, Vec<i16>),
    Overflow(u64),
}

#[derive(Default)]
pub(super) struct Buffer {
    convert: Downsample,
    detector: earshot::Detector,
    tail: VecDeque<i16>,
    state: Vec<u8>,
    scores: std::vec::IntoIter<f32>,
    deferred: bool,
    samples: Vec<i16>,
    active: bool,
    quiet: usize,
    elapsed: u64,
    refusal: Option<&'static str>,
}

impl Buffer {
    /// Only the assigned prefix is stable. Pending scores and rate conversion
    /// can still change which samples belong to this turn.
    pub fn assigned(&self) -> &[i16] {
        &self.samples
    }

    // An idle detector needs at least a voiced frame and a quiet one
    // to commit a turn. Preserve that decision across a later reset.
    pub fn may_end(&self, selection: &Selection) -> bool {
        self.active || self.tail.len() >= 2 * frame_size(selection)
    }

    pub fn invalidate(&mut self, automatic: bool) -> u64 {
        let at = self.elapsed / 16;
        *self = Self {
            refusal: Some("invalid_request"),
            active: automatic,
            ..Self::default()
        };
        at
    }

    pub fn append(
        &mut self,
        pcm: Vec<i16>,
        config: &Settings,
        selection: &Selection,
    ) -> Option<Boundary> {
        // Once an unscored buffer is refused, none of its suffix can start
        // a new turn. Clear, commit or a format reset starts fresh.
        if self.refusal.is_some() && !self.active {
            return None;
        }
        let limit = MAX_TURN_SAMPLES as u64 * u64::from(config.input_rate) / 16000;
        if config.detect.is_some() {
            if pcm.len() as u64 <= limit {
                let samples = self.convert.push(pcm, config.input_rate == 24000);
                if self.tail.len() + samples.len() <= MAX_TURN_SAMPLES + frame_size(selection) {
                    self.tail.extend(samples);
                    return None;
                }
            }
        } else {
            // At 24 kHz the converter retains a tail until commit. Apply
            // the duration limit to input before that lookahead.
            self.elapsed += pcm.len() as u64;
            if self.elapsed <= limit {
                self.samples
                    .extend(self.convert.push(pcm, config.input_rate == 24000));
                return None;
            }
        }
        let at = self.elapsed / 16;
        *self = Self {
            refusal: Some("audio_too_long"),
            ..Self::default()
        };
        Some(Boundary::Overflow(at))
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

    // The samples stay here until their scores arrive. A manual commit
    // can cancel either model without waiting for it or losing any PCM.
    pub fn next(&mut self, selection: &Selection, vad: &Detection) -> Option<Boundary> {
        let size = frame_size(selection);
        while self.tail.len() >= size {
            let score = if let Some(binding) = selection.vad.as_ref().filter(|b| !b.embedded()) {
                let Some(score) = self.scores.next() else {
                    // Bound the work before the next possible interruption.
                    let count = (self.tail.len() / size).min(8) * size;
                    let mut input = std::mem::take(&mut self.state);
                    input.resize(binding.state_bytes(), 0);
                    input.extend(
                        self.tail
                            .iter()
                            .take(count)
                            .copied()
                            .flat_map(i16::to_le_bytes),
                    );
                    return Some(Boundary::Check(binding.clone(), input));
                };
                score
            } else {
                let _processing = crate::activity::processing();
                let frame = &self.tail.make_contiguous()[..size];
                self.detector.predict_i16(frame)
            };
            let voiced = score >= vad.threshold;
            let start = (self.elapsed - self.samples.len() as u64) / 16;
            self.elapsed += size as u64;
            self.samples.extend(self.tail.drain(..size));
            self.quiet = if voiced || !self.active {
                0
            } else {
                self.quiet + size
            };
            if voiced {
                self.deferred = false;
                if !self.active {
                    self.active = true;
                    return Some(Boundary::Start(start));
                }
            }
            if !self.active {
                self.trim_idle(vad);
                continue;
            }
            let pause = self.quiet >= vad.silence_duration_ms * 16;
            if self.refusal.is_some() || self.samples.len() > MAX_TURN_SAMPLES {
                let first = self.refusal.is_none();
                self.samples.clear();
                self.active = !pause;
                self.refusal = (!pause).then_some(self.refusal.unwrap_or("audio_too_long"));
                if first {
                    return Some(Boundary::Overflow(self.elapsed / 16));
                }
            } else if pause && !self.deferred {
                if let Some(binding) = &selection.turn {
                    let tail =
                        &self.samples[self.samples.len().saturating_sub(binding.window_samples)..];
                    let input = tail.iter().copied().flat_map(i16::to_le_bytes).collect();
                    return Some(Boundary::Check(binding.clone(), input));
                }
                return Some(self.end());
            }
        }
        None
    }

    pub fn scored(
        &mut self,
        binding: &Detector,
        state: Vec<u8>,
        scores: Vec<f32>,
    ) -> Option<Boundary> {
        if binding.turn_completion {
            // One check per pause. A continuation keeps the same turn,
            // including its pre-roll, until speech resumes and pauses again.
            self.deferred = scores[0] <= 0.5;
            if !self.deferred {
                return Some(self.end());
            }
        } else {
            self.state = state;
            self.scores = scores.into_iter();
        }
        None
    }

    fn end(&mut self) -> Boundary {
        self.active = false;
        Boundary::End(self.elapsed / 16, std::mem::take(&mut self.samples))
    }

    pub fn commit(&mut self) -> Result<Vec<i16>, &'static str> {
        let mut input = std::mem::take(self);
        input.samples.extend(input.tail);
        input.samples.extend(input.convert.finish());
        if let Some(code) = input.refusal {
            Err(code)
        } else if input.samples.len() > MAX_TURN_SAMPLES {
            Err("audio_too_long")
        } else if input.samples.len() < MIN_TURN_SAMPLES {
            Err("input_audio_buffer_commit_empty")
        } else {
            Ok(input.samples)
        }
    }
}
