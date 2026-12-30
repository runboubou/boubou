use super::{
    Choice, Invalid, Manifest, Origin, Part, export::file_type, valid_path, valid_repo,
    valid_revision,
};
use crate::digest::{hex, sha256};
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use sha1::{Digest, Sha1};
use std::collections::BTreeMap;

pub(super) type Get<'a> = dyn Fn(&str, u64) -> Result<Vec<u8>> + 'a;

#[derive(PartialEq)]
enum Scope {
    File,
    Directory,
    Either,
}

pub(super) struct Source {
    pub repo: String,
    revision: Option<String>,
    pub path: String,
    /// The llama.h file type, shared by GGML and GGUF exports.
    pub quant: Option<u32>,
    scope: Scope,
}

impl Source {
    pub fn parse(input: &str) -> Result<Self, Invalid> {
        Self::read(input).map_err(|e| Invalid(e.to_string()))
    }

    fn read(input: &str) -> Result<Self> {
        const FORMAT: &str = "Use hf.co/owner/repo[@full-commit][/path], hf.co/owner/repo:QUANT or a Hugging Face HTTPS model page.";
        let (name, web) = if let Some(name) = input.strip_prefix("hf.co/") {
            (name, false)
        } else {
            let name = input
                .strip_prefix("https://huggingface.co/")
                .or_else(|| input.strip_prefix("https://hf.co/"))
                .context(FORMAT)?;
            (name, true)
        };
        let (owner, rest) = name.split_once('/').context(FORMAT)?;
        let (repo, tail) = rest.split_once('/').unwrap_or((rest, ""));
        let (repo, quant) = repo
            .split_once(':')
            .map_or((repo, None), |(repo, q)| (repo, Some(q)));
        let (repo, mut revision) = repo
            .split_once('@')
            .map_or((repo, None), |(repo, r)| (repo, Some(r)));
        let repo = format!("{owner}/{repo}");
        ensure!(valid_repo(&repo), "{FORMAT}");
        let quant = quant
            .map(|q| {
                ensure!(
                    tail.is_empty(),
                    "Use a repository quantization or an exact path."
                );
                file_type(q).context("Unsupported quantization. Select an exact supported file.")
            })
            .transpose()?;
        let (path, scope) = if web && !tail.is_empty() {
            ensure!(revision.is_none(), "{FORMAT}");
            let (page, tail) = tail.split_once('/').context(FORMAT)?;
            let (rev, path) = tail.split_once('/').unwrap_or((tail, ""));
            revision = (rev != "main").then_some(rev);
            match page {
                "tree" if path != "/" => (path.strip_suffix('/').unwrap_or(path), Scope::Directory),
                "blob" if !path.is_empty() => (path, Scope::File),
                "resolve" => {
                    let file = path.strip_suffix("?download=true").unwrap_or(path);
                    ensure!(!file.is_empty(), "{FORMAT}");
                    (file, Scope::File)
                }
                _ => bail!("{FORMAT}"),
            }
        } else if let Some(path) = tail.strip_suffix('/') {
            ensure!(!path.is_empty(), "{FORMAT}");
            (path, Scope::Directory)
        } else {
            (tail, Scope::Either)
        };
        ensure!(
            revision.is_none_or(valid_revision),
            "Use a full lowercase commit hash or a Hugging Face page on main."
        );
        let path = path
            .replace("%20", " ")
            .replace("%2B", "+")
            .replace("%2b", "+");
        ensure!(
            path.is_empty() || valid_path(&path),
            "Invalid Hugging Face file or directory path."
        );
        Ok(Self {
            repo,
            revision: revision.map(str::to_owned),
            path,
            quant,
            scope,
        })
    }

    fn normalized(&self) -> Value {
        json!([
            self.repo.to_ascii_lowercase(),
            self.revision,
            self.path,
            self.quant
                .map(|n| super::super::inspect::gguf::FILE_TYPES[n as usize])
        ])
    }

    // Keep the publisher's spelling (other casing may redirect) and require a file,
    // even if a directory later takes its name.
    fn file(&self, origin: &Origin, path: &str) -> String {
        format!(
            "https://huggingface.co/{}/blob/{}/{}",
            origin.repo,
            self.revision.as_deref().unwrap_or("main"),
            path.replace(' ', "%20")
        )
    }

