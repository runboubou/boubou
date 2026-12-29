//! Standalone and streaming detection over mono PCM16 at 16 kHz.

use anyhow::{Context, Result, ensure};
use earshot::Detector;
use serde::Serialize;

const SAMPLE_RATE: u32 = 16_000;
const SAMPLES_PER_MS: u64 = SAMPLE_RATE as u64 / 1000;
const FRAME_SAMPLES: usize = crate::models::catalog::EARSHOT.window_samples;
const THRESHOLD: f32 = 0.5;
pub const MAX_SECONDS: u64 = 600;
const MAX_WAV_BYTES: usize = 25 * 1024 * 1024;
const MAX_SAMPLES: u64 = SAMPLE_RATE as u64 * MAX_SECONDS;

/// A detected speech span in milliseconds from the start of the input audio.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct Segment {
    pub start_ms: u64,
    pub end_ms: u64,
}

use crate::{
    models::catalog::{Detector as Binding, Model, onnx},
    workers::{InferenceError, native::Job},
};

#[derive(Debug)]
pub enum Detection {
    Speech(Vec<Segment>),
    Turn(f32),
}

impl crate::Runtime {
    /// A detector scores speech frames or the completion of one utterance.
    /// Each file starts with fresh recurrent state.
    pub fn detect(
        &self,
        binding: &'static Binding,
        wav: &[u8],
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Detection> {
        check()?;
        if binding.embedded() {
            let result = detect(wav).map_err(|_| InferenceError::InvalidInput)?;
            check()?;
            return Ok(Detection::Speech(result));
        }
        let mut audio = reader(wav).map_err(|_| InferenceError::InvalidInput)?;
        let samples = audio.duration() as usize;
        if samples == 0 {
            ensure!(!binding.turn_completion, InferenceError::InvalidInput);
            return Ok(Detection::Speech(vec![]));
        }
        let start = if binding.turn_completion {
            samples.saturating_sub(binding.window_samples)
        } else {
            0
        };
        let mut pcm = vec![0; binding.state_bytes()];
        pcm.reserve(2 * (samples - start));
        for (i, sample) in audio.samples::<i16>().enumerate() {
            let sample = sample.map_err(|_| InferenceError::InvalidInput)?;
            if i >= start {
                pcm.extend_from_slice(&sample.to_le_bytes());
            }
        }
        let scores = self.ops.detect(binding, &mut pcm, check)?;
        if binding.turn_completion {
            Ok(Detection::Turn(scores[0]))
        } else {
            Ok(Detection::Speech(segments(
                samples,
                binding.window_samples,
                scores.into_iter().map(|p| p >= THRESHOLD),
            )))
        }
    }
}

impl Binding {
    pub(crate) fn state_bytes(&self) -> usize {
        if self.turn_completion || self.embedded() {
            0
        } else {
            onnx::STATE_BYTES
        }
    }
}

impl crate::local::Operations {
    /// Both files and streams send the state with the samples. Retain only
    /// verified state for the next call, never in the pooled process.
    pub(crate) fn detect(
        &self,
        binding: &'static Binding,
        input: &mut Vec<u8>,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Vec<f32>> {
        let prefix = binding.state_bytes();
        ensure!(
            input.len() > prefix && input.len().is_multiple_of(2),
            InferenceError::InvalidInput
        );
        let count = if binding.turn_completion {
            1
        } else {
            ((input.len() - prefix) / 2).div_ceil(binding.window_samples)
        };
        let mut job = Job::begin(self.lease(Model::Detector(binding), check)?, input, check)?;
        input.resize(prefix + 4 * count, 0);
        ensure!(
            job.next(input, false, check)? == Some(input.len()),
            InferenceError::Failed
        );
        let floats = |word: &[u8; 4]| f32::from_le_bytes(*word);
        let scores: Vec<_> = input[prefix..]
            .as_chunks::<4>()
            .0
            .iter()
            .map(floats)
            .collect();
        input.truncate(prefix);
        ensure!(
            input
                .as_chunks::<4>()
                .0
                .iter()
                .map(floats)
                .all(f32::is_finite)
                && scores.iter().all(|p| (0.0..=1.0).contains(p))
                && job.next(&mut [], true, check)?.is_none(),
            InferenceError::Failed
        );
        Ok(scores)
    }
}

/// Detect speech in memory with the embedded Earshot binding.
pub fn detect(wav: &[u8]) -> Result<Vec<Segment>> {
    let mut detector = Detector::default();
    detect_with(wav, |frame| detector.predict_i16(frame) >= THRESHOLD)
}

fn reader(wav: &[u8]) -> Result<hound::WavReader<&[u8]>> {
    ensure!(
        wav.len() <= MAX_WAV_BYTES,
        "WAV input exceeds the {MAX_WAV_BYTES}-byte limit"
    );
    let reader = hound::WavReader::new(wav).context("Invalid WAV input")?;
    let spec = reader.spec();
    ensure!(
        spec.channels == 1,
        "Expected mono WAV input, got {} channels",
        spec.channels
    );
    ensure!(
        spec.sample_rate == SAMPLE_RATE,
        "Expected {SAMPLE_RATE} Hz WAV input, got {} Hz",
        spec.sample_rate
    );
    ensure!(
        spec.sample_format == hound::SampleFormat::Int && spec.bits_per_sample == 16,
        "Expected 16-bit PCM WAV input, got {}-bit {:?}",
        spec.bits_per_sample,
        spec.sample_format
    );
    let total_samples = u64::from(reader.duration());
    ensure!(
        total_samples <= MAX_SAMPLES,
        "WAV input exceeds the {MAX_SECONDS}-second limit"
    );

    Ok(reader)
}

fn detect_with(
    wav: &[u8],
    mut is_speech: impl FnMut(&[i16; FRAME_SAMPLES]) -> bool,
) -> Result<Vec<Segment>> {
    let mut reader = reader(wav)?;
    let _processing = crate::activity::processing();
    let samples = reader.duration() as usize;
    let mut frames = Vec::with_capacity(samples.div_ceil(FRAME_SAMPLES));
    let mut frame = [0i16; FRAME_SAMPLES];
    for (i, sample) in reader.samples::<i16>().enumerate() {
        frame[i % FRAME_SAMPLES] = sample.context("Incomplete or invalid WAV audio data")?;
        if i % FRAME_SAMPLES == FRAME_SAMPLES - 1 {
            frames.push(is_speech(&frame));
        }
    }
    let tail = samples % FRAME_SAMPLES;
    if tail != 0 {
        frame[tail..].fill(0);
        frames.push(is_speech(&frame));
    }
    Ok(segments(samples, FRAME_SAMPLES, frames))
}

fn segments(samples: usize, frame: usize, scores: impl IntoIterator<Item = bool>) -> Vec<Segment> {
    let mut segments = Vec::new();
    let mut start = None;
    for (i, voiced) in scores.into_iter().chain([false]).enumerate() {
        let ms = (i * frame).min(samples) as u64 / SAMPLES_PER_MS;
        if voiced {
            start.get_or_insert(ms);
        } else if let Some(start_ms) = start.take()
            && ms > start_ms
        {
            segments.push(Segment {
                start_ms,
                end_ms: ms,
            });
        }
    }
    segments
}

#[cfg(test)]
mod tests {
    use super::*;
    use hound::{Sample, SampleFormat, WavSpec, WavWriter};
    use std::io::Cursor;

