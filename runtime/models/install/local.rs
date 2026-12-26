//! Choose only the files required by the selected operation.
use super::*;
use crate::models::catalog::CLONER;

pub fn desktop_root() -> Result<PathBuf> {
    let data = dirs::data_dir()
        .context("Cannot locate Application Support.")?
        .join("boubou");
    integrity::safe_destination(&data, Path::new("desktop/qwen/install.lock"))?;
    Ok(data.join("desktop/qwen"))
}

/// The desktop and local API keep separate lifetimes for their files. For a
/// shared digest, serialize the transfer on the API cache and copy the winner.
pub fn fetch_desktop(
    spec: &Download<'_>,
    relative: &Path,
    folder: &Path,
    observe: &dyn Fn(Option<u64>) -> Result<()>,
) -> Result<()> {
    let cache = dirs::cache_dir().map(|dir| dir.join("boubou/qwen"));
    let _lock = if let Some(root) = cache.as_deref()
        && crate::models::catalog::SPEECH
            .iter()
            .flat_map(|binding| binding.files())
            .any(|asset| asset.sha256 == spec.sha256)
    {
        integrity::safe_destination(root, Path::new("install.lock"))?;
        Some(assets::lock_while(root, &|| observe(None))?)
    } else {
        None
    };
    observe(None)?;
    assets::fetch_observed(
        spec,
        folder,
        false,
        cache.as_deref().map(|root| (root, relative)),
        observe,
    )?;
    Ok(())
}

fn selection(model: Model) -> (&'static str, Preparation) {
    match (model, crate::stt::BACKEND) {
        (Model::Speech(speech), _) => (speech.model, Preparation::PocketSpeech),
        (Model::Transcription, TranscriptionBackend::Whisper) => {
            (WHISPER_PROFILE, Preparation::WhisperOnly)
        }
        (Model::Transcription, TranscriptionBackend::Parakeet) => {
            (POCKET_SPEECH_PROFILE, Preparation::ParakeetOnly)
        }
        (Model::PrivateVoice, _) => (CLONER, Preparation::Full),
        (Model::Realtime(id), _) => (id, Preparation::Full),
    }
}

/// Prepares only the files that `model` reads, as `inventory` counts them.
pub(crate) fn prepare_model(
    model: Model,
    cache: &Path,
    offline: bool,
) -> Result<(PathBuf, Vec<PathBuf>)> {
    let (id, preparation) = selection(model);
    prepare_selected(id, &Voices::default(), cache, offline, preparation)
}

/// Discovery checks local metadata. Loading still verifies every requested digest.
pub(crate) struct Inventory {
    root: PathBuf,
    files: Vec<ModelFile>,
}

impl Inventory {
    pub fn new(cache: &Path) -> Self {
        let files = release_dir()
            .and_then(|dir| read_model_files(&dir))
            .unwrap_or_default();
        Self {
            root: cache.join("qwen"),
            files,
        }
    }

