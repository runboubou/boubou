//! Model files, offline reuse and bounded downloads. Never selects or launches a worker.
mod download;
mod integrity;
use super::catalog::{Asset, Model};
use crate::{
    InferenceError, Unavailable,
    activity::{Phase, phase},
};
use anyhow::{Context, Result, ensure};
use download::Download;
#[cfg(test)]
pub(crate) use download::preparation_lock;
pub use download::{NoSpace, VerificationFailed, listen};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    sync::{
        LazyLock, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::SystemTime,
};

pub fn desktop_root() -> Result<PathBuf> {
    let data = dirs::data_dir()
        .context("Cannot locate Application Support.")?
        .join("boubou");
    integrity::safe_destination(&data, Path::new("desktop/qwen/install.lock"))?;
    Ok(data.join("desktop/qwen"))
}

/// Network bytes still needed for each digest. Files can change after the estimate,
/// so a transfer checks it again under the writer lock.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Missing(BTreeMap<&'static str, u64>);

impl Missing {
    pub(crate) fn bytes(&self) -> u64 {
        self.0.values().sum()
    }

    pub(crate) fn covers(&self, needed: &Self) -> bool {
        needed
            .0
            .iter()
            .all(|(digest, &bytes)| bytes <= self.limit(digest))
    }

    /// Ask for what the transfer really needs. A digest that is no longer missing stays out.
    pub(crate) fn expand(&mut self, reason: &Recheck) {
        if let Some(bytes) = self.0.get_mut(reason.digest.as_str()) {
            *bytes = reason.bytes.max(*bytes);
        }
    }

    fn limit(&self, digest: &str) -> u64 {
        self.0.get(digest).copied().unwrap_or(0)
    }
}

/// A transfer needs more bytes than were approved.
#[derive(Debug)]
pub(crate) struct Recheck {
    pub(super) digest: String,
    pub(super) bytes: u64,
}

impl std::fmt::Display for Recheck {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "The download now needs {} bytes.", self.bytes)
    }
}

impl std::error::Error for Recheck {}

