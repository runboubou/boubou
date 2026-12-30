//! Standalone model preparation and the request-driven service.
use crate::{interrupted, pin, run};
use anyhow::{Context, Result, anyhow, bail};
use boubou_runtime::{
    Runtime,
    models::{
        catalog::{self, Model, Unsupported},
        pin::{self as runtime_pin, Record},
    },
};
use boubou_server::http::{Apis, DEFAULT_PORT, Options};
use std::{fmt::Write, io, path::Path};

#[derive(clap::Args)]
pub struct Selection {
    /// Listed ID, short alias, @record.json, stored bd1. ID or Hugging Face source.
    #[arg(value_parser = parse_target)]
    model: String,
    /// Require this model's exact backend.
    #[arg(long)]
    backend: Option<String>,
    /// Select a voice or use Label=SOURCE with a base model.
    #[arg(long)]
    voice: Option<String>,
}

fn parse_target(value: &str) -> Result<String, String> {
    if let Some(path) = value.strip_prefix('@') {
        if path.is_empty() {
            return Err("provide a pin record path after @".into());
        }
        return Ok(value.to_string());
    }
    if runtime_pin::valid_id(value) || pin::is_hub_source(value) {
        return Ok(value.to_string());
    }
    let canonical = runtime_pin::alias(value);
    match builtin(canonical, None) {
        Ok(_) => Ok(value.to_string()),
        Err(Unsupported::Hardware(reason)) => Err(reason.into()),
        _ => Err("use a built-in name, hf.co/ source, @file or a stored bd1. ID".into()),
    }
}

pub fn builtin(id: &str, backend: Option<&str>) -> Result<Model, Unsupported> {
    let mut operation = None;
    let mut selected = None;
    for binding in Model::supported().filter(|m| m.id() == id) {
        if operation.is_some_and(|op| op != binding.operation()) {
            return Err(Unsupported::Model);
        }
        operation = Some(binding.operation());
        if backend.is_none_or(|b| b == binding.backend()) {
            selected.get_or_insert(binding);
        }
    }
    if operation.is_some() {
        return selected.ok_or(Unsupported::Backend);
    }
    // An unavailable generator is absent from discovery. Still report a missing device.
    catalog::generation(id, backend).map(Model::Generation)
}

