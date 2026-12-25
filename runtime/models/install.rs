//! Verify, prepare and start the requested local models.
use crate::workers::unix::{PrivateApi, Server};
mod incremental;
use crate::models::{decision, integrity};
#[cfg(test)]
use crate::profiles::speaks_now;
pub use crate::profiles::{
    LANGUAGES, OMNIVOICE, Reader, VOXCPM, base, clones, packaged, reader, release_dir, unaccepted,
    whisper,
};
#[cfg(test)]
use crate::voices as library;
pub use crate::voices::selection::{CLONE, Voices, speech, uses_packaged_llm, voices};
use crate::voices::selection::{allow_language_hint, language};
use crate::{
    assets,
    profiles::{self, Download},
    progress::{self, Step},
};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::json;
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

#[derive(Deserialize)]
struct Runner {
    url: Option<String>,
    size: u64,
    sha256: String,
    /// Digest of the installed tree, so each start checks it without re-reading the archive.
    tree_sha256: String,
    #[serde(default)]
    entries: Vec<incremental::Entry>,
    #[serde(flatten)]
    host: Host,
}

/// The computer a runner was built for, with the minimum versions its build recorded.
#[derive(Deserialize)]
#[serde(untagged)]
enum Host {
    Mac {
        min_macos: String,
    },
    /// x86-64 Linux, with an NVIDIA driver that supports the CUDA libraries of the full runner.
    Cuda {
        /// Empty for the CPU runner.
        #[serde(default)]
        min_nvidia_driver: String,
        min_glibc: String,
    },
}

impl Host {
    /// The packaged script, beside the runner manifest, that serves the conversation.
    fn entry(&self) -> &'static str {
        match self {
            Self::Mac { .. } => "mac.py",
            Self::Cuda { .. } => "cuda.py",
        }
    }

    fn speech_entry(&self) -> &'static str {
        match self {
            Self::Mac { .. } => self.entry(),
            Self::Cuda { .. } => "pocket_speech.py",
        }
    }
}

impl Runner {
    fn archive(&self) -> Download<'_> {
        Download {
            name: "runner.tar.gz",
            url: self.url.as_deref().unwrap_or_default(),
            size: self.size,
            sha256: &self.sha256,
        }
    }
}

fn runner(dir: &Path) -> Result<Runner> {
    read_runner(&dir.join("runtime.json"))
}

/// The runner that `preparation` installs. Speech and transcription on Linux need no GPU, so they get
/// a runner without the CUDA libraries, unless the full one is already installed.
fn runner_for(preparation: Preparation, dir: &Path, root: &Path) -> Result<Runner> {
    let full = runner(dir)?;
    if matches!(full.host, Host::Cuda { .. })
        && preparation.cpu_on_linux()
        && !runtime_dir(root, &full)?.join("installed").is_dir()
    {
        return read_runner(&dir.join("runtime-cpu.json"));
    }
    Ok(full)
}

fn read_runner(manifest: &Path) -> Result<Runner> {
    let bytes = fs::read(manifest).context(
        "This build does not include a modular runtime manifest. Use a Boubou package with the modular runtime.",
    )?;
    let runner: Runner =
        serde_json::from_slice(&bytes).context("Invalid packaged modular runtime manifest")?;
    let digest = |text: &str| text.len() == 64 && text.bytes().all(|c| c.is_ascii_hexdigit());
    ensure!(
        runner
            .url
            .as_ref()
            .is_none_or(|url| url.starts_with("https://"))
            && digest(&runner.sha256)
            && digest(&runner.tree_sha256)
            && runner.size > 0,
        "Invalid packaged modular runtime manifest"
    );
    incremental::validate(&runner.entries, runner.size)?;
    Ok(runner)
}

fn version(text: &str) -> Result<(u32, u32, u32)> {
    let mut parts = text.trim().split('.');
    let major = parts.next().context("Missing version number")?.parse()?;
    let minor = parts.next().unwrap_or("0").parse()?;
    let patch = parts.next().unwrap_or("0").parse()?;
    Ok((major, minor, patch))
}

pub fn macos_version() -> Result<(u32, u32, u32)> {
    let os = Command::new("/usr/bin/sw_vers")
        .arg("-productVersion")
        .output()?;
    ensure!(
        os.status.success(),
        "Cannot determine the installed macOS version"
    );
    version(std::str::from_utf8(&os.stdout)?)
}

/// The loaded kernel module's version, such as 595.84 in
/// "NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  595.84  Release Build ...".
fn nvidia_driver(text: &str) -> Option<&str> {
    text.split_whitespace()
        .find(|word| word.contains('.') && word.bytes().all(|c| c.is_ascii_digit() || c == b'.'))
}

#[cfg(target_os = "linux")]
fn glibc_version() -> Result<(u32, u32, u32)> {
    let text = unsafe { std::ffi::CStr::from_ptr(libc::gnu_get_libc_version()) };
    version(text.to_str()?)
}

#[cfg(not(target_os = "linux"))]
fn glibc_version() -> Result<(u32, u32, u32)> {
    anyhow::bail!("glibc is only available on Linux")
}

/// Each card's compute capability, such as "8.6", on its own line. Empty without nvidia-smi, and
/// when the person chose cards for CUDA, because nvidia-smi can number them differently.
fn compute_capabilities() -> String {
    if env::var_os("CUDA_VISIBLE_DEVICES").is_some() {
        return String::new();
    }
    Command::new("nvidia-smi")
        .args(["--query-gpu=compute_cap", "--format=csv,noheader"])
        .output()
        .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
        .unwrap_or_default()
}

