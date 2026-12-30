//! Resolve a public Hub selection before Runtime downloads and inspects the model.
use super::{Manifest, Origin, Part, Record, valid_path, valid_repo, valid_revision};
use crate::models::{
    cache::{self, records},
    catalog::{self, Model},
};
use anyhow::{Context, Result, ensure};
use reqwest::{StatusCode, blocking::Client, redirect};
use source::{Get, Repo, Source};
use std::{
    collections::{HashMap, HashSet},
    io::Read,
    path::{Path, PathBuf},
    time::Duration,
};

mod export;
mod source;

/// A Hub request or a concrete answer offered by the picker.
#[derive(Debug)]
pub struct Choice {
    pub source: String,
    /// Values for `--voice`, in order.
    pub voices: Vec<String>,
}

/// A single Hub request and its local selection at the start of this command.
pub struct Local {
    request: Choice,
    root: PathBuf,
    key: String,
    previous: Option<Vec<u8>>,
}

impl Local {
    pub fn open(cache: &Path, request: Choice) -> Result<Self> {
        let root = cache::root(cache);
        let key = request.key()?;
        let previous = records::target(&root, &key)?;
        Ok(Self {
            request,
            root,
            key,
            previous,
        })
    }

    pub fn request(&self) -> &Choice {
        &self.request
    }

    pub fn saved(&self) -> Result<Option<Record>> {
        let Some(bytes) = &self.previous else {
            return Ok(None);
        };
        let record = records::named(&self.root, &self.key, bytes)?;
        self.request.validate(&record.manifest()?)?;
        Ok(Some(record))
    }

    /// Publish only after Runtime has verified and stored the record.
    pub fn remember(&self, id: &str, check: &dyn Fn() -> Result<()>) -> Result<()> {
        records::remember(&self.root, &self.key, self.previous.as_deref(), id, check)
    }
}

/// The request needs a correction. Network failures and malformed Hub data are other errors.
#[derive(Debug)]
pub struct Invalid(String);

impl std::fmt::Display for Invalid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Invalid {}

/// The `general.file_type` that a conventional GGUF filename promises. A vendor mix
/// such as `UD-Q4_K_M` or `Q4_K_L` promises none.
pub(super) fn gguf_quant(path: &str) -> Option<u32> {
    let (_, label) = export::split_gguf(path)?;
    export::file_type(label)
}

type Choose<'a> = dyn FnMut(&[Choice]) -> Result<usize> + 'a;

/// Input and resource limits for a Hub selection. Some readers need the
/// verified weights before they have an identity or can open a session.
pub struct Candidate {
    manifest: Manifest,
    preview: Model,
    // Only small Git-backed GGUF weights lack a SHA-256 in the listing.
    git: Option<String>,
}

impl Candidate {
    pub(crate) fn new(
        manifest: Manifest,
        git: Option<String>,
        backend: Option<&str>,
    ) -> Result<Self> {
        let preview = if manifest.reader == "gguf" {
            if git.is_none() {
                manifest.validate("generation", super::GGUF)?;
            }
            let binding = catalog::gguf(backend, manifest.files[0].size, None)?;
            super::require_isolation(binding.cuda)?;
            Model::Generation(binding)
        } else {
            manifest.binding(backend)?
        };
        Ok(Self {
            manifest,
            preview,
            git,
        })
    }

    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    /// Use the prepared record for identity and inference.
    pub fn preview(&self) -> &Model {
        &self.preview
    }

