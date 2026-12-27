//! Verified model assets. Preparation never chooses a backend.
use super::{catalog::Model, integrity};
use crate::{assets, profiles::Download, workers::Server};
use anyhow::{Context, Result, ensure};
use std::{
    env,
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

pub fn desktop_root() -> Result<PathBuf> {
    let data = dirs::data_dir()
        .context("Cannot locate Application Support.")?
        .join("boubou");
    integrity::safe_destination(&data, Path::new("desktop/qwen/install.lock"))?;
    Ok(data.join("desktop/qwen"))
}

/// Discovery reads metadata. Dispatch verifies all selected digests.
pub(crate) struct Inventory {
    pub(crate) root: PathBuf,
    pub(crate) offline: bool,
}

impl Inventory {
    pub(crate) fn new(cache: &Path, offline: bool) -> Self {
        Self {
            root: cache.join("qwen"),
            offline,
        }
    }

    pub(crate) fn progress(&self, selection: super::catalog::Selection) -> Result<(u64, u64)> {
        let root = &self.root;
        selection
            .models()
            .flat_map(Model::assets)
            .try_fold((0, 0), |(done, total), asset| {
                integrity::safe_destination(root, Path::new(asset.path))?;
                let bytes = |path: PathBuf| path.symlink_metadata().map_or(0, |m| m.len());
                let present = if bytes(root.join(asset.path)) == asset.size {
                    asset.size
                } else {
                    bytes(root.join(format!("{}.part", asset.path))).min(asset.size)
                };
                Ok((done + present, total + asset.size))
            })
    }

    pub(crate) fn check_space(&self, selection: super::catalog::Selection) -> Result<()> {
        let (done, total) = self.progress(selection)?;
        if done < total {
            fs::create_dir_all(&self.root)?;
            assets::check_space(&self.root, total - done)?;
        }
        Ok(())
    }

    pub(crate) fn installed(&self, model: Model, any_voice: bool) -> bool {
        if matches!(model, Model::Detector(b) if b.embedded()) {
            return true;
        }
        if executable(model).is_err() {
            return false;
        }
        let present = |asset: &super::catalog::Asset| {
            let path = Path::new(asset.path);
            integrity::safe_destination(&self.root, path).is_ok()
                && self
                    .root
                    .join(path)
                    .symlink_metadata()
                    .is_ok_and(|m| m.is_file() && m.len() == asset.size)
        };
        match model {
            Model::Speech(b) if any_voice => b.available(present),
            _ => {
                let files = model.assets();
                !files.is_empty() && files.into_iter().all(present)
            }
        }
    }

    pub(crate) fn worker(&self, model: Model, check: &dyn Fn() -> Result<()>) -> Result<Command> {
        check()?;
        let exe = executable(model)?;
        #[cfg(unix)]
        if exe
            .parent()
            .is_some_and(|dir| dir.ends_with("Contents/MacOS"))
        {
            verify_signature(
                exe.ancestors()
                    .nth(3)
                    .context("Missing application bundle")?,
            )?;
        } else {
            let receipt = exe.with_file_name("BUILD.json");
            if receipt.try_exists()? || exe.with_file_name("SHA256SUMS").try_exists()? {
                let build: serde_json::Value = serde_json::from_slice(&fs::read(receipt)?)?;
                ensure!(
                    build[format!("{}_sha256", model.worker())]
                        == assets::sha256(fs::File::open(&exe)?)?,
                    "The inference worker does not match this build."
                );
            }
        }
        let mut command = Server::command(exe);
        command.env_clear();
        if model.worker() == "candle" {
            let threads = std::thread::available_parallelism().map_or(1, |n| n.get().min(6));
            command
                .env("RAYON_NUM_THREADS", threads.to_string())
                .env("VECLIB_MAXIMUM_THREADS", threads.to_string());
        }
        match model {
            Model::Speech(b) => {
                command.arg(b.reader.family());
                use super::catalog::Synth;
                match b.reader {
                    Synth::Pocket(layout) => {
                        command.arg(layout).arg(b.languages().next().unwrap());
                    }
                    Synth::Kitten | Synth::Kokoro => {
                        command.arg(b.voice);
                    }
                    _ => (),
                }
            }
            Model::Generation(b) => {
                command
                    .arg(b.billions.to_string())
                    .arg(b.context_tokens.to_string())
                    .arg(b.defaults.total.to_string())
                    .arg(b.cuda.to_string());
            }
            Model::Detector(b) => {
                command.arg(if b.turn_completion {
                    "smart-turn"
                } else {
                    "silero"
                });
            }
            Model::Recognition(b) => {
                use super::catalog::Decoder;
                command.arg(match b.decoder {
                    Decoder::Whisper(count) => count.to_string(),
                    Decoder::Parakeet => "parakeet".into(),
                });
            }
            Model::Reference(b) => {
                use crate::profiles::Reader;
                command.arg(match b.reader {
                    Reader::Qwen => "qwen-base",
                    Reader::VoxCpm => "voxcpm",
                    Reader::OmniVoice => "omni",
                });
            }
        }
        Ok(command)
    }
    pub(crate) fn native_files(
        &self,
        model: Model,
        prepare: Option<bool>,
        lock_wait: std::time::Duration,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Vec<(&'static crate::models::catalog::Asset, fs::File)>> {
        let root = &self.root;
        let desktop = desktop_root().ok();
        let local = dirs::cache_dir().map(|dir| dir.join("boubou/qwen"));
        let from_desktop = desktop.as_ref() == Some(root);
        let first = local.as_deref().filter(|_| from_desktop).unwrap_or(root);
        let shared = if from_desktop {
            local.as_deref()
        } else if local.as_ref() == Some(root) {
            desktop.as_deref()
        } else {
            None
        };
        let mut files = Vec::new();
        for asset in model.assets() {
            check()?;
            let relative = Path::new(asset.path);
            integrity::safe_destination(root, relative)?;
            let (repo, object) = asset
                .path
                .strip_prefix("hub/models--")
                .and_then(|p| p.split_once("/snapshots/"))
                .context("Invalid model asset")?;
            let (owner, name) = repo.split_once("--").context("Invalid model repository")?;
            let url = format!("https://huggingface.co/{owner}/{name}/resolve/{object}");
            let spec = Download {
                name: relative
                    .file_name()
                    .and_then(OsStr::to_str)
                    .context("Missing model asset name")?,
                url: &url,
                size: asset.size,
                sha256: asset.sha256,
            };
            let path = root.join(relative);
            let file = if let Some(file) = assets::verified(&path, &spec, check)? {
                file
            } else {
                let offline = prepare.context(crate::workers::InferenceError::MissingFiles)?;
                // Bound contention only. Downloads and worker reads have their own timeouts.
                let waiting = std::time::Instant::now();
                let wait = || {
                    check()?;
                    ensure!(
                        waiting.elapsed() < lock_wait,
                        crate::workers::pool::Unavailable::Busy
                    );
                    Ok(())
                };
                // Always lock the CLI cache first. Hold Desktop's removal
                // lock from verification through copying in either direction.
                let _lock = assets::preparation(first, spec.sha256, &wait)?;
                let shared = shared.filter(|peer| from_desktop || peer.join(relative).is_file());
                let _desktop = if let Some(peer) = shared {
                    let desktop = if from_desktop { root } else { peer };
                    Some(assets::preparation(desktop, spec.sha256, &wait)?)
                } else {
                    None
                };
                check()?;
                integrity::safe_destination(root, relative)?;
                assets::fetch_observed(
                    &spec,
                    path.parent().unwrap(),
                    offline,
                    shared.map(|root| (root, relative)),
                    &|_| check(),
                )
                .map_err(|e| {
                    if offline
                        && !e.is::<crate::Cancelled>()
                        && !e.is::<crate::workers::InferenceError>()
                    {
                        e.context(crate::workers::InferenceError::MissingFiles)
                    } else {
                        e
                    }
                })?
            };
            files.push((asset, file));
        }
        Ok(files)
    }
}

#[cfg(unix)]
fn verify_signature(path: &Path) -> Result<()> {
    ensure!(
        Command::new("/usr/bin/codesign")
            .args(["--verify", "--strict", "--deep"])
            .arg(path)
            .status()?
            .success(),
        "The local runtime failed signature verification."
    );
    Ok(())
}

fn executable(model: Model) -> Result<PathBuf> {
    let name = format!("boubou-{}{}", model.worker(), env::consts::EXE_SUFFIX);
    let exe = env::current_exe()?;
    #[cfg(unix)]
    let exe = exe.canonicalize()?;
    let exe = exe.with_file_name(&name);
    #[cfg(windows)]
    super::windows::local(&exe)?;
    let meta = exe
        .symlink_metadata()
        .with_context(|| format!("Missing {name} worker"))?;
    ensure!(meta.is_file(), "Invalid {name} worker");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            meta.permissions().mode() & 0o111 != 0,
            "Non-executable {name} worker"
        );
    }
    Ok(exe)
}