/// llama.cpp ships ready GPU code from compute capability 8.6 (RTX 30) on. The driver compiles
/// it for older cards, which only works from the branch of the build's CUDA version: R615 for 13.4.
fn needed_driver<'a>(min_nvidia_driver: &'a str, capabilities: &str) -> &'a str {
    let compiles = capabilities
        .lines()
        .any(|card| version(card).is_ok_and(|card| card < (8, 6, 0)));
    if compiles { "615" } else { min_nvidia_driver }
}

// Runs before any download, so an unsupported computer does not fetch gigabytes first.
fn check_host(runner: &Runner) -> Result<()> {
    check_host_for(runner, Preparation::Full)
}

fn check_linux_requirements(
    min_glibc: &str,
    min_nvidia_driver: &str,
    preparation: Preparation,
    installed_glibc: (u32, u32, u32),
    driver: impl FnOnce() -> Result<String>,
) -> Result<()> {
    ensure!(
        installed_glibc >= version(min_glibc)?,
        "This modular runtime requires glibc {min_glibc} or later, for example Ubuntu 24.04."
    );
    if !preparation.cpu_on_linux() {
        let text = driver()?;
        let driver = nvidia_driver(&text).context("Cannot read the NVIDIA driver version")?;
        ensure!(
            version(driver)? >= version(min_nvidia_driver)?,
            "The modular runtime requires NVIDIA driver {min_nvidia_driver} or later, but {driver} is loaded. Update the driver and retry."
        );
    }
    Ok(())
}

fn check_host_for(runner: &Runner, preparation: Preparation) -> Result<()> {
    match &runner.host {
        Host::Mac { min_macos } => {
            ensure!(
                cfg!(all(target_os = "macos", target_arch = "aarch64")),
                "The modular runtime requires an Apple Silicon Mac."
            );
            ensure!(
                macos_version()? >= version(min_macos)?,
                "This modular runtime requires macOS {min_macos} or later."
            );
        }
        Host::Cuda {
            min_nvidia_driver,
            min_glibc,
        } => {
            let driver = if preparation.cpu_on_linux() {
                ensure!(
                    cfg!(all(target_os = "linux", target_arch = "x86_64")),
                    "This CPU-only modular runtime requires x86-64 Linux."
                );
                min_nvidia_driver
            } else {
                ensure!(
                    cfg!(all(target_os = "linux", target_arch = "x86_64")),
                    "This modular runtime requires x86-64 Linux with an NVIDIA GPU."
                );
                needed_driver(min_nvidia_driver, &compute_capabilities())
            };
            check_linux_requirements(min_glibc, driver, preparation, glibc_version()?, || {
                fs::read_to_string("/proc/driver/nvidia/version")
                        .context("The modular runtime on Linux requires an NVIDIA GPU, and no NVIDIA driver is loaded.")
            })?;
        }
    }
    Ok(())
}

fn runtime_dir(root: &Path, runner: &Runner) -> Result<PathBuf> {
    let relative = Path::new("runtimes").join(&runner.sha256);
    integrity::safe_destination(root, &relative.join("runner.tar.gz"))?;
    Ok(root.join(relative))
}

/// The verified runner archive: downloaded into the cache, or bundled beside the binary.
fn archive(runner: &Runner, dir: &Path, engine: &Path, offline: bool) -> Result<PathBuf> {
    if runner.url.is_some() {
        return assets::fetch(&runner.archive(), engine, offline);
    }
    let archive = dir.join("runner.tar.gz");
    ensure!(
        assets::verified(&archive, &runner.archive())?,
        "The bundled Python interpreter failed verification. Reinstall the package."
    );
    Ok(archive)
}