    pub fn matches(&self, path: &str) -> bool {
        self.path.is_empty()
            || (self.scope != Scope::Directory && self.path == path)
            || (self.scope != Scope::File
                && path
                    .strip_prefix(&self.path)
                    .is_some_and(|suffix| suffix.starts_with('/')))
    }

    pub fn same_commit(&mut self, other: &Self) -> Result<()> {
        ensure!(
            self.repo.eq_ignore_ascii_case(&other.repo),
            Invalid("Use one repository for all Phonon speakers.".into())
        );
        if let Some(revision) = &other.revision {
            ensure!(
                self.revision.get_or_insert_with(|| revision.clone()) == revision,
                Invalid("Use one exact commit per repository.".into())
            );
        }
        Ok(())
    }

    pub fn open(&self, get: &Get<'_>) -> Result<Repo> {
        let revision = self
            .revision
            .as_ref()
            .map_or_else(String::new, |r| format!("/revision/{r}"));
        let url = format!("api/models/{}{revision}?blobs=true", self.repo);
        let bytes = get(&url, 4 << 20)
            .with_context(|| format!("Cannot read public Hugging Face model {}.", self.repo))?;
        let listing: Listing =
            serde_json::from_slice(&bytes).context("Invalid Hugging Face file listing.")?;
        ensure!(
            !listing.private && listing.gated == false,
            "Select a public, ungated model."
        );
        ensure!(
            listing.id.eq_ignore_ascii_case(&self.repo)
                && valid_revision(&listing.sha)
                && self.revision.as_ref().is_none_or(|r| r == &listing.sha),
            "Hugging Face returned an unexpected model or revision."
        );
        let mut files = BTreeMap::new();
        for blob in listing.siblings {
            if valid_path(&blob.rfilename) {
                ensure!(
                    files.insert(blob.rfilename.clone(), blob).is_none(),
                    "Duplicate file in Hugging Face listing."
                );
            }
        }
        Ok(Repo {
            origin: Origin {
                repo: listing.id,
                revision: listing.sha,
            },
            files,
            tags: listing.tags,
        })
    }
}

impl Choice {
    /// Identify equivalent requests. File and directory links to one path share a key,
    /// so `validate` the saved selection before using it.
    pub(super) fn key(&self) -> Result<String> {
        let phonon = self.source == "phonon:31m-en";
        let model = if phonon {
            json!(self.source)
        } else {
            Source::parse(&self.source)?.normalized()
        };
        let voices = super::speakers(&self.voices)?
            .into_iter()
            .map(|(label, id)| {
                let voice = if phonon || id.contains('/') {
                    super::voice_source(label, id)?.normalized()
                } else {
                    json!(id)
                };
                Ok((label, voice))
            })
            .collect::<Result<Vec<_>>>()?;
        let bytes = serde_json::to_vec(&(model, voices))?;
        Ok(hex(&sha2::Sha256::digest(bytes)))
    }

    /// A blob and a tree can spell the same path. A speaker source is always an exact file.
    pub(super) fn validate(&self, saved: &Manifest) -> Result<()> {
        if self.source != "phonon:31m-en" {
            let source = Source::parse(&self.source)?;
            let origin = saved.sources.first().context("Missing Hub origin")?;
            ensure!(
                origin.repo.eq_ignore_ascii_case(&source.repo)
                    && source
                        .revision
                        .as_ref()
                        .is_none_or(|r| *r == origin.revision)
                    && saved
                        .files
                        .iter()
                        .any(|f| f.source == 0 && source.matches(&f.path)),
                Invalid(format!(
                    "{} does not match the saved selection. Choose an exact file or commit.",
                    self.source
                ))
            );
        }
        Ok(())
    }