#[cfg(any(windows, test, feature = "test-support"))]
fn installed_files(cache: &Path) -> impl Iterator<Item = PathBuf> + '_ {
    let root = cache.join("qwen");
    let paths = Model::catalogued()
        .flat_map(Model::assets)
        .flat_map(|a| [a.path.to_owned(), format!("{}.part", a.path)])
        .collect::<std::collections::BTreeSet<_>>();
    paths.into_iter().filter_map(move |path| {
        integrity::safe_destination(&root, Path::new(&path)).ok()?;
        let file = root.join(path);
        file.is_file().then_some(file)
    })
}

#[cfg(any(windows, test, feature = "test-support"))]
pub fn installed_bytes(cache: &Path) -> u64 {
    installed_files(cache)
        .filter_map(|p| p.metadata().ok())
        .map(|m| m.len())
        .sum()
}

/// Never remove user files, credentials, or other applications' snapshots.
#[cfg(any(windows, test, feature = "test-support"))]
pub fn remove_models(cache: &Path) -> Result<()> {
    let root = cache.join("qwen");
    if root.exists() {
        integrity::safe_destination(&root, Path::new("install.lock"))?;
        let _lock = assets::preparation_lock(&root)?;
        for path in installed_files(cache) {
            fs::remove_file(&path)?;
            for parent in path.ancestors().skip(1) {
                if parent == root || fs::remove_dir(parent).is_err() {
                    break;
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod whisper_acceptance;
