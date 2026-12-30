//! Immutable public Hub selections. A pin identifies bytes. The installed
//! reader owns interpretation, limits and worker selection.
pub mod hub;
pub(super) mod inspect;
mod resolve;
pub use inspect::Incompatible;
pub(super) use inspect::gguf::Layout;

use super::catalog::{self, Asset, Model, Pin, Speaker, Unsupported};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;

/// The worker still has to enter confinement on the actual host.
pub fn supported() -> bool {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        // SAFETY: the Landlock ABI query accepts no ruleset and changes nothing.
        let abi = unsafe {
            libc::syscall(
                libc::SYS_landlock_create_ruleset,
                std::ptr::null::<u8>(),
                0usize,
                1u32,
            )
        };
        abi >= 3
    }
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    cfg!(all(target_os = "macos", target_arch = "aarch64"))
}

/// The pin format alone does not qualify a particular worker placement.
pub(crate) fn require_isolation(cuda: bool) -> Result<()> {
    if !supported() {
        if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            bail!(
                "External models need Landlock ABI 3 or later and seccomp. Use `boubou list` for built-in models."
            );
        }
        bail!(
            "External models require Apple silicon or x86-64 Linux. Use `boubou list` for built-in models."
        );
    }
    ensure!(
        !cuda,
        "This build selected CUDA. External GGUF models on Linux need the CPU build. Use `boubou list` for built-in models."
    );
    Ok(())
}

pub const MAX_RECORD: usize = 64 * 1024;
// Compact JSON record with a 47-byte id and a trailing newline.
const MAX_PIN: usize = MAX_RECORD - 47 - br#"{"id":"","pin":""}"#.len() - 1;

fn valid_label(name: &str) -> bool {
    !name.trim().is_empty()
        && !name.chars().any(|c| {
            c.is_control()
                || matches!(c, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}')
        })
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    pub id: String,
    pub pin: String,
}

impl std::fmt::Debug for Record {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.id)
    }
}

