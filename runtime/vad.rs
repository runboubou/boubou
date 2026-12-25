//! Standalone voice activity detection over bounded mono PCM16 16 kHz WAV input.

use anyhow::{Context, Result, ensure};
use earshot::Detector;
use serde::Serialize;

const SAMPLE_RATE: u32 = 16_000;
const SAMPLES_PER_MS: u64 = SAMPLE_RATE as u64 / 1000;
const FRAME_SAMPLES: usize = 256;
const FRAME_MS: u64 = FRAME_SAMPLES as u64 / SAMPLES_PER_MS;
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

/// Detects speech segments in a bounded mono 16-bit PCM 16 kHz WAV buffer.
pub fn detect(wav: &[u8]) -> Result<Vec<Segment>> {
    let mut detector = Detector::default();
    detect_with(wav, |frame| detector.predict_i16(frame) >= THRESHOLD)
}

fn detect_with(
    wav: &[u8],
    mut is_speech: impl FnMut(&[i16; FRAME_SAMPLES]) -> bool,
) -> Result<Vec<Segment>> {
    ensure!(
        wav.len() <= MAX_WAV_BYTES,
        "WAV input exceeds the {MAX_WAV_BYTES}-byte limit"
    );
    let mut reader = hound::WavReader::new(wav).context("Invalid WAV input")?;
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

    let duration_ms = total_samples / SAMPLES_PER_MS;
    let mut segments = Vec::new();
    let mut open_start_ms = None;
    let mut frame_index = 0u64;
    let mut push_frame = |frame: &[i16; FRAME_SAMPLES]| {
        let frame_start_ms = frame_index * FRAME_MS;
        if is_speech(frame) {
            if open_start_ms.is_none() && frame_start_ms < duration_ms {
                open_start_ms = Some(frame_start_ms);
            }
        } else if let Some(start_ms) = open_start_ms.take() {
            let end_ms = frame_start_ms.min(duration_ms);
            if end_ms > start_ms {
                segments.push(Segment { start_ms, end_ms });
            }
        }
        frame_index += 1;
    };

    let mut frame = [0i16; FRAME_SAMPLES];
    let mut frame_len = 0usize;
    for sample in reader.samples::<i16>() {
        frame[frame_len] = sample.context("Incomplete or invalid WAV audio data")?;
        frame_len += 1;
        if frame_len == FRAME_SAMPLES {
            push_frame(&frame);
            frame_len = 0;
        }
    }
    if frame_len > 0 {
        frame[frame_len..].fill(0);
        push_frame(&frame);
    }
    if let Some(start_ms) = open_start_ms {
        let end_ms = (frame_index * FRAME_MS).min(duration_ms);
        if end_ms > start_ms {
            segments.push(Segment { start_ms, end_ms });
        }
    }

    Ok(segments)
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
