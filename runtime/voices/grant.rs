//! A revocable voice grant. The inference process sees only a random identifier and the pinned files.
use super::Pinned;
use anyhow::Result;
use serde_json::json;
use std::{
    fs::File,
    io::Read,
    sync::atomic::{AtomicBool, Ordering},
};

pub struct Share {
    id: String,
    voice: Pinned,
    /// Set until the voice is withdrawn. A run shares it only once.
    on: AtomicBool,
    /// Whether the runner refused the voice while it was shared. It then never reads it again.
    refused: AtomicBool,
    /// What the runner needs to find and check the voice.
    pub(crate) runner: String,
}

impl Share {
    pub fn new(voice: &Pinned) -> Result<Self> {
        let mut random = [0; 4];
        File::open("/dev/urandom")?.read_exact(&mut random)?;
        let id = format!("shared-{}", crate::assets::hex(&random));
        Self::with_id(voice, id)
    }

    pub(super) fn with_id(voice: &Pinned, id: String) -> Result<Self> {
        let (code, title) = voice.language;
        let runner = json!({
            "id": id, "code": code, "language": title.to_lowercase(), "files": voice.files()?,
        });
        Ok(Self {
            runner: runner.to_string(),
            id,
            voice: voice.clone(),
            on: AtomicBool::new(true),
            refused: AtomicBool::new(false),
        })
    }

    pub fn on(&self) -> bool {
        self.on.load(Ordering::SeqCst)
    }

    pub fn id(&self) -> &str {
        &self.id
    }
    pub fn voice(&self) -> &Pinned {
        &self.voice
    }
    pub fn refuse(&self) {
        self.refused.store(true, Ordering::SeqCst);
    }
    pub fn refused(&self) -> bool {
        self.refused.load(Ordering::SeqCst)
    }
    pub fn revoke(&self) -> bool {
        self.on.swap(false, Ordering::SeqCst)
    }
}