/// Checks, and online completes, the model files `id` and its voices need.
fn verified_models(
    owners: &[String],
    root: &Path,
    files: &[ModelFile],
    selected: &[&ModelFile],
    offline: bool,
) -> Result<()> {
    for owner in owners {
        require_model_profile(owner, files)?;
        verify_selected(owner, root, files, selected.iter().copied(), Some(offline))?;
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Preparation {
    Full,
    WhisperOnly,
    PocketSpeech,
    ParakeetOnly,
    SpeechTranscription,
    LinuxSpeechTranscription,
}

impl Preparation {
    /// Whether it runs without a GPU on Linux.
    fn cpu_on_linux(self) -> bool {
        matches!(
            self,
            Self::PocketSpeech | Self::ParakeetOnly | Self::LinuxSpeechTranscription
        )
    }
}

fn verified_model_paths(
    owners: &[String],
    root: &Path,
    files: &[ModelFile],
    selected: &[&ModelFile],
    offline: bool,
    preparation: Preparation,
) -> Result<Vec<PathBuf>> {
    if preparation == Preparation::SpeechTranscription {
        ensure!(
            matches!(owners, [id] if id == POCKET_SPEECH_PROFILE),
            "Unsupported speech and transcription profile"
        );
        ensure!(
            selected.len() == POCKET_SPEECH_ASSET_COUNT + 10,
            "Incomplete speech and transcription inventory"
        );
        let (speech, transcription) = selected.split_at(POCKET_SPEECH_ASSET_COUNT);
        verified_models(owners, root, files, speech, offline)?;
        verified_models(
            &[WHISPER_PROFILE.to_owned()],
            root,
            files,
            transcription,
            offline,
        )?;
    } else if preparation == Preparation::LinuxSpeechTranscription {
        ensure!(
            matches!(owners, [id] if id == POCKET_SPEECH_PROFILE),
            "Unsupported speech and transcription profile"
        );
        ensure!(
            selected.len() == POCKET_SPEECH_ASSET_COUNT + 1,
            "Incomplete speech and transcription inventory"
        );
        let (speech, transcription) = selected.split_at(POCKET_SPEECH_ASSET_COUNT);
        verified_models(owners, root, files, speech, offline)?;
        verified_models(owners, root, files, transcription, offline)?;
    } else {
        verified_models(owners, root, files, selected, offline)?;
    }
    Ok(if preparation != Preparation::Full {
        selected.iter().map(|file| file.path.clone()).collect()
    } else {
        Vec::new()
    })
}

fn prefetch_models(selected: &[&ModelFile], root: &Path, offline: bool) -> Result<()> {
    for f in selected {
        integrity::safe_destination(root, &f.path)?;
        let path = root.join(&f.path);
        assets::prefetch(
            &f.download()?,
            path.parent().context("Missing asset directory")?,
            offline,
        )?;
    }
    Ok(())
}

/// Offline, a missing or damaged file needs one start that may download. `pull` is not enough:
/// it fetches no voice other than the model's own.
fn missing(id: &str, offline: bool, error: anyhow::Error) -> anyhow::Error {
    if offline {
        error.context(format!(
            "Cannot prepare {id} offline. Run it once without --offline"
        ))
    } else {
        error
    }
}

fn tree_matches(installed: &Path, tree: &str) -> Result<bool> {
    Ok(integrity::tree_digest(installed)?.as_deref() == Some(tree))
}

fn check_selection_host(host: &Host, preparation: Preparation) -> Result<()> {
    if matches!(
        preparation,
        Preparation::ParakeetOnly | Preparation::LinuxSpeechTranscription
    ) {
        ensure!(
            matches!(host, Host::Cuda { .. }),
            "This preparation requires the Linux modular runtime."
        );
    }
    if !matches!(host, Host::Mac { .. }) {
        match preparation {
            Preparation::Full => {}
            Preparation::WhisperOnly => {
                anyhow::bail!("Whisper-only preparation requires the macOS modular runtime.")
            }
            Preparation::PocketSpeech
            | Preparation::ParakeetOnly
            | Preparation::LinuxSpeechTranscription => {}
            Preparation::SpeechTranscription => {
                anyhow::bail!(
                    "Speech and transcription preparation requires the macOS modular runtime."
                )
            }
        }
    }
    Ok(())
}

pub fn prepare(id: &str, voices: &Voices, cache: &Path, offline: bool) -> Result<PathBuf> {
    Ok(prepare_selected(id, voices, cache, offline, Preparation::Full)?.0)
}

fn prepare_selected(
    id: &str,
    voices: &Voices,
    cache: &Path,
    offline: bool,
    preparation: Preparation,
) -> Result<(PathBuf, Vec<PathBuf>)> {
    let dir = release_dir()?;
    let root = cache.join("qwen");
    let runner = runner_for(preparation, &dir, &root)?;
    check_selection_host(&runner.host, preparation)?;
    check_host_for(&runner, preparation)?;
    integrity::safe_destination(cache, Path::new("qwen/install.lock"))?;
    let _lock = assets::preparation_lock(&root)?;
    let engine = runtime_dir(&root, &runner)?;
    let installed = engine.join("installed");
    // The tree digest covers every installed file, so the archive is needed only to install.
    let mut current = tree_matches(&installed, &runner.tree_sha256)?;
    // Download everything first, then verify everything, so startup reads as two clear steps.
    progress::step(Step::Download);
    let mut prefetch_runtime = || -> Result<()> {
        if !current {
            current = incremental::install(&runner, &root, &installed, offline);
        }
        if !current && runner.url.is_some() {
            assets::prefetch(&runner.archive(), &engine, offline)?;
        }
        Ok(())
    };
    let select_before_runtime = matches!(
        preparation,
        Preparation::SpeechTranscription | Preparation::LinuxSpeechTranscription
    ) || (matches!(
        preparation,
        Preparation::PocketSpeech | Preparation::ParakeetOnly
    ) && matches!(runner.host, Host::Cuda { .. }));
    if !select_before_runtime {
        prefetch_runtime()?;
    }
    let files = model_files(id, &dir)?;
    let owner_ids = owners(id, voices);
    let selected = selected_model_files(&files, &owner_ids, preparation)?;
    // Reject invalid combined and Linux speech receipts before runtime or model prefetch.
    if select_before_runtime {
        prefetch_runtime()?;
    }
    prefetch_models(&selected, &root, offline)?;
    progress::step(Step::Verify);
    // A bundled archive comes with the package, so only a download can repair it.
    let archive = if current {
        None
    } else if runner.url.is_some() {
        Some(archive(&runner, &dir, &engine, offline).map_err(|e| missing(id, offline, e))?)
    } else {
        Some(archive(&runner, &dir, &engine, offline)?)
    };
    let paths = verified_model_paths(&owner_ids, &root, &files, &selected, offline, preparation)?;
    progress::step(Step::Start);
    if let Some(archive) = archive {
        assets::install_runtime(&archive, &installed, |staging| {
            tree_matches(staging, &runner.tree_sha256)
        })?;
        if runner.url.is_some() {
            fs::remove_file(&archive)?;
        }
    }
    // The runner starts meanwhile, and a stop request need not wait for macOS.
    #[cfg(target_os = "macos")]
    std::thread::spawn({
        let installed = installed.clone();
        move || incremental::scan_libraries(&runner, &installed)
    });
    Ok((installed, paths))
}

#[derive(Clone, Copy)]
pub enum TranscriptionBackend {
    Whisper,
    Parakeet,
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64"),
    test
))]
fn transcription_command(
    installed: &Path,
    entry: &Path,
    cache: &Path,
    paths: &[PathBuf],
    backend: TranscriptionBackend,
) -> Command {
    let api = PrivateApi::Transcription;
    let mut command = private_command(installed, entry, cache, paths, api);
    let whisper = matches!(backend, TranscriptionBackend::Whisper);
    allow_language_hint(&mut command, whisper);
    command
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64"),
    test
))]
fn private_command(
    installed: &Path,
    entry: &Path,
    cache: &Path,
    paths: &[PathBuf],
    api: PrivateApi,
) -> Command {
    let verb = match api {
        PrivateApi::Transcription => "serve-transcription",
        PrivateApi::Speech => "serve-speech",
    };
    let mut command = Server::command(installed.join("bin/python3"));
    command
        .args(["-I", "-B"])
        .arg(entry)
        .arg(verb)
        .arg(cache.join("qwen"))
        .args(paths)
        .env("HF_HUB_OFFLINE", "1")
        .env("HF_HUB_DISABLE_TELEMETRY", "1")
        .env_remove("BOUBOU_LINK_KEY")
        .env_remove("BOUBOU_DECISION_MODEL");
    command
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64"),
    test
))]
pub fn start_transcription(
    cache: &Path,
    offline: bool,
    stopped: &std::sync::atomic::AtomicBool,
) -> Result<(Server, TranscriptionBackend, impl Fn() -> Result<Server>)> {
    crate::check_cancel(stopped)?;
    let dir = release_dir()?;
    let host = runner(&dir)?.host;
    let (profile, preparation, backend) = match host {
        Host::Mac { .. } => (
            WHISPER_PROFILE,
            Preparation::WhisperOnly,
            TranscriptionBackend::Whisper,
        ),
        Host::Cuda { .. } => (
            POCKET_SPEECH_PROFILE,
            Preparation::ParakeetOnly,
            TranscriptionBackend::Parakeet,
        ),
    };
    check_selection_host(&host, preparation)?;
    let (installed, paths) =
        prepare_selected(profile, &Voices::default(), cache, offline, preparation)?;
    crate::check_cancel(stopped)?;
    let (entry, cache) = (dir.join(host.entry()), cache.to_owned());
    // Prepared once. A replacement starts from the same files.
    let launch = move || {
        let command = transcription_command(&installed, &entry, &cache, &paths, backend);
        Server::start_transcription(command, Duration::from_secs(300), stopped)
    };
    Ok((launch()?, backend, launch))
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64"),
    test
))]
pub fn start_speech(
    cache: &Path,
    offline: bool,
    stopped: &std::sync::atomic::AtomicBool,
) -> Result<Server> {
    crate::check_cancel(stopped)?;
    let (installed, paths) = prepare_selected(
        POCKET_SPEECH_PROFILE,
        &Voices::default(),
        cache,
        offline,
        Preparation::PocketSpeech,
    )?;
    crate::check_cancel(stopped)?;
    let dir = release_dir()?;
    let host = runner(&dir)?.host;
    check_selection_host(&host, Preparation::PocketSpeech)?;
    let command = private_command(
        &installed,
        &dir.join(host.speech_entry()),
        cache,
        &paths,
        PrivateApi::Speech,
    );
    Server::start_speech(command, Duration::from_secs(300), stopped)
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64"),
    test
))]
fn combined_commands(
    installed: &Path,
    speech_entry: &Path,
    transcription_entry: &Path,
    cache: &Path,
    paths: &[PathBuf],
    backend: TranscriptionBackend,
) -> Result<(Command, Command)> {
    let count = match backend {
        TranscriptionBackend::Whisper => 10,
        TranscriptionBackend::Parakeet => 1,
    };
    ensure!(
        paths.len() == POCKET_SPEECH_ASSET_COUNT + count,
        "Incomplete speech and transcription inventory"
    );
    let (speech, transcription) = paths.split_at(POCKET_SPEECH_ASSET_COUNT);
    Ok((
        private_command(installed, speech_entry, cache, speech, PrivateApi::Speech),
        transcription_command(
            installed,
            transcription_entry,
            cache,
            transcription,
            backend,
        ),
    ))
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64"),
    test
))]
/// The runners of `--apis speech,transcription`. They stop at the same time, so that both fit in
/// the time that a service manager allows.
pub struct Pair {
    pub speech: Server,
    pub transcription: Server,
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64"),
    test
))]
impl Drop for Pair {
    fn drop(&mut self) {
        std::thread::scope(|scope| {
            scope.spawn(|| self.speech.end());
            self.transcription.end();
        });
    }
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64"),
    test
))]
fn start_private_pair(
    speech: Command,
    transcription: Command,
    patience: Duration,
    stopped: &std::sync::atomic::AtomicBool,
) -> Result<Pair> {
    crate::check_cancel(stopped)?;
    let speech = Server::start_speech(speech, patience, stopped)?;
    crate::check_cancel(stopped)?;
    let mut pair = Pair {
        speech,
        transcription: Server::begin_transcription(transcription)?,
    };
    pair.transcription
        .transcription_ready(patience, stopped, || pair.speech.check())?;
    crate::check_cancel(stopped)?;
    pair.speech.check()?;
    pair.transcription.check()?;
    Ok(pair)
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64"),
    test
))]
pub fn start_speech_transcription(
    cache: &Path,
    offline: bool,
    stopped: &std::sync::atomic::AtomicBool,
) -> Result<(Pair, TranscriptionBackend)> {
    crate::check_cancel(stopped)?;
    let dir = release_dir()?;
    let host = runner(&dir)?.host;
    let (preparation, backend) = match host {
        Host::Mac { .. } => (
            Preparation::SpeechTranscription,
            TranscriptionBackend::Whisper,
        ),
        Host::Cuda { .. } => (
            Preparation::LinuxSpeechTranscription,
            TranscriptionBackend::Parakeet,
        ),
    };
    check_selection_host(&host, preparation)?;
    let (installed, paths) = prepare_selected(
        POCKET_SPEECH_PROFILE,
        &Voices::default(),
        cache,
        offline,
        preparation,
    )?;
    crate::check_cancel(stopped)?;
    let (speech, transcription) = combined_commands(
        &installed,
        &dir.join(host.speech_entry()),
        &dir.join(host.entry()),
        cache,
        &paths,
        backend,
    )?;
    let pair = start_private_pair(speech, transcription, Duration::from_secs(300), stopped)?;
    Ok((pair, backend))
}