// Field order is part of bb1. Serialize typed values, never a map.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub reader: String,
    pub variant: String,
    pub sources: Vec<Origin>,
    pub files: Vec<Part>,
    pub voices: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Origin {
    pub repo: String,
    pub revision: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Part {
    pub role: String,
    pub source: usize,
    pub path: String,
    pub size: u64,
    pub sha256: String,
}

/// Short names follow this build's tested defaults.
pub fn alias(name: &str) -> &str {
    match name {
        "qwen3.5" | "qwen3.5:2b" => "Qwen3.5-2B-Q4_K_M",
        "qwen3.5:4b" => "Qwen3.5-4B-Q4_K_M",
        "qwen3.5:9b" => "Qwen3.5-9B-Q4_K_M",
        "qwen3.5:27b" => "Qwen3.5-27B-Q4_K_M",
        "whisper" | "whisper:base" => "whisper-base",
        "whisper:tiny" => "whisper-tiny",
        "whisper:turbo" => "whisper-large-v3-turbo",
        "parakeet" => super::PARAKEET,
        "phonon" => "phonon:31m-en",
        "kokoro" => "kokoro:82m",
        "silero" => "silero-vad:5",
        _ => name,
    }
}

fn valid_repo(repo: &str) -> bool {
    repo.split('/').count() == 2
        && repo.split('/').all(|s| {
            (1..=96).contains(&s.len())
                && !s.starts_with(['.', '-'])
                && !s.ends_with(['.', '-'])
                && !s.contains("--")
                && !s.contains("..")
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        })
}

fn valid_path(path: &str) -> bool {
    path.len() <= 1024
        && path.split('/').all(|s| {
            !matches!(s, "" | "." | "..")
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_. +".contains(&b))
        })
}

pub(super) fn lower_hex(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn valid_revision(s: &str) -> bool {
    lower_hex(s, 40)
}

pub fn valid_id(s: &str) -> bool {
    s.len() == 47
        && s.strip_prefix("bd1.")
            .is_some_and(|key| B64.decode(key).is_ok())
}

fn identity(pin: &str) -> String {
    format!("bd1.{}", B64.encode(Sha256::digest(pin.as_bytes())))
}

impl Record {
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        ensure!(bytes.len() <= MAX_RECORD, "Model record exceeds 64 KiB");
        let record: Self = serde_json::from_slice(bytes).context("Invalid model record")?;
        record.manifest()?;
        Ok(record)
    }

    pub fn from_pin(pin: &str) -> Result<Self> {
        ensure!(pin.len() <= MAX_PIN, "Model pin exceeds the record limit");
        let record = Self {
            id: identity(pin),
            pin: pin.to_owned(),
        };
        record.manifest()?;
        Ok(record)
    }

    pub fn manifest(&self) -> Result<Manifest> {
        ensure!(self.pin.len() <= MAX_PIN, "Model record exceeds 64 KiB");
        ensure!(
            identity(&self.pin) == self.id,
            "Model ID does not match the pin"
        );
        let payload = self
            .pin
            .strip_prefix("bb1.")
            .context("Unsupported model pin version")?;
        let bytes = B64.decode(payload).context("Invalid model pin encoding")?;
        let manifest: Manifest = serde_json::from_slice(&bytes).context("Invalid model pin")?;
        ensure!(
            serde_json::to_vec(&manifest)? == bytes,
            "Noncanonical model pin"
        );
        manifest.profile()?;
        Ok(manifest)
    }

    pub fn model(&self, backend: Option<&str>, voice: Option<&str>) -> Result<Model> {
        let model = self.manifest()?.bind(self, backend).map_err(|e| match e {
            Unsupported::Hardware(reason) => anyhow::anyhow!(reason),
            Unsupported::Backend => anyhow::anyhow!("Unsupported backend for this model"),
            _ => anyhow::anyhow!("Unsupported model"),
        })?;
        match (model, voice) {
            (model, None) => Ok(model),
            (Model::Speech(s), Some(label)) => s
                .with_voice(Some(label))
                .map(Model::Speech)
                .map_err(|_| anyhow::anyhow!("Choose a voice declared by this model")),
            _ => bail!("Only speech models have voices"),
        }
    }
}

// Per-role byte ceilings bound downloads and inspection before any native
// parser sees a file. All limits and launch metadata come from this build.
struct Profile {
    operation: &'static str,
    template: &'static str,
    layout: Option<Layout>,
    roles: &'static [(&'static str, u64)],
}

const MIB: u64 = 1024 * 1024;
const GGUF: &[(&str, u64)] = &[("weights", 64 << 30)];

impl Manifest {
    pub fn record(&self) -> Result<Record> {
        self.profile()?;
        let pin = format!("bb1.{}", B64.encode(serde_json::to_vec(self)?));
        ensure!(pin.len() <= MAX_PIN, "Model record exceeds 64 KiB");
        Ok(Record {
            id: identity(&pin),
            pin,
        })
    }

