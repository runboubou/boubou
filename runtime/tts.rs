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

/// A checked recording borrowed for a single speech request.
pub struct Sample<'a> {
    binding: &'static Reference,
    wav: &'a [u8],
    words: &'a str,
    language: &'a str,
}

impl<'a> Sample<'a> {
    /// Report the field to correct before preparing any model files.
    pub fn new(
        binding: &'static Reference,
        wav: &'a [u8],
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
        check_recording(wav).map_err(|_| "file")?;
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
        request.extend_from_slice(sample.wav);
        let lease = self.ops.lease(Model::Reference(sample.binding), check)?;
        Reading::begin(lease, &request, check)
    }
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