    /// Whether `model` is installed, and the memory in bytes that its worker is expected to need.
    pub fn state(&self, model: Model) -> (bool, u64) {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        if let Model::Speech(binding) = model {
            let installed = crate::tts::native::executable().is_ok()
                && binding.files().iter().all(|asset| {
                    integrity::safe_destination(&self.root, Path::new(asset.path)).is_ok()
                        && self
                            .root
                            .join(asset.path)
                            .symlink_metadata()
                            .is_ok_and(|m| m.is_file() && m.len() == asset.size)
                });
            return (installed, crate::tts::native::PEAK);
        }
        let voices = match model {
            Model::Realtime(id) => Voices::preset(id),
            _ => Voices::default(),
        };
        let (installed, files) = self.selected_state(model, &voices);
        let peak = match model {
            Model::Realtime(id) => conversation_peak(id, files),
            _ => files,
        };
        (installed, peak)
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    pub(crate) fn speech_files(
        &self,
        binding: &crate::models::catalog::Speech,
        offline: bool,
        lock_wait: std::time::Duration,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Vec<fs::File>> {
        use std::os::unix::fs::OpenOptionsExt;
        let root = &self.root;
        let desktop = desktop_root().ok();
        let mut files = Vec::new();
        for asset in binding.files() {
            check()?;
            let relative = Path::new(asset.path);
            integrity::safe_destination(root, relative)?;
            let (repo, object) = asset
                .path
                .strip_prefix("hub/models--")
                .and_then(|p| p.split_once("/snapshots/"))
                .context("Invalid speech asset")?;
            let url = format!(
                "https://huggingface.co/{}/resolve/{object}",
                repo.replace("--", "/")
            );
            let spec = Download {
                name: relative
                    .file_name()
                    .and_then(OsStr::to_str)
                    .context("Missing speech asset name")?,
                url: &url,
                size: asset.size,
                sha256: asset.sha256,
            };
            let path = root.join(relative);
            if !assets::verified(&path, &spec)? {
                integrity::safe_destination(root, Path::new("install.lock"))?;
                // Bound contention only. Downloads and worker reads have their own timeouts.
                let waiting = std::time::Instant::now();
                let _lock = assets::lock_while(root, &|| {
                    check()?;
                    ensure!(
                        waiting.elapsed() < lock_wait,
                        crate::workers::pool::Unavailable::Busy
                    );
                    Ok(())
                })?;
                check()?;
                integrity::safe_destination(root, relative)?;
                assets::fetch_observed(
                    &spec,
                    path.parent().unwrap(),
                    offline,
                    desktop.as_deref().map(|root| (root, relative)),
                    &|_| check(),
                )
                .map_err(|e| {
                    if offline && !e.is::<crate::Cancelled>() && !e.is::<crate::tts::SpeechError>()
                    {
                        e.context(crate::tts::SpeechError::MissingFiles)
                    } else {
                        e
                    }
                })?;
            }
            let file = fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(path)?;
            ensure!(file.metadata()?.is_file(), "Invalid speech file");
            files.push(file);
        }
        Ok(files)
    }

    fn selected_state(&self, model: Model, voices: &Voices) -> (bool, u64) {
        let (id, mode) = selection(model);
        let owners = owners(id, voices);
        let selected = selected_model_files(&self.files, &owners, mode).unwrap_or_default();
        let files: u64 = selected.iter().map(|f| f.size).sum();
        let installed = !selected.is_empty()
            && owners
                .iter()
                .all(|id| require_model_profile(id, &self.files).is_ok())
            && selected.iter().all(|f| {
                self.root
                    .join(&f.path)
                    .symlink_metadata()
                    .is_ok_and(|m| m.is_file() && m.len() == f.size)
            });
        (installed, files)
    }
}

/// Holds the memory of `model` for the worker that `command` starts, until that worker is gone.
/// Fails with `Unavailable::Capacity` if it does not fit beside this user's other workers.
pub(crate) fn reserve(command: &mut Command, model: Model, cache: &Path) -> Result<()> {
    let (_, bytes) = Inventory::new(cache).state(model);
    crate::workers::budget::reserve(command, bytes, bytes)
}

fn conversation_peak(id: &'static str, files: u64) -> u64 {
    files.max(profiles::Model(id).memory_gib().unwrap_or_default() << 30)
}

/// Reserve the actual voice state and readers selected for this launch, including the
/// Base weights that the clone editor opens alongside its recognizer.
pub fn reserve_conversation(
    command: &mut Command,
    id: &'static str,
    voices: &Voices,
    cache: &Path,
) -> Result<()> {
    let (_, files) = Inventory::new(cache).selected_state(Model::Realtime(id), voices);
    // A legacy preset can qualify on a machine with exactly its quoted RAM.
    // Check its files at solo startup, but charge its full peak to every peer.
    crate::workers::budget::reserve(command, conversation_peak(id, files), files)
}

pub(crate) fn bundled(dir: &Path) -> Option<PathBuf> {
    let contents = dir.parent()?.parent()?;
    (cfg!(target_os = "macos") && contents.ends_with("Contents") && dir.ends_with("Resources/qwen"))
        .then(|| contents.join("Helpers/BouBou Runtime.app/Contents"))
        .filter(|runtime| runtime.join("MacOS/python3.11").is_file())
}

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

/// A desktop helper is signed with the application. CLI archives pin the
/// separate executable in their build receipt. Source builds have neither.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub(crate) fn speech_worker() -> Result<PathBuf> {
    let exe = crate::tts::native::executable()?;
    if exe.ends_with("Contents/MacOS/boubou-pocket") {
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
                build["pocket_sha256"] == assets::sha256(fs::File::open(&exe)?, None)?,
                "The native speech worker does not match this build."
            );
        }
    }
    Ok(exe)
}

pub(super) fn host(dir: &Path) -> Result<Host> {
    if bundled(dir).is_some() {
        return Ok(Host::Mac {
            min_macos: "15".into(),
        });
    }
    Ok(runner(dir)?.host)
}

pub(super) fn prepare_bundled(
    id: &str,
    voices: &Voices,
    cache: &Path,
    offline: bool,
    mode: Preparation,
    dir: &Path,
    python: PathBuf,
) -> Result<(PathBuf, Vec<PathBuf>)> {
    let app = dir
        .ancestors()
        .nth(3)
        .context("Missing application bundle")?;
    verify_signature(app)?;
    let platform = host(dir)?;
    check_selection_host(&platform, mode)?;
    check_platform(&platform, mode)?;
    let root = cache.join("qwen");
    integrity::safe_destination(cache, Path::new("qwen/install.lock"))?;
    let _lock = assets::preparation_lock(&root)?;
    let files = model_files(id, dir)?;
    let owners = owners(id, voices);
    let selected = selected_model_files(&files, &owners, mode)?;
    prefetch_models(&selected, &root, offline)?;
    let paths = verified_model_paths(&owners, &root, &files, &selected, offline, mode)?;
    Ok((python, paths))
}

pub(crate) fn interpreter(installed: &Path) -> Command {
    if installed.ends_with("BouBou Runtime.app/Contents") {
        let mut command = Server::command(installed.join("MacOS/python3.11"));
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", dirs::home_dir().unwrap_or_default())
            .env("TMPDIR", env::temp_dir())
            .env("PYTHONHOME", installed.join("Resources"))
            .args(["-s", "-P", "-B"]);
        command
    } else {
        let mut command = Server::command(installed.join("bin/python3"));
        command.args(["-I", "-B"]);
        command
    }
}

#[test]
fn the_editor_reserves_its_reader_and_recognizer_once() {
    let root = env::temp_dir().join(format!("boubou-clone-inventory-{}", std::process::id()));
    let voices = Voices::local(CLONE, None, &root);
    let base = base(crate::voices::model()).unwrap();
    let file = |profiles: &[&str], size| {
        serde_json::from_value(
            json!({"path": format!("weights-{size}"), "url": "https://example.invalid",
            "sha256": "digest", "size": size, "profiles": profiles}),
        )
        .unwrap()
    };
    let inventory = Inventory {
        root,
        files: vec![
            file(&[CLONE], 1),
            file(&[base], 2),
            file(&[CLONE, base], 4),
            file(&["other"], 8),
        ],
    };
    assert_eq!(
        inventory.selected_state(Model::Realtime(CLONE), &voices).1,
        7
    );
}
