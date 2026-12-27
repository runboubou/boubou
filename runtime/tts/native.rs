#[cfg(any(test, feature = "test-support"))]
use crate::workers::Server;
#[cfg(any(test, feature = "test-support"))]
use crate::workers::native::{
    frames::{END, FAILED, IDLE, header, parse},
    ready_reader as ready,
};
use crate::workers::{native::Job, pool::Lease};
use anyhow::{Result, ensure};
#[cfg(any(test, feature = "test-support"))]
use std::io::{Read, Write};
#[cfg(test)]
use std::time::{Duration, Instant};

#[path = "../../engines/pocket/protocol.rs"]
pub(crate) mod protocol;
#[cfg(any(test, feature = "test-support"))]
use protocol::READY;
use protocol::{FRAME_BYTES, MAX_TEXT_BYTES};

const _: () = assert!(crate::models::MAX_INPUT_CHARS * 4 <= MAX_TEXT_BYTES);
pub const MAX_AUDIO_SECONDS: usize = 600;

use crate::workers::InferenceError;

/// Dropping an unfinished reading cancels the job. Only a clean reset can
/// return a stock reader to the pool.
pub struct Reading<'a> {
    job: Job<'a>,
    frame: [u8; FRAME_BYTES],
    bytes: usize,
    pub(super) grant: Option<&'a crate::voices::registry::Registered>,
}

impl Drop for Reading<'_> {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl<'a> Reading<'a> {
    fn cancel(&mut self) {
        if self.grant.is_some() {
            self.job.retire();
        } else {
            self.job.cancel(&mut self.frame);
        }
    }

    pub(crate) fn begin(
        lease: Lease<'a>,
        input: &[u8],
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Self> {
        Ok(Self {
            job: Job::begin(lease, input, check)?,
            frame: [0; FRAME_BYTES],
            bytes: 0,
            grant: None,
        })
    }

    /// A borrowed frame of mono PCM16 LE at 24 kHz, or None after a clean end.
    pub fn next_pcm(&mut self, check: &dyn Fn() -> Result<()>) -> Result<Option<&[u8]>> {
        let check = &|| {
            check()?;
            anyhow::ensure!(
                self.grant.is_none_or(|voice| voice.on()),
                "Voice access was withdrawn"
            );
            Ok(())
        };
        let Some(n) = self.job.next(&mut self.frame, self.bytes > 0, check)? else {
            return Ok(None);
        };
        if let Err(error) = check() {
            self.cancel();
            return Err(error);
        }
        self.bytes += n;
        if n % 2 != 0 || self.bytes > MAX_AUDIO_SECONDS * 24000 * 2 {
            self.job.retire();
            anyhow::bail!(InferenceError::Failed);
        }
        Ok(Some(&self.frame[..n]))
    }
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) mod fixture;
#[cfg(test)]
mod tests;

impl crate::Runtime {
    pub fn speak(
        &self,
        binding: &'static crate::models::catalog::Speech,
        input: &str,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Reading<'_>> {
        self.speak_language(binding, input, None, check)
    }

    pub fn speak_language(
        &self,
        binding: &'static crate::models::catalog::Speech,
        input: &str,
        language: Option<&str>,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Reading<'_>> {
        self.ops.speak(binding, input, language, check)
    }
}

impl crate::local::Operations {
    pub(crate) fn speak(
        &self,
        binding: &'static crate::models::catalog::Speech,
        input: &str,
        language: Option<&str>,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Reading<'_>> {
        ensure!(
            !input.trim().is_empty() && input.chars().count() <= crate::models::MAX_INPUT_CHARS,
            InferenceError::InvalidInput
        );
        ensure!(
            language.is_none_or(|lang| binding.languages().any(|item| item == lang)),
            InferenceError::InvalidInput
        );
        use crate::models::catalog::{Model, Synth};
        let framed;
        let data = match binding.reader {
            Synth::Pocket(_) | Synth::Phonon => input.as_bytes(),
            Synth::Qwen => {
                // Omitted language preserves the selected speaker's dialect.
                framed = format!("{}:{}\0{input}", binding.voice, language.unwrap_or("auto"));
                framed.as_bytes()
            }
            _ => {
                let language = language.unwrap_or_else(|| binding.languages().next().unwrap());
                framed = format!("{language}\0{input}");
                framed.as_bytes()
            }
        };
        Reading::begin(
            self.lease(Model::Speech(binding.worker_binding()), check)?,
            data,
            check,
        )
    }
}
