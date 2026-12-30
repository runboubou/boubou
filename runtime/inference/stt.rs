//! Transcription for direct calls and Realtime.
use crate::{
    Runtime,
    models::catalog::{Bound, Model, Recognizer},
    protocol::onnx::ZIP_STATE,
    workers::{Executor, Job},
};
use anyhow::{Context, Result, ensure};

const TRANSCRIPT: usize = 256 * 1024;

impl Runtime {
    /// Recognize one mono, 16 kHz PCM16 recording.
    pub fn recognize(
        &self,
        binding: &Bound<Recognizer>,
        pcm: &[i16],
        language: Option<&str>,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<String> {
        Ok(self.recognize_language(binding, pcm, language, check)?.0)
    }

    /// Return a language code only when the selected decoder reports one.
    pub fn recognize_language(
        &self,
        binding: &Bound<Recognizer>,
        pcm: &[i16],
        language: Option<&str>,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<(String, Option<String>)> {
        self.executor.recognize(binding, pcm, language, check)
    }
}

impl Executor {
    pub(crate) fn recognize(
        &self,
        binding: &Bound<Recognizer>,
        pcm: &[i16],
        language: Option<&str>,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<(String, Option<String>)> {
        anyhow::ensure!(
            !pcm.is_empty() && pcm.len() <= crate::audio::MAX_SECONDS as usize * 16000,
            "Invalid recording length"
        );
        anyhow::ensure!(
            language.is_none_or(|code| binding.accepts_language(code)),
            "Unsupported transcription language"
        );
        if binding.incremental() {
            let (text, _) = self.advance(binding, pcm, &[], true, check)?;
            return Ok((text, None));
        }
        let mut input = Vec::with_capacity(4 + pcm.len() * 2);
        input.extend_from_slice(language.unwrap_or_default().as_bytes());
        input.push(0);
        input.extend(pcm.iter().flat_map(|s| s.to_le_bytes()));
        let mut job = Job::begin(
            self.lease(&Model::Recognition(binding.clone()), check)?,
            &input,
            check,
        )?;
        let mut text = vec![0; TRANSCRIPT];
        let Some(n) = job.next(&mut text, true, check)? else {
            return Ok((String::new(), None));
        };
        anyhow::ensure!(
            job.next(&mut [], true, check)?.is_none(),
            "Unexpected extra transcript"
        );
        let (code, transcript) = str::from_utf8(&text[..n])?
            .split_once('\0')
            .ok_or_else(|| anyhow::anyhow!("Malformed transcript"))?;
        anyhow::ensure!(
            code.is_empty() || binding.languages().any(|lang| lang == code),
            "Unexpected language"
        );
        Ok((
            transcript.to_owned(),
            (!code.is_empty()).then(|| code.to_owned()),
        ))
    }

    /// One optional step or the remainder of a recording. Only a final
    /// request can start a new worker or make room for the selected model.
    pub(crate) fn advance(
        &self,
        binding: &Bound<Recognizer>,
        pcm: &[i16],
        state: &[u8],
        last: bool,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<(String, Vec<u8>)> {
        let model = Model::Recognition(binding.clone());
        let lease = if last {
            self.lease(&model, check)?
        } else {
            self.preview_lease(&model, check)?
        };
        let mut input = Vec::with_capacity(5 + state.len() + pcm.len() * 2);
        input.push(u8::from(last));
        input.extend_from_slice(&u32::try_from(state.len())?.to_le_bytes());
        input.extend_from_slice(state);
        input.extend(pcm.iter().flat_map(|s| s.to_le_bytes()));
        let mut job = Job::begin(lease, &input, check)?;
        let mut reply = vec![0; TRANSCRIPT + if last { 0 } else { ZIP_STATE }];
        let n = job
            .next(&mut reply, false, check)?
            .context("Missing transcript")?;
        let mut parts = reply[..n].splitn(2, |&b| b == 0);
        let text = parts.next().unwrap();
        let next = parts.next().context("Malformed transcript")?;
        ensure!(
            text.len() < TRANSCRIPT && next.len() <= ZIP_STATE && next.is_empty() == last,
            "Invalid recognition state"
        );
        let text = str::from_utf8(text)?;
        ensure!(
            job.next(&mut [], true, check)?.is_none(),
            "Unexpected extra transcript"
        );
        Ok((text.to_owned(), next.to_vec()))
    }
}
