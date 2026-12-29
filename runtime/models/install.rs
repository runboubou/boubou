//! Verified model assets. Preparation never chooses a backend.
use super::{
    catalog::{Asset, Model},
    integrity,
};
use crate::{activity::Phase, assets, profiles::Download, progress::phase, workers::Server};
use anyhow::{Context, Result, ensure};
use std::{
    collections::{BTreeSet, HashMap},
    env,
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::LazyLock,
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

    // Different snapshots can pin the same bytes. Look only in known locations,
    // starting with the requested snapshot. Never scan user directories.
    fn copies<'a>(
        &'a self,
        root: &'a Path,
        asset: &'a Asset,
    ) -> impl Iterator<Item = PathBuf> + 'a {
        static PATHS: LazyLock<HashMap<&str, BTreeSet<&str>>> = LazyLock::new(|| {
            let mut paths = HashMap::new();
            for file in Model::catalogued().flat_map(Model::assets) {
                paths
                    .entry(file.sha256)
                    .or_insert_with(BTreeSet::new)
                    .insert(file.path);
            }
            paths
        });
        let others = PATHS.get(asset.sha256).into_iter().flatten().copied();
        std::iter::once(asset.path)
            .chain(others.filter(|&path| path != asset.path))
            .filter_map(move |relative| {
                integrity::safe_destination(root, Path::new(relative)).ok()?;
                let path = root.join(relative);
                let meta = path.symlink_metadata().ok()?;
                if !meta.is_file() || meta.len() != asset.size {
                    return None;
                }
                // Unusable alternate copies must not prevent a fresh download.
                if root != self.root || relative != asset.path {
                    assets::open(&path).ok()?;
                }
                Some(path)
            })
    }

    pub(crate) fn progress(&self, selection: super::catalog::Selection) -> Result<(u64, u64)> {
        let root = &self.root;
        selection
            .models()
            .flat_map(Model::assets)
            .try_fold((0, 0), |(done, total), asset| {
                integrity::safe_destination(root, Path::new(asset.path))?;
                let present = if self.copies(root, asset).next().is_some() {
                    asset.size
                } else {
                    root.join(format!("{}.part", asset.path))
                        .symlink_metadata()
                        .map_or(0, |m| m.len().min(asset.size))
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
        let present = |asset: &Asset| self.copies(&self.root, asset).next().is_some();
        match model {
            Model::Speech(b) if any_voice => b.available(present),
            _ => {
                let files = model.assets();
                !files.is_empty() && files.into_iter().all(present)
            }
        }
    }

    /// Only the two default caches can share assets. A custom cache is isolated.
    fn peer(&self) -> (bool, Option<PathBuf>) {
        let desktop = desktop_root().ok();
        let local = dirs::cache_dir().map(|dir| dir.join("boubou/qwen"));
        if desktop.as_ref() == Some(&self.root) {
            (true, local)
        } else if local.as_ref() == Some(&self.root) {
            (false, desktop)
        } else {
            (false, None)
        }
    }

    /// An offline voice change can reuse the other host's files. Admission
    /// checks presence. Dispatch still locks and verifies every selected pin.
    pub(crate) fn can_prepare_offline(&self, model: Model) -> bool {
        let (_, peer) = self.peer();
        executable(model).is_ok()
            && model.assets().into_iter().all(|asset| {
                self.copies(&self.root, asset).next().is_some()
                    || peer
                        .as_ref()
                        .is_some_and(|root| self.copies(root, asset).next().is_some())
            })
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
    ) -> Result<Vec<(&'static Asset, fs::File)>> {
        let root = &self.root;
        let (from_desktop, peer) = self.peer();
        let shared = peer.as_deref();
        let first = shared.filter(|_| from_desktop).unwrap_or(root);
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
            let open = |cache: &Path| -> Result<Option<fs::File>> {
                for path in self.copies(cache, asset) {
                    if let Some(file) = assets::verified(&path, &spec, check)? {
                        return Ok(Some(file));
                    }
                }
                Ok(None)
            };
            let file = if let Some(file) = open(root)? {
                file
            } else {
                let offline = prepare.context(crate::workers::InferenceError::MissingFiles)?;
                // Bound contention only. Downloads and worker reads have their own timeouts.
                let waiting = std::time::Instant::now();
                let wait = || {
                    phase(Phase::Waiting);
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
                let shared =
                    shared.filter(|peer| from_desktop || self.copies(peer, asset).next().is_some());
                let _desktop = if let Some(peer) = shared {
                    let desktop = if from_desktop { root } else { peer };
                    Some(assets::preparation(desktop, spec.sha256, &wait)?)
                } else {
                    None
                };
                check()?;
                integrity::safe_destination(root, relative)?;
                // Another waiter may have published a different snapshot.
                if let Some(file) = open(root)? {
                    files.push((asset, file));
                    continue;
                }
                let cached = shared.map(open).transpose()?.flatten();
                // Count this model's files together, including those already here.
                let done = files.iter().map(|(a, _)| a.size).sum::<u64>();
                let total = model.assets().iter().map(|a| a.size).sum();
                let downloading = |bytes: u64| phase(Phase::Downloading(done + bytes, total));
                if !offline && cached.is_none() {
                    downloading(0);
                }
                assets::fetch_observed(
                    &spec,
                    path.parent().unwrap(),
                    offline,
                    cached,
                    &|received| {
                        if let Some(bytes) = received {
                            downloading(bytes);
                        }
                        check()
                    },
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
    crate::platform::files::local(&exe)?;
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