/// The checklist's download chips: speech-to-text, language model, voice and runner.
pub fn parts(id: &str, voices: &Voices, cache: &Path) -> Result<Vec<progress::Part>> {
    let dir = release_dir()?;
    let runner = runner(&dir)?;
    let root = cache.join("qwen");
    let preset = profiles::presets().iter().find(|preset| preset.id == id);
    let name = |pick: fn(&profiles::Preset) -> &'static str, fallback: &str| {
        preset.map_or_else(|| fallback.to_owned(), |preset| pick(preset).to_owned())
    };
    let mut parts = vec![
        progress::Part {
            name: name(|p| p.stt, "Speech-to-text"),
            files: Vec::new(),
        },
        progress::Part {
            name: name(|p| p.llm, "Language model"),
            files: Vec::new(),
        },
        progress::Part {
            name: name(|p| p.tts, "Voice"),
            files: Vec::new(),
        },
        progress::Part {
            name: "Speech engine".into(),
            files: Vec::new(),
        },
    ];
    let engine = runtime_dir(&root, &runner)?;
    // An installed runner has no archive left to download or verify.
    if !engine.join("installed").is_dir() {
        let archive = if runner.url.is_some() { &engine } else { &dir }.join("runner.tar.gz");
        let size = incremental::estimate(&runner, &root, &engine.join("installed"));
        parts[3].files.push((archive, size.unwrap_or(runner.size)));
    }
    for f in needed(id, voices, &dir)? {
        let path = f.path.to_string_lossy().to_lowercase();
        let part = if path.contains("parakeet") || path.contains("whisper") {
            0
        } else if path.contains("qwen3.5") || path.contains("qwen3_5") {
            1
        } else {
            2
        };
        parts[part].files.push((root.join(&f.path), f.size));
    }
    parts.retain(|part| !part.files.is_empty());
    Ok(parts)
}

