//! Standalone model preparation and the request-driven service.
use crate::interrupted;
use anyhow::{Context, Result, ensure};
use boubou_runtime::{Runtime, check_cancel, models::catalog::Model};
use boubou_server::http::{Apis, DEFAULT_PORT, Options};
use clap::builder::PossibleValuesParser;
use std::path::Path;

#[derive(clap::Args)]
pub struct Selection {
    #[arg(value_parser = PossibleValuesParser::new(supported().map(Model::id)))]
    model: String,
    /// Require this model's exact backend.
    #[arg(long)]
    backend: Option<String>,
    /// Prepare this model's named built-in voice.
    #[arg(long)]
    voice: Option<String>,
}

impl Selection {
    pub fn resolve(&self) -> Result<Model> {
        let model = Model::supported()
            .find(|m| {
                m.id() == self.model && self.backend.as_deref().is_none_or(|id| id == m.backend())
            })
            .context("Unsupported backend for this model.")?;
        match (&self.voice, model) {
            (None, _) => Ok(model),
            (Some(voice), Model::Speech(binding)) => binding
                .with_voice(Some(voice))
                .map(Model::Speech)
                .map_err(|_| anyhow::anyhow!("Unsupported voice for this model and backend.")),
            _ => anyhow::bail!("Only speech models have built-in voices."),
        }
    }
}

pub fn supported() -> impl Iterator<Item = Model> {
    let mut listed = std::collections::HashSet::new();
    Model::supported().filter(move |model| listed.insert(model.id()))
}

#[derive(clap::Args)]
pub struct Serve {
    /// Offer only the listed operations (speech, transcription, detection, realtime), separated by commas.
    #[arg(long, value_name = "LIST", value_parser = operations)]
    apis: Option<Apis>,
    /// Use cached assets only. Never download.
    #[arg(long)]
    pub offline: bool,
    /// The port to listen on.
    #[arg(long, default_value_t = DEFAULT_PORT)]
    port: u16,
    /// Require a Bearer token on every public API request, including local requests.
    #[arg(long)]
    require_key: bool,
    #[cfg(unix)]
    /// Use a self-signed certificate without contacting lan.runboubou.com.
    #[arg(long)]
    self_signed: bool,
    /// Serve unattended with stdin closed. Required with --lan.
    #[arg(long)]
    pub headless: bool,
    #[cfg(unix)]
    /// With --headless, also listen on this computer's private network address. Apps there need
    /// the key over HTTPS or WSS.
    #[arg(long, requires = "headless")]
    lan: bool,
}

fn operations(list: &str) -> Result<Apis, String> {
    let mut apis = Apis::default();
    for name in list.split(',') {
        let named = match name {
            "speech" => &mut apis.speech,
            "transcription" => &mut apis.transcription,
            "detection" => &mut apis.detection,
            "realtime" => &mut apis.realtime,
            _ => {
                return Err(
                    "list speech, transcription, detection or realtime, separated by commas".into(),
                );
            }
        };
        if std::mem::replace(named, true) {
            return Err(format!("{name} is listed twice"));
        }
    }
    Ok(apis)
}

impl Serve {
    pub fn run(self, cache: &Path) -> Result<()> {
        let options = Options {
            port: self.port,
            require_key: self.require_key,
            apis: self.apis,
            #[cfg(unix)]
            lan: self.lan,
            #[cfg(unix)]
            self_signed: self.self_signed || self.offline,
        };
        let stopped = interrupted()?;
        match boubou_server::local::serve(cache, self.offline, &options, &stopped) {
            Err(error) if error.is::<boubou_runtime::Cancelled>() => Ok(()),
            result => result,
        }
    }
}

pub fn pull(selection: Selection, cache: &Path, offline: bool) -> Result<()> {
    let model = selection.resolve()?;
    let stopped = interrupted()?;
    Runtime::new(cache, offline).prepare(model, &|| check_cancel(&stopped))?;
    eprintln!(
        "Verified files for {}. Run boubou serve --offline.",
        model.id()
    );
    Ok(())
}

pub fn doctor(selection: Selection, cache: &Path) -> Result<()> {
    let model = selection.resolve()?;
    let id = model.id();
    println!("Model: {id} · {} · {}", model.operation(), model.backend());
    let mut pull = format!("boubou pull {id}");
    if let Some(backend) = selection.backend {
        pull.push_str(&format!(" --backend {backend}"));
    }
    if let Some(voice) = selection.voice {
        if voice.contains(char::is_whitespace) {
            pull.push_str(&format!(" --voice \"{voice}\""));
        } else {
            pull.push_str(&format!(" --voice {voice}"));
        }
    }
    let runtime = Runtime::new(cache, true);
    // Preparing a missing file would create the cache only to hold its lock.
    ensure!(
        runtime.installed(model),
        "{id} is missing or incomplete. Run `{pull}` while online."
    );
    let stopped = interrupted()?;
    runtime
        .prepare(model, &|| check_cancel(&stopped))
        .with_context(|| format!("{id} did not verify. Run `{pull}` while online to repair it"))?;
    println!("Files: verified");
    Ok(())
}

#[test]
fn filters_name_each_operation_once() {
    let parse =
        |list| operations(list).map(|a| (a.speech, a.transcription, a.detection, a.realtime));
    assert_eq!(parse("speech"), Ok((true, false, false, false)));
    assert_eq!(parse("transcription"), Ok((false, true, false, false)));
    assert_eq!(parse("detection"), Ok((false, false, true, false)));
    assert_eq!(parse("realtime"), Ok((false, false, false, true)));
    assert_eq!(
        parse("transcription,speech"),
        Ok((true, true, false, false))
    );
    assert_eq!(parse("speech,realtime"), Ok((true, false, false, true)));
    for refused in [
        "",
        "generation",
        "realtime,detection,realtime",
        "speech,speech",
        "speech,,transcription",
        "speech, transcription",
        "Speech",
    ] {
        assert!(parse(refused).is_err(), "{refused}");
    }
}