    /// Request the saved file and speaker again, moving only revisions left open here.
    pub fn for_update(&self, saved: &Manifest) -> Result<Self> {
        self.validate(saved)?;
        let source = if self.source == "phonon:31m-en" {
            self.source.clone()
        } else {
            Source::parse(&self.source)?.file(&saved.sources[0], &saved.files[0].path)
        };
        let mut voices = if self.voices.is_empty() {
            saved.voices.clone()
        } else {
            self.voices.clone()
        };
        if let Some(origin) = saved.sources.get(1) {
            for voice in &mut voices {
                let (label, id) = voice.split_once('=').context("Missing speaker source")?;
                let speaker = Source::parse(id)?;
                *voice = format!("{label}={}", speaker.file(origin, &speaker.path));
            }
        }
        Ok(Self { source, voices })
    }
}

#[derive(Deserialize)]
struct Listing {
    id: String,
    sha: String,
    private: bool,
    gated: serde_json::Value,
    #[serde(default)]
    tags: Vec<String>,
    siblings: Vec<Blob>,
}

#[derive(Deserialize)]
struct Blob {
    rfilename: String,
    #[serde(rename = "blobId")]
    id: String,
    size: u64,
    lfs: Option<Lfs>,
}

#[derive(Deserialize)]
struct Lfs {
    size: u64,
    sha256: String,
}

pub(super) struct Repo {
    pub origin: Origin,
    pub tags: Vec<String>,
    files: BTreeMap<String, Blob>,
}

impl Repo {
    pub fn paths(&self) -> impl Iterator<Item = &str> {
        self.files.keys().map(String::as_str)
    }

    pub fn contains(&self, path: &str) -> bool {
        self.files.contains_key(path)
    }

    pub fn kokoro_voices(&self, root: &str) -> impl Iterator<Item = (&str, &str)> {
        let dir = format!("{root}voices/");
        let offset = dir.len();
        self.files
            .range(dir.clone()..)
            .map(|(path, _)| path.as_str())
            .take_while(move |path| path.starts_with(&dir))
            .filter_map(move |path| {
                let id = path[offset..].strip_suffix(".bin")?;
                let (dialect, name) = id.split_once('_')?;
                (matches!(dialect, "af" | "am" | "bf" | "bm")
                    && !name.is_empty()
                    && !name.contains('/'))
                .then_some((id, path))
            })
    }

    pub fn source(&self, path: &str) -> String {
        format!("hf.co/{}@{}/{path}", self.origin.repo, self.origin.revision)
    }

    pub fn part(&self, source: usize, role: &str, path: &str, get: &Get<'_>) -> Result<Part> {
        let (mut part, git) = self.metadata(source, role, path)?;
        if let Some(id) = git {
            part.read_git(&self.origin, id, get)?;
        }
        Ok(part)
    }

    pub fn metadata(&self, source: usize, role: &str, path: &str) -> Result<(Part, Option<&str>)> {
        let file = self
            .files
            .get(path)
            .ok_or_else(|| Invalid(format!("Missing {role} file {path}.")))?;
        let size = file.size;
        ensure!(size > 0, "Empty {role} file {path}.");
        let (sha256, git) = if let Some(lfs) = &file.lfs {
            ensure!(
                lfs.size == size
                    && lfs.sha256.len() == 64
                    && lfs
                        .sha256
                        .bytes()
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
                "Invalid Git LFS metadata for {path}."
            );
            (lfs.sha256.clone(), None)
        } else {
            ensure!(
                size <= 4 << 20 && valid_revision(&file.id),
                "Invalid or oversized Git object for {path}."
            );
            (String::new(), Some(file.id.as_str()))
        };
        Ok((
            Part {
                role: role.into(),
                source,
                path: path.into(),
                size,
                sha256,
            },
            git,
        ))
    }
}

impl Part {
    pub(super) fn read_git(
        &mut self,
        origin: &Origin,
        expected: &str,
        get: &Get<'_>,
    ) -> Result<Vec<u8>> {
        let (path, size) = (&self.path, self.size);
        let url = format!("{}/raw/{}/{path}", origin.repo, origin.revision);
        let bytes = get(&url, size).with_context(|| format!("Cannot read {path}."))?;
        let id = Sha1::new()
            .chain_update(format!("blob {size}\0"))
            .chain_update(&bytes)
            .finalize();
        ensure!(
            bytes.len() as u64 == size && hex(&id) == expected,
            "Git verification failed for {path}."
        );
        self.sha256 = sha256(&bytes[..])?;
        Ok(bytes)
    }
}