pub fn doctor(id: &str, cache: &Path) -> Result<()> {
    let dir = release_dir()?;
    println!(
        "Profile: {id} · {} voice chat · speech-to-speech",
        language(id)
    );
    if let Some(weights) = profiles::noncommercial(id) {
        println!("{}", weights.notice());
    }
    let runner = runner(&dir)?;
    check_host(&runner)?;
    let root = cache.join("qwen");
    let engine = runtime_dir(&root, &runner)?;
    let ready = tree_matches(&engine.join("installed"), &runner.tree_sha256)?;
    println!(
        "Modular runtime: {}",
        if ready {
            "verified"
        } else {
            "missing or incomplete"
        }
    );
    model_assets(id, &root, &dir, None)?;
    ensure!(ready, "Run `boubou pull {id}` while online.");
    Ok(())
}

#[derive(Deserialize)]
pub struct ModelFile {
    pub path: PathBuf,
    url: String,
    size: u64,
    sha256: String,
    #[serde(default)]
    profile: Option<String>,
    #[serde(default)]
    profiles: Vec<String>,
    #[serde(default)]
    components: Option<serde_json::Value>,
}

impl ModelFile {
    pub fn download(&self) -> Result<Download<'_>> {
        Ok(Download {
            name: self
                .path
                .file_name()
                .and_then(|s| s.to_str())
                .context("Invalid asset name")?,
            url: &self.url,
            size: self.size,
            sha256: &self.sha256,
        })
    }

    fn applies_to(&self, id: &str) -> bool {
        self.profile.as_deref().is_none_or(|profile| profile == id)
            && (self.profiles.is_empty() || self.profiles.iter().any(|profile| profile == id))
    }

    /// Whether only speech recognition reads this file.
    pub fn recognizes(&self) -> bool {
        self.components == Some(json!(["stt"]))
    }
}

