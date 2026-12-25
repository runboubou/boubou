//! The separately installed, data-only action model shared by all modular hosts.

use serde::Deserialize;

#[derive(Deserialize)]
pub(super) struct Package {
    pub revision: String,
    pub files: Vec<File>,
}

#[derive(Deserialize)]
pub(super) struct File {
    pub path: String,
    pub size: u64,
    pub sha256: String,
}

pub(super) fn package() -> Package {
    serde_json::from_str(include_str!("../../packaging/qwen/decision-model.json"))
        .expect("invalid built-in decision model manifest")
}

pub(super) fn url(revision: &str, name: &str) -> String {
    format!("https://huggingface.co/runboubou/action-decider-149m/resolve/{revision}/{name}")
}
