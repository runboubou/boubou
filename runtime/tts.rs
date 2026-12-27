//! Speech jobs produce mono 24 kHz PCM. Reference jobs never reuse decoder state.
pub(crate) mod native;
pub use native::{MAX_AUDIO_SECONDS, Reading};

use crate::{
    Runtime,
    models::catalog::{Model, Reference},
    voices::{Pinned, registry::Registered},
};
use anyhow::{Result, ensure};

impl Runtime {
    pub fn speak_private<'a>(
        &'a self,
        voice: &'a Registered,
        input: &str,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Reading<'a>> {
        let active = || {
            check()?;
            ensure!(voice.on(), "Voice access was withdrawn");
            Ok(())
        };
        let mut reading = self.reference_job(voice.binding, &voice.pinned, input, None, &active)?;
        reading.grant = Some(voice);
        Ok(reading)
    }

    /// Preview a saved voice locally under the editor's current authorization.
    #[cfg(unix)]
    pub fn speak_reference(
        &self,
        voice: &Pinned,
        input: &str,
        seed: Option<u64>,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Reading<'_>> {
        let binding = crate::voices::binding(voice.language.0)?;
        self.reference_job(binding, voice, input, seed, check)
    }

    fn reference_job(
        &self,
        binding: &'static Reference,
        voice: &Pinned,
        input: &str,
        seed: Option<u64>,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Reading<'_>> {
        ensure!(
            binding.reader == voice.reader
                && binding.languages().any(|code| code == voice.language.0)
                && !input.trim().is_empty()
                && input.chars().count() <= crate::models::MAX_INPUT_CHARS,
            crate::workers::InferenceError::InvalidInput
        );
        check()?;
        let (wav, words) = voice.reference()?;
        let mut request = serde_json::to_vec(&(input, voice.language.0, words, seed))?;
        request.push(0);
        request.extend(wav);
        let lease = self.ops.lease(Model::Reference(binding), check)?;
        Reading::begin(lease, &request, check)
    }
}
