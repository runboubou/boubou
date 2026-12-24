//! One private voice that the person at the terminal shares for this run. Apps get a random ID and
//! its language. Where the voice is and what it is called stay on this computer.

use crate::library::Pinned;
use anyhow::Result;
use serde_json::{Value, json};
use std::{fs::File, io::Read};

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