    fn pcm16_mono_16k() -> WavSpec {
        WavSpec {
            channels: 1,
            sample_rate: SAMPLE_RATE,
            bits_per_sample: 16,
            sample_format: SampleFormat::Int,
        }
    }

    fn encode_wav<S: Sample + Copy>(spec: WavSpec, samples: &[S]) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut writer = WavWriter::new(Cursor::new(&mut bytes), spec).unwrap();
        for &sample in samples {
            writer.write_sample(sample).unwrap();
        }
        writer.finalize().unwrap();
        bytes
    }

    fn encode_pcm16(samples: &[i16]) -> Vec<u8> {
        encode_wav(pcm16_mono_16k(), samples)
    }

    #[test]
    fn embedded_detection_is_active_only_while_scoring() {
        use crate::activity::{Activity, Source};
        let activity = Activity::default();
        let operation = activity.admit(Source::Http, None).unwrap();
        let active = || activity.snapshot().entries[0].active;
        let wav = encode_pcm16(&[0; FRAME_SAMPLES]);
        operation.run(|| {
            assert!(!active());
            let mut scored = false;
            detect_with(&wav, |_| {
                scored = active();
                false
            })
            .unwrap();
            assert!(scored);
            assert!(!active());
        });
    }

    #[test]
    fn silence_produces_no_segments() {
        for count in [0, 160, 256, 512, 1_000, 16_000] {
            let wav = encode_pcm16(&vec![0; count]);
            assert!(
                detect(&wav).unwrap().is_empty(),
                "expected no segments for {count} silent samples"
            );
        }
    }