    pub(crate) fn weights(
        &self,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<(Manifest, Option<Vec<u8>>)> {
        let mut manifest = self.manifest.clone();
        let bytes = if let Some(id) = &self.git {
            let bytes = manifest.files[0].read_git(&manifest.sources[0], id, &client(check)?)?;
            check()?;
            manifest.validate("generation", super::GGUF)?;
            Some(bytes)
        } else {
            None
        };
        Ok((manifest, bytes))
    }
}

/// Offer choices on ambiguity. The caller owns their display, quoting and all terminal I/O.
pub fn resolve(
    source: &str,
    voices: &[String],
    backend: Option<&str>,
    choose: &mut Choose<'_>,
    check: &dyn Fn() -> Result<()>,
) -> Result<Candidate> {
    let (manifest, git) = select(source, voices, choose, &client(check)?)?;
    check()?;
    Candidate::new(manifest, git, backend)
}

fn client(check: &dyn Fn() -> Result<()>) -> Result<impl Fn(&str, u64) -> Result<Vec<u8>> + '_> {
    check()?;
    let client = Client::builder()
        .redirect(redirect::Policy::none())
        .timeout(Duration::from_secs(30))
        .build()?;
    Ok(move |path: &str, limit: u64| {
        check()?;
        let request = client.get(format!("https://huggingface.co/{path}"));
        crate::models::cache::abandonable(
            move || {
                let response = request.send().map_err(reqwest::Error::without_url)?;
                ensure!(
                    response.status() == StatusCode::OK,
                    "Hugging Face returned HTTP {}.",
                    response.status()
                );
                let mut body = Vec::new();
                response.take(limit + 1).read_to_end(&mut body)?;
                ensure!(
                    body.len() as u64 <= limit,
                    "Oversized Hugging Face response."
                );
                Ok(body)
            },
            check,
        )
    })
}

fn speakers(voices: &[String]) -> Result<Vec<(&str, &str)>> {
    let mut labels = HashSet::new();
    let mut speakers = Vec::new();
    for entry in voices {
        let (label, id) = entry.split_once('=').unwrap_or((entry, entry));
        ensure!(
            super::valid_label(label) && labels.insert(label),
            Invalid("Use distinct, nonempty voice labels without control characters.".into())
        );
        ensure!(
            !id.trim().is_empty() && !id.starts_with("http://"),
            Invalid("Use --voice with a speaker name or Label=hf.co/owner/repo/file.".into())
        );
        speakers.push((label, id));
    }
    Ok(speakers)
}

fn select(
    source: &str,
    voices: &[String],
    choose: &mut Choose<'_>,
    get: &Get<'_>,
) -> Result<(Manifest, Option<String>)> {
    let speakers = speakers(voices)?;
    let mut git = None;
    let mut manifest = if source == "phonon:31m-en" {
        super::phonon()
    } else {
        let source = Source::parse(source)?;
        let repo = source.open(get)?;
        let mut export = export::select(&repo, &source, &speakers, choose)?;
        let mut labels = Vec::new();
        if export.reader == "kokoro" {
            let selected = kokoro(&repo, &export.files[0].1, &speakers, choose)?;
            for (label, path) in selected {
                labels.push(label);
                export.files.push(("voice", path));
            }
        }
        let files = if export.reader == "gguf" {
            let (role, path) = &export.files[0];
            let (part, id) = repo.metadata(0, role, path)?;
            git = id.map(str::to_owned);
            vec![part]
        } else {
            export
                .files
                .iter()
                .map(|(role, path)| repo.part(0, role, path, get))
                .collect::<Result<_>>()?
        };
        Manifest {
            reader: export.reader.into(),
            variant: export.variant.into(),
            sources: vec![repo.origin],
            files,
            voices: labels,
        }
    };
    if manifest.reader == "phonon" {
        phonon_voices(&mut manifest, &speakers, get)?;
    }
    let mut files = HashSet::new();
    ensure!(
        manifest
            .files
            .iter()
            .all(|f| files.insert((f.source, &f.path))),
        Invalid("Select each voice only once.".into())
    );
    Ok((manifest, git))
}

