//! Model files, offline reuse and bounded downloads. Never selects or launches a worker.
mod download;
mod integrity;
pub(crate) mod records;
use super::catalog::{Asset, Generator, Model};
use crate::{
    InferenceError, Unavailable,
    activity::{Phase, phase},
};
use anyhow::{Context, Result, ensure};
use download::Download;
pub(crate) use download::abandonable;
#[cfg(test)]
pub(crate) use download::preparation_lock;
pub use download::{NoSpace, VerificationFailed, listen};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    ffi::OsStr,
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::{
        LazyLock, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

fn waiting(limit: Duration, check: &dyn Fn() -> Result<()>) -> impl Fn() -> Result<()> {
    let start = Instant::now();
    move || {
        phase(Phase::Waiting);
        check()?;
        if start.elapsed() >= limit {
            return Err(Unavailable::Busy).context("Timed out waiting for model files");
        }
        Ok(())
    }
}

// Only verified local handles from this attempt. Never retain them across a prompt or pause.
#[derive(Default)]
pub(crate) struct Verified(HashMap<String, (u64, fs::File)>);

impl Verified {
    fn insert(&mut self, asset: Asset<&str>, file: fs::File) {
        self.0.insert(asset.sha256.to_owned(), (asset.size, file));
    }
}

type Probe<'a> = &'a dyn Fn(&Model, &fs::File) -> Result<()>;

pub(super) fn root(cache: &Path) -> PathBuf {
    cache.join("qwen")
}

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
pub(crate) struct Missing(BTreeMap<String, u64>);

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

// Hub names never become local paths. A dynamic file has exactly one
// address in this cache, independent of repository, spelling or revision.
fn location(asset: Asset<&str>) -> PathBuf {
    if asset.path.starts_with("hf.co/") {
        Path::new("blobs").join(asset.sha256)
    } else {
        asset.path.into()
    }
}

fn url(asset: Asset<&str>) -> Result<String> {
    if let Some(path) = asset.path.strip_prefix("hf.co/") {
        return Ok(format!("https://huggingface.co/{path}"));
    }
    let (repo, object) = asset
        .path
        .strip_prefix("hub/models--")
        .and_then(|p| p.split_once("/snapshots/"))
        .context("Invalid model asset")?;
    let (owner, name) = repo.split_once("--").context("Invalid model repository")?;
    Ok(format!(
        "https://huggingface.co/{owner}/{name}/resolve/{object}"
    ))
}

/// The pinned download, without its URL.
fn pin(asset: Asset<&str>) -> Result<Download<'_>> {
    let name = Path::new(asset.path)
        .file_name()
        .and_then(OsStr::to_str)
        .context("Missing model asset name")?;
    Ok(Download {
        name,
        file: if asset.path.starts_with("hf.co/") {
            asset.sha256
        } else {
            name
        },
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
    // A hint only. Discard old negative results to bound unlisted origins.
    rejected: Mutex<HashMap<PathBuf, Stamp>>,
}

/// A replacement can preserve both timestamps. This hint only suppresses
/// repeated checks of a rejected copy. Only a digest establishes validity.
#[derive(PartialEq)]
struct Stamp {
    digest: String,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
    #[cfg(windows)]
    identity: (Option<u64>, Option<SystemTime>),
}

impl Inventory {
    pub(crate) fn new(cache: &Path) -> Self {
        Self {
            root: root(cache),
            published: AtomicU64::new(0),
            rejected: Mutex::default(),
        }
    }

    // Different snapshots can pin the same bytes. Look only in known locations,
    // starting with the requested snapshot. Never scan user directories.
    fn copies<'a>(
        &'a self,
        root: &'a Path,
        asset: Asset<&'a str>,
    ) -> impl Iterator<Item = (PathBuf, fs::Metadata)> + 'a {
        static PATHS: LazyLock<HashMap<&str, BTreeSet<&str>>> = LazyLock::new(|| {
            let mut paths = HashMap::new();
            for file in Model::catalogued().flat_map(|model| model.catalog_assets()) {
                paths
                    .entry(file.sha256)
                    .or_insert_with(BTreeSet::new)
                    .insert(file.path);
            }
            paths
        });
        let requested = location(asset);
        let skip = requested.clone();
        let others = PATHS
            .get(asset.sha256)
            .into_iter()
            .flatten()
            .map(PathBuf::from);
        std::iter::once(requested.clone())
            .chain(
                others
                    .chain(std::iter::once(Path::new("blobs").join(asset.sha256)))
                    .filter(move |path| path != &skip),
            )
            .filter_map(move |relative| {
                integrity::safe_destination(root, &relative).ok()?;
                let path = root.join(&relative);
                let meta = path.symlink_metadata().ok()?;
                if !meta.is_file() || meta.len() != asset.size {
                    return None;
                }
                // Unusable alternate copies must not prevent a fresh download.
                if root != self.root || relative != requested {
                    download::open(&path).ok()?;
                }
                Some((path, meta))
            })
    }

    pub(crate) fn progress(&self, selection: &super::catalog::Selection) -> Result<(u64, u64)> {
        let root = &self.root;
        let (mut done, mut total) = (0, 0);
        // Standalone sessions never transfer unlisted files. Their launch
        // reports missing pins directly, without allocating download space.
        for model in selection.models().filter(|m| m.pin().is_none()) {
            for asset in model.assets() {
                let relative = location(asset);
                integrity::safe_destination(root, &relative)?;
                done += if self.copies(root, asset).next().is_some() {
                    asset.size
                } else {
                    root.join(format!("{}.part", relative.display()))
                        .symlink_metadata()
                        .map_or(0, |m| m.len().min(asset.size))
                };
                total += asset.size;
            }
        }
        Ok((done, total))
    }

    pub(crate) fn check_space(&self, selection: &super::catalog::Selection) -> Result<()> {
        let (done, total) = self.progress(selection)?;
        if done < total {
            fs::create_dir_all(&self.root)?;
            download::check_space(&self.root, total - done)?;
        }
        Ok(())
    }

    pub(crate) fn present(&self, model: &Model, any_voice: bool) -> bool {
        let present = |asset: Asset<&str>| self.copies(&self.root, asset).next().is_some();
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
        asset: Asset<&'a str>,
    ) -> impl Iterator<Item = (PathBuf, Stamp)> + 'a {
        self.copies(root, asset).filter_map(move |(path, meta)| {
            #[cfg(unix)]
            use std::os::unix::fs::MetadataExt;
            let stamp = Stamp {
                digest: asset.sha256.to_owned(),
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

    /// Reuse only sources the caller can import, excluding known damaged copies.
    pub(crate) fn can_reuse(&self, model: &Model, allow_peer: bool) -> bool {
        if model.preview_only() {
            return false;
        }
        let peer = allow_peer.then(|| self.peer().1).flatten();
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
        models.iter().flat_map(Model::assets).any(|asset| {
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
    #[cfg(test)]
    pub(crate) fn missing(
        &self,
        models: &[Model],
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Option<Missing>> {
        self.missing_assets(
            models.iter().flat_map(Model::assets),
            &mut Verified::default(),
            check,
        )
    }

    fn missing_assets<'a>(
        &self,
        assets: impl Iterator<Item = Asset<&'a str>>,
        ready: &mut Verified,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Option<Missing>> {
        let root = &self.root;
        let (_, peer) = self.peer();
        let mut seen = BTreeMap::new();
        let mut missing: Option<Missing> = None;
        let mut room = 0;
        for asset in assets {
            check()?;
            // The first snapshot receives the download. Later ones reuse it.
            if let Some(size) = seen.insert(asset.sha256, asset.size) {
                ensure!(
                    size == asset.size,
                    "Inconsistent lengths for one model digest"
                );
                continue;
            }
            let relative = location(asset);
            integrity::safe_destination(root, &relative)?;
            let spec = pin(asset)?;
            let partial = root.join(format!("{}.part", relative.display()));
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
            if let Some(file) = self.reusable(root, asset, &spec, check)? {
                ready.insert(asset, file);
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
                needed
                    .0
                    .insert(asset.sha256.to_owned(), asset.size - resumable);
            }
        }
        if room > 0 {
            fs::create_dir_all(root)?;
            download::check_space(root, room)?;
        }
        Ok(missing)
    }

    // A cached file may have failed its native check. Only publication
    // establishes that this host has accepted a new text binding.
    pub(crate) fn check_probe(&self, model: &Model) -> Result<()> {
        if matches!(model, Model::Generation(b) if b.reader == Generator::Gguf) {
            records::prepared(&self.root, model.id())?;
        }
        Ok(())
    }

    // A stored record already passed its versioned reader's check. A new
    // text binding needs a native check after releasing the asset writers
    // and before taking the record writer.
    pub(crate) fn probe_new(
        &self,
        model: &Model,
        files: &[(Asset<&str>, fs::File)],
        probe: Probe<'_>,
    ) -> Result<()> {
        if self.check_probe(model).is_err() {
            let (_, file) = files.first().context("Missing GGUF weights")?;
            probe(model, file).with_context(|| model.clone())?;
        }
        Ok(())
    }

    /// One Desktop attempt. Returning an estimate drops all locks and handles
    /// before the caller waits for approval. Resume starts with a fresh check.
    pub(crate) fn prepare_files(
        &self,
        models: &[Model],
        approved: &Missing,
        retry: Option<&Recheck>,
        probe: Probe<'_>,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Option<Missing>> {
        let records = records::Pending::begin(&self.root, models, Duration::MAX, check)?;
        let assets: Vec<_> = models.iter().flat_map(Model::assets).collect();
        let mut ready = Verified::default();
        if let Some(mut needed) = self.missing_assets(assets.iter().copied(), &mut ready, check)? {
            if let Some(reason) = retry {
                needed.expand(reason);
            }
            if !approved.covers(&needed) {
                return Ok(Some(needed));
            }
        }
        let mut files = self.files(
            &assets,
            &ready,
            Duration::MAX,
            check,
            Access::Approved(approved),
        )?;
        let mut remaining = files.as_mut_slice();
        for model in models {
            let (bound, rest) = remaining.split_at_mut(model.assets().len());
            if let Some(pin) = model.pin() {
                super::pin::inspect::files(pin, bound, check).with_context(|| model.clone())?;
                self.probe_new(model, bound, probe)?;
            }
            remaining = rest;
        }
        check()?;
        records.publish(check)?;
        Ok(None)
    }

    /// The reader cannot be selected until the CLI has the verified file.
    /// Keep that handle for inspection, just as in Desktop preparation.
    pub(crate) fn author(
        &self,
        asset: Asset<&str>,
        data: Option<&[u8]>,
        identify: impl FnOnce(&mut fs::File) -> Result<Model>,
        probe: Probe<'_>,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<(Model, Verified)> {
        let wait = Duration::from_secs(300);
        // On a read-only preseeded cache the installation lock may not exist.
        // Allow an exact hit only. Never publish, copy or probe without a guard.
        let keep = download::retain(&self.root, &waiting(wait, check));
        let access = match keep {
            Ok(_) => data.map_or(Access::Download, Access::Import),
            Err(ref error)
                if error.downcast_ref::<std::io::Error>().is_some_and(|e| {
                    matches!(
                        e.kind(),
                        std::io::ErrorKind::ReadOnlyFilesystem
                            | std::io::ErrorKind::PermissionDenied
                    )
                }) && !self.root.join("install.lock").try_exists()? =>
            {
                Access::Inspect
            }
            Err(error) => return Err(error),
        };
        let mut files = match self.files(&[asset], &Verified::default(), wait, check, access) {
            Err(e) if matches!(e.downcast_ref(), Some(InferenceError::MissingFiles)) => {
                return Err(keep.err().unwrap_or(e));
            }
            result => result?,
        };
        let model = identify(&mut files[0].1)?;
        match keep {
            Ok(_guard) => {
                let records =
                    records::Pending::begin(&self.root, std::slice::from_ref(&model), wait, check)?;
                self.probe_new(&model, &files, probe)?;
                check()?;
                records.publish(check)?;
            }
            Err(error) => {
                records::prepared(&self.root, model.id()).map_err(|_| error)?;
                check()?;
            }
        }
        let (asset, file) = files.remove(0);
        let mut ready = Verified::default();
        ready.insert(asset, file);
        Ok((model, ready))
    }

    pub(crate) fn open<'a>(
        &self,
        model: &'a Model,
        access: Access<'_>,
        lock_wait: Duration,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Vec<(Asset<&'a str>, fs::File)>> {
        self.open_with(model, access, lock_wait, &Verified::default(), check)
    }

    pub(crate) fn open_with<'a>(
        &self,
        model: &'a Model,
        access: Access<'_>,
        lock_wait: Duration,
        ready: &Verified,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Vec<(Asset<&'a str>, fs::File)>> {
        let mut files = self.files(&model.assets(), ready, lock_wait, check, access)?;
        if let Some(pin) = model.pin() {
            super::pin::inspect::files(pin, &mut files, check)?;
        }
        Ok(files)
    }

    pub(crate) fn stage(
        &self,
        model: &Model,
        bundle: bool,
        access: Access<'_>,
        wait: Duration,
        probe: Probe<'_>,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        let records =
            records::Pending::begin(&self.root, std::slice::from_ref(model), wait, check)?;
        let files = self
            .open(model, access, wait, check)
            .with_context(|| model.clone())?;
        self.probe_new(model, &files, probe)?;
        drop(files);
        // All voices share the inspected base. Open one additional speaker
        // at a time so even a long list needs only one extra file handle.
        if bundle
            && model.pin().is_some()
            && let Model::Speech(selected) = model
        {
            for speaker in selected
                .variants()
                .filter(|s| s.voice() != selected.voice())
            {
                let binding = Model::Speech(speaker);
                let asset = binding.assets().pop().context("Missing speaker file")?;
                let mut files = self.files(&[asset], &Verified::default(), wait, check, access)?;
                let mut data = vec![0; usize::try_from(asset.size)?];
                files[0].1.read_exact(&mut data)?;
                super::pin::inspect::speaker(selected.reader, &data)?;
            }
        }
        check()?;
        records.publish(check)
    }

    fn reusable(
        &self,
        root: &Path,
        asset: Asset<&str>,
        spec: &Download<'_>,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Option<fs::File>> {
        for (path, stamp) in self.candidates(root, asset) {
            if let Some(file) = download::verified(&path, spec, check)? {
                return Ok(Some(file));
            }
            let mut rejected = self.rejected.lock().unwrap();
            if rejected.len() >= 1024 {
                rejected.clear();
            }
            rejected.insert(path, stamp);
        }
        Ok(None)
    }

    fn files<'a>(
        &self,
        assets: &[Asset<&'a str>],
        ready: &Verified,
        lock_wait: Duration,
        check: &dyn Fn() -> Result<()>,
        access: Access<'_>,
    ) -> Result<Vec<(Asset<&'a str>, fs::File)>> {
        let root = &self.root;
        let (from_desktop, peer) = self.peer();
        let shared = peer.as_deref();
        let first = shared.filter(|_| from_desktop).unwrap_or(root);
        let mut files = Vec::new();
        for &asset in assets {
            check()?;
            let destination = location(asset);
            let relative = destination.as_path();
            integrity::safe_destination(root, relative)?;
            if let Some((size, file)) = ready.0.get(asset.sha256) {
                ensure!(
                    *size == asset.size,
                    "Inconsistent lengths for one model digest"
                );
                files.push((asset, file.try_clone()?));
                continue;
            }
            let url = url(asset)?;
            let spec = Download {
                url: &url,
                ..pin(asset)?
            };
            let path = root.join(relative);
            let open = |cache: &Path| self.reusable(cache, asset, &spec, check);
            let file = if let Some(file) = open(root)? {
                file
            } else {
                let network = access
                    .allowance(asset.sha256)
                    .with_context(|| format!("Cannot verify {}", spec.name))?;
                // Bound contention only. Downloads and worker reads have their own timeouts.
                let wait = waiting(lock_wait, check);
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
                let mut source = access;
                let mut peer_file;
                let cached: Option<&mut dyn Read> = if let Access::Import(bytes) = &mut source {
                    Some(bytes)
                } else {
                    peer_file = shared.map(open).transpose()?.flatten();
                    peer_file.as_mut().map(|file| file as &mut dyn Read)
                };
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
pub(crate) enum Access<'a> {
    /// Inspect the selected cache without writing to it.
    Inspect,
    /// May import a local copy or recover a complete partial.
    Reuse,
    Download,
    Approved(&'a Missing),
    Import(&'a [u8]),
}

impl Access<'_> {
    fn allowance(self, digest: &str) -> Result<Option<u64>> {
        match self {
            Self::Inspect => anyhow::bail!(InferenceError::MissingFiles),
            Self::Reuse | Self::Import(_) => Ok(None),
            Self::Approved(approved) => Ok(Some(approved.limit(digest))),
            Self::Download => Ok(Some(u64::MAX)),
        }
    }
}

#[cfg(any(windows, test, feature = "test-support"))]
fn installed_files(cache: &Path) -> impl Iterator<Item = PathBuf> + '_ {
    let root = root(cache);
    let mut paths = Model::catalogued()
        .flat_map(|model| model.catalog_assets())
        .flat_map(|a| [a.path.to_owned(), format!("{}.part", a.path)])
        .collect::<std::collections::BTreeSet<_>>();
    for name in ["blobs", "records"] {
        if integrity::safe_destination(&root, &Path::new(name).join("entry")).is_err() {
            continue;
        }
        for entry in fs::read_dir(root.join(name))
            .into_iter()
            .flatten()
            .flatten()
        {
            let Some(file) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let key = file.strip_suffix(".part").unwrap_or(&file);
            if super::pin::lower_hex(key, 64)
                || (name == "records" && (file == "new.part" || records::name_key(&file).is_some()))
            {
                paths.insert(format!("{name}/{file}"));
            }
        }
    }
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
    let root = root(cache);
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
