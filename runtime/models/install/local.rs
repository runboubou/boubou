//! Choose only the files required by the selected operation.
use super::*;
use crate::models::catalog::CLONER;

fn selection(model: Model) -> (&'static str, Preparation) {
    match (model, crate::stt::BACKEND) {
        (Model::Speech, _) => (POCKET_SPEECH_PROFILE, Preparation::PocketSpeech),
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

    pub fn state(&self, model: Model) -> (bool, u64) {
        let (id, mode) = selection(model);
        let Ok(selected) = selected_model_files(&self.files, &[id.to_owned()], mode) else {
            return (false, 0);
        };
        let bytes = selected.iter().map(|f| f.size).sum();
        let installed = !selected.is_empty()
            && require_model_profile(id, &self.files).is_ok()
            && selected.iter().all(|f| {
                self.root
                    .join(&f.path)
                    .symlink_metadata()
                    .is_ok_and(|m| m.is_file() && m.len() == f.size)
            });
        (installed, bytes)
    }
}

pub(crate) fn bundled(dir: &Path) -> Option<PathBuf> {
    let contents = dir.parent()?.parent()?;
    (cfg!(target_os = "macos") && contents.ends_with("Contents") && dir.ends_with("Resources/qwen"))
        .then(|| contents.join("Helpers/BouBou Runtime.app/Contents"))
        .filter(|runtime| runtime.join("MacOS/python3.11").is_file())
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
    ensure!(
        Command::new("/usr/bin/codesign")
            .args(["--verify", "--strict", "--deep"])
            .arg(app)
            .status()?
            .success(),
        "The local runtime failed signature verification."
    );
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