/// The profiles whose files `id` reads: its own, any local clone readers,
/// and the voice state of a Pocket TTS preset it does not start with. The
/// runner reads one voice state per Pocket TTS profile, so each other preset has a profile of
/// its own, `<id>/<voice>`, and only the voice chosen is downloaded.
fn owners(id: &str, voices: &Voices) -> Vec<String> {
    let preset = profiles::pocket(id)
        .zip(voices.selected.as_ref())
        .filter(|((_, own), (name, _))| own != name)
        .map(|(_, (name, _))| format!("{id}/{name}"));
    [id.to_owned()]
        .into_iter()
        .chain(
            voices
                .readers
                .iter()
                .map(|(_, profile)| (*profile).to_owned()),
        )
        .chain(preset)
        .collect()
}

fn applies_to_any(file: &ModelFile, owner_ids: &[String]) -> bool {
    owner_ids.iter().any(|id| file.applies_to(id))
}

// Only this preset and these two revisions have an isolated Whisper receipt.
// A pin change requires a new receipt; untagged files are not generally unnecessary.
pub const WHISPER_PROFILE: &str = "qwen3-tts:0.6b-customvoice-whisper";
pub const POCKET_SPEECH_PROFILE: &str = "pocket-tts:english_2026-10";
const PARAKEET_ASSET: &str = "hub/models--nvidia--parakeet-tdt-0.6b-v3/snapshots/541d1f99c6b0c3cd0b11a95167540bb8edefd82b/parakeet-tdt-0.6b-v3.nemo";

const POCKET_SPEECH_INVENTORY: [&str; 3] = [
    "hub/models--kyutai--pocket-tts-without-voice-cloning/snapshots/a7056f505a4a8ca72d8b5fb1440071d6f1a35739/languages/english_2026-10/model.safetensors",
    "hub/models--kyutai--pocket-tts-without-voice-cloning/snapshots/a7056f505a4a8ca72d8b5fb1440071d6f1a35739/languages/english_2026-10/embeddings/alba.safetensors",
    "hub/models--kyutai--pocket-tts-without-voice-cloning/snapshots/00eac05ed3d16bdc3f6b5d598874019c34a89214/languages/english_2026-09/tokenizer.json",
];
const POCKET_SPEECH_ASSET_COUNT: usize = POCKET_SPEECH_INVENTORY.len();

