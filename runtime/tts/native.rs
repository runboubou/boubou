#[cfg(any(test, feature = "test-support"))]
use crate::workers::native::{
    frames::{END, FAILED, IDLE, header, parse},
    ready_reader as ready,
};
#[cfg(any(test, feature = "test-support"))]
use crate::workers::unix::Server;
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

// BF16 source and f32 weights overlap during loading. This also covers the
// decoder, the 50-token prompt and KV cache, socket and HTTP response buffers.
pub(crate) const PEAK: u64 = 1 << 30;

use crate::workers::InferenceError;

/// One reading owns one worker until reset. Dropping an unfinished reading
/// retires that worker, even if it is blocked in a decoder or socket write.
pub struct Reading<'a> {
    job: Job<'a>,
    frame: [u8; FRAME_BYTES],
    bytes: usize,
}

impl<'a> Reading<'a> {
    pub(crate) fn begin(
        lease: Lease<'a>,
        input: &str,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Self> {
        Ok(Self {
            job: Job::begin(lease, input.as_bytes(), check)?,
            frame: [0; FRAME_BYTES],
            bytes: 0,
        })
    }

    /// A borrowed frame of mono PCM16 LE at 24 kHz, or None after a clean end.
    pub fn next_pcm(&mut self, check: &dyn Fn() -> Result<()>) -> Result<Option<&[u8]>> {
        let Some(n) = self.job.next(&mut self.frame, self.bytes > 0, check)? else {
            return Ok(None);
        };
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
        self.ops.speak(binding, input, check)
    }
}

impl crate::local::Operations {
    pub(crate) fn speak(
        &self,
        binding: &'static crate::models::catalog::Speech,
        input: &str,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Reading<'_>> {
        ensure!(
            !input.trim().is_empty() && input.chars().count() <= crate::models::MAX_INPUT_CHARS,
            InferenceError::InvalidInput
        );
        Reading::begin(
            self.lease(crate::models::catalog::Model::Speech(binding), check)?,
            input,
            check,
        )
    }
}
