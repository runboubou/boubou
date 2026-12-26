//! Standalone local speech-to-text.
use crate::models::catalog::Model;
#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
use crate::{
    models::install,
    workers::unix::{PrivateApi, Server},
};
use anyhow::Result;

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
pub fn start_transcription(
    cache: &std::path::Path,
    offline: bool,
    stopped: &std::sync::atomic::AtomicBool,
) -> Result<(Server, impl Fn() -> Result<Server>)> {
    crate::check_cancel(stopped)?;
    let (installed, paths) = install::prepare_model(Model::Transcription, cache, offline)?;
    crate::check_cancel(stopped)?;
    let (entry, cache) = (install::entry(&install::release_dir()?)?, cache.to_owned());
    let launch = move || {
        let mut command = install::private_command(
            &installed,
            &entry,
            &cache,
            &paths,
            PrivateApi::Transcription,
        );
        install::reserve(&mut command, Model::Transcription, &cache)?;
        Server::start_transcription(command, std::time::Duration::from_secs(300), stopped)
    };
    Ok((launch()?, launch))
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
impl crate::Runtime {
    /// Recognize one mono, 16 kHz PCM16 recording.
    pub fn recognize(
        &self,
        binding: &'static crate::models::catalog::Recognizer,
        pcm: &[i16],
        language: Option<&str>,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<String> {
        self.ops.recognize(binding, pcm, language, check)
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
impl crate::local::Operations {
    pub(crate) fn recognize(
        &self,
        binding: &'static crate::models::catalog::Recognizer,
        pcm: &[i16],
        language: Option<&str>,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<String> {
        use crate::workers::native::{Job, whisper::MAX_AUDIO};
        anyhow::ensure!(
            !pcm.is_empty() && pcm.len() <= MAX_AUDIO,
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
            return Ok(String::new());
        };
        anyhow::ensure!(
            job.next(&mut [], true, check)?.is_none(),
            "Unexpected extra transcript"
        );
        text.truncate(n);
        Ok(String::from_utf8(text)?)
    }
}