    fn profile(&self) -> Result<Profile> {
        let (operation, template, roles): (_, _, &'static [(&str, u64)]) =
            match (self.reader.as_str(), self.variant.as_str()) {
                ("gguf", _) => ("generation", "", GGUF),
                ("qwen35", "0.8b" | "2b") => (
                    "generation",
                    "Qwen3.5-2B-Q4_K_M",
                    &[("weights", 2560 * MIB)],
                ),
                ("qwen35", "4b") => (
                    "generation",
                    "Qwen3.5-4B-Q4_K_M",
                    &[("weights", 3400 * MIB)],
                ),
                ("qwen35", "9b") => (
                    "generation",
                    "Qwen3.5-9B-Q4_K_M",
                    &[("weights", 7200 * MIB)],
                ),
                ("whisper", "tiny") => ("transcription", "whisper-tiny", &[("weights", 80 * MIB)]),
                ("whisper", "base") => ("transcription", "whisper-base", &[("weights", 150 * MIB)]),
                ("whisper", "large-v3-turbo") => (
                    "transcription",
                    "whisper-large-v3-turbo",
                    &[("weights", 1600 * MIB)],
                ),
                ("tdt", "int8") => (
                    "transcription",
                    super::PARAKEET,
                    &[
                        ("features", MIB),
                        ("encoder", 768 * MIB),
                        ("decoder", 32 * MIB),
                        ("vocab", MIB),
                    ],
                ),
                ("silero", "16k") => ("detection", "silero-vad:5", &[("graph", 4 * MIB)]),
                ("kokoro", "en") => (
                    "speech",
                    "kokoro:82m",
                    &[("graph", 400 * MIB), ("tokenizer", MIB)],
                ),
                ("phonon", "31m-en") => (
                    "speech",
                    "phonon:31m-en",
                    &[
                        ("config", MIB),
                        ("tokenizer", MIB),
                        ("weights", 110 * MIB),
                        ("index", MIB),
                    ],
                ),
                _ => return Err(Incompatible).context("Unsupported reader or model variant"),
            };
        self.validate(operation, roles)?;
        let layout = if self.reader == "gguf" {
            let file = &self.files[0];
            let layout = Layout::parse(&self.variant).context(Incompatible)?;
            ensure!(
                layout.stage <= file.size
                    && hub::gguf_quant(&file.path).is_none_or(|kind| kind == layout.quant),
                Incompatible
            );
            Some(layout)
        } else {
            None
        };
        Ok(Profile {
            operation,
            template,
            layout,
            roles,
        })
    }

    fn validate(&self, operation: &str, roles: &[(&str, u64)]) -> Result<()> {
        let phonon = self.reader == "phonon";
        ensure!(
            self.sources.len() == if phonon { 2 } else { 1 }
                && self
                    .sources
                    .iter()
                    .all(|o| valid_repo(&o.repo) && valid_revision(&o.revision)),
            "Expected a pinned public Hub revision"
        );
        ensure!(
            self.files.len() == roles.len() + self.voices.len()
                && (operation == "speech") == !self.voices.is_empty(),
            "Incomplete model files or unexpected voices"
        );

        let mut labels = HashSet::new();
        for name in &self.voices {
            ensure!(
                valid_label(name) && labels.insert(name),
                "Voice names must be distinct and printable"
            );
        }
        let mut paths = HashSet::new();
        for (i, part) in self.files.iter().enumerate() {
            let voice_limit = if phonon {
                inspect::phonon::MAX_BYTES as u64
            } else {
                MIB
            };
            let (role, limit) = roles.get(i).copied().unwrap_or(("voice", voice_limit));
            ensure!(
                part.role == role
                    && part.source == usize::from(phonon && i >= 3)
                    && (1..=limit).contains(&part.size)
                    && lower_hex(&part.sha256, 64)
                    && valid_path(&part.path)
                    && paths.insert((part.source, &part.path)),
                "Invalid or duplicate {role} file in model pin"
            );
        }
        if self.reader == "tdt" {
            let root = self.files[0]
                .path
                .strip_suffix("nemo128.onnx")
                .context("Expected NeMo features")?;
            let names = [
                "encoder-model.int8.onnx",
                "decoder_joint-model.int8.onnx",
                "vocab.txt",
            ];
            ensure!(
                self.files[1..]
                    .iter()
                    .zip(names)
                    .all(|(f, n)| f.path.strip_prefix(root) == Some(n)),
                "Select a complete TDT bundle in one directory"
            );
        }
        if self.reader == "qwen35" {
            let kind = quant(&self.files[0].path)?;
            if kind != 15 && !matches!(self.variant.as_str(), "0.8b" | "2b") {
                return Err(Incompatible).context("This Qwen3.5 size requires Q4_K_M");
            }
        }
        if phonon {
            let base = crate::models::pin::phonon();
            ensure!(
                self.files[..3] == base.files
                    && self.sources[0] == base.sources[0]
                    && !self.sources[1]
                        .repo
                        .eq_ignore_ascii_case(&self.sources[0].repo)
                    && self.files[3].path == "voices.jsonl",
                "Incompatible Phonon base or speaker source"
            );
        }
        if self.reader == "kokoro" {
            let root = self.files[0]
                .path
                .rsplit_once("onnx/")
                .context("Missing Kokoro graph folder")?
                .0;
            ensure!(
                self.files[1].path == format!("{root}tokenizer.json"),
                "Mismatched Kokoro tokenizer"
            );
            for voice in &self.files[roles.len()..] {
                let stem = voice
                    .path
                    .strip_prefix(root)
                    .and_then(|p| p.strip_prefix("voices/"))
                    .and_then(|s| s.strip_suffix(".bin"));
                ensure!(stem.is_some_and(|s| !s.contains('/') && matches!(s.split_once('_'), Some(("af" | "am" | "bf" | "bm", name)) if !name.is_empty())), "Expected an English Kokoro speaker");
            }
        }
        Ok(())
    }

    fn asset(&self, part: &Part) -> Asset<String> {
        let origin = &self.sources[part.source];
        Asset {
            path: format!(
                "hf.co/{}/resolve/{}/{}",
                origin.repo, origin.revision, part.path
            ),
            size: part.size,
            sha256: part.sha256.clone(),
        }
    }

    fn bind(&self, record: &Record, backend: Option<&str>) -> Result<Model, Unsupported> {
        let profile = self.profile().map_err(|_| Unsupported::Model)?;
        let model = if let Some(layout) = &profile.layout {
            Model::Generation(catalog::gguf(backend, self.files[0].size, Some(layout))?)
        } else {
            Model::resolve(profile.operation, profile.template, backend)?
        };
        let (files, voices) = self.files.split_at(profile.roles.len());
        let speakers = voices
            .iter()
            .zip(&self.voices)
            .map(|(part, label)| {
                let name = part.path.rsplit('/').next().unwrap();
                Speaker {
                    label: label.clone(),
                    worker_voice: name.strip_suffix(".bin").unwrap_or(name).to_owned(),
                    asset: self.asset(part),
                }
            })
            .collect();
        Ok(model.pinned(Pin {
            id: record.id.clone(),
            encoded: record.pin.clone(),
            variant: self.variant.clone(),
            files: files.iter().map(|part| self.asset(part)).collect(),
            speakers,
        }))
    }
}

/// Choose what to do after checking a Hub selection. Open carries the
/// caller's pending input back to it without sending it to the probe.
pub enum GgufAction<T> {
    Cancel,
    Pin,
    Open(T),
}

impl crate::Runtime {
    /// Check local input before transferring any weights. Only an immediate
    /// open returns a session and reuses the verified handle from this call.
    pub fn prepare_gguf<T>(
        &self,
        manifest: &mut Manifest,
        check: &dyn Fn() -> Result<()>,
        confirm: impl FnOnce(&catalog::Selection) -> Result<GgufAction<T>>,
    ) -> Result<Option<(catalog::Selection, crate::realtime::Session, T)>> {
        use crate::workers::{Executor, Mode};
        ensure!(
            self.executor.mode == Mode::Online && manifest.reader == "gguf",
            "Expected an online GGUF selection"
        );
        manifest.validate("generation", GGUF)?;
        let part = manifest.files[0].clone();
        let preflight = catalog::gguf(None, part.size, None).map_err(|reason| match reason {
            Unsupported::Hardware(message) => anyhow::anyhow!(message),
            _ => anyhow::anyhow!("Unsupported backend for this model"),
        })?;
        require_isolation(preflight.cuda)?;
        let selection = catalog::Selection::from(preflight.clone());
        let action = confirm(&selection)?;
        if matches!(action, GgufAction::Cancel) {
            return Ok(None);
        }
        selection.check_capacity()?;
        Executor::check_runner(&Model::Generation(preflight), check)?;
        let asset = manifest.asset(&part);
        let (model, verified) = self.executor.files.author(
            asset.borrowed(),
            |file| {
                let layout = inspect::gguf::layout(file).context(Incompatible)?;
                ensure!(
                    hub::gguf_quant(&part.path).is_none_or(|kind| kind == layout.quant),
                    "The GGUF quantization does not match the selected file"
                );
                // Keep old IDs and typed calls only for qualified Qwen exports.
                if let Some(size) = layout.qwen()
                    && quant(&part.path).ok() == Some(layout.quant)
                    && inspect::gguf::inspect(file, size).is_ok()
                {
                    manifest.reader = "qwen35".into();
                    manifest.variant = size.into();
                } else {
                    manifest.variant = layout.variant();
                }
                let model = manifest.record()?.model(None, None)?;
                model.check_capacity()?;
                Ok(model)
            },
            &|model, file| self.executor.probe(model, file, check),
            check,
        )?;
        let GgufAction::Open(input) = action else {
            return Ok(None);
        };
        let Model::Generation(llm) = model else {
            unreachable!()
        };
        let selection = catalog::Selection::from(llm);
        let session = self.open_with(selection.clone(), &verified, check)?;
        Ok(Some((selection, session, input)))
    }
}

fn phonon() -> Manifest {
    let assets = catalog::PHONON_31M_EN;
    let (repo, path) = assets[0]
        .path
        .strip_prefix("hub/models--")
        .unwrap()
        .split_once("/snapshots/")
        .unwrap();
    let revision = path.split_once('/').unwrap().0;
    let files = ["config", "tokenizer", "weights"]
        .into_iter()
        .zip(assets)
        .map(|(role, a)| Part {
            role: role.into(),
            source: 0,
            path: a.path.rsplit('/').next().unwrap().into(),
            size: a.size,
            sha256: a.sha256.into(),
        })
        .collect();
    Manifest {
        reader: "phonon".into(),
        variant: "31m-en".into(),
        sources: vec![Origin {
            repo: repo.replace("--", "/"),
            revision: revision.into(),
        }],
        files,
        voices: vec![],
    }
}

/// Keep the filename chosen for a quantization in sync with the GGML header check.
pub(crate) fn whisper_export(path: &str) -> Option<(&'static str, u32)> {
    let stem = path
        .rsplit('/')
        .next()?
        .strip_prefix("ggml-")?
        .strip_suffix(".bin")?
        .to_ascii_lowercase();
    for variant in ["tiny", "base", "large-v3-turbo"] {
        if let Some(suffix) = stem.strip_prefix(variant) {
            let kind = match suffix {
                "" | "-f16" => 1,
                "-q5_0" => 8,
                "-q5_1" => 9,
                "-q8_0" => 7,
                _ => return None,
            };
            return Some((variant, kind));
        }
    }
    None
}

// Legacy qwen35 pins bind one of three suffixes even if a publisher
// includes its own label. Hub discovery is stricter about default choices.
pub(crate) fn quant(path: &str) -> Result<u32> {
    let upper = path.to_ascii_uppercase();
    for (suffix, kind) in [("Q4_K_M.GGUF", 15), ("Q5_K_M.GGUF", 17), ("Q8_0.GGUF", 7)] {
        if upper
            .strip_suffix(suffix)
            .is_some_and(|prefix| prefix.is_empty() || prefix.ends_with(['/', '-', '.', '_']))
        {
            return Ok(kind);
        }
    }
    Err(Incompatible).context("Unsupported GGUF quantization")
}

#[cfg(test)]
mod tests;