fn selected_model_files<'a>(
    files: &'a [ModelFile],
    owner_ids: &[String],
    preparation: Preparation,
) -> Result<Vec<&'a ModelFile>> {
    if preparation == Preparation::Full {
        return Ok(files
            .iter()
            .filter(|file| applies_to_any(file, owner_ids))
            .collect());
    }

    if preparation == Preparation::SpeechTranscription {
        ensure!(
            matches!(owner_ids, [id] if id == POCKET_SPEECH_PROFILE),
            "Unsupported speech and transcription profile"
        );
        let mut speech = selected_model_files(files, owner_ids, Preparation::PocketSpeech)?;
        let transcription = selected_model_files(
            files,
            &[WHISPER_PROFILE.to_owned()],
            Preparation::WhisperOnly,
        )?;
        ensure!(
            speech
                .iter()
                .all(|s| transcription.iter().all(|t| s.path != t.path)),
            "Overlapping speech and transcription assets"
        );
        speech.extend(transcription);
        return Ok(speech);
    }

    if preparation == Preparation::LinuxSpeechTranscription {
        ensure!(
            matches!(owner_ids, [id] if id == POCKET_SPEECH_PROFILE),
            "Unsupported speech and transcription profile"
        );
        let mut speech = selected_model_files(files, owner_ids, Preparation::PocketSpeech)?;
        let transcription = selected_model_files(files, owner_ids, Preparation::ParakeetOnly)?;
        ensure!(
            speech
                .iter()
                .all(|s| transcription.iter().all(|t| s.path != t.path)),
            "Overlapping speech and transcription assets"
        );
        speech.extend(transcription);
        return Ok(speech);
    }

    if preparation == Preparation::ParakeetOnly {
        ensure!(
            matches!(owner_ids, [id] if id == POCKET_SPEECH_PROFILE),
            "Unsupported Parakeet profile"
        );
        let mut selected = None;
        for file in files
            .iter()
            .filter(|file| file.applies_to(POCKET_SPEECH_PROFILE))
        {
            let tags = file.components.as_ref().and_then(|v| v.as_array());
            if file.path.as_os_str() == std::ffi::OsStr::new(PARAKEET_ASSET) {
                ensure!(
                    tags.is_some_and(|tags| matches!(tags.as_slice(), [tag] if tag == "stt")),
                    "Invalid Parakeet component tags"
                );
                ensure!(selected.replace(file).is_none(), "Duplicate Parakeet asset");
            } else if file.path.as_os_str()
                == std::ffi::OsStr::new(
                    "hub/models--nvidia--parakeet-tdt-0.6b-v3/snapshots/541d1f99c6b0c3cd0b11a95167540bb8edefd82b/README.md",
                )
            {
                ensure!(
                    tags.is_some_and(|tags| matches!(tags.as_slice(), [tag] if tag == "stt")),
                    "Invalid Parakeet component tags"
                );
            } else {
                ensure!(
                    !tags.is_some_and(|tags| tags.iter().any(|tag| tag == "stt")),
                    "Unexpected Parakeet asset"
                );
            }
        }
        return Ok(vec![selected.context("Missing Parakeet asset")?]);
    }

    if preparation == Preparation::PocketSpeech {
        ensure!(
            matches!(owner_ids, [id] if id == POCKET_SPEECH_PROFILE),
            "Unsupported Pocket speech profile"
        );
        let mut seen = [false; POCKET_SPEECH_ASSET_COUNT];
        let mut selected = Vec::new();
        for file in files
            .iter()
            .filter(|file| file.applies_to(POCKET_SPEECH_PROFILE))
        {
            let tags = file.components.as_ref().and_then(|v| v.as_array());
            if let Some(index) = POCKET_SPEECH_INVENTORY
                .iter()
                .position(|path| file.path.as_os_str() == std::ffi::OsStr::new(path))
            {
                ensure!(
                    tags.is_some_and(|tags| matches!(tags.as_slice(), [tag] if tag == "tts")),
                    "Invalid Pocket speech component tags"
                );
                ensure!(!seen[index], "Duplicate Pocket speech asset");
                seen[index] = true;
                selected.push(file);
            } else {
                ensure!(
                    !tags.is_some_and(|tags| tags.iter().any(|tag| tag == "tts")),
                    "Unexpected Pocket speech asset"
                );
            }
        }
        ensure!(
            seen.into_iter().all(|found| found),
            "Incomplete Pocket speech inventory"
        );
        return Ok(selected);
    }

    const INVENTORY: [&str; 10] = [
        "hub/models--mlx-community--whisper-large-v3-turbo/snapshots/a4aaeec0636e6fef84abdcbe3544cb2bf7e9f6fb/config.json",
        "hub/models--mlx-community--whisper-large-v3-turbo/snapshots/a4aaeec0636e6fef84abdcbe3544cb2bf7e9f6fb/weights.safetensors",
        "hub/models--openai--whisper-large-v3/snapshots/06f233fe06e710322aca913c1bc4249a0d71fce1/added_tokens.json",
        "hub/models--openai--whisper-large-v3/snapshots/06f233fe06e710322aca913c1bc4249a0d71fce1/merges.txt",
        "hub/models--openai--whisper-large-v3/snapshots/06f233fe06e710322aca913c1bc4249a0d71fce1/normalizer.json",
        "hub/models--openai--whisper-large-v3/snapshots/06f233fe06e710322aca913c1bc4249a0d71fce1/preprocessor_config.json",
        "hub/models--openai--whisper-large-v3/snapshots/06f233fe06e710322aca913c1bc4249a0d71fce1/special_tokens_map.json",
        "hub/models--openai--whisper-large-v3/snapshots/06f233fe06e710322aca913c1bc4249a0d71fce1/tokenizer.json",
        "hub/models--openai--whisper-large-v3/snapshots/06f233fe06e710322aca913c1bc4249a0d71fce1/tokenizer_config.json",
        "hub/models--openai--whisper-large-v3/snapshots/06f233fe06e710322aca913c1bc4249a0d71fce1/vocab.json",
    ];
    ensure!(
        matches!(owner_ids, [id] if id == WHISPER_PROFILE),
        "Unsupported Whisper-only profile"
    );
    let mut seen = [false; 10];
    let mut selected = Vec::new();
    for file in files.iter().filter(|file| file.applies_to(WHISPER_PROFILE)) {
        let tags = file.components.as_ref().and_then(|v| v.as_array());
        if let Some(index) = INVENTORY
            .iter()
            .position(|path| file.path.as_os_str() == std::ffi::OsStr::new(path))
        {
            ensure!(
                tags.is_some_and(|tags| matches!(tags.as_slice(), [tag] if tag == "stt")),
                "Invalid Whisper component tags"
            );
            ensure!(!seen[index], "Duplicate Whisper asset");
            seen[index] = true;
            selected.push(file);
        } else {
            ensure!(
                !tags.is_some_and(|tags| tags.iter().any(|tag| tag == "stt")),
                "Unexpected Whisper asset"
            );
        }
    }
    ensure!(
        seen.into_iter().all(|found| found),
        "Incomplete Whisper inventory"
    );
    Ok(selected)
}

/// The files `id` reads with `voices`.
pub fn needed(id: &str, voices: &Voices, dir: &Path) -> Result<Vec<ModelFile>> {
    let ids = owners(id, voices);
    let mut files = model_files(id, dir)?;
    files.retain(|f| applies_to_any(f, &ids));
    Ok(files)
}

fn read_model_files(dir: &Path) -> Result<Vec<ModelFile>> {
    Ok(serde_json::from_slice(&fs::read(dir.join("models.json"))?)?)
}

fn require_model_profile(id: &str, files: &[ModelFile]) -> Result<()> {
    ensure!(
        files.iter().any(|f| {
            f.profile.as_deref() == Some(id) || f.profiles.iter().any(|profile| profile == id)
        }),
        "Missing modular model profile {id}"
    );
    Ok(())
}

fn model_files(id: &str, dir: &Path) -> Result<Vec<ModelFile>> {
    let files = read_model_files(dir)?;
    require_model_profile(id, &files)?;
    Ok(files)
}

