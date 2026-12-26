//! Models and the local service on Apple silicon. Each request names the model it uses, so the
//! service loads none at start.

use crate::{
    listener::Listen,
    serve::Beside,
    unix::{interrupted, stopped_cleanly},
};
use anyhow::{Context, Result, ensure};
use boubou_runtime::{Runtime, check_cancel};
use std::path::Path;

pub use boubou_runtime::models::catalog::Model;

/// Private voices have their own runner, which `clone` and voice registration prepare.
pub fn supported() -> impl Iterator<Item = Model> {
    let mut listed = std::collections::HashSet::new();
    Model::supported()
        .filter(move |model| *model != Model::PrivateVoice && listed.insert(model.id()))
}

#[derive(clap::Args)]
pub struct Serve {
    /// Limit the service to speech, transcription or both, separated by commas.
    #[arg(long, value_name = "LIST", value_parser = file_operations)]
    apis: Option<Beside>,
    /// Use cached assets only. Never download.
    #[arg(long)]
    pub offline: bool,
    #[command(flatten)]
    pub listen: Listen,
}

fn file_operations(list: &str) -> Result<Beside, String> {
    let mut files = Beside {
        speech: false,
        transcription: false,
    };
    for name in list.split(',') {
        let named = match name {
            "speech" => &mut files.speech,
            "transcription" => &mut files.transcription,
            _ => {
                return Err(
                    "list speech, transcription or both, as in speech,transcription".into(),
                );
            }
        };
        if std::mem::replace(named, true) {
            return Err(format!("{name} is listed twice"));
        }
    }
    Ok(files)
}

impl Serve {
    pub fn run(self, cache: &Path) -> Result<()> {
        let options = self.listen.options(self.offline, self.apis);
        let stopped = interrupted()?;
        stopped_cleanly(boubou_server::local::serve(
            cache,
            self.offline,
            &options,
            &stopped,
        ))
    }
}

pub fn pull(model: Model, cache: &Path, offline: bool) -> Result<()> {
    let stopped = interrupted()?;
    Runtime::new(cache, offline).prepare(model, &|| check_cancel(&stopped))?;
    eprintln!(
        "Verified files for {}. Run boubou serve --offline.",
        model.id()
    );
    Ok(())
}

pub fn doctor(model: Model, cache: &Path) -> Result<()> {
    let id = model.id();
    println!("Model: {id} · {}", model.operation());
    let runtime = Runtime::new(cache, true);
    // Preparing a missing file would create the cache only to hold its lock.
    ensure!(
        runtime.state(model).0,
        "{id} is missing or incomplete. Run `boubou pull {id}` while online."
    );
    let stopped = interrupted()?;
    runtime
        .prepare(model, &|| check_cancel(&stopped))
        .with_context(|| {
            format!("{id} did not verify. Run `boubou pull {id}` while online to repair it")
        })?;
    println!("Files: verified");
    Ok(())
}

#[test]
fn file_filters_name_each_operation_once() {
    let parse = |list| file_operations(list).map(|files| (files.speech, files.transcription));
    assert_eq!(parse("speech"), Ok((true, false)));
    assert_eq!(parse("transcription"), Ok((false, true)));
    for both in ["speech,transcription", "transcription,speech"] {
        assert_eq!(parse(both), Ok((true, true)));
    }
    for refused in [
        "",
        "realtime",
        "speech,realtime",
        "speech,speech",
        "speech,,transcription",
        "speech, transcription",
        "Speech",
    ] {
        assert!(parse(refused).is_err(), "{refused}");
    }
}