/// The pinned download, without its URL.
fn pin(asset: &'static Asset) -> Result<Download<'static>> {
    Ok(Download {
        name: Path::new(asset.path)
            .file_name()
            .and_then(OsStr::to_str)
            .context("Missing model asset name")?,
        url: "",
        size: asset.size,
        sha256: asset.sha256,
    })
}

/// Discovery reads metadata. Dispatch verifies all selected digests.
pub(crate) struct Inventory {
    pub(crate) root: PathBuf,
    /// Wake unanswered prompts after another consumer publishes local files.
    pub(crate) published: AtomicU64,
    // Bounded by the catalog and the two eligible cache roots.
    rejected: Mutex<HashMap<PathBuf, Stamp>>,
}

/// A replacement can preserve both timestamps. This hint only suppresses
/// repeated checks of a rejected copy. Only a digest establishes validity.
#[derive(PartialEq)]
struct Stamp {
    digest: &'static str,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
    #[cfg(windows)]
    identity: (Option<u64>, Option<SystemTime>),
}

impl Inventory {
    pub(crate) fn new(cache: &Path) -> Self {
        Self {
            root: cache.join("qwen"),
            published: AtomicU64::new(0),
            rejected: Mutex::default(),
        }
    }

    // Different snapshots can pin the same bytes. Look only in known locations,
    // starting with the requested snapshot. Never scan user directories.
    fn copies<'a>(
        &'a self,
        root: &'a Path,
        asset: &'a Asset,
    ) -> impl Iterator<Item = (PathBuf, fs::Metadata)> + 'a {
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
                    download::open(&path).ok()?;
                }
                Some((path, meta))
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
            download::check_space(&self.root, total - done)?;
        }
        Ok(())
    }

    pub(crate) fn present(&self, model: Model, any_voice: bool) -> bool {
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

    // A queued game may probe after each heartbeat. Never hash an unchanged
    // corrupt file in a loop, and never hold the guard during file I/O.
    fn candidates<'a>(
        &'a self,
        root: &'a Path,
        asset: &'a Asset,
    ) -> impl Iterator<Item = (PathBuf, Stamp)> + 'a {
        self.copies(root, asset).filter_map(move |(path, meta)| {
            #[cfg(unix)]
            use std::os::unix::fs::MetadataExt;
            let stamp = Stamp {
                digest: asset.sha256,
                modified: meta.modified().ok(),
                #[cfg(unix)]
                identity: (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec()),
                #[cfg(windows)]
                identity: (
                    crate::platform::files::open_identified(&path)
                        .ok()
                        .map(|(_, id)| id),
                    meta.created().ok(),
                ),
            };
            let known_bad = self.rejected.lock().unwrap().get(&path) == Some(&stamp);
            (!known_bad).then_some((path, stamp))
        })
    }

    /// The other default cache can supply missing pins at launch.
    pub(crate) fn can_reuse(&self, model: Model) -> bool {
        let (_, peer) = self.peer();
        model.assets().into_iter().all(|asset| {
            self.candidates(&self.root, asset).next().is_some()
                || peer
                    .as_ref()
                    .is_some_and(|root| self.candidates(root, asset).next().is_some())
        })
    }

    /// Verify a changed candidate off the menu thread before retiring an offer.
    pub(crate) fn published_copy(
        &self,
        models: &[Model],
        missing: &Missing,
        check: &dyn Fn() -> Result<()>,
    ) -> bool {
        let (_, peer) = self.peer();
        models.iter().flat_map(|m| m.assets()).any(|asset| {
            if missing.limit(asset.sha256) == 0 {
                return false;
            }
            let Ok(spec) = pin(asset) else { return false };
            std::iter::once(&self.root).chain(peer.iter()).any(|root| {
                self.reusable(root, asset, &spec, check)
                    .is_ok_and(|file| file.is_some())
            })
        })
    }

    /// None means all pins verified in place. A zero-byte estimate still needs
    /// the writer to publish a complete partial or copy a verified peer file.
    pub(crate) fn missing(
        &self,
        models: &[Model],
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Option<Missing>> {
        self.missing_assets(models.iter().flat_map(|model| model.assets()), check)
    }

    fn missing_assets(
        &self,
        assets: impl Iterator<Item = &'static Asset>,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Option<Missing>> {
        let root = &self.root;
        let (_, peer) = self.peer();
        let mut seen = BTreeSet::new();
        let mut missing: Option<Missing> = None;
        let mut room = 0;
        for asset in assets {
            check()?;
            // The first snapshot receives the download. Later ones reuse it.
            if !seen.insert(asset.sha256) {
                continue;
            }
            integrity::safe_destination(root, Path::new(asset.path))?;
            let spec = pin(asset)?;
            let partial = root.join(format!("{}.part", asset.path));
            let kept = || {
                partial
                    .symlink_metadata()
                    .map_or(0, |m| m.len().min(asset.size))
            };
            // Another writer may be about to publish or replace a full partial.
            if kept() == asset.size {
                let _lock = download::preparation(root, asset.sha256, &|| {
                    phase(Phase::Waiting);
                    check()
                })?;
                if download::verified(&partial, &spec, check)?.is_some() {
                    missing.get_or_insert_default();
                    continue;
                }
            }
            // Read the partial before the final path, so a rename in between is not missed.
            let kept = kept();
            if self.reusable(root, asset, &spec, check)?.is_some() {
                continue;
            }
            let needed = missing.get_or_insert_default();
            room += asset.size - kept;
            let shared = match &peer {
                Some(peer) => self.reusable(peer, asset, &spec, check)?,
                None => None,
            };
            if shared.is_none() {
                // A full partial that failed verification starts over.
                let resumable = if kept < asset.size { kept } else { 0 };
                needed.0.insert(asset.sha256, asset.size - resumable);
            }
        }
        if room > 0 {
            fs::create_dir_all(root)?;
            download::check_space(root, room)?;
        }
        Ok(missing)
    }

    /// Downloads at most the approved bytes of each digest. Returns `Recheck` before asking a
    /// server for more. A long transfer elsewhere can be awaited until `check` fails.
    pub(crate) fn prepare_files(
        &self,
        models: &[Model],
        approved: &Missing,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        let assets: Vec<_> = models.iter().flat_map(|model| model.assets()).collect();
        self.files(&assets, std::time::Duration::MAX, check, &|asset| {
            Ok(Some(approved.limit(asset.sha256)))
        })?;
        Ok(())
    }

    pub(crate) fn open(
        &self,
        model: Model,
        access: Access,
        lock_wait: std::time::Duration,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Vec<(&'static Asset, fs::File)>> {
        self.files(&model.assets(), lock_wait, check, &|_| match access {
            Access::Inspect => anyhow::bail!(InferenceError::MissingFiles),
            Access::Reuse => Ok(None),
            Access::Download => Ok(Some(u64::MAX)),
        })
    }

    fn reusable(
        &self,
        root: &Path,
        asset: &'static Asset,
        spec: &Download<'_>,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Option<fs::File>> {
        for (path, stamp) in self.candidates(root, asset) {
            if let Some(file) = download::verified(&path, spec, check)? {
                return Ok(Some(file));
            }
            self.rejected.lock().unwrap().insert(path, stamp);
        }
        Ok(None)
    }

    /// `network` gives the most bytes to download for a missing asset, or None when offline.
    fn files(
        &self,
        assets: &[&'static Asset],
        lock_wait: std::time::Duration,
        check: &dyn Fn() -> Result<()>,
        network: &dyn Fn(&Asset) -> Result<Option<u64>>,
    ) -> Result<Vec<(&'static Asset, fs::File)>> {
        let root = &self.root;
        let (from_desktop, peer) = self.peer();
        let shared = peer.as_deref();
        let first = shared.filter(|_| from_desktop).unwrap_or(root);
        let mut files = Vec::new();
        for &asset in assets {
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
                url: &url,
                ..pin(asset)?
            };
            let path = root.join(relative);
            let open = |cache: &Path| self.reusable(cache, asset, &spec, check);
            let file = if let Some(file) = open(root)? {
                file
            } else {
                let network = network(asset)?;
                // Bound contention only. Downloads and worker reads have their own timeouts.
                let waiting = std::time::Instant::now();
                let wait = || {
                    phase(Phase::Waiting);
                    check()?;
                    ensure!(waiting.elapsed() < lock_wait, Unavailable::Busy);
                    Ok(())
                };
                // Always lock the CLI cache first. Hold Desktop's removal
                // lock from verification through copying in either direction.
                let _lock = download::preparation(first, spec.sha256, &wait)?;
                let shared =
                    shared.filter(|peer| from_desktop || self.copies(peer, asset).next().is_some());
                let _desktop = if let Some(peer) = shared {
                    let desktop = if from_desktop { root } else { peer };
                    Some(download::preparation(desktop, spec.sha256, &wait)?)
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
                // Count the requested files together, including those already here.
                let done = files.iter().map(|(a, _)| a.size).sum::<u64>();
                let total = assets.iter().map(|a| a.size).sum();
                let file = download::fetch_observed(
                    &spec,
                    path.parent().unwrap(),
                    network,
                    cached,
                    &|received| {
                        if let Some(bytes) = received {
                            phase(Phase::Downloading(done + bytes, total));
                        }
                        check()
                    },
                )
                .map_err(|e| {
                    if network.is_none() && !e.is::<crate::Cancelled>() && !e.is::<InferenceError>()
                    {
                        e.context(InferenceError::MissingFiles)
                    } else {
                        e
                    }
                })?;
                self.published.fetch_add(1, Ordering::Relaxed);
                file
            };
            files.push((asset, file));
        }
        Ok(files)
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Access {
    /// Inspect the selected cache without writing to it.
    Inspect,
    /// May import a local copy or recover a complete partial.
    Reuse,
    Download,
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
        let _lock = download::preparation_lock(&root)?;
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
