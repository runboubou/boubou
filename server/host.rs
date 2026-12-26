//! Supervise the fixed Linux service and its replacement runner.
use crate::progress::{self, Step};
use anyhow::{Result, ensure};
pub use boubou_runtime::models::install::*;
use boubou_runtime::workers::unix::Server;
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

pub fn serve_transcription(
    cache: &Path,
    offline: bool,
    options: &crate::http::Options,
    stopped: &std::sync::atomic::AtomicBool,
    front: &impl Front,
) -> Result<()> {
    use crate::http::{Beside, Door, Profile, Service};
    let (mut server, launch) = start_transcription(cache, offline, stopped)?;
    let service = |server: &Server| {
        let profile = Profile {
            id: POCKET_SPEECH_PROFILE,
            tools: false,
            decision_model: false,
            beside: Beside::ALL,
        };
        Ok(Service::Transcription(crate::http::Fixed::new(
            server, None, profile,
        )?))
    };
    let door = Door::open(options, cache, service(&server)?)?;
    front.announce(&door)?;
    keep_serving(
        &door,
        &mut server,
        stopped,
        Server::stop,
        launch,
        service,
        |server| door.wait(stopped, || server.check()),
    )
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
    if decision_model {
        ensure!(
            uses_packaged_llm(pipeline) && voices.public.is_some(),
            "The decision model needs the packaged language model and a public voice."
        );
    }
    let public_id = if pipeline.is_empty() { id } else { "custom" };
    let installed = prepare(id, voices, cache, offline)?;
    let dir = release_dir()?;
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
    // Prepared once. A replacement starts from the same files.
    let launch = || {
        let mut command = conversation(
            &installed,
            &dir,
            id,
            cache,
            voices,
            explicit_language,
            pipeline,
        )?;
        if hub {
            command.env("HF_HUB_OFFLINE", "0");
        }
        if let Some(dir) = &decision {
            command.env("BOUBOU_DECISION_MODEL", dir);
        }
        // A custom pipeline may fetch its model first.
        let patience = Duration::from_secs(if hub { 3600 } else { 300 });
        Server::launch(command, patience, stopped)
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
            beside: options.files.unwrap_or(crate::http::Beside::ALL),
        };
        let api = crate::http::Fixed::new(server, voices.public.clone(), profile)?;
        anyhow::Ok(crate::http::Service::Modular(api))
    };
    let door = crate::http::Door::open(options, cache, service(&server)?)?;
    front.announce(&door)?;
    keep_serving(
        &door,
        &mut server,
        stopped,
        Server::stop,
        launch,
        service,
        |server| front.wait(&door, stopped, &mut || server.check()),
    )
}

#[cfg(test)]
pub(crate) mod tests;
