//! A language hint terminated by NUL, then mono 16 kHz PCM16 little endian.
use crate::worker::{self, Job};
use anyhow::{Context, Result, ensure};

const MAX_AUDIO: usize = 600 * 16000;

pub fn serve(
    ready: &[u8],
    mut recognize: impl FnMut(&[i16], Option<&str>, &Job) -> Result<(String, Option<&'static str>)>,
) -> Result<()> {
    worker::serve(ready, 4 + 2 * MAX_AUDIO, |request, job| {
        let mut parts = request.splitn(2, |&b| b == 0);
        let hint = str::from_utf8(parts.next().unwrap())?;
        let (samples, tail) = parts.next().context("Missing audio")?.as_chunks::<2>();
        ensure!(
            tail.is_empty() && !samples.is_empty() && samples.len() <= MAX_AUDIO,
            "Invalid PCM"
        );
        let pcm: Vec<_> = samples.iter().copied().map(i16::from_le_bytes).collect();
        let (text, language) = recognize(&pcm, (!hint.is_empty()).then_some(hint), job)?;
        if !text.is_empty() && !job.cancelled() {
            let mut output = language.unwrap_or_default().as_bytes().to_vec();
            output.push(0);
            output.extend(text.as_bytes());
            job.send(&output)?;
        }
        Ok(())
    })
}