fn kokoro(
    repo: &Repo,
    graph: &str,
    voices: &[(&str, &str)],
    choose: &mut Choose<'_>,
) -> Result<Vec<(String, String)>> {
    let root = graph
        .rsplit_once("onnx/")
        .context("Invalid Kokoro graph path.")?
        .0;
    let speakers: Vec<_> = repo.kokoro_voices(root).collect();
    if voices.is_empty() {
        let index = if speakers.len() == 1 {
            0
        } else {
            let choices: Vec<_> = speakers
                .iter()
                .map(|(id, _)| Choice {
                    source: repo.source(graph),
                    voices: vec![id.to_string()],
                })
                .collect();
            choose(&choices)?
        };
        let (id, path) = *speakers.get(index).context("Invalid voice choice.")?;
        return Ok(vec![(id.to_owned(), path.to_owned())]);
    }
    voices
        .iter()
        .map(|&(label, id)| {
            let (_, path) = speakers
                .iter()
                .find(|(name, _)| *name == id)
                .context("Use --voice with an English Kokoro voice from this export.")?;
            Ok((label.to_owned(), path.to_string()))
        })
        .collect()
}

const PHONON_VOICE: &str = "Use --voice LABEL=hf.co/owner/repo/voices/ID.safetensors with Phonon.";

fn voice_source(label: &str, name: &str) -> Result<Source> {
    ensure!(label != name, Invalid(PHONON_VOICE.into()));
    let source = Source::parse(name)?;
    ensure!(
        source.path.starts_with("voices/")
            && source.path.ends_with(".safetensors")
            && source.matches(&source.path),
        Invalid(PHONON_VOICE.into())
    );
    Ok(source)
}

fn phonon_voices(manifest: &mut Manifest, voices: &[(&str, &str)], get: &Get<'_>) -> Result<()> {
    let mut sources = Vec::new();
    for &(label, name) in voices {
        let source = voice_source(label, name)?;
        ensure!(
            !source.repo.eq_ignore_ascii_case(&manifest.sources[0].repo),
            Invalid("Use a separate repository for Phonon voices.".into())
        );
        sources.push(source);
        manifest.voices.push(label.to_owned());
    }
    let (first, rest) = sources
        .split_first_mut()
        .ok_or_else(|| Invalid(PHONON_VOICE.into()))?;
    for other in rest {
        first.same_commit(other)?;
    }
    let repo = first.open(get)?;
    let (mut index, git) = repo.metadata(1, "index", "voices.jsonl")?;
    let bytes = index.read_git(
        &repo.origin,
        git.context("Expected a Git voice index.")?,
        get,
    )?;
    let speakers = sources
        .iter()
        .map(|s| repo.part(1, "voice", &s.path, get))
        .collect::<Result<Vec<_>>>()?;
    check_phonon_index(&bytes, &speakers)?;
    manifest.sources.push(repo.origin);
    manifest.files.push(index);
    manifest.files.extend(speakers);
    Ok(())
}

/// Match the exact publisher-side file and language independently of the app's display label.
pub(super) fn check_phonon_index(bytes: &[u8], voices: &[Part]) -> Result<()> {
    #[derive(serde::Deserialize)]
    struct Voice {
        voice_id: String,
        filename: String,
        language: String,
    }
    ensure!(bytes.len() <= 4 << 20, "Oversized Phonon voice index.");
    let mut index = HashMap::new();
    for line in bytes.split(|b| *b == b'\n').filter(|line| !line.is_empty()) {
        let voice: Voice = serde_json::from_slice(line).context("Invalid Phonon voices.jsonl.")?;
        ensure!(
            voice.filename == format!("voices/{}.safetensors", voice.voice_id)
                && !voice.voice_id.contains('/')
                && !voice.voice_id.is_empty()
                && index.insert(voice.filename, voice.language).is_none(),
            "Inconsistent Phonon voice index."
        );
    }
    ensure!(
        !voices.is_empty()
            && voices
                .iter()
                .all(|v| index.get(&v.path).is_some_and(|lang| lang == "en")),
        Invalid("Select English Phonon voices listed in voices.jsonl.".into())
    );
    Ok(())
}

#[cfg(test)]
mod tests;