    #[test]
    fn malformed_wav_is_rejected() {
        assert!(detect(b"").is_err());
        assert!(detect(b"not a wav file").is_err());

        let valid = encode_pcm16(&[0; 32]);
        assert!(detect(&valid[..12]).is_err());
        assert!(detect(&valid[..valid.len() - 4]).is_err());

        let mut odd_data = encode_pcm16(&[]);
        assert_eq!(&odd_data[36..40], b"data");
        odd_data[4..8].copy_from_slice(&39u32.to_le_bytes());
        odd_data[40..44].copy_from_slice(&3u32.to_le_bytes());
        odd_data.extend_from_slice(&[0, 0, 0]);
        assert!(detect(&odd_data).is_err());
    }

    #[test]
    fn unsupported_formats_are_rejected() {
        let pcm = pcm16_mono_16k();
        let invalid = [
            encode_wav(WavSpec { channels: 2, ..pcm }, &[0i16; 64]),
            encode_wav(
                WavSpec {
                    bits_per_sample: 8,
                    ..pcm
                },
                &[0i8; 64],
            ),
            encode_wav(
                WavSpec {
                    bits_per_sample: 24,
                    ..pcm
                },
                &[0i32; 64],
            ),
            encode_wav(
                WavSpec {
                    bits_per_sample: 32,
                    sample_format: SampleFormat::Float,
                    ..pcm
                },
                &[0.0f32; 64],
            ),
        ];
        for wav in invalid {
            assert!(detect(&wav).is_err());
        }
        for sample_rate in [8_000, 24_000, 44_100] {
            let wav = encode_wav(WavSpec { sample_rate, ..pcm }, &[0i16; 64]);
            assert!(detect(&wav).is_err());
        }
    }

    #[test]
    fn bounds_are_enforced() {
        let too_large = vec![0u8; MAX_WAV_BYTES + 1];
        assert!(detect(&too_large).is_err());

        let mut too_long = encode_pcm16(&[]);
        assert_eq!(&too_long[36..40], b"data");
        let data_bytes = u32::try_from((MAX_SAMPLES + 1) * 2).unwrap();
        let riff_size = data_bytes + 36;
        too_long[4..8].copy_from_slice(&riff_size.to_le_bytes());
        too_long[40..44].copy_from_slice(&data_bytes.to_le_bytes());
        let err = detect(&too_long).unwrap_err().to_string();
        assert!(err.contains("limit"), "unexpected error: {err}");
    }

    #[test]
    fn synthetic_decisions_segment_consistently_and_bound_the_final_end() {
        let run = |sample_count: usize, decisions: &[bool]| {
            let wav = encode_pcm16(&vec![1; sample_count]);
            let mut iter = decisions.iter().copied();
            let mut seen_frames = 0usize;
            let tail = sample_count % FRAME_SAMPLES;
            let segments = detect_with(&wav, |frame| {
                seen_frames += 1;
                if seen_frames == decisions.len() && tail != 0 {
                    assert!(frame[..tail].iter().all(|&s| s == 1));
                    assert!(frame[tail..].iter().all(|&s| s == 0));
                }
                iter.next().expect("decision for each frame")
            })
            .unwrap();
            assert_eq!(seen_frames, decisions.len());
            segments
        };

        let span = |start_ms, end_ms| Segment { start_ms, end_ms };
        assert!(run(0, &[]).is_empty());
        assert_eq!(
            run(
                7 * FRAME_SAMPLES,
                &[false, true, true, false, false, true, false]
            ),
            [span(16, 48), span(80, 96)]
        );
        assert_eq!(run(3 * FRAME_SAMPLES, &[false, true, true]), [span(16, 48)]);

        // Round down to whole milliseconds and exclude zero-length segments.
        assert_eq!(run(640, &[false, true, true]), [span(16, 40)]);
        assert_eq!(run(270, &[true, true]), [span(0, 16)]);
        assert!(run(270, &[false, true]).is_empty());
        assert_eq!(run(300, &[false, true]), [span(16, 18)]);
        assert_eq!(run(160, &[true]), [span(0, 10)]);
        assert_eq!(
            serde_json::to_value(span(16, 48)).unwrap(),
            serde_json::json!({"start_ms":16,"end_ms":48})
        );
    }
}
