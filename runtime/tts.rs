//! Speech jobs produce mono 24 kHz PCM. Reference jobs never reuse decoder state.
pub(crate) mod native;
pub use native::{MAX_AUDIO_SECONDS, Reading};
#[path = "../engines/candle/wav.rs"]
mod wav;

use crate::{
    Runtime,
    models::{
        MAX_INPUT_CHARS,
        catalog::{Model, Reference},
    },
    workers::InferenceError,
};
use anyhow::{Result, ensure};
use std::borrow::Cow;

/// A checked recording for a single speech request.
pub struct Sample<'a> {
    binding: &'static Reference,
    wav: Cow<'a, [u8]>,
    words: &'a str,
    language: &'a str,
}

impl<'a> Sample<'a> {
    /// Report the field to correct before preparing any model files.
    pub fn new(
        binding: &'static Reference,
        file: &'a [u8],
        words: &'a str,
        language: &'a str,
    ) -> Result<Self, &'static str> {
        let words = words.trim();
        if words.is_empty() || words.chars().nth(500).is_some() {
            return Err("reference_text");
        }
        if !binding.languages().any(|code| code == language) {
            return Err("language");
        }
        let wav = recording(binding, file).map_err(|_| "file")?;
        Ok(Self {
            binding,
            wav,
            words,
            language,
        })
    }

    pub fn backend(&self) -> &'static str {
        self.binding.backend
    }
}

impl Runtime {
    pub fn speak_reference(
        &self,
        sample: Sample<'_>,
        input: &str,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Reading<'_>> {
        ensure!(
            !input.trim().is_empty() && input.chars().count() <= MAX_INPUT_CHARS,
            InferenceError::InvalidInput
        );
        check()?;
        let mut request = serde_json::to_vec(&(input, sample.language, sample.words))?;
        request.push(0);
        request.extend_from_slice(&sample.wav);
        let lease = self.ops.lease(Model::Reference(sample.binding), check)?;
        Reading::begin(lease, &request, check)
    }
}

fn recording<'a>(binding: &Reference, file: &'a [u8]) -> Result<Cow<'a, [u8]>> {
    use crate::profiles::Reader;
    if file.starts_with(b"RIFF") {
        check_recording(file)?;
        return Ok(Cow::Borrowed(file));
    }
    // Match the reference encoder so the worker does not resample a second time.
    let wav = match binding.reader {
        Reader::VoxCpm => crate::audio::decode_reference::<16000>(file)?,
        Reader::Qwen | Reader::OmniVoice => crate::audio::decode_reference::<24000>(file)?,
    };
    Ok(Cow::Owned(wav))
}

fn check_recording(wav: &[u8]) -> Result<()> {
    ensure!(
        wav.len() <= crate::audio::MAX_INPUT_BYTES,
        "WAV exceeds 25 MiB"
    );
    let mut samples = wav::reader(wav)?;
    // The source rate bounds the resampling filter width. Duration bounds output samples.
    let spec = samples.spec();
    crate::audio::validate_rate(spec.sample_rate)?;
    crate::audio::validate_channels(usize::from(spec.channels))?;
    let seconds = f64::from(samples.duration()) / f64::from(spec.sample_rate);
    const INVALID: &str = "Invalid reference WAV";
    ensure!((3.0..=30.0).contains(&seconds), INVALID);
    ensure!(
        match spec.sample_format {
            hound::SampleFormat::Int => samples.samples::<i32>().all(|s| s.is_ok()),
            hound::SampleFormat::Float => samples
                .samples::<f32>()
                .all(|s| s.is_ok_and(f32::is_finite)),
        },
        INVALID
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::catalog::reference;
    use opus_pure::{OggOpusWriter, OpusHead};

    #[test]
    fn reference_duration_uses_the_source_clock_and_output_matches_the_encoder() {
        // Opus counts 960 samples per 20 ms packet and skips the first 312.
        let opus = |seconds, tail| {
            let mut writer =
                OggOpusWriter::new(Vec::new(), OpusHead::new(1, 48_000).unwrap()).unwrap();
            let silence = [0xf8, 0xff, 0xfe];
            for _ in 0..seconds * 50 {
                writer.write_packet(&silence).unwrap();
            }
            writer.write_packet_with_duration(&silence, tail).unwrap();
            writer.finish().unwrap()
        };
        let file = opus(3, 312);
        for (model, rate) in [("voxcpm2:2b", 16_000), ("qwen3-tts:0.6b-base", 24_000)] {
            let binding = reference(model, None).unwrap();
            let bytes = recording(binding, &file).unwrap();
            let audio = wav::reader(&bytes).unwrap();
            assert_eq!(audio.spec().channels, 1);
            assert_eq!(audio.spec().bits_per_sample, 16);
            assert_eq!(audio.spec().sample_rate, rate);
            assert_eq!(audio.duration(), 3 * rate);
            assert!(matches!(
                recording(binding, &bytes).unwrap(),
                Cow::Borrowed(_)
            ));
        }
        let binding = reference("omnivoice:clone", None).unwrap();
        assert!(recording(binding, &opus(3, 311)).is_err());
        assert!(recording(binding, &opus(30, 312)).is_ok());
        assert!(recording(binding, &opus(30, 313)).is_err());
    }
}