impl Selection {
    fn local(
        &mut self,
        runtime: &Runtime,
        cache: &Path,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Option<Record>> {
        if let Some(name) = pin::hub_name(cache, &self.model, self.voice.as_deref())?
            && let Some(record) = pin::lookup(&name, cache, true)?
        {
            // The record already selects the voice. Repair by ID, without refreshing the name.
            self.model = record.id.clone();
            self.voice = None;
            return Ok(Some(record));
        }
        pin::local_record(runtime, cache, &self.model, check)
    }

    pub fn resolve(&self, record: Option<&Record>) -> Result<Model> {
        let backend = self.backend.as_deref();
        let voice = self.voice.as_deref();
        if let Some(record) = record {
            return record.model(backend, voice);
        }
        let model = builtin(runtime_pin::alias(&self.model), backend)
            .map_err(|_| anyhow!("Unsupported backend for this model."))?;
        match (model, voice) {
            (model, None) => Ok(model),
            (Model::Speech(s), voice) => s
                .with_voice(voice)
                .map(Model::Speech)
                .map_err(|_| anyhow!("Unsupported voice for this model and backend.")),
            _ => bail!("Only speech models have built-in voices."),
        }
    }

    fn pull_command(&self, cache: &Path) -> String {
        let mut command = format!(
            "boubou pull {}",
            pin::quote(runtime_pin::alias(&self.model))
        );
        if let Some(backend) = &self.backend {
            command.push_str(&pin::option("backend", backend));
        }
        if let Some(voice) = &self.voice {
            command.push_str(&pin::option("voice", voice));
        }
        if self.model.starts_with('@') || runtime_pin::valid_id(&self.model) {
            command.push_str(&pin::cache_option(cache));
        }
        command
    }
}

pub fn supported() -> impl Iterator<Item = Model> {
    let mut listed = std::collections::HashSet::new();
    Model::supported().filter(move |model| listed.insert(model.id().to_owned()))
}

#[derive(clap::Args)]
pub struct Serve {
    /// Offer only the listed operations (generation, speech, transcription, detection, realtime), separated by commas.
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
            "generation" => &mut apis.generation,
            "speech" => &mut apis.speech,
            "transcription" => &mut apis.transcription,
            "detection" => &mut apis.detection,
            "realtime" => &mut apis.realtime,
            _ => {
                return Err(
                    "list generation, speech, transcription, detection or realtime, separated by commas".into(),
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

pub fn chat_capability(model: &Model) -> Option<&'static str> {
    let Model::Generation(binding) = model else {
        return None;
    };
    Some(if binding.supports_tools() {
        "text and function calls"
    } else {
        "text only"
    })
}

pub fn pull(mut selection: Selection, cache: &Path, offline: bool) -> Result<()> {
    let runtime = Runtime::new(cache, offline);
    let check = run::interruptible()?;
    if !offline
        && let Some(name) = pin::hub_name(cache, &selection.model, selection.voice.as_deref())?
    {
        let record = pin::pull(&runtime, &name, selection.backend.as_deref(), &check)?;
        return run::stderr(format!("Verified files for {}.\n", record.id));
    }
    let record = selection.local(&runtime, cache, &check)?;
    let model = selection.resolve(record.as_ref())?;
    if record.is_some() {
        model.check_capacity()?;
    }
    runtime.prepare(&model, &check).map_err(|e| {
        if offline && runtime_pin::valid_id(&selection.model) {
            pin::repair(e, model.id(), cache)
        } else {
            e
        }
    })?;
    if record.is_some() {
        run::stderr(format!("Verified files for {}.\n", model.id()))
    } else {
        run::stderr(format!(
            "Verified files for {}. Run boubou serve --offline.\n",
            model.id()
        ))
    }
}

pub fn doctor(mut selection: Selection, cache: &Path) -> Result<()> {
    let runtime = Runtime::new(cache, true);
    let check = run::interruptible()?;
    let record = selection.local(&runtime, cache, &check)?;
    let model = selection.resolve(record.as_ref());
    let write = run::writer(io::stdout(), &check)?;
    let mut report = String::new();
    if let Some(record) = &record {
        let manifest = record.manifest()?;
        writeln!(
            report,
            "Model: {} · {}/{}",
            record.id,
            manifest.reader,
            manifest.variant.split(':').next().unwrap_or_default()
        )?;
        match &model {
            Ok(model) => writeln!(
                report,
                "Reader: {} · {}",
                model.operation(),
                model.backend()
            )?,
            Err(error) => writeln!(report, "Eligibility: ineligible ({error})")?,
        }
        writeln!(report, "Origins:")?;
        for (i, origin) in manifest.sources.iter().enumerate() {
            writeln!(report, "  [{i}] hf.co/{}@{}", origin.repo, origin.revision)?;
        }
        writeln!(report, "Assets:")?;
        for part in manifest.files {
            writeln!(
                report,
                "  {}: [{}] {} ({} bytes, sha256:{})",
                part.role, part.source, part.path, part.size, part.sha256
            )?;
        }
        let mut speakers = manifest.voices;
        if let Some(first) = speakers.first_mut() {
            first.push_str(" (default)");
            writeln!(report, "Speakers: {}", speakers.join(", "))?;
        } else {
            writeln!(report, "Speakers: none")?;
        }
    } else if let Ok(model) = &model {
        writeln!(
            report,
            "Model: {} · {} · {}",
            model.id(),
            model.operation(),
            model.backend()
        )?;
    }
    if let Some(chat) = model.as_ref().ok().and_then(chat_capability) {
        writeln!(report, "Chat: {chat}")?;
    }
    write(report.into_bytes())?;
    let model = model?;
    if let Err(error) = runtime.verify(&model, &check) {
        if record.is_none()
            || matches!(
                error.downcast_ref(),
                Some(boubou_runtime::InferenceError::MissingFiles)
            )
        {
            return Err(error).with_context(|| {
                format!(
                    "{} did not verify. Run `{}` while online to repair it",
                    model.id(),
                    selection.pull_command(cache)
                )
            });
        }
        return Err(error);
    }
    if record.is_some() {
        model.check_capacity()?;
        write(b"Eligibility: eligible\n".to_vec())?;
    }
    let summary = match model {
        Model::Speech(s) => format!("Files: verified for voice {}\n", s.voice()),
        _ => "Files: verified\n".into(),
    };
    write(summary.into_bytes())
}

#[test]
fn filters_name_each_operation_once() {
    let parse = |list| {
        operations(list).map(|a| {
            (
                a.speech,
                a.transcription,
                a.detection,
                a.realtime,
                a.generation,
            )
        })
    };
    assert_eq!(parse("speech"), Ok((true, false, false, false, false)));
    assert_eq!(
        parse("transcription"),
        Ok((false, true, false, false, false))
    );
    assert_eq!(parse("detection"), Ok((false, false, true, false, false)));
    assert_eq!(parse("realtime"), Ok((false, false, false, true, false)));
    assert_eq!(parse("generation"), Ok((false, false, false, false, true)));
    assert_eq!(
        parse("transcription,speech"),
        Ok((true, true, false, false, false))
    );
    assert_eq!(
        parse("speech,realtime,generation"),
        Ok((true, false, false, true, true))
    );
    for refused in [
        "",
        "chat",
        "realtime,detection,realtime",
        "speech,speech",
        "speech,,transcription",
        "speech, transcription",
        "Speech",
    ] {
        assert!(parse(refused).is_err(), "{refused}");
    }
}
