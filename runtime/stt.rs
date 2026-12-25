//! Standalone local speech-to-text.
use crate::{
    models::{catalog::Model, install},
    voices::selection::allow_language_hint,
    workers::unix::{PrivateApi, Server},
};
use anyhow::Result;
use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::AtomicBool,
    time::Duration,
};

#[derive(Clone, Copy)]
pub enum TranscriptionBackend {
    Whisper,
    Parakeet,
}

/// The recognizer this computer prepares. An unsupported host fails preparation.
pub(crate) const BACKEND: TranscriptionBackend = if cfg!(target_os = "macos") {
    TranscriptionBackend::Whisper
} else {
    TranscriptionBackend::Parakeet
};

pub(crate) fn transcription_command(
    installed: &Path,
    entry: &Path,
    cache: &Path,
    paths: &[PathBuf],
    backend: TranscriptionBackend,
) -> Command {
    let api = PrivateApi::Transcription;
    let mut command = install::private_command(installed, entry, cache, paths, api);
    let whisper = matches!(backend, TranscriptionBackend::Whisper);
    allow_language_hint(&mut command, whisper);
    command
}

pub fn start_transcription(
    cache: &Path,
    offline: bool,
    stopped: &AtomicBool,
) -> Result<(Server, TranscriptionBackend, impl Fn() -> Result<Server>)> {
    crate::check_cancel(stopped)?;
    let (installed, paths) = install::prepare_model(Model::Transcription, cache, offline)?;
    crate::check_cancel(stopped)?;
    let (entry, cache) = (install::entry(&install::release_dir()?)?, cache.to_owned());
    // Prepared once. A replacement starts from the same files.
    let launch = move || {
        let mut command = transcription_command(&installed, &entry, &cache, &paths, BACKEND);
        install::reserve(&mut command, Model::Transcription, &cache)?;
        Server::start_transcription(command, Duration::from_secs(300), stopped)
    };
    Ok((launch()?, BACKEND, launch))
}
