//! Standalone local speech-to-text.
use crate::models::catalog::Model;
use anyhow::Result;

impl crate::Runtime {
    /// Recognize one mono, 16 kHz PCM16 recording.
    pub fn recognize(
        &self,
        binding: &'static crate::models::catalog::Recognizer,
        pcm: &[i16],
        language: Option<&str>,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<String> {
        Ok(self.recognize_language(binding, pcm, language, check)?.0)
    }

    /// Return a language code only when the selected decoder reports one.
    pub fn recognize_language(
        &self,
        binding: &'static crate::models::catalog::Recognizer,
        pcm: &[i16],
        language: Option<&str>,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<(String, Option<String>)> {
        self.ops.recognize(binding, pcm, language, check)
    }
}

impl crate::local::Operations {
    pub(crate) fn recognize(
        &self,
        binding: &'static crate::models::catalog::Recognizer,
        pcm: &[i16],
        language: Option<&str>,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<(String, Option<String>)> {
        use crate::workers::native::Job;
        anyhow::ensure!(
            !pcm.is_empty() && pcm.len() <= crate::audio::MAX_SECONDS as usize * 16000,
            "Invalid recording length"
        );
        anyhow::ensure!(
            language.is_none_or(|code| binding.accepts_language(code)),
            "Unsupported transcription language"
        );
        let mut input = Vec::with_capacity(4 + pcm.len() * 2);
        input.extend_from_slice(language.unwrap_or_default().as_bytes());
        input.push(0);
        input.extend(pcm.iter().flat_map(|s| s.to_le_bytes()));
        let mut job = Job::begin(
            self.lease(Model::Recognition(binding), check)?,
            &input,
            check,
        )?;
        let mut text = vec![0; 256 * 1024];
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
}