pub struct Requirements {
    /// Zeros for the Linux runner. `supported` checks its computer.
    pub min_macos: (u32, u32, u32),
    pub download: u64,
    pub disk: u64,
}

/// Whether the packaged runner can hold a conversation on this computer, or why not.
pub fn supported() -> Result<()> {
    check_host(&runner(&release_dir()?)?)
}

pub fn requirements(id: &str, cache: &Path) -> Result<Requirements> {
    estimate(id, cache, &release_dir()?)
}

// Estimates use sizes only. Preparation still verifies every selected file by SHA-256.
fn estimate(id: &str, cache: &Path, dir: &Path) -> Result<Requirements> {
    let runner = runner(dir)?;
    // The Linux archive is 3.6 GB and unpacks to 6.5 GB.
    let (min_macos, unpacked) = match &runner.host {
        Host::Mac { min_macos } => (version(min_macos)?, 8),
        Host::Cuda { .. } => ((0, 0, 0), 2),
    };
    let root = cache.join("qwen");
    let mut download = 0;
    for file in needed(id, &Voices::local(id, None, cache), dir)? {
        integrity::safe_destination(&root, &file.path)?;
        if !root
            .join(&file.path)
            .metadata()
            .is_ok_and(|m| m.is_file() && m.len() == file.size)
        {
            download += file.size;
        }
    }
    let engine = runtime_dir(&root, &runner)?;
    // An installed runtime no longer keeps its archive. A corrupt one may still need
    // repair; preparation remains authoritative.
    let installed = engine.join("installed/bin/python3").is_file();
    if runner.url.is_some()
        && !installed
        && !engine
            .join("runner.tar.gz")
            .metadata()
            .is_ok_and(|m| m.is_file() && m.len() == runner.size)
    {
        download += runner.size;
    }
    // Allow unpacking and staging when the interpreter is not installed.
    let disk = download + if installed { 0 } else { unpacked * runner.size };
    Ok(Requirements {
        min_macos,
        download,
        disk,
    })
}

// None checks the cache in place. Some(offline) performs verified preparation.
fn model_assets(id: &str, root: &Path, dir: &Path, prepare: Option<bool>) -> Result<()> {
    verify_files(id, root, &model_files(id, dir)?, prepare)
}

fn verify_files(id: &str, root: &Path, files: &[ModelFile], prepare: Option<bool>) -> Result<()> {
    verify_selected(id, root, files, files.iter(), prepare)
}

fn verify_selected<'a>(
    id: &str,
    root: &Path,
    files: &[ModelFile],
    candidates: impl Iterator<Item = &'a ModelFile>,
    prepare: Option<bool>,
) -> Result<()> {
    let mut ready = true;
    let mut selected = Vec::new();
    let mut specs = Vec::new();
    for f in candidates.filter(|f| f.applies_to(id)) {
        integrity::safe_destination(root, &f.path)?;
        selected.push(f.path.as_path());
        specs.push((root.join(&f.path), f.download()?));
    }
    if let Some(offline) = prepare {
        // Only a file that a download replaces; other damage keeps its own step.
        assets::fetch_all(&specs, offline).map_err(|e| missing(id, offline, e))?;
    } else {
        for ((path, _), valid) in specs.iter().zip(assets::verified_all(&specs)?) {
            if !valid {
                println!("Missing or invalid: {}", path.strip_prefix(root)?.display());
                ready = false;
            }
        }
    }
    ensure!(ready, "Run `boubou pull {id}` while online.");
    let listed: Vec<&Path> = files.iter().map(|f| f.path.as_path()).collect();
    integrity::model_snapshots(root, &listed, &selected)
}

pub fn decision_files() -> (PathBuf, Vec<ModelFile>) {
    let decision::Package { revision, files } = decision::package();
    let snapshot =
        Path::new("hub/models--runboubou--action-decider-149m/snapshots").join(&revision);
    let files = files
        .into_iter()
        .map(|file| ModelFile {
            path: snapshot.join(&file.path),
            url: decision::url(&revision, &file.path),
            size: file.size,
            sha256: file.sha256,
            profile: None,
            profiles: Vec::new(),
            components: None,
        })
        .collect();
    (snapshot, files)
}

pub fn decision_part(cache: &Path) -> progress::Part {
    progress::Part {
        name: "Action decisions".into(),
        files: decision_files()
            .1
            .into_iter()
            .map(|file| (cache.join("qwen").join(file.path), file.size))
            .collect(),
    }
}

pub fn prepare_decision(cache: &Path, offline: bool) -> Result<PathBuf> {
    let root = cache.join("qwen");
    integrity::safe_destination(cache, Path::new("qwen/install.lock"))?;
    let _lock = assets::preparation_lock(&root)?;
    let (snapshot, files) = decision_files();
    progress::step(Step::Download);
    for file in &files {
        integrity::safe_destination(&root, &file.path)?;
        assets::prefetch(&file.download()?, &root.join(&snapshot), offline)?;
    }
    progress::step(Step::Verify);
    verify_files("action-decider", &root, &files, Some(offline))?;
    Ok(root.join(snapshot))
}

pub fn entry(dir: &Path) -> Result<PathBuf> {
    Ok(dir.join(runner(dir)?.host.entry()))
}
#[cfg(test)]
mod tests;
#[cfg(test)]
mod whisper_acceptance;
