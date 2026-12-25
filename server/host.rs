//! Bind the selected operations and supervise service recovery.
mod chat;
use crate::progress::{self, Step};
use anyhow::{Result, ensure};
pub use boubou_runtime::models::install::*;
pub use chat::{Server, Session};
use serde_json::json;
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
/// Serves with `visits` until `stopped`. If the runner exits, ends what is left of it and starts
/// one replacement. If that fails, the service keeps answering that it is unavailable.
fn keep_serving(
    door: &crate::http::Door,
    server: &mut Server,
    stopped: &std::sync::atomic::AtomicBool,
    stop: impl Fn(&mut Server) -> Result<()>,
    launch: impl Fn() -> Result<Server>,
    service: impl Fn(&Server) -> Result<crate::http::Service>,
    mut visits: impl FnMut(&mut Server) -> Result<()>,
) -> Result<()> {
    loop {
        let Err(failed) = visits(server) else {
            return Ok(());
        };
        if crate::check_cancel(stopped).is_err() {
            return Ok(());
        }
        let Err(lost) = server.check() else {
            return Err(failed);
        };
        eprintln!("{lost} Starting it again.");
        let replaced = door.close_on_stop(stopped, || {
            // Two runners at once could need more memory than the computer has.
            stop(server)?;
            crate::check_cancel(stopped)?;
            let mut next = launch()?;
            door.replace(service(&next)?, stopped, || {
                crate::check_cancel(stopped)?;
                next.check()
            })?;
            anyhow::Ok(next)
        });
        match replaced {
            Ok(next) => {
                *server = next;
                eprintln!("The voice runner is ready again.");
            }
            Err(_) if crate::check_cancel(stopped).is_err() => return Ok(()),
            Err(error) => {
                eprintln!(
                    "{error:#}\nThe voice runner could not be replaced, so requests fail. Restart \
                     `boubou serve` to try again."
                );
                door.wait(stopped, || Ok(()))?;
                return Ok(());
            }
        }
    }
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
pub fn serve_speech_transcription(
    cache: &Path,
    offline: bool,
    options: &crate::http::Options,
    stopped: &std::sync::atomic::AtomicBool,
    front: &impl Front,
) -> Result<()> {
    let (mut pair, backend) = start_speech_transcription(cache, offline, stopped)?;
    let Pair {
        speech,
        transcription,
    } = &mut pair;
    let speech_api = chat::api(
        speech,
        Some(speech_catalog()),
        crate::http::Profile {
            id: POCKET_SPEECH_PROFILE,
            tools: false,
            decision_model: false,
            beside: crate::http::Beside::ALL,
        },
        false,
    )?;
    let transcription_api = chat::api(
        transcription,
        None,
        crate::http::Profile {
            id: match backend {
                crate::http::TranscriptionBackend::Whisper => WHISPER_PROFILE,
                crate::http::TranscriptionBackend::Parakeet => POCKET_SPEECH_PROFILE,
            },
            tools: false,
            decision_model: false,
            beside: crate::http::Beside::ALL,
        },
        false,
    )?;
    crate::check_cancel(stopped)?;
    speech.check()?;
    transcription.check()?;
    let door = crate::http::Door::open(
        options,
        cache,
        crate::http::Service::SpeechTranscription {
            speech: speech_api,
            transcription: transcription_api,
            backend,
        },
    )?;
    front.announce(&door)?;
    let result = door
        .wait(stopped, || {
            speech.check()?;
            transcription.check()
        })
        .map(|_| ());
    drop(door);
    crate::check_cancel(stopped)?;
    result
}

#[cfg(not(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
)))]
pub fn serve_speech_transcription(
    _cache: &Path,
    _offline: bool,
    _options: &crate::http::Options,
    _stopped: &std::sync::atomic::AtomicBool,
    _front: &impl Front,
) -> Result<()> {
    anyhow::bail!("--apis speech,transcription requires Apple Silicon or x86-64 Linux.")
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64"),
    test
))]
fn speech_catalog() -> String {
    json!({"voices": [{"id": "default", "name": "Alba", "languages": [{"code": "en", "title": "English"}]}]}).to_string()
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
pub fn serve_speech(
    cache: &Path,
    offline: bool,
    options: &crate::http::Options,
    stopped: &std::sync::atomic::AtomicBool,
    front: &impl Front,
) -> Result<()> {
    let mut server = start_speech(cache, offline, stopped)?;
    let api = chat::api(
        &server,
        Some(speech_catalog()),
        crate::http::Profile {
            id: POCKET_SPEECH_PROFILE,
            tools: false,
            decision_model: false,
            beside: crate::http::Beside::ALL,
        },
        false,
    )?;
    let door = crate::http::Door::open(options, cache, crate::http::Service::Speech(api))?;
    front.announce(&door)?;
    let result = door.wait(stopped, || server.check()).map(|_| ());
    drop(door);
    crate::check_cancel(stopped)?;
    result
}

#[cfg(not(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
)))]
pub fn serve_speech(
    _cache: &Path,
    _offline: bool,
    _options: &crate::http::Options,
    _stopped: &std::sync::atomic::AtomicBool,
    _front: &impl Front,
) -> Result<()> {
    anyhow::bail!("--apis speech requires Apple Silicon or x86-64 Linux.")
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
pub fn serve_transcription(
    cache: &Path,
    offline: bool,
    options: &crate::http::Options,
    stopped: &std::sync::atomic::AtomicBool,
    front: &impl Front,
) -> Result<()> {
    let (mut server, backend, launch) = start_transcription(cache, offline, stopped)?;
    let service = |server: &Server| {
        let profile = crate::http::Profile {
            id: match backend {
                crate::http::TranscriptionBackend::Whisper => WHISPER_PROFILE,
                crate::http::TranscriptionBackend::Parakeet => POCKET_SPEECH_PROFILE,
            },
            tools: false,
            decision_model: false,
            beside: crate::http::Beside::ALL,
        };
        let api = chat::api(server, None, profile, true)?;
        anyhow::Ok(crate::http::Service::Transcription(api, backend))
    };
    let door = crate::http::Door::open(options, cache, service(&server)?)?;
    front.announce(&door)?;
    let result = keep_serving(
        &door,
        &mut server,
        stopped,
        Server::stop,
        launch,
        service,
        |server| door.wait(stopped, || server.check()).map(drop),
    );
    drop(door);
    crate::check_cancel(stopped)?;
    result
}

#[cfg(not(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
)))]
pub fn serve_transcription(
    _cache: &Path,
    _offline: bool,
    _options: &crate::http::Options,
    _stopped: &std::sync::atomic::AtomicBool,
    _front: &impl Front,
) -> Result<()> {
    anyhow::bail!("--apis transcription requires Apple Silicon or x86-64 Linux.")
}

