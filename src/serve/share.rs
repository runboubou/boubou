//! One private voice that the person at the terminal shares for this run. Apps get a random ID and
//! its language. Where the voice is and what it is called stay on this computer.

use crate::library::Pinned;
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::{
    fs::{self, DirBuilder, File},
    io::Read,
    os::unix::fs::DirBuilderExt,
    path::PathBuf,
};

pub struct Share {
    id: String,
    /// Its language as the voice list gives it, and what reads it.
    language: (&'static str, &'static str),
    reader: &'static str,
    /// What the runner needs to find and check the voice.
    pub(crate) runner: String,
}

impl Share {
    pub(crate) fn new(voice: &Pinned) -> Result<Self> {
        let mut random = [0; 4];
        File::open("/dev/urandom")?.read_exact(&mut random)?;
        let id = format!("shared-{}", crate::assets::hex(&random));
        let (code, title) = voice.language;
        let runner = json!({
            "id": id, "code": code, "language": title.to_lowercase(), "files": voice.files()?,
        });
        Ok(Self {
            runner: runner.to_string(),
            id,
            language: voice.language,
            reader: voice.reader_name(),
        })
    }

    /// The voice list `public` with this voice at its end.
    pub(super) fn listed(&self, public: &str) -> String {
        let (code, title) = self.language;
        let mut list: Value = serde_json::from_str(public).expect("generated voice catalog");
        let voices = list["voices"].as_array_mut().expect("a list of voices");
        voices.push(json!({
            "id": self.id, "name": "Shared voice", "languages": [{"code": code, "title": title}],
        }));
        list.to_string()
    }

    /// What the person at the terminal reads once Boubou is ready.
    pub(super) fn ready(&self) -> [String; 2] {
        [
            format!(
                "Sharing a private voice as {} ({}, read by {}).",
                self.id, self.language.1, self.reader
            ),
            "Anyone with the key can have it read any text. Stopping boubou serve ends this."
                .into(),
        ]
    }
}

/// The temporary folder of the runners that read a shared voice. A runner that crashes or is killed
/// cannot delete its copy of the recording, so Boubou does.
pub(crate) struct Temporary(pub(crate) PathBuf);

impl Temporary {
    pub(crate) fn new() -> Result<Self> {
        let mut random = [0; 16];
        File::open("/dev/urandom")?.read_exact(&mut random)?;
        let name = format!("boubou-shared-{}", crate::assets::hex(&random));
        let folder = Self(std::env::temp_dir().join(name));
        folder.create()?;
        Ok(folder)
    }

    fn create(&self) -> Result<()> {
        let made = DirBuilder::new().mode(0o700).create(&self.0);
        made.context("Cannot create a temporary folder for the shared voice")
    }

    /// Deletes what a stopped runner left, for the next one.
    pub(crate) fn clear(&self) -> Result<()> {
        fs::remove_dir_all(&self.0)
            .context("Cannot delete the temporary folder of the shared voice")?;
        self.create()
    }
}

impl Drop for Temporary {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.0) {
            eprintln!("Cannot delete the temporary folder of the shared voice: {error}\r");
        }
    }
}
