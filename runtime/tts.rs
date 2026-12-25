//! Standalone local text-to-speech: Pocket TTS and the private voice cloner.
use crate::{
    models::{
        catalog::{CLONER, Model},
        install,
    },
    voices::Share,
    workers::unix::{PrivateApi, Server},
};
use anyhow::Result;
use std::{path::Path, sync::atomic::AtomicBool, time::Duration};

pub fn start_speech(cache: &Path, offline: bool, stopped: &AtomicBool) -> Result<Server> {
    crate::check_cancel(stopped)?;
    let (installed, paths) = install::prepare_model(Model::Speech, cache, offline)?;
    crate::check_cancel(stopped)?;
    let entry = install::speech_entry(&install::release_dir()?)?;
    let mut command =
        install::private_command(&installed, &entry, cache, &paths, PrivateApi::Speech);
    install::reserve(&mut command, Model::Speech, cache)?;
    Server::start_speech(command, Duration::from_secs(300), stopped)
}

pub fn start_clone(
    cache: &Path,
    offline: bool,
    share: &Share,
    stopped: &AtomicBool,
) -> Result<Server> {
    crate::check_cancel(stopped)?;
    anyhow::ensure!(
        cfg!(all(target_os = "macos", target_arch = "aarch64")),
        "Voice registration requires Apple Silicon."
    );
    anyhow::ensure!(share.on(), "Voice access was withdrawn.");
    let (installed, _) = install::prepare_model(Model::PrivateVoice, cache, offline)?;
    crate::check_cancel(stopped)?;
    anyhow::ensure!(share.on(), "Voice access was withdrawn.");
    let dir = install::release_dir()?;
    let mut command = install::interpreter(&installed);
    command
        .arg(install::entry(&dir)?)
        .arg("serve-clone")
        .arg(cache.join("qwen"))
        .arg(dir.join("models.json"))
        .env("BOUBOU_CLONER", CLONER)
        .env("BOUBOU_SHARED_VOICE", &share.runner)
        .env("HF_HUB_OFFLINE", "1")
        .env_remove("BOUBOU_LINK_KEY")
        .env_remove("BOUBOU_DECISION_MODEL");
    install::reserve(&mut command, Model::PrivateVoice, cache)?;
    Server::start_speech(command, Duration::from_secs(300), stopped)
}