/// Someone at a terminal reads the warning and talks without action decisions. A service asked
/// for them has nobody to read it, so it does not start.
fn decision_package(package: Result<PathBuf>, required: bool) -> Result<Option<PathBuf>> {
    match package {
        Ok(dir) => Ok(Some(dir)),
        Err(error) if required => Err(error),
        Err(error) => {
            eprintln!("Action decisions unavailable: {error:#}");
            Ok(None)
        }
    }
}

/// A service's log shows one step to take before the runner's own last words.
fn startup_failed(id: &str, error: anyhow::Error) -> anyhow::Error {
    if error.is::<crate::Cancelled>() {
        return error;
    }
    error.context(format!(
        "The voice engine for {id} did not start. Fix the cause shown after this, then start the \
         service again"
    ))
}

/// Only the interactive CLI handles prompts on a terminal.
pub trait Front {
    fn announce(&self, door: &crate::http::Door) -> Result<()>;
    fn wait(
        &self,
        door: &crate::http::Door,
        stopped: &std::sync::atomic::AtomicBool,
        idle: &mut dyn FnMut() -> Result<()>,
    ) -> Result<()>;
}

#[allow(clippy::too_many_arguments)]
pub fn serve(
    id: &'static str,
    cache: &Path,
    offline: bool,
    options: &crate::http::Options,
    decision_model: bool,
    voices: &Voices,
    explicit_language: bool,
    pipeline: &[String],
    stopped: &std::sync::atomic::AtomicBool,
    front: &dyn Front,
) -> Result<()> {
    serve_with(
        id,
        cache,
        offline,
        options,
        decision_model,
        voices,
        explicit_language,
        pipeline,
        stopped,
        front,
        || Ok((prepare(id, voices, cache, offline)?, release_dir()?)),
    )
}

#[allow(clippy::too_many_arguments)]
fn serve_with(
    id: &'static str,
    cache: &Path,
    offline: bool,
    options: &crate::http::Options,
    decision_model: bool,
    voices: &Voices,
    explicit_language: bool,
    pipeline: &[String],
    stopped: &std::sync::atomic::AtomicBool,
    front: &dyn Front,
    prepare: impl FnOnce() -> Result<(PathBuf, PathBuf)>,
) -> Result<()> {
    if decision_model {
        ensure!(
            uses_packaged_llm(pipeline) && voices.public.is_some(),
            "The decision model needs the packaged language model and a public voice."
        );
    }
    let public_id = if pipeline.is_empty() { id } else { "custom" };
    let (installed, dir) = prepare()?;
    let entry = entry(&dir)?;
    // Pipeline options may name any model, so only they let the runner reach the Hub.
    let hub = !(offline || pipeline.is_empty());
    let headless = options.headless;
    let decision = if decision_model {
        let package = prepare_decision(cache, offline);
        progress::step(Step::Start);
        decision_package(package, headless)?
    } else {
        None
    };
    // Declared before the server, so it is deleted only after the last runner has stopped.
    let temporary = voices.share.as_ref().map(|_| crate::http::Temporary::new());
    let temporary = temporary.transpose()?;
    // Prepared once. A replacement starts from the same files.
    let command = || {
        let mut command = chat::Server::command(installed.join("bin/python3"));
        command
            .args(["-I", "-B"])
            .arg(&entry)
            .arg(id)
            .arg(cache.join("qwen"))
            .arg(dir.join("models.json"));
        // Later options replace earlier ones: the voice replaces the model's own speaker, and
        // pipeline options replace both.
        voices.configure(&mut command, id, cache, explicit_language, pipeline);
        command
            .env("HF_HUB_OFFLINE", if hub { "0" } else { "1" })
            .env_remove("BOUBOU_DECISION_MODEL");
        if let Some(dir) = &decision {
            command.env("BOUBOU_DECISION_MODEL", dir);
        }
        if let Some(temporary) = &temporary {
            command.env("TMPDIR", &temporary.0);
        }
        command
    };
    // A model that the Hub client fetches first can take long to arrive.
    let patience = Duration::from_secs(if hub { 3600 } else { 300 });

    let launch = || {
        let (server, _) = Server::start(command(), patience, false, stopped)?;
        Ok(server)
    };
    let mut server = launch().map_err(|error| {
        if headless {
            startup_failed(id, error)
        } else {
            error
        }
    })?;
    let service = |server: &Server| {
        let profile = crate::http::Profile {
            id: public_id,
            tools: uses_packaged_llm(pipeline),
            decision_model: decision.is_some(),
            beside: options.beside,
        };
        let mut api = chat::api(server, voices.public.clone(), profile, true)?;
        api.share = voices.share.clone();
        anyhow::Ok(crate::http::Service::Modular(api))
    };
    let door = crate::http::Door::open(options, cache, service(&server)?)?;
    front.announce(&door)?;
    keep_serving(
        &door,
        &mut server,
        stopped,
        |server| {
            let stopped = server.stop();
            if let Some(temporary) = &temporary {
                temporary.clear()?;
            }
            stopped
        },
        launch,
        service,
        |server| front.wait(&door, stopped, &mut || server.check()),
    )
}

#[cfg(test)]
mod tests;
