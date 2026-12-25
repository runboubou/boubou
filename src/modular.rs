//! Installs and launches the packaged modular speech-to-speech runtime.

mod chat;
mod decision;
#[cfg(any(target_os = "macos", test))]
#[path = "../desktop/macos/host.rs"]
pub mod desktop;
mod incremental;
mod integrity;

pub(crate) use chat::{Server, Session};

use crate::{
    assets, library,
    link::AppVoices,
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
    sync::Arc,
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

fn release_dir() -> Result<PathBuf> {
    Ok(env::current_exe()?
        .parent()
        .context("Cannot locate the Boubou package")?
        .join("qwen"))
}

pub fn packaged() -> bool {
    release_dir()
        .is_ok_and(|dir| dir.join("runtime.json").is_file() && dir.join("models.json").is_file())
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
        assets::install_runtime(&archive, &installed, true, |staging| {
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
    backend: crate::serve::TranscriptionBackend,
) -> Command {
    let api = chat::PrivateApi::Transcription;
    let mut command = private_command(installed, entry, cache, paths, api);
    let whisper = matches!(backend, crate::serve::TranscriptionBackend::Whisper);
    allow_language_hint(&mut command, whisper);
    command
}

/// Gives the runner the codes that discovery lists, so it takes a language hint exactly when
/// discovery says so.
fn allow_language_hint(command: &mut Command, whisper: bool) {
    if whisper {
        let codes = LANGUAGES.map(|(code, _)| code).join(" ");
        command.env("BOUBOU_LANGUAGE_CODES", codes);
    } else {
        command.env_remove("BOUBOU_LANGUAGE_CODES");
    }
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
    api: chat::PrivateApi,
) -> Command {
    let verb = match api {
        chat::PrivateApi::Transcription => "serve-transcription",
        chat::PrivateApi::Speech => "serve-speech",
    };
    let mut command = chat::Server::command(installed.join("bin/python3"));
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
fn start_transcription(
    cache: &Path,
    offline: bool,
    stopped: &std::sync::atomic::AtomicBool,
) -> Result<(
    Server,
    crate::serve::TranscriptionBackend,
    impl Fn() -> Result<Server>,
)> {
    crate::check_cancel(stopped)?;
    let dir = release_dir()?;
    let host = runner(&dir)?.host;
    let (profile, preparation, backend) = match host {
        Host::Mac { .. } => (
            WHISPER_PROFILE,
            Preparation::WhisperOnly,
            crate::serve::TranscriptionBackend::Whisper,
        ),
        Host::Cuda { .. } => (
            POCKET_SPEECH_PROFILE,
            Preparation::ParakeetOnly,
            crate::serve::TranscriptionBackend::Parakeet,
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

/// Serves with `visits` until `stopped`. If the runner exits, ends what is left of it and starts
/// one replacement. If that fails, the service keeps answering that it is unavailable.
fn keep_serving(
    door: &crate::serve::Door,
    server: &mut Server,
    stopped: &std::sync::atomic::AtomicBool,
    stop: impl Fn(&mut Server) -> Result<()>,
    launch: impl Fn() -> Result<Server>,
    service: impl Fn(&Server) -> Result<crate::serve::Service>,
    mut visits: impl FnMut(&mut Server) -> Result<()>,
) -> Result<()> {
    loop {
        let Err(failed) = visits(server) else {
            return Ok(());
        };
        if crate::check_cancel(stopped).is_err() {
            return Ok(());
        }
        let Err(lost) = server.check() else {
            return Err(failed);
        };
        eprintln!("{lost} Starting it again.");
        let replaced = door.close_on_stop(stopped, || {
            // Two runners at once could need more memory than the computer has.
            stop(server)?;
            // A page that connected before the port closed would talk to no one.
            door.turn_away();
            crate::check_cancel(stopped)?;
            let mut next = launch()?;
            door.replace(service(&next)?, stopped, || next.check())?;
            anyhow::Ok(next)
        });
        match replaced {
            Ok(next) => {
                *server = next;
                eprintln!("The voice runner is ready again.");
            }
            Err(_) if crate::check_cancel(stopped).is_err() => return Ok(()),
            Err(error) => {
                eprintln!(
                    "{error:#}\nThe voice runner could not be replaced, so requests fail. Restart \
                     `boubou serve` to try again."
                );
                while door.wait(stopped, || Ok(()))?.is_some() {}
                return Ok(());
            }
        }
    }
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64"),
    test
))]
fn start_speech(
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
        chat::PrivateApi::Speech,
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
    backend: crate::serve::TranscriptionBackend,
) -> Result<(Command, Command)> {
    let count = match backend {
        crate::serve::TranscriptionBackend::Whisper => 10,
        crate::serve::TranscriptionBackend::Parakeet => 1,
    };
    ensure!(
        paths.len() == POCKET_SPEECH_ASSET_COUNT + count,
        "Incomplete speech and transcription inventory"
    );
    let (speech, transcription) = paths.split_at(POCKET_SPEECH_ASSET_COUNT);
    Ok((
        private_command(
            installed,
            speech_entry,
            cache,
            speech,
            chat::PrivateApi::Speech,
        ),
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
struct Pair {
    speech: Server,
    transcription: Server,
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
fn start_speech_transcription(
    cache: &Path,
    offline: bool,
    stopped: &std::sync::atomic::AtomicBool,
) -> Result<(Pair, crate::serve::TranscriptionBackend)> {
    crate::check_cancel(stopped)?;
    let dir = release_dir()?;
    let host = runner(&dir)?.host;
    let (preparation, backend) = match host {
        Host::Mac { .. } => (
            Preparation::SpeechTranscription,
            crate::serve::TranscriptionBackend::Whisper,
        ),
        Host::Cuda { .. } => (
            Preparation::LinuxSpeechTranscription,
            crate::serve::TranscriptionBackend::Parakeet,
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

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
pub(crate) fn serve_speech_transcription(
    cache: &Path,
    offline: bool,
    options: &crate::serve::Options,
    stopped: &std::sync::atomic::AtomicBool,
) -> Result<()> {
    let (mut pair, backend) = start_speech_transcription(cache, offline, stopped)?;
    let Pair {
        speech,
        transcription,
    } = &mut pair;
    let speech_api = speech.api(
        Some(speech_catalog()),
        crate::serve::Profile {
            id: POCKET_SPEECH_PROFILE,
            tools: false,
            decision_model: false,
            beside: crate::serve::Beside::ALL,
        },
    )?;
    let transcription_api = transcription.api(
        None,
        crate::serve::Profile {
            id: match backend {
                crate::serve::TranscriptionBackend::Whisper => WHISPER_PROFILE,
                crate::serve::TranscriptionBackend::Parakeet => POCKET_SPEECH_PROFILE,
            },
            tools: false,
            decision_model: false,
            beside: crate::serve::Beside::ALL,
        },
    )?;
    crate::check_cancel(stopped)?;
    speech.check()?;
    transcription.check()?;
    let door = crate::serve::Door::open(
        options,
        cache,
        crate::serve::Service::SpeechTranscription {
            speech: speech_api,
            transcription: transcription_api,
            backend,
        },
    )?;
    let result = door
        .wait(stopped, || {
            speech.check()?;
            transcription.check()
        })
        .map(|_| ());
    drop(door);
    crate::check_cancel(stopped)?;
    result
}

#[cfg(not(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
)))]
pub(crate) fn serve_speech_transcription(
    _cache: &Path,
    _offline: bool,
    _options: &crate::serve::Options,
    _stopped: &std::sync::atomic::AtomicBool,
) -> Result<()> {
    anyhow::bail!("--apis speech,transcription requires Apple Silicon or x86-64 Linux.")
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64"),
    test
))]
fn speech_catalog() -> String {
    json!({"voices": [{"id": "default", "name": "Alba", "languages": [{"code": "en", "title": "English"}]}]}).to_string()
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
pub(crate) fn serve_speech(
    cache: &Path,
    offline: bool,
    options: &crate::serve::Options,
    stopped: &std::sync::atomic::AtomicBool,
) -> Result<()> {
    let mut server = start_speech(cache, offline, stopped)?;
    let api = server.api(
        Some(speech_catalog()),
        crate::serve::Profile {
            id: POCKET_SPEECH_PROFILE,
            tools: false,
            decision_model: false,
            beside: crate::serve::Beside::ALL,
        },
    )?;
    let door = crate::serve::Door::open(options, cache, crate::serve::Service::Speech(api))?;
    let result = door.wait(stopped, || server.check()).map(|_| ());
    drop(door);
    crate::check_cancel(stopped)?;
    result
}

#[cfg(not(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
)))]
pub(crate) fn serve_speech(
    _cache: &Path,
    _offline: bool,
    _options: &crate::serve::Options,
    _stopped: &std::sync::atomic::AtomicBool,
) -> Result<()> {
    anyhow::bail!("--apis speech requires Apple Silicon or x86-64 Linux.")
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
pub(crate) fn serve_transcription(
    cache: &Path,
    offline: bool,
    options: &crate::serve::Options,
    stopped: &std::sync::atomic::AtomicBool,
) -> Result<()> {
    let (mut server, backend, launch) = start_transcription(cache, offline, stopped)?;
    let service = |server: &Server| {
        let profile = crate::serve::Profile {
            id: match backend {
                crate::serve::TranscriptionBackend::Whisper => WHISPER_PROFILE,
                crate::serve::TranscriptionBackend::Parakeet => POCKET_SPEECH_PROFILE,
            },
            tools: false,
            decision_model: false,
            beside: crate::serve::Beside::ALL,
        };
        let api = server.replaceable_api(None, profile)?;
        anyhow::Ok(crate::serve::Service::Transcription(api, backend))
    };
    let door = crate::serve::Door::open(options, cache, service(&server)?)?;
    let result = keep_serving(
        &door,
        &mut server,
        stopped,
        Server::stop,
        launch,
        service,
        |server| door.wait(stopped, || server.check()).map(drop),
    );
    drop(door);
    crate::check_cancel(stopped)?;
    result
}

#[cfg(not(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
)))]
pub(crate) fn serve_transcription(
    _cache: &Path,
    _offline: bool,
    _options: &crate::serve::Options,
    _stopped: &std::sync::atomic::AtomicBool,
) -> Result<()> {
    anyhow::bail!("--apis transcription requires Apple Silicon or x86-64 Linux.")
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

/// Whisper entries hear languages Parakeet does not, such as Chinese; the others use Parakeet.
pub fn whisper(id: &str) -> bool {
    id.ends_with("-whisper") || id == "chattts:whisper"
}

/// Language modes are explicit; Pocket profiles name their stock language.
fn language(id: &str) -> String {
    if whisper(id) {
        // Kokoro's Whisper entry speaks any of its languages; the others were tested in these two.
        let kokoro = id.starts_with("kokoro:");
        return if kokoro {
            "Multilingual (Whisper)"
        } else {
            "Chinese / English (Whisper)"
        }
        .into();
    }
    let Some(config) = id.strip_prefix("pocket-tts:") else {
        return "English".into();
    };
    let mut name = config.split('_').next().unwrap_or(config).chars();
    name.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(name).collect()
    })
}

/// The languages of the voices a voice list names, by the codes it gives them: the ten Qwen3-TTS
/// speaks, then the twenty more VoxCPM2 reads cloned voices in, Dutch and Hindi first, then the
/// seventy more Whisper hears, which OmniVoice reads. Supertonic's are
/// `profiles::SUPERTONIC_LANGUAGES`.
pub const LANGUAGES: [(&str, &str); 100] = [
    ("en", "English"),
    ("ja", "Japanese"),
    ("zh", "Chinese"),
    ("ko", "Korean"),
    ("es", "Spanish"),
    ("fr", "French"),
    ("de", "German"),
    ("pt", "Portuguese"),
    ("it", "Italian"),
    ("ru", "Russian"),
    ("nl", "Dutch"),
    ("hi", "Hindi"),
    ("ar", "Arabic"),
    ("my", "Burmese"),
    ("da", "Danish"),
    ("fi", "Finnish"),
    ("el", "Greek"),
    ("he", "Hebrew"),
    ("id", "Indonesian"),
    ("km", "Khmer"),
    ("lo", "Lao"),
    ("ms", "Malay"),
    ("no", "Norwegian"),
    ("pl", "Polish"),
    ("sw", "Swahili"),
    ("sv", "Swedish"),
    ("tl", "Tagalog"),
    ("th", "Thai"),
    ("tr", "Turkish"),
    ("vi", "Vietnamese"),
    ("ca", "Catalan"),
    ("uk", "Ukrainian"),
    ("cs", "Czech"),
    ("ro", "Romanian"),
    ("hu", "Hungarian"),
    ("ta", "Tamil"),
    ("ur", "Urdu"),
    ("hr", "Croatian"),
    ("bg", "Bulgarian"),
    ("lt", "Lithuanian"),
    ("la", "Latin"),
    ("mi", "Maori"),
    ("ml", "Malayalam"),
    ("cy", "Welsh"),
    ("sk", "Slovak"),
    ("te", "Telugu"),
    ("fa", "Persian"),
    ("lv", "Latvian"),
    ("bn", "Bengali"),
    ("sr", "Serbian"),
    ("az", "Azerbaijani"),
    ("sl", "Slovenian"),
    ("kn", "Kannada"),
    ("et", "Estonian"),
    ("mk", "Macedonian"),
    ("br", "Breton"),
    ("eu", "Basque"),
    ("is", "Icelandic"),
    ("hy", "Armenian"),
    ("ne", "Nepali"),
    ("mn", "Mongolian"),
    ("bs", "Bosnian"),
    ("kk", "Kazakh"),
    ("sq", "Albanian"),
    ("gl", "Galician"),
    ("mr", "Marathi"),
    ("pa", "Punjabi"),
    ("si", "Sinhala"),
    ("sn", "Shona"),
    ("yo", "Yoruba"),
    ("so", "Somali"),
    ("af", "Afrikaans"),
    ("oc", "Occitan"),
    ("ka", "Georgian"),
    ("be", "Belarusian"),
    ("tg", "Tajik"),
    ("sd", "Sindhi"),
    ("gu", "Gujarati"),
    ("am", "Amharic"),
    ("yi", "Yiddish"),
    ("uz", "Uzbek"),
    ("fo", "Faroese"),
    ("ht", "Haitian Creole"),
    ("ps", "Pashto"),
    ("tk", "Turkmen"),
    ("nn", "Norwegian Nynorsk"),
    ("mt", "Maltese"),
    ("sa", "Sanskrit"),
    ("lb", "Luxembourgish"),
    ("bo", "Tibetan"),
    ("mg", "Malagasy"),
    ("as", "Assamese"),
    ("tt", "Tatar"),
    ("haw", "Hawaiian"),
    ("ln", "Lingala"),
    ("ha", "Hausa"),
    ("ba", "Bashkir"),
    ("jw", "Javanese"),
    ("su", "Sundanese"),
    ("yue", "Cantonese"),
];

/// VoxCPM2's weights, which read the voices cloned in the twenty languages after Qwen3-TTS's
/// ten, from the recording and its words. A Qwen3-TTS conversation hands it those voices'
/// sentences.
pub const VOXCPM: &str = "voxcpm2:2b";
/// OmniVoice's weights, the ones its own entry runs, which read the voices cloned in the other
/// languages Whisper hears. Its model allows noncommercial use only, so its voices speak once
/// the person accepted that (`library::accepted`).
pub const OMNIVOICE: &str = "omnivoice:clone";

/// What reads a voice cloned in a language.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Reader {
    /// Qwen3-TTS's Base weights, for its ten languages.
    Qwen,
    /// VoxCPM2, for the next twenty.
    VoxCpm,
    /// OmniVoice, for the rest, for noncommercial use only.
    OmniVoice,
}

/// What reads a voice cloned in the language `speaks`.
pub fn reader(speaks: &str) -> Reader {
    match LANGUAGES.iter().position(|(_, title)| *title == speaks) {
        Some(0..10) => Reader::Qwen,
        Some(10..30) => Reader::VoxCpm,
        _ => Reader::OmniVoice,
    }
}

/// The voices cloned on this computer that can speak, by name, each with the language it speaks.
/// A recording renamed in the folder is found by its new name. A voice OmniVoice reads speaks
/// once the person accepted its noncommercial terms.
pub fn clones(cache: &Path) -> Vec<profiles::Voice> {
    let accepted = library::accepted();
    every_clone(cache)
        .into_iter()
        .filter(|(_, speaks)| speaks_now(speaks, accepted))
        .collect()
}

/// Whether a voice in the language `speaks` can speak, once the person `accepted` OmniVoice's
/// noncommercial terms or not.
fn speaks_now(speaks: &str, accepted: bool) -> bool {
    accepted || reader(speaks) != Reader::OmniVoice
}

/// Every voice cloned on this computer, whether it can speak yet or not.
fn every_clone(cache: &Path) -> Vec<profiles::Voice> {
    let folder = library::folder(cache);
    // A folder Boubou cannot write to still lists the voices it holds.
    let _ = library::tidy(&folder);
    let voices = library::scan(&folder).voices;
    voices
        .iter()
        .map(|voice| (voice.name.clone(), voice.speaks()))
        .collect()
}

/// The voices cloned on this computer that wait for the person to accept OmniVoice's
/// noncommercial terms.
pub fn unaccepted(cache: &Path) -> Vec<String> {
    let accepted = library::accepted();
    let every = every_clone(cache).into_iter();
    every
        .filter(|(_, speaks)| !speaks_now(speaks, accepted))
        .map(|(name, _)| name)
        .collect()
}

/// The Base weights of a Qwen3-TTS entry's size, which clone. CustomVoice weights cannot.
pub(crate) fn base(id: &str) -> Option<&'static str> {
    match id.get(..14)? {
        "qwen3-tts:0.6b" => Some("qwen3-tts:0.6b-base"),
        "qwen3-tts:1.7b" => Some("qwen3-tts:1.7b-base"),
        _ => None,
    }
}

/// Resolve the voice once, before the checklist, downloads and runner startup.
#[derive(Default)]
pub struct Voices {
    selected: Option<profiles::Voice>,
    /// Environment variable and weight profile for each local reader.
    readers: Vec<(&'static str, &'static str)>,
    /// Only a server with a built-in default offers voices to visitors.
    pub(crate) public: Option<String>,
    /// The private voice that a server offers to clients with the key.
    share: Option<Arc<crate::serve::Share>>,
}

impl Voices {
    pub fn local(id: &str, selected: Option<profiles::Voice>, cache: &Path) -> Self {
        let mut readers = Vec::new();
        if id == CLONE || base(id).is_some() {
            let cloned = clones(cache);
            let reads = |which| cloned.iter().any(|(_, language)| reader(language) == which);
            let cloner = if id == CLONE {
                base(library::model())
            } else {
                base(id).filter(|_| reads(Reader::Qwen))
            };
            if let Some(profile) = cloner {
                readers.push(("BOUBOU_CLONER", profile));
            }
            if reads(Reader::VoxCpm) {
                readers.push(("BOUBOU_VOXCPM", VOXCPM));
            }
            if reads(Reader::OmniVoice) {
                readers.push(("BOUBOU_OMNIVOICE", OMNIVOICE));
            }
        }
        Self {
            selected,
            readers,
            public: None,
            share: None,
        }
    }

    /// Says on stderr which weights of the profile `id` and of the readers of cloned voices allow
    /// noncommercial use only, before they are downloaded or loaded. It asks nothing.
    pub fn show_terms(&self, id: &str) {
        for notice in self.terms(id) {
            eprintln!("{notice}");
        }
    }

    fn terms(&self, id: &str) -> Vec<String> {
        // The page fetches OmniVoice later, once a voice in one of its languages first speaks.
        if id == CLONE {
            return profiles::noncommercial(OMNIVOICE)
                .map(|weights| format!("OmniVoice reads some languages. {}", weights.notice()))
                .into_iter()
                .collect();
        }
        std::iter::once(id)
            .chain(self.readers.iter().map(|(_, profile)| *profile))
            .filter_map(profiles::noncommercial)
            .map(profiles::Weights::notice)
            .collect()
    }

    pub fn serve(
        model: profiles::Model,
        selected: Option<profiles::Voice>,
        language: Option<&str>,
        pipeline: &[String],
        cache: &Path,
    ) -> Self {
        // Never consult the folder again. A renamed or removed entry is still private.
        // Keep the chosen recognizer, but don't configure a clone even for warmup.
        if model.library_voice(selected.as_ref().map(|(name, _)| name.as_str())) {
            return Self::default();
        }
        Self {
            public: public_voices(model, selected.as_ref(), language, pipeline, cache),
            selected,
            readers: Vec::new(),
            share: None,
        }
    }

    /// Adds the private `voice` to what a server with the model `id` offers, and what reads it.
    pub fn share(mut self, id: &str, voice: &library::Pinned) -> Result<Self> {
        let base = base(id).context("This model cannot read a cloned voice.")?;
        self.readers.push(match voice.reader {
            Reader::Qwen => ("BOUBOU_CLONER", base),
            Reader::VoxCpm => ("BOUBOU_VOXCPM", VOXCPM),
            Reader::OmniVoice => ("BOUBOU_OMNIVOICE", OMNIVOICE),
        });
        self.share = Some(Arc::new(crate::serve::Share::new(voice)?));
        Ok(self)
    }

    /// The voices that an app on the private link can choose. Qwen3-TTS, Kokoro, KittenTTS and
    /// Phonon take a voice for one session. Every other engine keeps the one it started with.
    pub(crate) fn for_apps(
        &self,
        id: &'static str,
        explicit_language: bool,
        pipeline: &[String],
    ) -> AppVoices {
        let model = profiles::Model::Modular(id);
        let selected = self.selected.as_ref();
        let listed = if model.library_voice(selected.map(|(name, _)| name.as_str())) {
            None
        } else {
            let language = selected
                .filter(|_| explicit_language)
                .map(|(_, title)| *title);
            public_voices(model, selected, language, pipeline, Path::new(""))
        };
        let listed: serde_json::Value = listed.map_or(json!(null), |list| {
            serde_json::from_str(&list).expect("a voice list is JSON")
        });
        let startup = &listed["voices"][0];
        // A clone, a recording and a voice that only pipeline options name have no language here.
        let Some(language) = startup["languages"][0]["title"].as_str() else {
            return AppVoices::only("custom");
        };
        let startup = match startup["id"].as_str() {
            Some(name) if name != "default" => name,
            _ => profiles::pocket(id).map_or("default", |(_, voice)| voice),
        };
        let catalog = profiles::catalog();
        let names: Vec<&str> = match id.split(':').next() {
            Some("qwen3-tts") => {
                return AppVoices {
                    startup: startup.into(),
                    others: profiles::VOICES.map(|(name, _)| (name, name.into())).into(),
                };
            }
            // This option changes the language of every Kokoro voice.
            Some("kokoro") if pipeline_option(pipeline, "kokoro_lang_code").is_none() => {
                catalog.kokoro.clone()
            }
            Some("kitten-tts") => profiles::KITTEN_VOICES
                .iter()
                .flat_map(|(name, id)| [*name, *id])
                .collect(),
            Some("phonon") => catalog.phonon.iter().map(|voice| voice.name).collect(),
            _ => Vec::new(),
        };
        let offered = |name| {
            let (found, voice) = model.voiced(Some(name), None, Path::new("")).ok()?;
            let (voice, speaks) = voice?;
            (found.id() == id && speaks == language).then_some((name, voice))
        };
        AppVoices {
            startup: startup.into(),
            others: names.into_iter().filter_map(offered).collect(),
        }
    }
}

fn pipeline_option<'a>(pipeline: &'a [String], name: &str) -> Option<&'a str> {
    pipeline.iter().enumerate().rev().find_map(|(i, arg)| {
        let flag = arg.strip_prefix("--")?;
        let (key, value) = match flag.split_once('=') {
            Some(pair) => pair,
            None => (flag, pipeline.get(i + 1)?.as_str()),
        };
        // Both runners accept hyphens, underscores and unambiguous prefixes.
        (!key.is_empty() && name.starts_with(&key.replace('-', "_"))).then_some(value)
    })
}

/// Pipeline flags follow --voice. Keep the original arguments and downloads, but
/// publish only speakers the active synthesizer can actually select.
fn public_voices(
    model: profiles::Model,
    selected: Option<&profiles::Voice>,
    language: Option<&str>,
    pipeline: &[String],
    cache: &Path,
) -> Option<String> {
    let id = model.id();
    let option = |name: &str| pipeline_option(pipeline, name);
    let family = id.split(':').next()?;
    let preset = match family {
        "qwen3-tts" => "qwen3",
        "kitten-tts" => "kitten",
        "pocket-tts" => "pocket",
        "chattts" => "chatTTS",
        "mms-tts" => "facebookMMS",
        other => other,
    };
    let active = option("tts").unwrap_or(preset);
    // A reference or voice file is not a public speaker. Never copy a path or
    // arbitrary model-specific name into the response or the public catalog.
    let private = match active {
        "qwen3" => option("qwen3_tts_ref_audio").or_else(|| option("qwen3_tts_ref_spk")),
        "omnivoice" => option("omnivoice_ref_audio")
            .or_else(|| option("omnivoice_ref_voices_dir"))
            .or_else(|| option("omnivoice_voice_clone_prompt")),
        "pocket" => {
            option("pocket_tts_voice").filter(|name| !profiles::catalog().pocket.contains(name))
        }
        "drama3" => option("drama3_ref_audio"),
        "irodori" => option("irodori_ref_audio"),
        _ => None,
    };
    if private.is_some() {
        return None;
    }
    let prefix = match active {
        "qwen3" | "phonon" | "supertonic" | "pocket" => format!("{active}_tts"),
        _ => active.to_owned(),
    };
    let custom =
        || json!({"voices":[{"id":"default","name":"Default","languages":[]}]}).to_string();
    if active != preset || option(&format!("{prefix}_model_name")).is_some() {
        return Some(custom());
    }
    let field = if active == "qwen3" {
        "speaker"
    } else {
        "voice"
    };
    let Some(name) = option(&format!("{prefix}_{field}")) else {
        return Some(voices(id, selected));
    };
    // A raw Qwen speaker option doesn't change the recognizer or name a clone.
    let choice = if active == "qwen3" {
        profiles::VOICES
            .into_iter()
            .find(|(speaker, _)| speaker.eq_ignore_ascii_case(name))
            .map(|(speaker, own)| {
                (
                    speaker.to_owned(),
                    selected.filter(|_| language.is_some()).map_or(own, |v| v.1),
                )
            })
    } else {
        model
            .voiced(Some(name), language, cache)
            .ok()
            .and_then(|(_, voice)| voice)
    };
    Some(
        choice
            .as_ref()
            .map_or_else(custom, |voice| voices(id, Some(voice))),
    )
}

/// What `GET /v1/audio/voices` answers for a model: the voices a text to read aloud can name,
/// first the one that reads when none is named. Qwen3-TTS offers its built-in speakers.
/// Every other model offers the one voice it starts with.
pub(crate) fn voices(id: &str, voice: Option<&profiles::Voice>) -> String {
    let named = |name: &str, speaks: &[&str]| {
        let languages: Vec<_> = speaks
            .iter()
            .map(|&title| {
                let mut codes = LANGUAGES.iter().chain(&profiles::SUPERTONIC_LANGUAGES);
                let code = codes.find(|(_, speaks)| *speaks == title);
                json!({"code": code.map_or("en", |(code, _)| *code), "title": title})
            })
            .collect();
        json!({"id": name.to_lowercase(), "name": name, "languages": languages})
    };
    let voices: Vec<_> = if id.starts_with("qwen3-tts:") {
        // The speaker the runner starts this entry with, unless --voice names another.
        let own = voice.map_or(if whisper(id) { "Vivian" } else { "Aiden" }, |voice| {
            &voice.0
        });
        let mut speakers = profiles::VOICES;
        speakers.sort_by_key(|(name, _)| *name != own);
        speakers
            .iter()
            .map(|(name, speaks)| match voice {
                // The speaker that speaks first does so in the language --language named.
                Some((first, language)) if first == name => named(name, &[language]),
                _ => named(name, &[speaks]),
            })
            .collect()
    } else if let Some((name, speaks)) = voice {
        // The Kokoro, KittenTTS or Supertonic voice that --voice named.
        vec![named(name, &[speaks])]
    } else if id == "chattts:whisper" {
        vec![named("Default", &["Chinese", "English"])]
    } else {
        // Kokoro's Whisper entry starts as its Parakeet entry does, in English.
        let speaks = if whisper(id) {
            "English".into()
        } else {
            language(id)
        };
        vec![named("Default", &[&speaks])]
    };
    json!({ "voices": voices }).to_string()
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
struct ModelFile {
    path: PathBuf,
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
    fn download(&self) -> Result<Download<'_>> {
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
    #[cfg(any(target_os = "macos", test))]
    fn recognizes(&self) -> bool {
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
pub(crate) const WHISPER_PROFILE: &str = "qwen3-tts:0.6b-customvoice-whisper";
pub(crate) const POCKET_SPEECH_PROFILE: &str = "pocket-tts:english_2026-10";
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
fn needed(id: &str, voices: &Voices, dir: &Path) -> Result<Vec<ModelFile>> {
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

fn decision_files() -> (PathBuf, Vec<ModelFile>) {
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

fn prepare_decision(cache: &Path, offline: bool) -> Result<PathBuf> {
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

/// Someone at a terminal reads the warning and talks without action decisions. A service asked
/// for them has nobody to read it, so it does not start.
fn decision_package(package: Result<PathBuf>, required: bool) -> Result<Option<PathBuf>> {
    match package {
        Ok(dir) => Ok(Some(dir)),
        Err(error) if required => Err(error),
        Err(error) => {
            eprintln!("Action decisions unavailable: {error:#}");
            Ok(None)
        }
    }
}

/// A service's log shows one step to take before the runner's own last words.
fn startup_failed(id: &str, error: anyhow::Error) -> anyhow::Error {
    if error.is::<crate::Cancelled>() {
        return error;
    }
    error.context(format!(
        "The voice engine for {id} did not start. Fix the cause shown after this, then start the \
         service again"
    ))
}

fn uses_packaged_llm(pipeline: &[String]) -> bool {
    [
        "llm_backend",
        "model_name",
        "base_url",
        "responses_api_base_url",
        "responses_api_stream",
    ]
    .iter()
    .all(|name| pipeline_option(pipeline, name).is_none())
}

/// Talks through this computer's audio devices, or through a browser page served at `door`.
/// With `mailboxes`, which only the per-user mailbox writer passes, a game can link, and gets
/// answers from the start. `stopped` ends it, and its owner decides what sets it.
#[allow(clippy::too_many_arguments)]
pub fn run(
    id: &'static str,
    cache: &Path,
    offline: bool,
    door: Option<&crate::serve::Options>,
    manual: bool,
    decision_model: bool,
    voices: Voices,
    explicit_language: bool,
    pipeline: &[String],
    mailboxes: Option<crate::link::Mailboxes>,
    recordings: Option<&crate::Recordings>,
    route: &crate::audio::Route,
    stopped: &std::sync::atomic::AtomicBool,
) -> Result<()> {
    run_with(
        id,
        cache,
        offline,
        door,
        manual,
        decision_model,
        &voices,
        explicit_language,
        pipeline,
        mailboxes,
        recordings,
        stopped,
        || Ok((prepare(id, &voices, cache, offline)?, release_dir()?)),
        |model, game| {
            crate::live::microphone(
                cache,
                model,
                stopped,
                manual,
                route,
                voices
                    .selected
                    .as_ref()
                    .map_or_else(|| language(id), |(_, language)| (*language).into())
                    .trim_end_matches(" (Whisper)"),
                || game.map(crate::link::Answering::finish).transpose(),
            )
        },
    )
}

/// `run`, with what a test cannot use passed in: `prepare` returns the installed runtime and the
/// folder of the packaged runner, and `microphone` talks through the audio devices.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_with(
    id: &'static str,
    cache: &Path,
    offline: bool,
    door: Option<&crate::serve::Options>,
    manual: bool,
    decision_model: bool,
    voices: &Voices,
    explicit_language: bool,
    pipeline: &[String],
    mailboxes: Option<crate::link::Mailboxes>,
    recordings: Option<&crate::Recordings>,
    stopped: &std::sync::atomic::AtomicBool,
    prepare: impl FnOnce() -> Result<(PathBuf, PathBuf)>,
    microphone: impl FnOnce(crate::live::Model, Option<crate::link::Answering>) -> Result<()>,
) -> Result<()> {
    if decision_model {
        ensure!(
            uses_packaged_llm(pipeline),
            "--decision-model requires the packaged language model."
        );
        ensure!(
            door.is_none() || voices.public.is_some(),
            "--decision-model requires a Realtime voice."
        );
    }
    let public_id = if pipeline.is_empty() { id } else { "custom" };
    let game = mailboxes
        .filter(|_| door.is_none())
        .map(|mailboxes| {
            let voices = voices.for_apps(id, explicit_language, pipeline);
            let ready = crate::link::Ready::modular(id, public_id, voices);
            crate::link::Answering::start(mailboxes, ready)
        })
        .transpose()?;
    let (installed, dir) = prepare()?;
    let entry = dir.join(runner(&dir)?.host.entry());
    // Pipeline options may name any model, so only they let the runner reach the Hub.
    let hub = !(offline || pipeline.is_empty());
    let headless = door.is_some_and(crate::serve::Options::headless);
    let decision = if decision_model {
        let package = prepare_decision(cache, offline);
        progress::step(Step::Start);
        decision_package(package, headless)?
    } else {
        None
    };
    // Declared before the server, so it is deleted only after the last runner has stopped.
    let temporary = voices
        .share
        .as_ref()
        .map(|_| crate::serve::Temporary::new());
    let temporary = temporary.transpose()?;
    // Prepared once. A replacement starts from the same files.
    let command = || {
        let mut command = chat::Server::command(installed.join("bin/python3"));
        command
            .args(["-I", "-B"])
            .arg(&entry)
            .arg(id)
            .arg(cache.join("qwen"))
            .arg(dir.join("models.json"));
        // Later options replace earlier ones: the voice replaces the model's own speaker, and
        // pipeline options replace both.
        voices.configure(&mut command, id, cache, explicit_language, pipeline);
        command
            .env("HF_HUB_OFFLINE", if hub { "0" } else { "1" })
            .env_remove("BOUBOU_DECISION_MODEL");
        if let Some(dir) = &decision {
            command.env("BOUBOU_DECISION_MODEL", dir);
        }
        if let Some(temporary) = &temporary {
            command.env("TMPDIR", &temporary.0);
        }
        command
    };
    // A model that the Hub client fetches first can take long to arrive.
    let patience = Duration::from_secs(if hub { 3600 } else { 300 });
    let mut first = command();
    if let Some(game) = &game {
        first.env("BOUBOU_LINK_KEY", &game.runner_key);
    }
    let (mut server, mut session) =
        Server::start(first, patience, manual, stopped).map_err(|error| {
            if headless {
                startup_failed(id, error)
            } else {
                error
            }
        })?;
    let serving = door.is_some();
    let result = match (door, recordings) {
        (Some(options), _) => {
            // Starting proved the runner ready; its one conversation goes to whoever visits.
            drop(session);
            let service = |server: &Server| {
                let profile = crate::serve::Profile {
                    id: public_id,
                    tools: uses_packaged_llm(pipeline),
                    decision_model: decision.is_some(),
                    beside: options.beside(),
                };
                let mut api = server.replaceable_api(voices.public.clone(), profile)?;
                api.share = voices.share.clone();
                anyhow::Ok(crate::serve::Service::Modular(api))
            };
            let launch = || {
                let (server, _) = Server::start(command(), patience, manual, stopped)?;
                anyhow::Ok(server)
            };
            let door = crate::serve::Door::open(options, cache, service(&server)?)?;
            keep_serving(
                &door,
                &mut server,
                stopped,
                |server| {
                    let stopped = server.stop();
                    if let Some(temporary) = &temporary {
                        temporary.clear()?;
                    }
                    stopped
                },
                launch,
                service,
                |server| chat::from_browser(server, &door, stopped),
            )
        }
        (None, Some(recordings)) => chat::FileTurns::new(&mut server, &mut session, stopped)
            .and_then(|mut turns| crate::from_files(recordings, &mut turns, stopped)),
        (None, None) => microphone(crate::live::Model::Modular(&mut server, &mut session), game),
    };
    crate::check_cancel(stopped)?;
    // Explaining can take a moment. Ctrl+C then ends the wait and keeps the error.
    result.map_err(|error| match serving {
        true => error,
        false => server.explain(error, stopped),
    })
}

impl Voices {
    fn configure(
        &self,
        command: &mut Command,
        id: &str,
        cache: &Path,
        explicit_language: bool,
        pipeline: &[String],
    ) {
        // Never inherit a library, a reader, a default or a private Link from the shell.
        for key in [
            "BOUBOU_LINK_KEY",
            "BOUBOU_BIN",
            "BOUBOU_KEY",
            "BOUBOU_VOICES_DIR",
            "BOUBOU_VOICES",
            "BOUBOU_PUBLIC_VOICES",
            "BOUBOU_VOICE",
            "BOUBOU_CLONER",
            "BOUBOU_VOXCPM",
            "BOUBOU_OMNIVOICE",
            "BOUBOU_SHARED_VOICE",
            "BOUBOU_REPLY_LANGUAGE",
            "BOUBOU_TYPED_ONLY",
        ] {
            command.env_remove(key);
        }
        // Give the reader the same default and IDs the gateway lists.
        if let Some(list) = &self.public {
            command.env("BOUBOU_PUBLIC_VOICES", list);
        }
        command.envs(self.readers.iter().copied());
        if let Some(share) = &self.share {
            // Only this voice. The runner learns of no folder.
            command.env("BOUBOU_SHARED_VOICE", &share.runner);
        } else if !self.readers.is_empty() {
            command.env("BOUBOU_VOICES", library::folder(cache));
        }
        if let Some(voice) = &self.selected {
            if id.starts_with("qwen3-tts:") && !library::built_in(&voice.0) {
                command.env("BOUBOU_VOICE", &voice.0);
            }
            let (options, language) = speech(id, voice, explicit_language);
            command.args(options);
            if let Some(language) = language {
                command.env("BOUBOU_REPLY_LANGUAGE", language);
            }
        }
        command.args(pipeline);
        // Pipeline options may replace the recognizer.
        allow_language_hint(command, pipeline.is_empty() && whisper(id));
    }
}

/// The speech options and any fixed reply language that replaces the profile's default.
fn speech(
    id: &str,
    voice: &profiles::Voice,
    explicit_language: bool,
) -> (Vec<String>, Option<&'static str>) {
    let (name, language) = (voice.0.as_str(), voice.1);
    let lowercase = language.to_lowercase();
    let mut reply = Some(language);
    let options = if id.starts_with("kokoro:") {
        // On Whisper, Kokoro switches voices with the speaker's language.
        if whisper(id) {
            reply = None;
        }
        // A Kokoro voice's first letter is its language code.
        vec!["--kokoro_voice", name, "--kokoro_lang_code", &name[..1]]
    } else if id.starts_with("kitten-tts:") {
        vec!["--kitten_voice", name]
    } else if id.starts_with("pocket-tts:") {
        // The SDK finds a preset's voice state for the profile's config in the pinned snapshot.
        vec!["--pocket_tts_voice", name]
    } else if id.starts_with("phonon:") {
        vec!["--phonon_tts_voice", name]
    } else if id.starts_with("supertonic:") {
        let code = profiles::SUPERTONIC_LANGUAGES
            .iter()
            .find(|(_, speaks)| *speaks == language)
            .map_or("en", |(code, _)| *code);
        // Upstream reads each reply in the language Parakeet heard, and in this one when it
        // could not tell.
        vec![
            "--supertonic_tts_voice",
            name,
            "--supertonic_tts_lang",
            code,
        ]
    } else {
        // The runner finds a cloned voice by its name instead of a speaker option.
        let mut options = Vec::new();
        if library::built_in(name) {
            options.extend(["--qwen3_tts_speaker", name]);
        }
        if explicit_language {
            options.extend(["--qwen3_tts_language", &lowercase]);
        } else if reader(language) == Reader::Qwen {
            // Qwen speakers follow the profile unless --language was given. A clone read
            // by VoxCPM2 or OmniVoice always needs its own language.
            reply = None;
        }
        options
    };
    (options.into_iter().map(String::from).collect(), reply)
}

/// What `boubou clone` prepares: Qwen3-TTS 0.6B Base weights, which clone, and Whisper, which
/// writes down what an uploaded clip says.
pub const CLONE: &str = "qwen3-tts:clone";

/// Opens the runner's page in a browser, where a person clones a voice into `voices`, until
/// Ctrl+C. The page lists the folder through `boubou voices`, with the commands for each voice.
pub fn clone(cache: &Path, voices: &Path, setup: &Voices) -> Result<()> {
    use std::{io::Read, sync::atomic::Ordering};

    library::ready(voices)?;
    let installed = prepare(CLONE, setup, cache, false)?;
    let stopped = crate::interrupted()?;
    // Only the browser Boubou opens holds the key to what the page does.
    let mut key = [0; 16];
    fs::File::open("/dev/urandom")?.read_exact(&mut key)?;
    let key = assets::hex(&key);
    let mut command = chat::Server::command(installed.join("bin/python3"));
    command
        .args(["-I", "-B"])
        .arg(release_dir()?.join("mac.py"))
        .args(["clone", CLONE])
        .arg(cache.join("qwen"))
        .arg(release_dir()?.join("models.json"))
        .env("BOUBOU_VOICES", voices)
        .env(
            "BOUBOU_CLONER",
            base(library::model()).context("No Base weights clone here.")?,
        )
        // Fetched by `boubou voices --prepare` when a voice they read first speaks.
        .env("BOUBOU_VOXCPM", VOXCPM)
        .env("BOUBOU_OMNIVOICE", OMNIVOICE)
        .env("BOUBOU_BIN", std::env::current_exe()?)
        .env("BOUBOU_KEY", &key);
    let (mut server, _) = chat::Server::launch(command, Duration::from_secs(300), &stopped)?;
    let link = format!("http://127.0.0.1:{}/#{key}", server.address.port());
    let opened = Command::new("open").arg(&link).status();
    let note = if opened.is_ok_and(|status| status.success()) {
        "Opened the voice page in your browser."
    } else {
        "Open the voice page in a browser:"
    };
    if !progress::finish(note) {
        eprintln!("{note}");
    }
    eprintln!("  {link}\n  Press Ctrl+C when you are done.");
    while !stopped.load(Ordering::SeqCst) {
        server.check()?;
        std::thread::sleep(Duration::from_millis(200));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The codes `command` gives its runner. `Some(None)` keeps out those of the shell.
    fn language_codes(command: &Command) -> Option<Option<&std::ffi::OsStr>> {
        let mut envs = command.get_envs();
        envs.find_map(|(name, codes)| (name == "BOUBOU_LANGUAGE_CODES").then_some(codes))
    }

    #[test]
    fn transcription_command_preserves_prepared_paths_and_is_offline() {
        let installed = Path::new("/installed runtime");
        let entry = Path::new("/package/qwen/mac.py");
        let cache = Path::new("/cache root");
        let paths: Vec<PathBuf> = (0..10)
            .map(|index| PathBuf::from(format!("hub/snapshot/file-{index}")))
            .collect();
        let backend = crate::serve::TranscriptionBackend::Whisper;
        let command = transcription_command(installed, entry, cache, &paths, backend);
        let codes = LANGUAGES.map(|(code, _)| code).join(" ");
        assert_eq!(language_codes(&command), Some(Some(codes.as_ref())));
        let args: Vec<_> = command.get_args().collect();
        let mut expected = vec![
            installed.join("bin/python3").into_os_string(),
            "-I".into(),
            "-B".into(),
            entry.as_os_str().to_owned(),
            "serve-transcription".into(),
            cache.join("qwen").into_os_string(),
        ];
        expected.extend(paths.iter().map(|path| path.as_os_str().to_owned()));
        assert!(
            args.ends_with(
                &expected
                    .iter()
                    .map(|arg| arg.as_os_str())
                    .collect::<Vec<_>>()
            )
        );
        let envs: std::collections::HashMap<_, _> = command.get_envs().collect();
        assert_eq!(
            envs.get(std::ffi::OsStr::new("HF_HUB_OFFLINE")),
            Some(&Some(std::ffi::OsStr::new("1")))
        );
        assert_eq!(
            envs.get(std::ffi::OsStr::new("HF_HUB_DISABLE_TELEMETRY")),
            Some(&Some(std::ffi::OsStr::new("1")))
        );
        assert_eq!(
            envs.get(std::ffi::OsStr::new("BOUBOU_LINK_KEY")),
            Some(&None)
        );
        assert_eq!(
            envs.get(std::ffi::OsStr::new("BOUBOU_DECISION_MODEL")),
            Some(&None)
        );
    }

    #[test]
    fn speech_transcription_commands_partition_verified_paths() -> Result<()> {
        let installed = Path::new("/installed runtime");
        let entry = Path::new("/package/qwen/mac.py");
        let cache = Path::new("/cache root");
        let paths: Vec<PathBuf> = (0..13)
            .map(|i| PathBuf::from(format!("hub/file-{i}")))
            .collect();
        let (speech, transcription) = combined_commands(
            installed,
            entry,
            entry,
            cache,
            &paths,
            crate::serve::TranscriptionBackend::Whisper,
        )?;
        let codes = LANGUAGES.map(|(code, _)| code).join(" ");
        assert_eq!(language_codes(&speech), None);
        assert_eq!(language_codes(&transcription), Some(Some(codes.as_ref())));
        for (command, verb, selected) in [
            (speech, "serve-speech", &paths[..3]),
            (transcription, "serve-transcription", &paths[3..]),
        ] {
            let args: Vec<_> = command.get_args().collect();
            let mut expected = vec![
                installed.join("bin/python3").into_os_string(),
                "-I".into(),
                "-B".into(),
                entry.as_os_str().to_owned(),
                verb.into(),
                cache.join("qwen").into_os_string(),
            ];
            expected.extend(selected.iter().map(|path| path.as_os_str().to_owned()));
            assert!(
                args.ends_with(
                    &expected
                        .iter()
                        .map(|arg| arg.as_os_str())
                        .collect::<Vec<_>>()
                )
            );
            assert_eq!(args.len(), expected.len() + 3);
        }
        assert!(
            combined_commands(
                installed,
                entry,
                entry,
                cache,
                &paths[..12],
                crate::serve::TranscriptionBackend::Whisper
            )
            .is_err()
        );
        let speech_entry = Path::new("/package/qwen/pocket_speech.py");
        let transcription_entry = Path::new("/package/qwen/cuda.py");
        let (speech, transcription) = combined_commands(
            installed,
            speech_entry,
            transcription_entry,
            cache,
            &paths[..4],
            crate::serve::TranscriptionBackend::Parakeet,
        )?;
        let speech_args: Vec<_> = speech.get_args().collect();
        let stt_args: Vec<_> = transcription.get_args().collect();
        assert!(speech_args.contains(&speech_entry.as_os_str()));
        assert!(
            speech_args.ends_with(&paths[..3].iter().map(|p| p.as_os_str()).collect::<Vec<_>>())
        );
        assert!(stt_args.contains(&transcription_entry.as_os_str()));
        assert!(stt_args.ends_with(&[paths[3].as_os_str()]));
        // Parakeet takes no hint, whatever the shell says.
        assert_eq!(language_codes(&transcription), Some(None));
        assert!(
            combined_commands(
                installed,
                speech_entry,
                transcription_entry,
                cache,
                &paths[..3],
                crate::serve::TranscriptionBackend::Parakeet
            )
            .is_err()
        );
        assert!(
            combined_commands(
                installed,
                speech_entry,
                transcription_entry,
                cache,
                &paths[..4],
                crate::serve::TranscriptionBackend::Whisper
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn linux_combined_inventory_and_host_guards() -> Result<()> {
        let owners = vec![POCKET_SPEECH_PROFILE.to_owned()];
        let mut records = pocket_speech_manifest_fixture();
        records.retain(|record| record["components"] != json!(["stt"]));
        records.push(
            json!({"path": PARAKEET_ASSET, "url": "https://example.invalid/model",
            "size": 1, "sha256": "a".repeat(64), "profiles": owners, "components": ["stt"]}),
        );
        let parse = |values: &[serde_json::Value]| -> Result<Vec<ModelFile>> {
            Ok(serde_json::from_value(json!(values))?)
        };
        let files = parse(&records)?;
        let selected =
            selected_model_files(&files, &owners, Preparation::LinuxSpeechTranscription)?;
        assert_eq!(selected.len(), 4);
        assert_eq!(selected[3].path, Path::new(PARAKEET_ASSET));
        assert!(selected[..3].iter().all(|f| f.path != selected[3].path));
        for index in [0, records.len() - 1] {
            let mut missing = records.clone();
            missing.remove(index);
            assert!(
                selected_model_files(
                    &parse(&missing)?,
                    &owners,
                    Preparation::LinuxSpeechTranscription
                )
                .is_err()
            );
            let mut duplicate = records.clone();
            duplicate.push(duplicate[index].clone());
            assert!(
                selected_model_files(
                    &parse(&duplicate)?,
                    &owners,
                    Preparation::LinuxSpeechTranscription
                )
                .is_err()
            );
            let mut forged = records.clone();
            forged[index]["path"] = json!("hub/forged");
            assert!(
                selected_model_files(
                    &parse(&forged)?,
                    &owners,
                    Preparation::LinuxSpeechTranscription
                )
                .is_err()
            );
            let mut wrong = records.clone();
            wrong[index]["components"] = json!(["llm"]);
            assert!(
                selected_model_files(
                    &parse(&wrong)?,
                    &owners,
                    Preparation::LinuxSpeechTranscription
                )
                .is_err()
            );
        }
        let mut extra = records.clone();
        extra.push(json!({"path":"hub/extra", "url":"", "size":1, "sha256":"x", "profiles":owners, "components":["stt"]}));
        assert!(
            selected_model_files(
                &parse(&extra)?,
                &owners,
                Preparation::LinuxSpeechTranscription
            )
            .is_err()
        );
        assert!(
            selected_model_files(
                &files,
                &["other".into()],
                Preparation::LinuxSpeechTranscription
            )
            .is_err()
        );
        check_linux_requirements(
            "2.39",
            "580.65.06",
            Preparation::LinuxSpeechTranscription,
            (2, 39, 0),
            || panic!("driver must not be checked"),
        )?;
        assert!(
            check_linux_requirements(
                "2.39",
                "580.65.06",
                Preparation::LinuxSpeechTranscription,
                (2, 38, 0),
                || panic!("glibc first")
            )
            .is_err()
        );
        let mac = Host::Mac {
            min_macos: "15".into(),
        };
        let linux = Host::Cuda {
            min_nvidia_driver: "580.65.06".into(),
            min_glibc: "2.39".into(),
        };
        assert!(check_selection_host(&mac, Preparation::LinuxSpeechTranscription).is_err());
        check_selection_host(&linux, Preparation::LinuxSpeechTranscription)?;
        assert!(check_selection_host(&linux, Preparation::SpeechTranscription).is_err());
        Ok(())
    }

    #[test]
    fn linux_combined_verifies_both_partitions_offline() -> Result<()> {
        let dir = env::temp_dir().join(format!("boubou-linux-combined-{}", std::process::id()));
        fs::create_dir(&dir)?;
        let result = (|| -> Result<()> {
            let owners = vec![POCKET_SPEECH_PROFILE.to_owned()];
            let mut records = pocket_speech_manifest_fixture();
            records.retain(|record| record["components"] != json!(["stt"]));
            records.push(json!({"path": PARAKEET_ASSET, "url": "https://example.invalid/model",
                "size": 1, "sha256": assets::sha256(&b"a"[..], None)?, "profiles": owners, "components": ["stt"]}));
            let digest = assets::sha256(&b"a"[..], None)?;
            for record in &mut records {
                record["sha256"] = json!(digest);
            }
            let files: Vec<ModelFile> = serde_json::from_value(json!(records))?;
            let selected =
                selected_model_files(&files, &owners, Preparation::LinuxSpeechTranscription)?;
            for file in &selected {
                let path = dir.join(&file.path);
                fs::create_dir_all(path.parent().unwrap())?;
                fs::write(path, b"a")?;
            }
            assert_eq!(
                verified_model_paths(
                    &owners,
                    &dir,
                    &files,
                    &selected,
                    true,
                    Preparation::LinuxSpeechTranscription
                )?
                .len(),
                4
            );
            for index in [0, 3] {
                let path = dir.join(&selected[index].path);
                fs::write(&path, b"b")?;
                assert!(
                    verified_model_paths(
                        &owners,
                        &dir,
                        &files,
                        &selected,
                        true,
                        Preparation::LinuxSpeechTranscription
                    )
                    .is_err()
                );
                fs::remove_file(&path)?;
                assert!(
                    verified_model_paths(
                        &owners,
                        &dir,
                        &files,
                        &selected,
                        true,
                        Preparation::LinuxSpeechTranscription
                    )
                    .is_err()
                );
                fs::write(&path, b"a")?;
            }
            Ok(())
        })();
        fs::remove_dir_all(dir)?;
        result
    }

    /// A private runner that takes 2 seconds to stop. It serves the API at `path`, or makes
    /// the file `path` and keeps loading.
    fn slow_to_stop(path: &str) -> Command {
        let mut command = Server::command("python3");
        command.args([
            "-I",
            "-B",
            "-c",
            r#"
import os, signal, socket, sys, time
with os.fdopen(int(os.environ.pop("BOUBOU_RUNNER_FD")), "rb") as pipe:
    key = pipe.read()
listener = socket.socket(fileno=int(os.environ.pop("BOUBOU_RUNNER_SOCKET")))
def stop(*_):
    time.sleep(2)
    os._exit(0)
signal.signal(signal.SIGTERM, stop)
if not sys.argv[1].startswith("/v1/"):
    open(sys.argv[1], "x").close()
    time.sleep(30)
listener.listen()
while True:
    with listener.accept()[0] as peer:
        request = b""
        while not request.endswith(b"\r\n\r\n") and (part := peer.recv(1024)):
            request += part
        assert request.startswith(("POST " + sys.argv[1] + " HTTP/1.1\r\n").encode())
        assert b"Boubou-Runner-Key: " + key + b"\r\n" in request
        peer.sendall(b"HTTP/1.1 415 Unsupported Media Type\r\n\r\n")
"#,
            path,
        ]);
        command
    }

    #[test]
    fn speech_transcription_pair_starts_and_stops_both_private_listeners() -> Result<()> {
        use std::net::TcpStream;
        use std::sync::atomic::AtomicBool;
        if crate::test_support::passed_alone() {
            return Ok(());
        }
        let mut pair = start_private_pair(
            slow_to_stop("/v1/audio/speech"),
            slow_to_stop("/v1/audio/transcriptions"),
            Duration::from_secs(5),
            &AtomicBool::new(false),
        )?;
        pair.speech.check()?;
        pair.transcription.check()?;
        let speech_address = pair.speech.address;
        let transcription_address = pair.transcription.address;
        assert_ne!(speech_address, transcription_address);
        // Each runner takes 2 seconds to stop, and both stop during the same two.
        let began = std::time::Instant::now();
        drop(pair);
        let took = began.elapsed().as_millis();
        assert!((2000..3500).contains(&took), "{took} ms");
        for address in [speech_address, transcription_address] {
            assert!(TcpStream::connect_timeout(&address, Duration::from_millis(200)).is_err());
        }
        Ok(())
    }

    #[test]
    fn a_stop_while_the_second_runner_loads_stops_both_at_once() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Instant;
        if crate::test_support::passed_alone() {
            return;
        }
        let loading = env::temp_dir().join(format!("boubou-pair-loading-{}", std::process::id()));
        let stopped = AtomicBool::new(false);
        let (began, error) = std::thread::scope(|scope| {
            let stop = scope.spawn(|| {
                let deadline = Instant::now() + Duration::from_secs(10);
                while !loading.exists() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(10));
                }
                stopped.store(true, Ordering::SeqCst);
                Instant::now()
            });
            let error = start_private_pair(
                slow_to_stop("/v1/audio/speech"),
                slow_to_stop(loading.to_str().unwrap()),
                Duration::from_secs(10),
                &stopped,
            )
            .err()
            .expect("a stop must end the start");
            (stop.join().unwrap(), error)
        });
        let took = began.elapsed().as_millis();
        assert!(error.is::<crate::Cancelled>(), "{error}");
        assert!((2000..3500).contains(&took), "{took} ms");
        fs::remove_file(loading).unwrap();
    }

    #[test]
    fn speech_transcription_second_failure_releases_first_listener() -> Result<()> {
        use std::net::TcpStream;
        use std::sync::atomic::AtomicBool;
        if crate::test_support::passed_alone() {
            return Ok(());
        }
        let dir = env::temp_dir().join(format!("boubou-pair-start-{}", std::process::id()));
        fs::create_dir(&dir)?;
        let result = (|| -> Result<()> {
            let address = dir.join("listener");
            let mut speech = Server::command("python3");
            speech
                .args([
                    "-I",
                    "-B",
                    "-c",
                    r#"
import os, socket, sys, time
with os.fdopen(int(os.environ.pop("BOUBOU_RUNNER_FD")), "rb") as pipe:
    key = pipe.read()
listener = socket.socket(fileno=int(os.environ.pop("BOUBOU_RUNNER_SOCKET")))
listener.listen()
with open(sys.argv[1], "w") as out:
    out.write(str(listener.getsockname()[1]))
with listener.accept()[0] as peer:
    request = b""
    while not request.endswith(b"\r\n\r\n"):
        request += peer.recv(1)
    assert request.startswith(b"POST /v1/audio/speech HTTP/1.1\r\n")
    assert b"Boubou-Runner-Key: " + key + b"\r\n" in request
    peer.sendall(b"HTTP/1.1 415 Unsupported Media Type\r\n\r\n")
time.sleep(30)
"#,
                ])
                .arg(&address);
            let mut transcription = Server::command("python3");
            transcription.args(["-I", "-B", "-c", "raise SystemExit(1)"]);
            assert!(
                start_private_pair(
                    speech,
                    transcription,
                    Duration::from_secs(5),
                    &AtomicBool::new(false)
                )
                .is_err()
            );
            let port: u16 = fs::read_to_string(&address)?.parse()?;
            assert!(
                TcpStream::connect_timeout(
                    &([127, 0, 0, 1], port).into(),
                    Duration::from_millis(200)
                )
                .is_err()
            );
            Ok(())
        })();
        fs::remove_dir_all(dir)?;
        result
    }

    #[test]
    fn speech_transcription_aborts_second_start_when_speech_exits() -> Result<()> {
        use std::net::TcpStream;
        use std::sync::atomic::AtomicBool;
        use std::time::Instant;

        if crate::test_support::passed_alone() {
            return Ok(());
        }
        let dir = env::temp_dir().join(format!("boubou-pair-peer-exit-{}", std::process::id()));
        fs::create_dir(&dir)?;
        let result = (|| -> Result<()> {
            let speech_port = dir.join("speech-port");
            let transcription_port = dir.join("transcription-port");
            let mut speech = Server::command("python3");
            speech
                .args([
                    "-I",
                    "-B",
                    "-c",
                    r#"
import os, socket, sys, time
with os.fdopen(int(os.environ.pop("BOUBOU_RUNNER_FD")), "rb") as pipe:
    key = pipe.read()
listener = socket.socket(fileno=int(os.environ.pop("BOUBOU_RUNNER_SOCKET")))
listener.listen()
with open(sys.argv[1], "w") as out:
    out.write(str(listener.getsockname()[1]))
listener.settimeout(4)
with listener.accept()[0] as peer:
    peer.settimeout(4)
    request = b""
    while not request.endswith(b"\r\n\r\n"):
        part = peer.recv(256)
        if not part:
            raise SystemExit(2)
        request += part
    assert b"Boubou-Runner-Key: " + key + b"\r\n" in request
    peer.sendall(b"HTTP/1.1 415 Unsupported Media Type\r\n\r\n")
deadline = time.monotonic() + 6
while not os.path.exists(sys.argv[2]) and time.monotonic() < deadline:
    time.sleep(0.01)
if not os.path.exists(sys.argv[2]):
    raise SystemExit(3)
"#,
                ])
                .arg(&speech_port)
                .arg(&transcription_port);
            let mut transcription = Server::command("python3");
            transcription
                .args([
                    "-I",
                    "-B",
                    "-c",
                    r#"
import os, socket, sys, time
os.close(int(os.environ.pop("BOUBOU_RUNNER_FD")))
listener = socket.socket(fileno=int(os.environ.pop("BOUBOU_RUNNER_SOCKET")))
listener.listen()
with open(sys.argv[1] + ".tmp", "w") as out:
    out.write(str(listener.getsockname()[1]))
os.replace(sys.argv[1] + ".tmp", sys.argv[1])
listener.settimeout(6)
try:
    with listener.accept()[0] as peer:
        peer.settimeout(1)
        request = b""
        while not request.endswith(b"\r\n\r\n"):
            part = peer.recv(256)
            if not part:
                break
            request += part
        time.sleep(6)
except (TimeoutError, OSError):
    pass
"#,
                ])
                .arg(&transcription_port);
            let began = Instant::now();
            let error = start_private_pair(
                speech,
                transcription,
                Duration::from_secs(8),
                &AtomicBool::new(false),
            )
            .err()
            .expect("speech exit must abort second startup");
            assert!(error.to_string().contains("runner stopped"));
            assert!(began.elapsed() < Duration::from_secs(4));
            for path in [&speech_port, &transcription_port] {
                let port: u16 = fs::read_to_string(path)?.parse()?;
                assert!(
                    TcpStream::connect_timeout(
                        &([127, 0, 0, 1], port).into(),
                        Duration::from_millis(200)
                    )
                    .is_err()
                );
            }
            Ok(())
        })();
        fs::remove_dir_all(dir)?;
        result
    }

    #[test]
    fn speech_transcription_start_checks_cancellation_before_preparation() {
        let stopped = std::sync::atomic::AtomicBool::new(true);
        let error = start_speech_transcription(Path::new("/unused"), true, &stopped)
            .err()
            .expect("cancelled startup must fail");
        assert!(error.is::<crate::Cancelled>());
    }

    #[test]
    fn speech_catalog_contains_only_default_alba() {
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&speech_catalog()).unwrap(),
            json!({"voices": [{"id": "default", "name": "Alba", "languages": [{"code": "en", "title": "English"}]}]})
        );
    }

    #[test]
    fn speech_start_checks_cancellation_before_preparation() {
        let stopped = std::sync::atomic::AtomicBool::new(true);
        let error = start_speech(Path::new("/unused"), true, &stopped)
            .err()
            .expect("cancelled startup must fail");
        assert!(error.is::<crate::Cancelled>());
    }

    #[test]
    fn linux_speech_uses_private_entry_and_exact_pinned_assets() {
        let host = Host::Cuda {
            min_nvidia_driver: "580.65.06".into(),
            min_glibc: "2.39".into(),
        };
        let mac = Host::Mac {
            min_macos: "15".into(),
        };
        assert_eq!(host.speech_entry(), "pocket_speech.py");
        assert_eq!(host.entry(), "cuda.py");
        assert_eq!(mac.speech_entry(), "mac.py");
        let installed = Path::new("/installed");
        let entry = Path::new("/package/qwen").join(host.speech_entry());
        let cache = Path::new("/cache");
        let paths: Vec<_> = POCKET_SPEECH_INVENTORY.iter().map(PathBuf::from).collect();
        let command = private_command(installed, &entry, cache, &paths, chat::PrivateApi::Speech);
        let args: Vec<_> = command.get_args().collect();
        let mut expected = vec![
            installed.join("bin/python3").into_os_string(),
            "-I".into(),
            "-B".into(),
            entry.into_os_string(),
            "serve-speech".into(),
            cache.join("qwen").into_os_string(),
        ];
        expected.extend(paths.iter().map(|path| path.as_os_str().to_owned()));
        assert!(
            args.ends_with(
                &expected
                    .iter()
                    .map(|arg| arg.as_os_str())
                    .collect::<Vec<_>>()
            )
        );
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    fn linux_speech_checks_the_actual_host_and_glibc() -> Result<()> {
        let mut runner: Runner = serde_json::from_value(json!({
            "size": 1, "sha256": "a".repeat(64), "tree_sha256": "a".repeat(64),
            "min_nvidia_driver": "580.65.06", "min_glibc": "0"
        }))?;
        check_host_for(&runner, Preparation::PocketSpeech)?;
        let Host::Cuda { min_glibc, .. } = &mut runner.host else {
            unreachable!()
        };
        *min_glibc = "9999.0".into();
        assert!(
            check_host_for(&runner, Preparation::PocketSpeech)
                .unwrap_err()
                .to_string()
                .contains("glibc 9999.0")
        );
        Ok(())
    }

    #[test]
    fn linux_cpu_speech_requires_glibc_but_only_full_requires_driver() -> Result<()> {
        check_linux_requirements(
            "2.39",
            "580.65.06",
            Preparation::PocketSpeech,
            (2, 39, 0),
            || panic!("CPU-only speech must not inspect the NVIDIA driver"),
        )?;
        let error = check_linux_requirements(
            "2.39",
            "580.65.06",
            Preparation::PocketSpeech,
            (2, 38, 0),
            || panic!("glibc must be checked first"),
        )
        .unwrap_err();
        assert!(error.to_string().contains("glibc 2.39"));
        for preparation in [
            Preparation::Full,
            Preparation::WhisperOnly,
            Preparation::SpeechTranscription,
        ] {
            let error =
                check_linux_requirements("2.39", "580.65.06", preparation, (2, 39, 0), || {
                    anyhow::bail!("no NVIDIA driver")
                })
                .unwrap_err();
            assert!(error.to_string().contains("no NVIDIA driver"));
            assert!(
                check_linux_requirements("2.39", "580.65.06", preparation, (2, 39, 0), || {
                    Ok("NVRM version: 575.57.08".into())
                })
                .is_err()
            );
            check_linux_requirements("2.39", "580.65.06", preparation, (2, 39, 0), || {
                Ok("NVRM version: 580.65.06".into())
            })?;
        }
        Ok(())
    }

    #[test]
    fn only_speech_and_transcription_on_linux_get_the_cpu_runner() -> Result<()> {
        let dir = env::temp_dir().join(format!("boubou-cpu-runner-{}", std::process::id()));
        fs::create_dir(&dir)?;
        let result = (|| -> Result<()> {
            let (full, cpu) = ("a".repeat(64), "b".repeat(64));
            let write = |name: &str, digest: &str, host: serde_json::Value| {
                let mut manifest = json!({"size": 1, "sha256": digest, "tree_sha256": digest});
                manifest
                    .as_object_mut()
                    .unwrap()
                    .extend(host.as_object().unwrap().clone());
                fs::write(dir.join(name), manifest.to_string())
            };
            let chosen = |preparation| anyhow::Ok(runner_for(preparation, &dir, &dir)?.sha256);
            let cpu_only = [
                Preparation::PocketSpeech,
                Preparation::ParakeetOnly,
                Preparation::LinuxSpeechTranscription,
            ];
            write("runtime-cpu.json", &cpu, json!({"min_glibc": "2.39"}))?;
            write("runtime.json", &full, json!({"min_macos": "15"}))?;
            assert_eq!(chosen(Preparation::PocketSpeech)?, full);
            write(
                "runtime.json",
                &full,
                json!({"min_glibc": "2.39", "min_nvidia_driver": "580.65.06"}),
            )?;
            assert_eq!(chosen(Preparation::Full)?, full);
            for preparation in cpu_only {
                assert_eq!(chosen(preparation)?, cpu);
            }
            // The full runner serves them too, so nobody who has it downloads another.
            fs::create_dir_all(dir.join("runtimes").join(&full).join("installed"))?;
            for preparation in cpu_only {
                assert_eq!(chosen(preparation)?, full);
            }
            Ok(())
        })();
        fs::remove_dir_all(dir)?;
        result
    }

    #[test]
    fn cards_older_than_rtx_30_need_the_driver_of_the_runners_cuda() {
        for (capabilities, driver) in [
            ("8.6\n12.0\n", "580.65.06"),
            ("12.0\n7.5\n", "615"),
            ("[N/A]\n", "580.65.06"),
            ("", "580.65.06"),
        ] {
            assert_eq!(
                needed_driver("580.65.06", capabilities),
                driver,
                "{capabilities:?}"
            );
        }
    }

    #[test]
    fn parakeet_selection_and_cpu_requirements() -> Result<()> {
        let owners = vec![POCKET_SPEECH_PROFILE.to_owned()];
        let asset = json!({"path": PARAKEET_ASSET, "url": "https://example.invalid/model",
            "size": 1, "sha256": "a".repeat(64), "profiles": owners, "components": ["stt"]});
        let readme = json!({"path": PARAKEET_ASSET.replace("parakeet-tdt-0.6b-v3.nemo", "README.md"),
            "url": "", "size": 1, "sha256": "a".repeat(64), "profiles": owners, "components": ["stt"]});
        let parse = |values: Vec<serde_json::Value>| -> Result<Vec<ModelFile>> {
            Ok(serde_json::from_value(json!(values))?)
        };
        let files = parse(vec![asset.clone(), readme.clone()])?;
        let selected = selected_model_files(&files, &owners, Preparation::ParakeetOnly)?;
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].path, Path::new(PARAKEET_ASSET));
        for values in [vec![readme.clone()], vec![asset.clone(), asset.clone()]] {
            assert!(
                selected_model_files(&parse(values)?, &owners, Preparation::ParakeetOnly).is_err()
            );
        }
        let mut changed = asset.clone();
        changed["path"] = json!(PARAKEET_ASSET.replace("541d1f99", "00000000"));
        assert!(
            selected_model_files(&parse(vec![changed])?, &owners, Preparation::ParakeetOnly)
                .is_err()
        );
        let mut changed = asset.clone();
        changed["profiles"] = json!(["other"]);
        assert!(
            selected_model_files(&parse(vec![changed])?, &owners, Preparation::ParakeetOnly)
                .is_err()
        );
        for tags in [json!(null), json!("stt"), json!(["stt", "tts"])] {
            let mut changed = asset.clone();
            changed["components"] = tags;
            assert!(
                selected_model_files(&parse(vec![changed])?, &owners, Preparation::ParakeetOnly)
                    .is_err()
            );
        }
        assert!(
            selected_model_files(&files, &["other".into()], Preparation::ParakeetOnly).is_err()
        );
        check_linux_requirements(
            "2.39",
            "580.65.06",
            Preparation::ParakeetOnly,
            (2, 39, 0),
            || panic!("driver must not be checked"),
        )?;
        assert!(
            check_linux_requirements(
                "2.39",
                "580.65.06",
                Preparation::ParakeetOnly,
                (2, 38, 0),
                || panic!("driver must not be checked")
            )
            .is_err()
        );
        let mac = Host::Mac {
            min_macos: "15".into(),
        };
        let linux = Host::Cuda {
            min_nvidia_driver: "580.65.06".into(),
            min_glibc: "2.39".into(),
        };
        assert!(check_selection_host(&mac, Preparation::ParakeetOnly).is_err());
        check_selection_host(&linux, Preparation::ParakeetOnly)?;
        let command = transcription_command(
            Path::new("/installed"),
            &Path::new("/package").join(linux.entry()),
            Path::new("/cache"),
            &[PathBuf::from(PARAKEET_ASSET)],
            crate::serve::TranscriptionBackend::Parakeet,
        );
        assert_eq!(language_codes(&command), Some(None));
        let args: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(args.ends_with(&[
            "/installed/bin/python3".into(),
            "-I".into(),
            "-B".into(),
            "/package/cuda.py".into(),
            "serve-transcription".into(),
            "/cache/qwen".into(),
            PARAKEET_ASSET.into()
        ]));
        let stopped = std::sync::atomic::AtomicBool::new(true);
        assert!(
            start_transcription(Path::new("/unused"), true, &stopped)
                .err()
                .unwrap()
                .is::<crate::Cancelled>()
        );
        Ok(())
    }

    /// A voice runner without a model. It starts as `modes` says, one letter per start: `r`eady,
    /// `w`ait for the file `go`, `e`xit at once, `b`usy for ever, `s`low to say that it is busy, or `h`ung when asked. It leaves behind a process
    /// that ignores SIGTERM and holds a lock, so that a second runner sees whether it has gone. The
    /// runner itself does not exit on SIGTERM while the file `hold` exists.
    const FAKE_RUNNER: &str = r#"
import base64, fcntl, hashlib, json, os, signal, socket, struct, subprocess, sys, threading, time
folder, modes = sys.argv[1:3]
def leave(*_):
    while os.path.exists(folder + "/hold"):
        time.sleep(0.01)
    os._exit(0)
signal.signal(signal.SIGTERM, leave)
with os.fdopen(int(os.environ.pop("BOUBOU_RUNNER_FD")), "rb") as pipe:
    key = pipe.read()
listener = socket.socket(fileno=int(os.environ.pop("BOUBOU_RUNNER_SOCKET")))
lock = open(folder + "/lock", "a")
try:
    fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
except OSError:
    open(folder + "/overlap", "w").close()
with open(folder + "/starts", "a+") as starts:
    starts.seek(0)
    mode = modes[len(starts.readlines())]
    starts.write(f"{os.getpid()}\n")
left = "import signal, time; signal.signal(signal.SIGTERM, signal.SIG_IGN); print(flush=True); time.sleep(60)"
child = subprocess.Popen([sys.executable, "-I", "-c", left], pass_fds=[lock.fileno()], stdout=subprocess.PIPE)
child.stdout.readline()
if mode == "e":
    sys.exit(3)
while mode == "w" and not os.path.exists(folder + "/go"):
    time.sleep(0.01)
listener.listen()

def send_event(peer, event):
    peer.sendall(b"\x81\x7e" + struct.pack(">H", len(event)) + event)

def send(peer, kind, **session):
    send_event(peer, json.dumps({"type": kind, "session": {"id": str(os.getpid()), **session}}).encode())

def converse(peer, nonce):
    accept = hashlib.sha1(nonce + b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11").digest()
    peer.sendall(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
                 b"Sec-WebSocket-Accept: " + base64.b64encode(accept) + b"\r\n\r\n")
    send(peer, "session.created")
    size = peer.recv(2, socket.MSG_WAITALL)[1] & 127
    if size == 126:
        size, = struct.unpack(">H", peer.recv(2, socket.MSG_WAITALL))
    mask = peer.recv(4, socket.MSG_WAITALL)
    update = bytes(b ^ mask[i % 4] for i, b in enumerate(peer.recv(size, socket.MSG_WAITALL)))
    send(peer, "session.updated", audio=json.loads(update)["session"]["audio"])
    with open(folder + f"/talks-{os.getpid()}", "a") as talks:
        talks.write("talk\n")
    peer.settimeout(0.01)
    while True:
        if os.path.exists(folder + "/drop"):
            os.remove(folder + "/drop")
            peer.shutdown(socket.SHUT_RDWR)
            time.sleep(0.5)
            os._exit(1)
        if os.path.exists(folder + "/events"):
            with open(folder + "/events", "rb") as file:
                events = file.read().splitlines()
            # Before sending, because the test may answer with the next events.
            os.remove(folder + "/events")
            for event in events:
                send_event(peer, event)
        try:
            if not peer.recv(4096):
                return
        except TimeoutError:
            pass

def serve(peer):
    with peer:
        head = b""
        while not head.endswith(b"\r\n\r\n"):
            part = peer.recv(1)
            if not part:
                return
            head += part
        fields = [line.split(b": ", 1) for line in head.split(b"\r\n")[1:-2]]
        fields = {name.lower(): value for name, value in fields}
        assert fields[b"boubou-runner-key"] == key
        if head.startswith(b"GET /private/idle "):
            time.sleep({"h": 60, "s": 1}.get(mode, 0))
            status = b"503 Service Unavailable" if mode in "bs" else b"204 No Content"
            peer.sendall(b"HTTP/1.1 " + status + b"\r\n\r\n")
        elif head.startswith(b"GET /v1/realtime"):
            converse(peer, fields[b"sec-websocket-key"])
        elif b"octet-stream" in head:
            peer.sendall(b"HTTP/1.1 415 Unsupported Media Type\r\n\r\n")
        elif peer.recv(4, socket.MSG_WAITALL) == b"hang":
            open(folder + "/hangs", "w").close()
            time.sleep(60)
        else:
            body = str(os.getpid()).encode()
            peer.sendall(b"HTTP/1.1 200 OK\r\nContent-Length: %d\r\n\r\n%s" % (len(body), body))

while True:
    threading.Thread(target=serve, args=[listener.accept()[0]], daemon=True).start()
"#;

    /// A service in front of [`FAKE_RUNNER`], and what its clients and its owner see.
    struct Fake<'a> {
        folder: &'a Path,
        link: String,
        stopped: &'a std::sync::atomic::AtomicBool,
    }

    /// Lets the service end even if the test fails.
    impl Drop for Fake<'_> {
        fn drop(&mut self) {
            if std::thread::panicking() {
                self.stop();
            }
        }
    }

    impl Fake<'_> {
        fn address_and_key(&self) -> (&str, &str) {
            let (_, rest) = self.link.split_once("://").unwrap();
            rest.split_once("/#").unwrap()
        }

        fn connect(&self) -> std::net::TcpStream {
            let stream = std::net::TcpStream::connect(self.address_and_key().0).unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(20)))
                .unwrap();
            stream
        }

        fn request(&self, line: &str, body: &str) -> String {
            use std::io::{Read, Write};
            let mut stream = self.connect();
            let (address, key) = self.address_and_key();
            write!(
                stream,
                "{line} HTTP/1.1\r\nHost: {address}\r\nAuthorization: Bearer {key}\r\nContent-Type: multipart/form-data; boundary=x\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            let mut reply = String::new();
            stream.read_to_string(&mut reply).unwrap();
            reply
        }

        fn transcribe(&self, body: &str) -> String {
            self.request("POST /v1/audio/transcriptions", body)
        }

        /// Opens a WebSocket, as a phone or a program does.
        fn visit(
            &self,
            path: &str,
        ) -> tungstenite::Result<tungstenite::WebSocket<std::net::TcpStream>> {
            let (address, key) = self.address_and_key();
            use tungstenite::client::IntoClientRequest;
            let mut request = format!("ws://{address}{path}").into_client_request()?;
            let bearer = format!("Bearer {key}").parse().unwrap();
            request.headers_mut().insert("Authorization", bearer);
            tungstenite::client(request, self.connect())
                .map(|(socket, _)| socket)
                .map_err(|error| match error {
                    tungstenite::HandshakeError::Failure(error) => error,
                    tungstenite::HandshakeError::Interrupted(_) => panic!("No answer"),
                })
        }

        fn state(&self) -> String {
            let reply = self.request("GET /v1/capabilities", "");
            let (_, body) = reply.split_once("\r\n\r\n").unwrap();
            let body: serde_json::Value = serde_json::from_str(body).unwrap();
            assert_eq!(
                body["transcription"]["ready"],
                body["state"] != "unavailable"
            );
            body["state"].as_str().unwrap().into()
        }

        fn until(&self, what: &str, mut done: impl FnMut() -> bool) {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while !done() {
                assert!(std::time::Instant::now() < deadline, "never {what}");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }

        fn has(&self, name: &str) -> bool {
            self.folder.join(name).exists()
        }

        fn starts(&self) -> Vec<libc::pid_t> {
            let starts = fs::read_to_string(self.folder.join("starts")).unwrap();
            starts.lines().map(|pid| pid.parse().unwrap()).collect()
        }

        /// Calls from the phone page, and returns once the runner has the conversation.
        fn call(&self) -> tungstenite::WebSocket<std::net::TcpStream> {
            let file = format!("talks-{}", self.starts().last().unwrap());
            // Starting the runner was the first one.
            let talks = || {
                let file = fs::read_to_string(self.folder.join(&file));
                file.unwrap_or_default().lines().count()
            };
            // The runner may record it only after Boubou counts as started.
            self.until("started", || talks() > 0);
            let before = talks();
            let mut page = self.visit("/talk").unwrap();
            self.until("talking", || talks() > before);
            // Closed from here on if the conversation ends.
            page.get_mut()
                .set_read_timeout(Some(std::time::Duration::from_secs(20)))
                .unwrap();
            page
        }

        /// Makes the runner send these Realtime events in its conversation.
        fn send(&self, events: &[serde_json::Value]) {
            let lines: String = events.iter().map(|event| format!("{event}\n")).collect();
            let partial = self.folder.join("events-partial");
            fs::write(&partial, lines).unwrap();
            fs::rename(partial, self.folder.join("events")).unwrap();
        }

        fn kill_runner(&self) {
            unsafe { libc::kill(*self.starts().last().unwrap(), libc::SIGKILL) };
        }

        fn stop(&self) {
            self.stopped
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// Every process of every [`FAKE_RUNNER`] in this folder has exited.
    fn lock_is_free(folder: &Path) -> bool {
        use std::os::fd::AsRawFd;
        let lock = fs::File::open(folder.join("lock")).unwrap();
        unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 }
    }

    /// What [`FAKE_RUNNER`] serves.
    #[derive(Clone, Copy, PartialEq)]
    enum Offer {
        Transcription,
        Full,
        /// Also to a phone. Needs a terminal.
        Phone,
    }

    fn with_fake_runner(
        modes: &str,
        stop: impl Fn(&mut Server, &std::sync::atomic::AtomicBool) -> Result<()>,
        client: impl FnOnce(&Fake) + Send,
    ) -> usize {
        let (launches, result) = with_fake_service(Offer::Transcription, modes, stop, client);
        result.unwrap();
        launches
    }

    /// Serves [`FAKE_RUNNER`] while `client` runs, then checks that no process is left. Returns
    /// how many runners Boubou launched, and how serving ended.
    fn with_fake_service(
        offer: Offer,
        modes: &str,
        stop: impl Fn(&mut Server, &std::sync::atomic::AtomicBool) -> Result<()>,
        client: impl FnOnce(&Fake) + Send,
    ) -> (usize, Result<()>) {
        use std::{sync::atomic::AtomicBool, time::Duration};
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let next = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let name = format!("boubou-replace-{}-{next}", std::process::id());
        let folder = &env::temp_dir().join(name);
        fs::create_dir(folder).unwrap();
        let stopped = AtomicBool::new(false);
        let launches = std::cell::Cell::new(0);
        let launch = || {
            launches.set(launches.get() + 1);
            let mut command = Server::command("python3");
            command
                .args(["-I", "-B", "-c", FAKE_RUNNER])
                .arg(folder)
                .arg(modes);
            // Enough for two interpreters to start on a busy machine.
            let patience = Duration::from_secs(8);
            match offer {
                Offer::Transcription => Server::start_transcription(command, patience, &stopped),
                _ => Ok(Server::start(command, patience, false, &stopped)?.0),
            }
        };
        let service = |server: &Server| {
            let profile = crate::serve::Profile {
                id: POCKET_SPEECH_PROFILE,
                tools: false,
                decision_model: false,
                beside: crate::serve::Beside::ALL,
            };
            let voices = (offer != Offer::Transcription).then(|| r#"["alba"]"#.into());
            let api = server.replaceable_api(voices, profile)?;
            Ok(match offer {
                Offer::Transcription => crate::serve::Service::Transcription(
                    api,
                    crate::serve::TranscriptionBackend::Parakeet,
                ),
                _ => crate::serve::Service::Modular(api),
            })
        };
        let mut server = launch().unwrap();
        let (door, link) = crate::serve::Door::here(
            &folder.join("cache"),
            service(&server).unwrap(),
            offer != Offer::Phone,
        );
        let fake = Fake {
            folder,
            link,
            stopped: &stopped,
        };
        let result = std::thread::scope(|scope| {
            let client = scope.spawn(move || client(&fake));
            let stop = |server: &mut Server| stop(server, &stopped);
            let visits = |server: &mut Server| match offer {
                Offer::Transcription => door.wait(&stopped, || server.check()).map(drop),
                _ => chat::from_browser(server, &door, &stopped),
            };
            let result = keep_serving(&door, &mut server, &stopped, stop, launch, service, visits);
            client.join().unwrap();
            result
        });
        drop(door);
        drop(server);
        assert!(!folder.join("overlap").exists(), "two runners at once");
        assert!(lock_is_free(folder), "a process is left");
        fs::remove_dir_all(folder).unwrap();
        (launches.get(), result)
    }

    #[test]
    fn an_exited_runner_is_replaced_and_its_requests_fail_once() {
        use std::io::{Read, Write};
        let launches = with_fake_runner(
            "rwr",
            |server, _| server.stop(),
            |fake| {
                let first = fake.transcribe("read");
                assert!(first.ends_with(&fake.starts()[0].to_string()), "{first}");
                std::thread::scope(|scope| {
                    let active = scope.spawn(|| fake.transcribe("hang"));
                    fake.until("at the runner", || fake.has("hangs"));
                    let waiting = [(); 2].map(|()| scope.spawn(|| fake.transcribe("read")));
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    fake.kill_runner();
                    for request in [active].into_iter().chain(waiting) {
                        let reply = request.join().unwrap();
                        assert!(reply.starts_with("HTTP/1.1 503 "), "{reply}");
                        assert_eq!(reply.matches("runner_unavailable").count(), 1, "{reply}");
                    }
                });
                // The new runner is still loading its model.
                fake.until("started again", || fake.starts().len() == 2);
                assert_eq!(fake.state(), "unavailable");
                assert!(fake.transcribe("read").contains("runner_unavailable"));
                // A connection opened now, whose request comes later, gets the new runner.
                let mut early = fake.connect();
                write!(early, "GET /v1/capabilities HTTP/1.1\r\nX-Slow: ").unwrap();
                fs::write(fake.folder.join("go"), "").unwrap();
                fake.until("idle", || {
                    // Boubou closes a connection that stays silent.
                    early.write_all(b"x").unwrap();
                    fake.state() == "idle"
                });
                let (_, key) = fake.address_and_key();
                write!(early, "\r\nAuthorization: Bearer {key}\r\n\r\n").unwrap();
                let mut reply = String::new();
                early.read_to_string(&mut reply).unwrap();
                assert!(reply.contains(r#""state":"idle""#), "{reply}");
                let second = fake.transcribe("read");
                assert!(second.ends_with(&fake.starts()[1].to_string()), "{second}");
                // It works more than once.
                fake.kill_runner();
                fake.until("replaced again", || {
                    fake.starts().len() == 3 && fake.state() == "idle"
                });
                assert!(fake.transcribe("read").starts_with("HTTP/1.1 200 "));
                fake.stop();
            },
        );
        assert_eq!(launches, 3);
    }

    #[test]
    fn the_full_service_replaces_its_runner_between_and_during_visits() {
        let (launches, result) = with_fake_service(
            Offer::Full,
            "rrr",
            |server, _| server.stop(),
            |fake| {
                let talk = || {
                    let mut socket = fake.visit("/v1/realtime").unwrap();
                    let created = socket.read().unwrap();
                    let runner = fake.starts().last().unwrap().to_string();
                    assert!(created.to_text().unwrap().contains(&runner), "{created}");
                    socket
                };
                let replaced = |starts| {
                    fake.until("replaced", || {
                        fake.starts().len() == starts && fake.state() == "idle"
                    });
                };
                replaced(1);
                let mut visit = talk();
                assert_eq!(fake.state(), "busy");
                fake.kill_runner();
                assert!(visit.read().is_err());
                replaced(2);
                // Nobody is connected this time.
                fake.kill_runner();
                replaced(3);
                drop(talk());
                fake.stop();
            },
        );
        result.unwrap();
        assert_eq!(launches, 3);
    }

    #[test]
    fn a_killed_runner_leaves_no_copy_of_the_shared_voice() {
        use clap::Parser;
        let root = env::temp_dir().join(format!("boubou-copy-{}", std::process::id()));
        let library = root.join("voices");
        library::keep(&library, "granny", "en");
        let id = "qwen3-tts:0.6b-customvoice";
        let model = profiles::Model::Modular(id);
        let voice = library::read(Some(library), "granny").unwrap();
        let voices = Voices::serve(model, None, None, &[], &root);
        let voices = voices.share(id, &voice).unwrap();
        // Keeps a copy until it is killed, as during a reading, and notes the copies it can find.
        let runner = r#"
import glob, os, sys, tempfile
folder = os.path.dirname(os.path.abspath(__file__))
sys.argv = ["runner", folder, "rr"]
work = tempfile.mkdtemp(prefix="boubou-qwen-")
with open(work + "/shared.wav", "w") as copy:
    copy.write("private")
with open(folder + "/copies", "a") as copies:
    print(tempfile.gettempdir(), oct(os.stat(tempfile.gettempdir()).st_mode & 0o777),
          len(glob.glob(tempfile.gettempdir() + "/*/shared.wav")), file=copies)
"#;
        fs::write(root.join("mac.py"), format!("{runner}\n{FAKE_RUNNER}")).unwrap();
        let digest = "a".repeat(64);
        let runtime =
            json!({"size": 1, "sha256": digest, "tree_sha256": digest, "min_macos": "15"});
        fs::write(root.join("runtime.json"), runtime.to_string()).unwrap();
        fs::create_dir(root.join("bin")).unwrap();
        let python = "#!/bin/sh\nexec python3 \"$@\"\n";
        crate::test_support::write_program(&root.join("bin/python3"), python);
        // A test build offers only the Liquid models on the command line.
        let line = [
            "boubou",
            "serve",
            profiles::DEFAULT.id,
            "--headless",
            "--port",
            "0",
        ];
        let cli = crate::Cli::try_parse_from(line).unwrap();
        let Some(crate::Action::Serve { door, .. }) = cli.command else {
            unreachable!()
        };
        let stopped = std::sync::atomic::AtomicBool::new(false);
        let lines = |name: &str| -> Vec<String> {
            let text = fs::read_to_string(root.join(name)).unwrap_or_default();
            text.lines().map(Into::into).collect()
        };
        let result = std::thread::scope(|scope| {
            scope.spawn(|| {
                let started = |count| {
                    let deadline = std::time::Instant::now() + Duration::from_secs(30);
                    let talked = |pid: &String| root.join(format!("talks-{pid}")).exists();
                    while lines("starts").iter().filter(|pid| talked(pid)).count() < count {
                        if std::time::Instant::now() > deadline {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                };
                started(1);
                if let Some(pid) = lines("starts").last() {
                    unsafe { libc::kill(pid.parse().unwrap(), libc::SIGKILL) };
                    started(2);
                }
                stopped.store(true, std::sync::atomic::Ordering::SeqCst);
            });
            run_with(
                id,
                &root.join("cache"),
                true,
                Some(&door),
                false,
                false,
                &voices,
                false,
                &[],
                None,
                None,
                &stopped,
                || Ok((root.clone(), root.clone())),
                |_, _| unreachable!(),
            )
        });
        assert!(result.is_err_and(|error| error.is::<crate::Cancelled>()));
        // Both runners used the same private folder, and the second found only its own copy.
        let copies = lines("copies");
        assert_eq!(copies.len(), 2);
        assert_eq!(copies[0], copies[1]);
        let (folder, rest) = copies[0].split_once(' ').unwrap();
        assert_eq!(rest, "0o700 1");
        assert_ne!(Path::new(folder), env::temp_dir());
        assert!(!Path::new(folder).exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_phone_can_call_again_after_its_runner_exits() {
        let test = "modular::tests::a_phone_can_call_again_after_its_runner_exits";
        crate::tests::hang_up_with_input(test, b"", &[("Called again.", b"")], || {
            let (launches, result) = with_fake_service(
                Offer::Phone,
                "rr",
                |server, _| server.stop(),
                |fake| {
                    fake.until("idle", || fake.state() == "idle");
                    let mut page = fake.call();
                    // This runner closes the connection half a second before it exits.
                    fs::write(fake.folder.join("drop"), "").unwrap();
                    while page.read().is_ok() {}
                    fake.until("replaced", || {
                        fake.starts().len() == 2 && fake.state() == "idle"
                    });
                    drop(fake.call());
                    fake.until("idle", || fake.state() == "idle");
                    eprintln!("\nCalled again.");
                },
            );
            assert_eq!(launches, 2);
            // The runner still works, so the closed terminal ends the service.
            result
        });
    }

    #[test]
    fn a_failed_reply_ends_only_its_own_phone_call() {
        use serde_json::json;
        let test = "modular::tests::a_failed_reply_ends_only_its_own_phone_call";
        // Each failure is printed, in this order.
        let printed: [(&str, &[u8]); 4] = [
            (
                "Could not continue the conversation with the browser: Modular runtime: \"No voice.\"",
                b"",
            ),
            ("The conversation ended. Open the link again", b""),
            ("could not answer (status: failed)", b""),
            ("Called again.", b""),
        ];
        crate::tests::hang_up_with_input(test, b"", &printed, || {
            let (launches, result) = with_fake_service(
                Offer::Phone,
                "rr",
                |server, _| server.stop(),
                |fake| {
                    let idle = || fake.until("idle", || fake.state() == "idle");
                    let created = |id| json!({"type":"response.created","response":{"id":id}});
                    let audio = |id, pcm| json!({"type":"response.output_audio.delta","response_id":id,"delta":pcm});
                    let done = |id, status| json!({"type":"response.done","response":{"id":id,"status":status}});
                    idle();
                    let mut first = fake.call();
                    let error = json!({"type":"error","error":{"type":"response_failed","message":"No voice."}});
                    fake.send(&[created("r1"), audio("r1", "AQA="), error]);
                    while first.read().is_ok() {}
                    idle();

                    // The next visitor hears its own reply only, from the same runner.
                    let mut second = fake.call();
                    fake.send(&[created("r2"), audio("r2", "AgA="), done("r2", "completed")]);
                    let heard = loop {
                        if let tungstenite::Message::Binary(pcm) = second.read().unwrap() {
                            break pcm;
                        }
                    };
                    assert_eq!(heard[..], [2, 0]);
                    fake.send(&[created("r3"), done("r3", "failed")]);
                    while second.read().is_ok() {}
                    idle();
                    drop(fake.call());
                    idle();
                    assert_eq!(fake.starts().len(), 1);

                    // A runner that exits after a failure is still replaced.
                    let mut last = fake.call();
                    fake.send(&[done("r4", "failed")]);
                    while last.read().is_ok() {}
                    fake.kill_runner();
                    fake.until("replaced", || {
                        fake.starts().len() == 2 && fake.state() == "idle"
                    });
                    drop(fake.call());
                    idle();
                    eprintln!("\nCalled again.");
                },
            );
            assert_eq!(launches, 2);
            // The runner still works, so the closed terminal ends the service.
            result
        });
    }

    #[test]
    fn a_runner_that_does_not_finish_its_work_is_replaced() {
        for mode in ["sr", "hr"] {
            let launches = with_fake_runner(
                mode,
                |server, _| server.stop(),
                |fake| {
                    // The client has its answer, but the runner never says that it is idle.
                    let first = fake.transcribe("read");
                    assert!(first.ends_with(&fake.starts()[0].to_string()), "{first}");
                    if mode == "sr" {
                        assert_eq!(fake.state(), "busy");
                        let waiting = fake.transcribe("read");
                        assert!(waiting.contains("runner_unavailable"), "{waiting}");
                    }
                    fake.until("replaced", || {
                        fake.starts().len() == 2 && fake.state() == "idle"
                    });
                    let second = fake.transcribe("read");
                    assert!(second.ends_with(&fake.starts()[1].to_string()), "{second}");
                    fake.until("idle", || fake.state() == "idle");
                    fake.stop();
                },
            );
            assert_eq!(launches, 2, "{mode}");
        }
    }

    #[test]
    fn a_runner_that_never_finishes_a_transcription_is_replaced_while_its_client_waits() {
        let launches = with_fake_runner(
            "hr",
            |server, _| server.stop(),
            |fake| {
                let reply = fake.transcribe("hang");
                assert!(reply.starts_with("HTTP/1.1 504 "), "{reply}");
                assert_eq!(reply.matches("runner_timeout").count(), 1, "{reply}");
                fake.until("replaced", || {
                    fake.starts().len() == 2 && fake.state() == "idle"
                });
                let second = fake.transcribe("read");
                assert!(second.ends_with(&fake.starts()[1].to_string()), "{second}");
                fake.stop();
            },
        );
        assert_eq!(launches, 2);
    }

    /// The first runner is killed, and the second one cannot take its place.
    fn stays_unavailable(modes: &str) {
        let launches = with_fake_runner(
            modes,
            |server, _| server.stop(),
            |fake| {
                fake.kill_runner();
                fake.until("started again", || fake.starts().len() == 2);
                fake.until("given up", || {
                    assert_eq!(fake.state(), "unavailable");
                    lock_is_free(fake.folder)
                });
                assert!(fake.transcribe("read").contains("runner_unavailable"));
                fake.stop();
            },
        );
        assert_eq!(launches, 2);
    }

    #[test]
    fn a_service_whose_new_runner_exits_stays_unavailable() {
        stays_unavailable("re");
    }

    #[test]
    fn a_service_whose_new_runner_never_becomes_ready_stays_unavailable() {
        stays_unavailable("rw");
    }

    #[test]
    fn a_service_whose_new_runner_never_confirms_that_it_is_idle_stays_unavailable() {
        stays_unavailable("rb");
    }

    #[test]
    fn nothing_starts_unless_the_old_runner_is_known_to_be_gone() {
        let failed = std::sync::atomic::AtomicBool::new(false);
        let launches = with_fake_runner(
            "rr",
            |server, _| {
                server.stop()?;
                failed.store(true, std::sync::atomic::Ordering::SeqCst);
                anyhow::bail!("Some processes did not exit.")
            },
            |fake| {
                fake.kill_runner();
                fake.until("unavailable", || {
                    fake.transcribe("read").contains("runner_unavailable")
                });
                fake.until("told", || failed.load(std::sync::atomic::Ordering::SeqCst));
                // A launch would follow at once. Leave it time before stopping prevents it.
                std::thread::sleep(std::time::Duration::from_millis(300));
                fake.stop();
            },
        );
        assert_eq!(launches, 1);
    }

    /// Stopping during a replacement closes the port while the runner of that moment still ends.
    fn stopping_wins(modes: &str, starts: usize) {
        use std::{
            io::{Read, Write},
            sync::atomic::{AtomicBool, Ordering::SeqCst},
            time::{Duration, Instant},
        };
        // The port must be gone once it is closed.
        if crate::test_support::passed_alone() {
            return;
        }
        let mut began = None;
        let (arrived, checked) = (AtomicBool::new(false), AtomicBool::new(false));
        // A failed check must not block the other thread for ever.
        let wait = |flag: &AtomicBool| {
            let until = Instant::now() + Duration::from_secs(10);
            while !flag.load(SeqCst) && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let launches = with_fake_runner(
            modes,
            |server, stopped| {
                server.stop()?;
                if starts == 1 {
                    wait(&arrived);
                    stopped.store(true, SeqCst);
                    wait(&checked);
                }
                Ok(())
            },
            |fake| {
                fake.kill_runner();
                fake.until("unavailable", || fake.state() == "unavailable");
                if starts == 2 {
                    fake.until("started again", || fake.starts().len() == 2);
                    // Long enough for the busy runner to be asked.
                    std::thread::sleep(Duration::from_millis(400));
                    fs::write(fake.folder.join("hold"), "").unwrap();
                }
                let mut early = [
                    ("GET /v1/capabilities", ""),
                    ("POST /v1/audio/transcriptions", "read"),
                ]
                .map(|(line, body)| {
                    let mut stream = fake.connect();
                    write!(stream, "{line} HTTP/1.1\r\nX-Slow: ").unwrap();
                    (stream, body)
                });
                // Connections are admitted in order, so those two are by now.
                assert_eq!(fake.state(), "unavailable");
                arrived.store(true, SeqCst);
                if starts == 2 {
                    fake.stop();
                }
                fake.until("stopped", || fake.stopped.load(SeqCst));
                let stopped = Instant::now();
                began = Some(stopped);
                let (address, key) = fake.address_and_key();
                fake.until("closed", || std::net::TcpStream::connect(address).is_err());
                assert!(stopped.elapsed() < Duration::from_secs(1));
                for (stream, body) in &mut early {
                    write!(
                        stream,
                        "x\r\nAuthorization: Bearer {key}\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    )
                    .unwrap();
                    let mut reply = String::new();
                    stream.read_to_string(&mut reply).unwrap();
                    assert!(reply.starts_with("HTTP/1.1 503 "), "{reply}");
                    assert_eq!(reply.matches("shutting_down").count(), 1, "{reply}");
                }
                if starts == 2 {
                    assert!(!lock_is_free(fake.folder), "The runner ended first");
                    fs::remove_file(fake.folder.join("hold")).unwrap();
                }
                checked.store(true, SeqCst);
            },
        );
        assert_eq!(launches, starts);
        // Well before loading gives up after eight seconds, or the idle check after four.
        assert!(began.unwrap().elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn stopping_wins_before_the_new_runner_starts() {
        stopping_wins("rr", 1);
    }

    #[test]
    fn stopping_wins_while_the_new_runner_loads() {
        stopping_wins("rw", 2);
    }

    #[test]
    fn stopping_wins_while_the_new_runner_is_asked_whether_it_is_idle() {
        stopping_wins("rb", 2);
    }

    #[test]
    fn speech_command_preserves_prepared_paths_and_is_offline() {
        let installed = Path::new("/installed runtime");
        let entry = Path::new("/package/qwen/mac.py");
        let cache = Path::new("/cache root");
        let paths: Vec<PathBuf> = (0..3)
            .map(|index| PathBuf::from(format!("hub/snapshot/file-{index}")))
            .collect();
        let command = private_command(installed, entry, cache, &paths, chat::PrivateApi::Speech);
        let args: Vec<_> = command.get_args().collect();
        let mut expected = vec![
            installed.join("bin/python3").into_os_string(),
            "-I".into(),
            "-B".into(),
            entry.as_os_str().to_owned(),
            "serve-speech".into(),
            cache.join("qwen").into_os_string(),
        ];
        expected.extend(paths.iter().map(|path| path.as_os_str().to_owned()));
        assert!(
            args.ends_with(
                &expected
                    .iter()
                    .map(|arg| arg.as_os_str())
                    .collect::<Vec<_>>()
            )
        );
        let envs: std::collections::HashMap<_, _> = command.get_envs().collect();
        for name in ["HF_HUB_OFFLINE", "HF_HUB_DISABLE_TELEMETRY"] {
            assert_eq!(
                envs.get(std::ffi::OsStr::new(name)),
                Some(&Some(std::ffi::OsStr::new("1")))
            );
        }
        for name in ["BOUBOU_LINK_KEY", "BOUBOU_DECISION_MODEL"] {
            assert_eq!(envs.get(std::ffi::OsStr::new(name)), Some(&None));
        }
    }

    #[test]
    fn a_file_missing_offline_names_one_step() -> Result<()> {
        let dir = env::temp_dir().join(format!("boubou-offline-{}", std::process::id()));
        let root = dir.join("qwen");
        fs::create_dir_all(&root)?;
        let file = serde_json::json!([{
            "profile": "test:1b",
            "path": "hub/models--x/snapshots/a/w.bin",
            "size": 1,
            "sha256": assets::sha256(&b"a"[..], None)?,
            "url": "https://example.invalid/w.bin",
        }]);
        fs::write(dir.join("models.json"), file.to_string())?;
        let voices = Voices::default();
        let files = model_files("test:1b", &dir)?;
        let owner_ids = owners("test:1b", &voices);
        let selected: Vec<_> = files
            .iter()
            .filter(|f| applies_to_any(f, &owner_ids))
            .collect();
        let prepare = |offline| verified_models(&owner_ids, &root, &files, &selected, offline);
        let step = "Cannot prepare test:1b offline. Run it once without --offline: ";
        let message = format!("{:#}", prepare(true).unwrap_err());
        assert!(message.starts_with(step), "{message}");
        assert!(message.contains("offline mode"), "{message}");
        assert_eq!(message.matches("Run ").count(), 1, "{message}");
        let weights = root.join("hub/models--x/snapshots/a/w.bin");
        fs::create_dir_all(weights.parent().unwrap())?;
        fs::write(&weights, b"b")?;
        assert!(format!("{:#}", prepare(true).unwrap_err()).starts_with(step));
        fs::write(&weights, b"a")?;
        prepare(true)?;
        // A file no download removes keeps its own step.
        let stray = weights.with_file_name("stray");
        fs::write(&stray, b"a")?;
        let kept = format!("{:#}", prepare(true).unwrap_err());
        assert!(
            kept.contains("Remove") && !kept.contains("without --offline"),
            "{kept}"
        );
        fs::remove_file(&stray)?;
        // Checking the cache in place keeps its own step.
        fs::remove_file(&weights)?;
        let checked = format!(
            "{:#}",
            model_assets("test:1b", &root, &dir, None).unwrap_err()
        );
        assert!(
            checked.starts_with("Run `") && checked.contains("pull test:1b"),
            "{checked}"
        );
        fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn online_preparation_errors_and_a_bundled_runner_keep_their_own_step() {
        let error = missing("test:1b", false, anyhow::anyhow!("network down"));
        assert_eq!(format!("{error:#}"), "network down");
        let runner: Runner = serde_json::from_value(serde_json::json!({
            "sha256": "0".repeat(64),
            "tree_sha256": "0".repeat(64),
            "size": 1,
            "min_nvidia_driver": "1",
            "min_glibc": "1",
        }))
        .unwrap();
        let dir = env::temp_dir().join(format!("boubou-bundled-{}", std::process::id()));
        let error = archive(&runner, &dir, &dir.join("engine"), true).unwrap_err();
        assert!(format!("{error:#}").ends_with("Reinstall the package."));
    }

    #[test]
    fn a_service_asked_for_action_decisions_does_not_start_without_them() {
        let cache = env::temp_dir().join(format!("boubou-decide-{}", std::process::id()));
        let package = || prepare_decision(&cache, true);
        let message = format!("{:#}", decision_package(package(), true).unwrap_err());
        let step = "Cannot prepare action-decider offline. Run it once without --offline: ";
        assert!(message.starts_with(step), "{message}");
        assert!(decision_package(package(), false).unwrap().is_none());
        let dir = PathBuf::from("/decisions");
        assert_eq!(decision_package(Ok(dir.clone()), true).unwrap(), Some(dir));
        let _ = fs::remove_dir_all(&cache);
    }

    #[test]
    fn a_service_whose_engine_stops_names_one_step_before_its_output() {
        let mut command = chat::Server::command("python3");
        command.args([
            "-I",
            "-B",
            "-c",
            "import sys; print('no weights'); sys.exit(3)",
        ]);
        let stopped = std::sync::atomic::AtomicBool::new(false);
        let error = chat::Server::start(command, Duration::from_secs(30), false, &stopped)
            .err()
            .expect("startup must fail");
        let message = format!("{:#}", startup_failed("test:1b", error));
        let step = "The voice engine for test:1b did not start. Fix the cause shown after this, then start the service again: ";
        assert!(message.starts_with(step), "{message}");
        assert!(message.contains("exit status: 3") && message.contains("no weights"));
        let cancelled = startup_failed("test:1b", crate::Cancelled.into());
        assert!(cancelled.is::<crate::Cancelled>() && cancelled.chain().count() == 1);
    }

    #[test]
    fn decision_prompts_stay_on_the_packaged_language_model() {
        assert!(uses_packaged_llm(&["--stt".into(), "whisper".into()]));
        for arg in [
            "--llm-backend",
            "--model_name",
            "--responses_api_base_url",
            "--responses-api-base-url=custom",
            "--responses_api_base",
            "--responses_api_stream",
        ] {
            assert!(!uses_packaged_llm(&[arg.into(), "custom".into()]));
        }
    }

    #[test]
    fn decision_package_is_separate_pinned_and_verified_offline() -> Result<()> {
        let cache = env::temp_dir().join(format!("boubou-action-{}", std::process::id()));
        let root = cache.join("qwen");
        let (snapshot, mut files) = decision_files();
        let weights = files
            .iter()
            .find(|f| f.path.ends_with("model.safetensors"))
            .unwrap();
        assert_eq!(
            weights.sha256,
            "0316e1504c416857f6a9035da56e2c283d7a34c488b0313c74d905be80c5e936"
        );
        assert_eq!(files.len(), 9);
        assert_eq!(decision_part(&cache).files.len(), files.len());
        assert!(!root.exists());
        assert!(prepare_decision(&cache, true).is_err());
        // Exercise the same snapshot and digest checks with a tiny synthetic file for each entry.
        fs::create_dir_all(root.join(&snapshot))?;
        for file in &mut files {
            assert_eq!(file.path.parent(), Some(snapshot.as_path()));
            assert!(file.url.contains(decision::package().revision.as_str()));
            file.size = 1;
            file.sha256 = assets::sha256(&b"a"[..], None)?;
            fs::write(root.join(&file.path), b"a")?;
        }
        let check = || verify_files("action-decider", &root, &files, Some(true));
        check()?;
        let extra = root.join(&snapshot).join("extra");
        fs::write(&extra, b"a")?;
        assert!(check().is_err());
        fs::remove_file(extra)?;
        fs::write(root.join(&files[0].path), b"b")?;
        assert!(check().is_err());
        fs::remove_dir_all(&cache)?;
        Ok(())
    }

    #[test]
    fn a_model_lists_the_voices_a_text_can_name_with_its_own_first() {
        let ids = |id, voice: Option<(&str, &'static str)>| {
            let voice = voice.map(|(name, speaks)| (name.to_owned(), speaks));
            let listed = voices(id, voice.as_ref());
            let listed: serde_json::Value = serde_json::from_str(&listed).unwrap();
            let voices = listed["voices"].as_array().unwrap().iter();
            let ids = voices.map(|voice| voice["id"].as_str().unwrap().to_owned());
            ids.collect::<Vec<_>>()
        };
        let small = "qwen3-tts:0.6b-customvoice";
        let whisper = "qwen3-tts:0.6b-customvoice-whisper";
        assert_eq!(ids(small, None).len(), 9);
        assert_eq!(ids(small, None)[..3], ["aiden", "ryan", "ono_anna"]);
        assert_eq!(ids(whisper, None)[..2], ["vivian", "aiden"]);
        let anna = ids(whisper, Some(("Ono_Anna", "Japanese")));
        assert_eq!(anna[..3], ["ono_anna", "aiden", "ryan"]);
        assert_eq!(
            voices(whisper, None).split_once(',').unwrap().0,
            r#"{"voices":[{"id":"vivian""#
        );
        assert!(voices(whisper, None).contains(
            r#"{"id":"ono_anna","languages":[{"code":"ja","title":"Japanese"}],"name":"Ono_Anna"}"#
        ));
        assert_eq!(
            voices("pocket-tts:french_24l", None),
            r#"{"voices":[{"id":"default","languages":[{"code":"fr","title":"French"}],"name":"Default"}]}"#
        );
        let both =
            r#""languages":[{"code":"zh","title":"Chinese"},{"code":"en","title":"English"}]"#;
        assert!(voices("chattts:whisper", None).contains(both));
        assert_eq!(ids("kokoro:82m", None), ["default"]);
        assert_eq!(
            voices("kokoro:82m-whisper", None),
            voices("kokoro:82m", None)
        );
        assert_eq!(
            voices("kokoro:82m-whisper", Some(&("hf_alpha".into(), "Hindi"))),
            r#"{"voices":[{"id":"hf_alpha","languages":[{"code":"hi","title":"Hindi"}],"name":"hf_alpha"}]}"#
        );
        // The speaker that speaks first is listed in the language --language named.
        assert!(
            voices(whisper, Some(&("Ryan".into(), "German"))).starts_with(
                r#"{"voices":[{"id":"ryan","languages":[{"code":"de","title":"German"}],"name":"Ryan"},{"id":"aiden","languages":[{"code":"en","title":"English"}]"#
            )
        );
        // Supertonic lists the voice --voice named, in the language --language named.
        assert_eq!(
            voices("supertonic:3", Some(&("F1".into(), "Swedish"))),
            r#"{"voices":[{"id":"f1","languages":[{"code":"sv","title":"Swedish"}],"name":"F1"}]}"#
        );
        // Kokoro lists the voice --voice named, in that voice's language.
        assert_eq!(
            voices("kokoro:82m-9b", Some(&("ef_dora".into(), "Spanish"))),
            r#"{"voices":[{"id":"ef_dora","languages":[{"code":"es","title":"Spanish"}],"name":"ef_dora"}]}"#
        );
    }

    #[test]
    fn public_voices_follow_the_final_active_speaker_without_rewriting_startup() {
        let cache = env::temp_dir().join(format!("boubou-speakers-{}", std::process::id()));
        let catalog = |id, voice, language, pipeline: &str| {
            let (model, selected) = profiles::Model::Modular(id)
                .voiced(voice, language, &cache)
                .unwrap();
            let args = shlex::split(pipeline).unwrap();
            let setup = Voices::serve(model, selected.clone(), language, &args, &cache);
            assert_eq!(setup.selected, selected);
            let mut worker = Command::new("python3");
            setup.configure(&mut worker, model.id(), &cache, language.is_some(), &args);
            let listed = setup.public.unwrap();
            assert!(worker.get_envs().any(|(key, value)| {
                key == "BOUBOU_PUBLIC_VOICES" && value == Some(listed.as_ref())
            }));
            serde_json::from_str::<serde_json::Value>(&listed).unwrap()["voices"].clone()
        };
        let qwen = "qwen3-tts:0.6b-customvoice";
        for (speaker, _) in profiles::VOICES {
            let args = format!("--qwen3_tts_speaker Aiden --qwen3-tts-speaker={speaker}");
            let list = catalog(qwen, Some("Ryan"), None, &args);
            assert_eq!(list[0]["name"], speaker);
            assert_eq!(list[0]["id"], speaker.to_ascii_lowercase());
            assert_eq!(list.as_array().unwrap().len(), profiles::VOICES.len());
        }
        let args = "--qwen3_tts_speaker vIvIaN --kitten_voice Luna --stt whisper";
        assert_eq!(catalog(qwen, None, None, args)[0]["id"], "vivian");
        let list = catalog(qwen, Some("Ryan"), Some("de"), args);
        assert_eq!(list[0]["languages"][0]["code"], "de");

        let kitten = "kitten-tts:nano-0.8-int8";
        let args = "--kitten_voice Leo --kitten-voice=Luna";
        let list = catalog(kitten, Some("Kiki"), None, args);
        assert_eq!(list.as_array().unwrap().len(), 1);
        assert_eq!(list[0]["id"], "luna");
        let args = "--kitten_voice Leo --kitten-voic=Luna";
        assert_eq!(catalog(kitten, None, None, args)[0]["id"], "luna");
        let args = "--tts=kitten --qwen3-tts-speaker Vivian --stt whisper";
        assert_eq!(catalog(kitten, Some("Kiki"), None, args)[0]["id"], "kiki");
        for (id, args, expected) in [
            (kitten, "--kitten_voice expr-voice-3-f", "luna"),
            (
                "kitten-tts:mini-0.1",
                "--kitten-voice expr-voice-3-f",
                "expr-voice-3-f",
            ),
            ("kokoro:82m", "--kokoro_voice ef_dora", "ef_dora"),
            ("pocket-tts:french_24l", "--pocket-tts-voice lola", "lola"),
            ("supertonic:3", "--supertonic_tts_voice F2", "f2"),
            (
                "phonon:31m-en",
                "--phonon-tts-voice 'Old Mortlake'",
                "old mortlake",
            ),
        ] {
            let list = catalog(id, None, None, args);
            assert_eq!(list.as_array().unwrap().len(), 1);
            assert_eq!(list[0]["id"], expected);
        }
        assert!(!cache.exists());
    }

    #[test]
    fn pipeline_overrides_cannot_publish_paths_or_inherit_another_models_speakers() {
        let model = profiles::Model::Modular("qwen3-tts:0.6b-customvoice");
        let cache = env::temp_dir().join(format!("boubou-speaker-paths-{}", std::process::id()));
        let list = |options: &str| {
            let args = shlex::split(options).unwrap();
            Voices::serve(model, None, None, &args, &cache).public
        };
        for args in [
            "--tts kitten --kitten_voice Luna",
            "--qwen3-tts-model-name=/other/model --qwen3_tts_speaker private",
            "--qwen3_tts_speaker private",
        ] {
            let body: serde_json::Value = serde_json::from_str(&list(args).unwrap()).unwrap();
            assert_eq!(
                body["voices"],
                json!([{"id":"default","name":"Default","languages":[]}])
            );
        }
        assert!(list("--qwen3_tts_ref_audio /private.wav").is_none());
        assert!(list("--tts=pocket --pocket-tts-voice=/private.wav").is_none());
        assert!(list("--tts omnivoice --omnivoice_voice_clone_prompt private").is_none());
        assert!(
            list("--pocket_tts_voice /private.wav")
                .unwrap()
                .contains("ryan")
        );
        assert!(!cache.exists());
    }

    #[test]
    fn an_app_gets_only_voices_that_the_running_model_can_change_to() {
        let cache = env::temp_dir().join(format!("boubou-app-voices-{}", std::process::id()));
        library::keep(&cache.join("voices"), "sample", "en");
        let voices = |id, voice, language, pipeline: &str| {
            let (model, selected) = profiles::Model::Modular(id)
                .voiced(voice, language, &cache)
                .unwrap();
            let args = shlex::split(pipeline).unwrap();
            Voices::local(model.id(), selected, &cache).for_apps(
                model.id(),
                language.is_some(),
                &args,
            )
        };
        let small = "qwen3-tts:0.6b-customvoice";
        let kitten = "kitten-tts:nano-0.8-int8";
        for (id, voice, language, pipeline, startup, count) in [
            (small, None, None, "", "aiden", 9),
            (small, Some("ONO_ANNA"), None, "", "ono_anna", 9),
            (small, Some("ryan"), Some("de"), "", "ryan", 9),
            (small, None, None, "--qwen3_tts_speaker serena", "serena", 9),
            // Only the voices of the language that the run speaks, British English included.
            ("kokoro:82m", None, None, "", "default", 28),
            ("kokoro:82m-9b", Some("bf_emma"), None, "", "bf_emma", 28),
            ("kokoro:82m", Some("ef_dora"), None, "", "ef_dora", 3),
            ("kokoro:82m-whisper", None, None, "", "default", 28),
            (
                "kokoro:82m",
                None,
                None,
                "--kokoro_lang_code e",
                "default",
                0,
            ),
            // Each by its name and by its ID.
            (kitten, None, None, "", "default", 16),
            (
                kitten,
                Some("Kiki"),
                None,
                "--kitten-voice=Luna",
                "luna",
                16,
            ),
            ("phonon:31m-en", None, None, "", "default", 37),
            // These speak with the voice they started with, whatever a session asks for.
            ("pocket-tts:english_2026-10", None, None, "", "alba", 0),
            ("pocket-tts:french_24l", None, None, "", "estelle", 0),
            ("pocket-tts:french", Some("lola"), None, "", "lola", 0),
            ("supertonic:3", Some("f2"), Some("fr"), "", "f2", 0),
            ("mms-tts:eng", None, None, "", "default", 0),
            // Neither a name nor a path of the person's own.
            (small, Some("sample"), None, "", "custom", 0),
            (
                small,
                None,
                None,
                "--qwen3_tts_ref_audio /a.wav",
                "custom",
                0,
            ),
            (small, None, None, "--qwen3_tts_speaker sample", "custom", 0),
            (small, None, None, "--tts=kitten", "custom", 0),
            (
                "kokoro:82m",
                None,
                None,
                "--kokoro_voice /a.pt",
                "custom",
                0,
            ),
            (
                "pocket-tts:dutch",
                None,
                None,
                "--pocket_tts_voice /a.wav",
                "custom",
                0,
            ),
        ] {
            let voices = voices(id, voice, language, pipeline);
            let case = format!("{id} {voice:?} {pipeline}");
            assert_eq!(voices.startup, startup, "{case}");
            assert_eq!(voices.others.len(), count, "{case}: {:?}", voices.others);
        }
        // The engine gets its own name for each.
        let others = voices(kitten, None, None, "").others;
        assert!(others.contains(&("Luna", "Luna".into())));
        assert!(others.contains(&("expr-voice-3-f", "Luna".into())));
        let others = voices("kitten-tts:mini-0.1", None, None, "").others;
        assert!(others.contains(&("Luna", "expr-voice-3-f".into())));
        // The app gets back the name it used, also for the voice that already speaks.
        for id in [kitten, "kitten-tts:mini-0.1"] {
            for startup in [None, Some("Luna")] {
                let voices = voices(id, startup, None, "");
                for asked in ["Luna", "EXPR-voice-3-f"] {
                    let speaking = voices.speaking(Some(&asked.into()));
                    assert_eq!(speaking, asked.to_lowercase(), "{id} {startup:?}");
                }
            }
        }
        fs::remove_dir_all(cache).unwrap();
    }

    #[test]
    fn serve_keeps_the_library_out_of_model_selection_and_the_runner() {
        let cache = env::temp_dir().join(format!("boubou-private-{}", std::process::id()));
        let folder = cache.join("voices");
        library::keep(&folder, "sample", "th");
        library::keep(&folder, "ryan", "en"); // Conflicts with a built-in speaker.
        let model = profiles::Model::Modular("qwen3-tts:0.6b-customvoice");
        let (whisper, selected) = model.voiced(Some("Sample"), None, &cache).unwrap();
        assert!(super::whisper(whisper.id()));
        let local = Voices::local(whisper.id(), selected.clone(), &cache);
        assert_eq!(owners(whisper.id(), &local), [whisper.id(), VOXCPM]);
        let mut command = Command::new("python3");
        command
            .args([
                "-I",
                "-B",
                "-c",
                r#"
import json, runpy, sys
from pathlib import Path

entry, folder, speakers = sys.argv[1:4]
local = runpy.run_path(entry)
assert local["SPEAKERS"] == {s.lower(): s for s in json.loads(speakers)}
expected = (str((Path(folder) / "sample.wav").resolve()), "Hello.", "th")
assert local["cloned"](local["OWN"]) == expected
"#,
                "packaging/qwen/mac.py",
            ])
            .arg(&folder)
            .arg(serde_json::to_string(&profiles::VOICES.map(|(name, _)| name)).unwrap());
        local.configure(&mut command, whisper.id(), &cache, false, &[]);
        let output = command.output().unwrap();
        assert_eq!(
            output.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );

        // A rename during startup must neither make the old choice public nor cause
        // a built-in selection to rescan the library and repair the renamed entry.
        fs::rename(folder.join("sample.wav"), folder.join("later.wav")).unwrap();
        let private = Voices::serve(whisper, selected, None, &[], &cache);
        assert!(private.public.is_none());
        let (_, selected) = model.voiced(Some("RyAn"), None, &cache).unwrap();
        let built_in = Voices::serve(model, selected, None, &[], &cache);
        let list: serde_json::Value =
            serde_json::from_str(built_in.public.as_ref().unwrap()).unwrap();
        assert_eq!(list["voices"][0]["id"], "ryan");
        assert_eq!(
            list["voices"].as_array().unwrap().len(),
            profiles::VOICES.len()
        );
        assert!(!folder.join("later.json").exists());
        library::keep(&folder, "sample", "en");
        for (model, setup) in [(whisper, private), (model, built_in)] {
            assert_eq!(owners(model.id(), &setup), [model.id()]);
            let mut worker = Command::new("python3");
            for name in [
                "BOUBOU_LINK_KEY",
                "BOUBOU_VOICES",
                "BOUBOU_VOICES_DIR",
                "BOUBOU_PUBLIC_VOICES",
                "BOUBOU_VOICE",
                "BOUBOU_CLONER",
                "BOUBOU_VOXCPM",
                "BOUBOU_OMNIVOICE",
                "BOUBOU_LANGUAGE_CODES",
            ] {
                worker.env(name, "sample");
            }
            setup.configure(&mut worker, model.id(), &cache, false, &[]);
            let mut env = worker.get_envs().filter_map(|(k, v)| Some((k, v?)));
            if super::whisper(model.id()) {
                let codes = LANGUAGES.map(|(code, _)| code).join(" ");
                assert_eq!(
                    env.next(),
                    Some(("BOUBOU_LANGUAGE_CODES".as_ref(), codes.as_ref()))
                );
            }
            let args = worker.get_args().collect::<Vec<_>>();
            if let Some(list) = &setup.public {
                assert_eq!(
                    env.next(),
                    Some(("BOUBOU_PUBLIC_VOICES".as_ref(), list.as_ref()))
                );
                assert_eq!(args, ["--qwen3_tts_speaker", "Ryan"]);
            } else {
                assert!(args.is_empty());
            }
            assert!(env.next().is_none());
            // Pipeline options make it a custom service, which takes no hint.
            let pipeline = ["--stt".into(), "parakeet-tdt".into()];
            setup.configure(&mut worker, model.id(), &cache, false, &pipeline);
            assert_eq!(language_codes(&worker), Some(None));
            assert!(worker.get_args().any(|arg| arg == "parakeet-tdt"));
        }
        fs::remove_dir_all(cache).unwrap();
    }

    #[test]
    fn a_shared_voice_reaches_the_runner_without_the_library() {
        let cache = env::temp_dir().join(format!("boubou-share-{}", std::process::id()));
        let folder = cache.join("voices");
        for (id, code, title, reader, profile) in [
            (
                "qwen3-tts:0.6b-customvoice",
                "de",
                "german",
                "BOUBOU_CLONER",
                "qwen3-tts:0.6b-base",
            ),
            (
                "qwen3-tts:1.7b-customvoice-whisper",
                "zh",
                "chinese",
                "BOUBOU_CLONER",
                "qwen3-tts:1.7b-base",
            ),
            (
                "qwen3-tts:0.6b-customvoice",
                "th",
                "thai",
                "BOUBOU_VOXCPM",
                VOXCPM,
            ),
            (
                "qwen3-tts:0.6b-customvoice",
                "yue",
                "cantonese",
                "BOUBOU_OMNIVOICE",
                OMNIVOICE,
            ),
        ] {
            library::keep(&folder, "granny", code);
            let voice = library::read(Some(folder.clone()), "granny").unwrap();
            let model = profiles::Model::Modular(id);
            let plain = || Voices::serve(model, None, None, &[], &cache);
            let voices = plain().share(id, &voice).unwrap();
            // Its weights are the only ones that a start with it needs besides the usual ones.
            assert_eq!(owners(id, &voices), [id, profile]);
            assert_eq!(voices.public, plain().public);

            // The runner itself accepts the files as Boubou describes them.
            let mut runner = Command::new("python3");
            runner.args([
                "-I",
                "-B",
                "-c",
                r#"
import json, os, runpy, sys, tempfile
from pathlib import Path

with tempfile.TemporaryDirectory() as work:
    shared = runpy.run_path(sys.argv[1])["Shared"](json.loads(os.environ["BOUBOU_SHARED_VOICE"]), work)
    recording, *words = shared.open()
    assert Path(recording).read_bytes() == Path(sys.argv[2], "granny.wav").read_bytes()
    print(*words, shared.language)
"#,
                "packaging/qwen/voice.py",
            ]);
            runner.arg(&folder);
            // A value from outside never replaces the voice that this start names.
            for key in ["BOUBOU_SHARED_VOICE", "BOUBOU_VOICES", "BOUBOU_VOICE"] {
                runner.env(key, "granny");
            }
            voices.configure(&mut runner, id, &cache, false, &[]);
            let output = runner.output().unwrap();
            assert_eq!(
                String::from_utf8_lossy(&output.stdout),
                format!("Hello. {code} {title}\n"),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let mut set: Vec<_> = runner
                .get_envs()
                .filter_map(|(key, value)| value.map(|_| key.to_str().unwrap()))
                .filter(|key| *key != "BOUBOU_LANGUAGE_CODES")
                .collect();
            set.sort();
            let mut expected = ["BOUBOU_PUBLIC_VOICES", "BOUBOU_SHARED_VOICE", reader];
            expected.sort();
            assert_eq!(set, expected);
            for argument in runner.get_args().skip(6) {
                assert!(!argument.to_str().unwrap().contains("granny"));
            }

            let mut runner = Command::new("python3");
            runner.env("BOUBOU_SHARED_VOICE", "granny");
            plain().configure(&mut runner, id, &cache, false, &[]);
            assert!(
                runner
                    .get_envs()
                    .any(|(key, value)| key == "BOUBOU_SHARED_VOICE" && value.is_none())
            );
        }
        fs::remove_dir_all(cache).unwrap();
    }

    #[test]
    fn a_run_without_games_starts_with_the_chosen_library_voice_or_stops() {
        let cache = env::temp_dir().join(format!("boubou-own-voice-{}", std::process::id()));
        let folder = cache.join("voices");
        let id = "qwen3-tts:1.7b-customvoice-whisper";
        let reads = [
            (
                "mom",
                "zh",
                "Chinese",
                "BOUBOU_CLONER",
                "qwen3-tts:1.7b-base",
            ),
            ("nok", "th", "Thai", "BOUBOU_VOXCPM", VOXCPM),
            ("kat", "yue", "Cantonese", "BOUBOU_OMNIVOICE", OMNIVOICE),
        ];
        let files: Vec<_> = reads
            .iter()
            .zip(["Qwen3-TTS-Base", "VoxCPM2", "OmniVoice"])
            .map(|((.., profile), repo)| {
                json!({
                    "path": format!("hub/models--fixture--{repo}/snapshots/pinned/config.json"),
                    "profiles": [profile]
                })
            })
            .collect();
        fs::create_dir(&cache).unwrap();
        fs::write(cache.join("models.json"), json!(files).to_string()).unwrap();
        for (name, code, language, reader, profile) in reads {
            library::keep(&folder, name, code);
            let start = |readers| {
                let voices = Voices {
                    selected: Some((name.into(), language)),
                    readers,
                    ..Voices::default()
                };
                let mut command = Command::new("python3");
                command
                    .args([
                        "-I",
                        "-B",
                        "-c",
                        r#"
import runpy, sys

entry, cache = sys.argv[1:3]
arguments = runpy.run_path(entry)["arguments"]
script = arguments.__globals__
script["keep_marks"] = lambda: None
script["pinned"] = lambda *_: ["--qwen3_tts_model_name", "stock"]
options = arguments("qwen3-tts", cache, f"{cache}/models.json", None)
print(script["kind"](script["cloned"](script["OWN"])), *options)
"#,
                        "packaging/qwen/mac.py",
                    ])
                    .arg(&cache);
                voices.configure(&mut command, id, &cache, false, &[]);
                command.output().unwrap()
            };
            let output = start(vec![(reader, profile)]);
            let error = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "{error}");
            let started = String::from_utf8(output.stdout).unwrap();
            let expected = match name {
                "mom" => {
                    let root = fs::canonicalize(&cache).unwrap();
                    format!(
                        "base --qwen3_tts_model_name {} --qwen3_tts_ref_audio {} --qwen3_tts_ref_text Hello.",
                        root.join("hub/models--fixture--Qwen3-TTS-Base/snapshots/pinned")
                            .display(),
                        root.join("voices/mom.wav").display()
                    )
                }
                "nok" => "voxcpm --qwen3_tts_model_name stock".into(),
                _ => "omnivoice --qwen3_tts_model_name stock".into(),
            };
            assert_eq!(started.trim(), expected);

            // Neither a voice without its weights nor one that left the library starts another.
            let unread = start(Vec::new());
            fs::remove_file(folder.join(format!("{name}.wav"))).unwrap();
            for output in [unread, start(vec![(reader, profile)])] {
                let error = String::from_utf8(output.stderr).unwrap();
                assert_eq!(output.status.code(), Some(1), "{error}");
                assert!(output.stdout.is_empty());
                assert!(
                    error.starts_with("Cannot read the chosen voice from your voice library.")
                        && !error.contains(name),
                    "{error}"
                );
            }
        }
        fs::remove_dir_all(cache).unwrap();
    }

    #[test]
    fn a_voice_reaches_the_pipeline_with_its_language() {
        let cache = std::env::temp_dir().join(format!("boubou-speech-{}", std::process::id()));
        library::keep(&cache.join("voices"), "mom", "zh");
        library::keep(&cache.join("voices"), "nok", "th");
        let options = |id, name, language, expected| {
            let (model, voice) = profiles::Model::Modular(id)
                .voiced(Some(name), language, &cache)
                .unwrap();
            let (options, reply) = speech(model.id(), &voice.unwrap(), language.is_some());
            assert_eq!(reply, expected, "{id} {name}");
            options
        };
        assert_eq!(
            options("kokoro:82m", "ef_dora", None, Some("Spanish")),
            ["--kokoro_voice", "ef_dora", "--kokoro_lang_code", "e"]
        );
        assert_eq!(
            options("kokoro:82m-whisper", "ef_dora", None, None),
            ["--kokoro_voice", "ef_dora", "--kokoro_lang_code", "e"]
        );
        assert_eq!(
            options("kitten-tts:mini-0.8", "Luna", None, Some("English")),
            ["--kitten_voice", "Luna"]
        );
        assert_eq!(
            options("pocket-tts:french_24l", "lola", None, Some("French")),
            ["--pocket_tts_voice", "lola"]
        );
        assert_eq!(
            options("phonon:31m-en", "Old Mortlake", None, Some("English")),
            ["--phonon_tts_voice", "Old Mortlake"]
        );
        assert_eq!(
            options("supertonic:3", "F1", None, Some("English")),
            [
                "--supertonic_tts_voice",
                "F1",
                "--supertonic_tts_lang",
                "en"
            ]
        );
        assert_eq!(
            options("supertonic:3", "M2", Some("sv"), Some("Swedish")),
            [
                "--supertonic_tts_voice",
                "M2",
                "--supertonic_tts_lang",
                "sv"
            ]
        );
        let whisper = "qwen3-tts:0.6b-customvoice-whisper";
        let anna = ["--qwen3_tts_speaker", "Ono_Anna"];
        // The same speaker follows the user unless --language pins a language, even her own.
        assert_eq!(options(whisper, "ono_anna", None, None), anna);
        for (code, language) in [("ja", "Japanese"), ("de", "German")] {
            assert_eq!(
                options(whisper, "ono_anna", Some(code), Some(language)),
                [
                    &anna[..],
                    &["--qwen3_tts_language", &language.to_lowercase()]
                ]
                .concat()
            );
        }
        assert!(options(whisper, "mom", None, None).is_empty());
        assert_eq!(
            options(whisper, "mom", Some("de"), Some("German")),
            ["--qwen3_tts_language", "german"]
        );
        // A clone read by VoxCPM2 fixes the reply language without changing Qwen's options.
        assert!(options(whisper, "nok", None, Some("Thai")).is_empty());
        fs::remove_dir_all(&cache).unwrap();
    }

    #[test]
    fn cloned_voices_are_listed_and_bring_the_base_weights_of_their_size() {
        let cache = std::env::temp_dir().join(format!("boubou-clones-{}", std::process::id()));
        let small = "qwen3-tts:0.6b-customvoice-whisper";
        let local = |id| owners(id, &Voices::local(id, None, &cache));
        assert_eq!(local(small), [small]);
        let voices = cache.join("voices");
        library::keep(&voices, "mom", "zh");
        library::keep(&voices, "dad", "en");
        // Half-written, in a language no model here speaks, not a name the page gives, or words
        // without a recording.
        library::keep(&voices, "pet", "zu");
        fs::copy(voices.join("dad.json"), voices.join(".kid.json")).unwrap();
        fs::copy(voices.join("dad.json"), voices.join("Big.json")).unwrap();
        fs::copy(voices.join("dad.json"), voices.join("gone.json")).unwrap();
        let both = vec![("dad".into(), "English"), ("mom".into(), "Chinese")];
        assert_eq!(clones(&cache), both);
        // A renamed recording is its voice under the new name, without another step.
        fs::rename(voices.join("mom.wav"), voices.join("mother.wav")).unwrap();
        let renamed = vec![("dad".into(), "English"), ("mother".into(), "Chinese")];
        assert_eq!(clones(&cache), renamed);
        fs::rename(voices.join("mother.wav"), voices.join("mom.wav")).unwrap();
        fs::rename(voices.join("mother.json"), voices.join("mom.json")).unwrap();
        assert_eq!(clones(&cache), both);
        let large = "qwen3-tts:1.7b-customvoice-27b";
        assert_eq!(local(small), [small, "qwen3-tts:0.6b-base"]);
        assert_eq!(local(large), [large, "qwen3-tts:1.7b-base"]);
        // `boubou clone` speaks with the Base weights of the size this computer clones with.
        assert_eq!(local(CLONE), [CLONE, base(library::model()).unwrap()]);
        // VoxCPM2 comes once a voice speaks a language Qwen3-TTS does not, and only then.
        library::keep(&voices, "nok", "th");
        assert_eq!(clones(&cache)[2], ("nok".into(), "Thai"));
        for id in [small, large, CLONE] {
            assert!(local(id).contains(&VOXCPM.to_owned()), "{id}");
        }
        assert_eq!(local("kokoro:82m"), ["kokoro:82m"]);
        assert_eq!(local(small), [small, "qwen3-tts:0.6b-base", VOXCPM]);
        // With only such voices, no Base weights are fetched.
        for name in ["mom", "dad"] {
            for extension in ["wav", "json"] {
                fs::remove_file(voices.join(format!("{name}.{extension}"))).unwrap();
            }
        }
        assert_eq!(local(small), [small, VOXCPM]);
        assert_eq!(
            ["Chinese", "Thai", "Cantonese"].map(reader),
            [Reader::Qwen, Reader::VoxCpm, Reader::OmniVoice]
        );
        // A conversation that brings OmniVoice for a cloned voice shows its terms, like its profile.
        let with_clone = Voices {
            readers: vec![("BOUBOU_VOXCPM", VOXCPM), ("BOUBOU_OMNIVOICE", OMNIVOICE)],
            ..Voices::default()
        };
        let stock = Voices::default().terms("omnivoice:0.6b");
        assert_eq!(stock.len(), 1);
        assert_eq!(with_clone.terms("qwen3-tts:0.6b-customvoice"), stock);
        assert!(
            Voices::default()
                .terms("qwen3-tts:0.6b-customvoice")
                .is_empty()
        );
        // The cloning page may need OmniVoice before any voice does.
        for voices in [Voices::default(), with_clone] {
            let shown = voices.terms(CLONE);
            assert!(
                shown.len() == 1 && shown[0].ends_with(&stock[0]),
                "{shown:?}"
            );
        }
        // OmniVoice's voices speak once its noncommercial terms are accepted; the others always.
        assert!(!speaks_now("Cantonese", false) && speaks_now("Cantonese", true));
        assert!(speaks_now("Thai", false) && speaks_now("Chinese", false));
        // Every language Whisper hears has a title, and each reader the share it was given.
        let readers = LANGUAGES.map(|(_, title)| reader(title));
        let count = |which| readers.iter().filter(|r| **r == which).count();
        assert_eq!(
            [Reader::Qwen, Reader::VoxCpm, Reader::OmniVoice].map(count),
            [10, 20, 70]
        );
        let codes: std::collections::HashSet<_> = LANGUAGES.iter().map(|(code, _)| code).collect();
        assert_eq!(codes.len(), 100);
        fs::remove_dir_all(&cache).unwrap();
    }

    #[test]
    fn runner_manifests_name_their_host() {
        let manifest = |host: &str| {
            serde_json::from_str::<Runner>(&format!(
                r#"{{"url":null,"size":1,"sha256":"{0}","tree_sha256":"{0}"{host}}}"#,
                "a".repeat(64)
            ))
        };
        let mac = manifest(r#","min_macos":"15.0""#).unwrap();
        assert_eq!(mac.host.entry(), "mac.py");
        let cuda =
            manifest(r#","sources_sha256":"c","min_nvidia_driver":"580.65.06","min_glibc":"2.39""#)
                .unwrap();
        assert_eq!(cuda.host.entry(), "cuda.py");
        assert!(manifest("").is_err());
        // A runner built for the other system stops before anything is downloaded.
        let foreign = if cfg!(target_os = "macos") { cuda } else { mac };
        assert!(check_host(&foreign).is_err());
    }

    #[test]
    fn nvidia_driver_version_comes_from_the_loaded_kernel_module() {
        let text = "NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  595.84  Release Build  (dvs-builder@U22-I3-AM02-24-3)  Thu Oct 30 2026\nGCC version:  gcc version 13.3.0 (Ubuntu 13.3.0-6ubuntu2~24.04)\n";
        assert_eq!(nvidia_driver(text), Some("595.84"));
        assert!(version("595.84").unwrap() >= version("580.65.06").unwrap());
        assert!(version("575.57.08").unwrap() < version("580.65.06").unwrap());
        assert_eq!(nvidia_driver("NVRM version: unavailable"), None);
    }

    #[test]
    fn one_manifest_preserves_owner_selection_and_snapshot_checks() -> Result<()> {
        let dir = env::temp_dir().join(format!("boubou-owner-snapshot-{}", std::process::id()));
        let root = dir.join("qwen");
        let snapshot = "hub/models--x/snapshots/a";
        fs::create_dir(&dir)?;
        fs::create_dir_all(root.join(snapshot))?;
        let digest = assets::sha256(&b"a"[..], None)?;
        let file = |name: &str, ownership: serde_json::Value| {
            let mut item = serde_json::json!({
                "path": format!("{snapshot}/{name}"),
                "url": format!("https://example.invalid/{name}"),
                "size": 1,
                "sha256": digest,
            });
            item.as_object_mut()
                .unwrap()
                .extend(ownership.as_object().unwrap().clone());
            item
        };
        let manifest = serde_json::json!([
            file("main", serde_json::json!({"profile": "main"})),
            file("reader", serde_json::json!({"profiles": ["reader"]})),
            file("other", serde_json::json!({"profile": "other"})),
            file("shared", serde_json::json!({})),
        ]);
        fs::write(dir.join("models.json"), manifest.to_string())?;
        for name in ["main", "reader", "other", "shared"] {
            fs::write(root.join(snapshot).join(name), b"a")?;
        }
        let result = (|| -> Result<()> {
            let files = model_files("main", &dir)?;
            let owner_ids = vec!["main".to_owned(), "reader".to_owned()];
            let selected: Vec<_> = files
                .iter()
                .filter(|file| applies_to_any(file, &owner_ids))
                .map(|file| file.path.file_name().unwrap().to_str().unwrap())
                .collect();
            assert_eq!(selected, ["main", "reader", "shared"]);
            fs::remove_file(dir.join("models.json"))?;
            let selected: Vec<_> = files
                .iter()
                .filter(|f| applies_to_any(f, &owner_ids))
                .collect();
            verified_models(&owner_ids, &root, &files, &selected, true)?;

            fs::write(root.join(snapshot).join("reader"), b"b")?;
            assert!(verified_models(&owner_ids, &root, &files, &selected, true).is_err());
            fs::write(root.join(snapshot).join("reader"), b"a")?;
            let missing = vec!["main".to_owned(), "absent".to_owned()];
            let error = verified_models(&missing, &root, &files, &selected, true).unwrap_err();
            assert_eq!(error.to_string(), "Missing modular model profile absent");
            Ok(())
        })();
        fs::remove_dir_all(dir)?;
        result
    }

    fn pocket_speech_manifest_fixture() -> Vec<serde_json::Value> {
        let root = "hub/models--kyutai--pocket-tts-without-voice-cloning/snapshots";
        let latest = "a7056f505a4a8ca72d8b5fb1440071d6f1a35739";
        let tokenizer = "00eac05ed3d16bdc3f6b5d598874019c34a89214";
        let paths = [
            format!("{root}/{latest}/languages/english_2026-10/model.safetensors"),
            format!("{root}/{latest}/languages/english_2026-10/embeddings/alba.safetensors"),
            format!("{root}/{tokenizer}/languages/english_2026-09/tokenizer.json"),
        ];
        let mut records: Vec<_> = paths.into_iter().map(|path| json!({
            "path": path, "url": "https://example.invalid/file", "size": 1, "sha256": "fake",
            "profiles": [POCKET_SPEECH_PROFILE], "components": ["tts"]
        })).collect();
        for (path, components) in [
            ("license", json!(null)),
            ("stt", json!(["stt"])),
            ("llm", json!(["llm"])),
        ] {
            records.push(json!({
                "path": format!("{root}/{latest}/{path}"), "url": "https://example.invalid/file", "size": 1, "sha256": "fake",
                "profiles": [POCKET_SPEECH_PROFILE], "components": components
            }));
        }
        records
    }

    #[test]
    fn pocket_speech_selection_is_exact_and_fail_closed() -> Result<()> {
        let records = pocket_speech_manifest_fixture();
        let owners = vec![POCKET_SPEECH_PROFILE.to_owned()];
        let parse = |values: &[serde_json::Value]| -> Result<Vec<ModelFile>> {
            Ok(serde_json::from_value(json!(values))?)
        };
        let files = parse(&records)?;
        let selected = selected_model_files(&files, &owners, Preparation::PocketSpeech)?;
        assert_eq!(selected.len(), 3);
        assert!(
            selected
                .iter()
                .zip(&files[..3])
                .all(|(a, b)| std::ptr::eq(*a, b))
        );
        let full = selected_model_files(&files, &owners, Preparation::Full)?;
        assert_eq!(full.len(), records.len());

        for bad in [
            vec![],
            vec!["other".into()],
            vec![owners[0].clone(), "other".into()],
        ] {
            assert!(selected_model_files(&files, &bad, Preparation::PocketSpeech).is_err());
        }
        let rejects = |values: &[serde_json::Value]| -> Result<()> {
            assert!(
                selected_model_files(&parse(values)?, &owners, Preparation::PocketSpeech).is_err()
            );
            Ok(())
        };
        let mut changed = records.clone();
        changed.remove(0);
        rejects(&changed)?;
        let mut changed = records.clone();
        changed[0]["profiles"] = json!(["other"]);
        rejects(&changed)?;
        for tags in [
            json!(null),
            json!("tts"),
            json!(["tts", "stt"]),
            json!(["stt"]),
        ] {
            let mut changed = records.clone();
            changed[0]["components"] = tags;
            rejects(&changed)?;
        }
        let mut changed = records.clone();
        changed[0].as_object_mut().unwrap().remove("components");
        rejects(&changed)?;
        let mut changed = records.clone();
        changed.push(changed[0].clone());
        rejects(&changed)?;
        let mut changed = records.clone();
        changed.push(json!({
            "path": "hub/other/unexpected", "url": "", "size": 0, "sha256": "",
            "profiles": [POCKET_SPEECH_PROFILE], "components": ["tts"]
        }));
        rejects(&changed)?;
        Ok(())
    }

    #[test]
    fn pocket_speech_verified_paths_reject_missing_and_corrupt_assets() -> Result<()> {
        let dir = env::temp_dir().join(format!("boubou-pocket-verified-{}", std::process::id()));
        fs::create_dir(&dir)?;
        let root = dir.join("qwen");
        let result = (|| -> Result<()> {
            let mut records = pocket_speech_manifest_fixture();
            let digest = assets::sha256(&b"a"[..], None)?;
            for record in &mut records {
                record["sha256"] = json!(digest);
            }
            let files: Vec<ModelFile> = serde_json::from_value(json!(records))?;
            let owners = vec![POCKET_SPEECH_PROFILE.to_owned()];
            let selected = selected_model_files(&files, &owners, Preparation::PocketSpeech)?;
            for file in &selected {
                let path = root.join(&file.path);
                fs::create_dir_all(path.parent().unwrap())?;
                fs::write(path, b"a")?;
            }
            prefetch_models(&selected, &root, true)?;
            let verify = || {
                verified_model_paths(
                    &owners,
                    &root,
                    &files,
                    &selected,
                    true,
                    Preparation::PocketSpeech,
                )
            };
            let paths = verify()?;
            assert_eq!(paths.len(), 3);
            assert_eq!(
                paths,
                selected
                    .iter()
                    .map(|file| file.path.clone())
                    .collect::<Vec<_>>()
            );
            fs::write(root.join(&paths[0]), b"b")?;
            assert!(verify().is_err());
            fs::write(root.join(&paths[0]), b"a")?;
            fs::remove_file(root.join(&paths[1]))?;
            assert!(verify().is_err());
            Ok(())
        })();
        fs::remove_dir_all(dir)?;
        result
    }

    fn whisper_manifest_fixture() -> Vec<serde_json::Value> {
        let owners = ["qwen3-tts:0.6b-customvoice-whisper", "qwen3-tts:clone"];
        let repos: [(&str, &str, &[&str]); 2] = [
            (
                "models--mlx-community--whisper-large-v3-turbo",
                "a4aaeec0636e6fef84abdcbe3544cb2bf7e9f6fb",
                &["config.json", "weights.safetensors"],
            ),
            (
                "models--openai--whisper-large-v3",
                "06f233fe06e710322aca913c1bc4249a0d71fce1",
                &[
                    "added_tokens.json",
                    "merges.txt",
                    "normalizer.json",
                    "preprocessor_config.json",
                    "special_tokens_map.json",
                    "tokenizer.json",
                    "tokenizer_config.json",
                    "vocab.json",
                ],
            ),
        ];
        let mut files = Vec::new();
        for (repo, revision, names) in repos {
            for name in names {
                files.push(json!({
                    "path": format!("hub/{repo}/snapshots/{revision}/{name}"),
                    "url": "https://example.invalid/file", "size": 1, "sha256": "fake",
                    "profiles": owners, "components": ["stt"]
                }));
            }
            files.push(json!({
                "path": format!("hub/{repo}/snapshots/{revision}/README.md"),
                "url": "https://example.invalid/readme", "size": 1, "sha256": "fake",
                "profiles": owners
            }));
        }
        for component in ["tts", "llm"] {
            files.push(json!({
                "path": format!("hub/models--other/snapshots/revision/{component}"),
                "url": "https://example.invalid/file", "size": 1, "sha256": "fake",
                "profiles": owners, "components": [component]
            }));
        }
        files
    }

    #[test]
    fn speech_transcription_selection_and_offline_verification() -> Result<()> {
        let dir = env::temp_dir().join(format!("boubou-combined-verified-{}", std::process::id()));
        fs::create_dir(&dir)?;
        let root = dir.join("qwen");
        let result = (|| -> Result<()> {
            let mut records = pocket_speech_manifest_fixture();
            records.extend(whisper_manifest_fixture());
            let digest = assets::sha256(&b"a"[..], None)?;
            for record in &mut records {
                record["sha256"] = json!(digest);
            }
            let parse = |values: &[serde_json::Value]| -> Result<Vec<ModelFile>> {
                Ok(serde_json::from_value(json!(values))?)
            };
            let files = parse(&records)?;
            let owners = vec![POCKET_SPEECH_PROFILE.to_owned()];
            let whisper_owners = vec![WHISPER_PROFILE.to_owned()];
            let pocket = selected_model_files(&files, &owners, Preparation::PocketSpeech)?;
            let whisper = selected_model_files(&files, &whisper_owners, Preparation::WhisperOnly)?;
            let combined = selected_model_files(&files, &owners, Preparation::SpeechTranscription)?;
            assert_eq!(pocket.len(), 3);
            assert_eq!(whisper.len(), 10);
            assert_eq!(combined.len(), 13);
            assert!(
                combined[..3]
                    .iter()
                    .zip(&pocket)
                    .all(|(a, b)| std::ptr::eq(*a, *b))
            );
            assert!(
                combined[3..]
                    .iter()
                    .zip(&whisper)
                    .all(|(a, b)| std::ptr::eq(*a, *b))
            );
            assert!(
                pocket
                    .iter()
                    .all(|a| whisper.iter().all(|b| a.path != b.path))
            );
            for bad in [
                vec![],
                vec![WHISPER_PROFILE.to_owned()],
                vec![owners[0].clone(), "other".into()],
            ] {
                assert!(
                    selected_model_files(&files, &bad, Preparation::SpeechTranscription).is_err()
                );
            }
            for index in [0, pocket_speech_manifest_fixture().len()] {
                let mut missing = records.clone();
                missing.remove(index);
                assert!(
                    selected_model_files(
                        &parse(&missing)?,
                        &owners,
                        Preparation::SpeechTranscription
                    )
                    .is_err()
                );
                let mut wrong_tag = records.clone();
                wrong_tag[index]["components"] = json!(["llm"]);
                assert!(
                    selected_model_files(
                        &parse(&wrong_tag)?,
                        &owners,
                        Preparation::SpeechTranscription
                    )
                    .is_err()
                );
                let mut duplicate = records.clone();
                duplicate.push(duplicate[index].clone());
                assert!(
                    selected_model_files(
                        &parse(&duplicate)?,
                        &owners,
                        Preparation::SpeechTranscription
                    )
                    .is_err()
                );
            }
            for (owner, component) in [(POCKET_SPEECH_PROFILE, "tts"), (WHISPER_PROFILE, "stt")] {
                let mut extra = records.clone();
                extra.push(json!({
                    "path": format!("hub/extra/{component}"), "url": "", "size": 0, "sha256": "",
                    "profiles": [owner], "components": [component]
                }));
                assert!(
                    selected_model_files(
                        &parse(&extra)?,
                        &owners,
                        Preparation::SpeechTranscription
                    )
                    .is_err()
                );
            }
            for file in &combined {
                let path = root.join(&file.path);
                fs::create_dir_all(path.parent().unwrap())?;
                fs::write(path, b"a")?;
            }
            prefetch_models(&combined, &root, true)?;
            let verify = || {
                verified_model_paths(
                    &owners,
                    &root,
                    &files,
                    &combined,
                    true,
                    Preparation::SpeechTranscription,
                )
            };
            let paths = verify()?;
            assert_eq!(
                paths,
                combined.iter().map(|f| f.path.clone()).collect::<Vec<_>>()
            );
            for file in files
                .iter()
                .filter(|file| !combined.iter().any(|f| std::ptr::eq(*f, *file)))
            {
                assert!(!root.join(&file.path).exists());
            }
            for index in [0, 3] {
                fs::write(root.join(&paths[index]), b"b")?;
                assert!(verify().is_err());
                fs::write(root.join(&paths[index]), b"a")?;
                fs::remove_file(root.join(&paths[index]))?;
                assert!(verify().is_err());
                fs::write(root.join(&paths[index]), b"a")?;
            }
            Ok(())
        })();
        fs::remove_dir_all(dir)?;
        result
    }

    #[test]
    fn whisper_inventory_selection_is_pin_bounded_and_fail_closed() -> Result<()> {
        let owner = "qwen3-tts:0.6b-customvoice-whisper".to_owned();
        let owners = vec![owner.clone()];
        let records = whisper_manifest_fixture();
        let parse = |values: &[serde_json::Value]| -> Result<Vec<ModelFile>> {
            Ok(serde_json::from_value(json!(values))?)
        };
        let files = parse(&records)?;
        let expected: Vec<_> = files
            .iter()
            .filter(|f| f.components.as_ref() == Some(&json!(["stt"])))
            .collect();
        let selected = selected_model_files(&files, &owners, Preparation::WhisperOnly)?;
        assert_eq!(selected.len(), 10);
        assert!(
            selected
                .iter()
                .zip(&expected)
                .all(|(a, b)| std::ptr::eq(*a, *b))
        );

        for bad_owners in [
            vec![],
            vec!["other".to_owned()],
            vec![owner.clone(), "other".to_owned()],
        ] {
            assert!(selected_model_files(&files, &bad_owners, Preparation::WhisperOnly).is_err());
        }

        let mut legacy = records.clone();
        for (i, value) in [
            json!(null),
            json!("stt"),
            json!({"stt": true}),
            json!([1, false]),
        ]
        .into_iter()
        .enumerate()
        {
            legacy[i]["components"] = value;
        }
        legacy[4].as_object_mut().unwrap().remove("components");
        let legacy = parse(&legacy)?;
        let all = selected_model_files(&legacy, &owners, Preparation::Full)?;
        assert_eq!(all.len(), legacy.len());
        assert!(all.iter().zip(&legacy).all(|(a, b)| std::ptr::eq(*a, b)));

        let rejects = |values: &[serde_json::Value]| -> Result<()> {
            assert!(
                selected_model_files(&parse(values)?, &owners, Preparation::WhisperOnly).is_err()
            );
            Ok(())
        };
        let mut changed = records.clone();
        changed.remove(0);
        rejects(&changed)?;
        let mut changed = records.clone();
        changed[0]["profiles"] = json!(["other"]);
        rejects(&changed)?;
        let mut changed = records.clone();
        changed[0].as_object_mut().unwrap().remove("components");
        rejects(&changed)?;
        for tag in [
            json!(null),
            json!("stt"),
            json!({"stt": true}),
            json!([1, false]),
        ] {
            let mut changed = records.clone();
            changed[0]["components"] = tag;
            rejects(&changed)?;
        }
        let mut changed = records.clone();
        changed.push(changed[0].clone());
        rejects(&changed)?;
        let mut changed = records.clone();
        let mut untagged = changed[0].clone();
        untagged.as_object_mut().unwrap().remove("components");
        changed.push(untagged);
        rejects(&changed)?;
        let mut changed = records.clone();
        let mut mixed = changed[0].clone();
        mixed["components"] = json!(["stt", "tts"]);
        changed.push(mixed);
        rejects(&changed)?;
        for (index, revision) in [
            (0, "a4aaeec0636e6fef84abdcbe3544cb2bf7e9f6fb"),
            (3, "06f233fe06e710322aca913c1bc4249a0d71fce1"),
        ] {
            let mut changed = records.clone();
            changed[index]["path"] = json!(
                changed[index]["path"]
                    .as_str()
                    .unwrap()
                    .replace(revision, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",)
            );
            rejects(&changed)?;
        }
        let mut changed = records.clone();
        changed[0]["path"] = json!(format!("{}/extra", changed[0]["path"].as_str().unwrap()));
        rejects(&changed)?;
        let mut changed = records.clone();
        changed[0]["path"] = json!(
            changed[0]["path"]
                .as_str()
                .unwrap()
                .replacen("hub/", "hub//", 1)
        );
        rejects(&changed)?;
        let mut changed = records.clone();
        changed.push(json!({
            "path": "hub/models--other/snapshots/revision/extra",
            "url": "", "size": 0, "sha256": "", "profiles": [owner], "components": ["stt"]
        }));
        rejects(&changed)?;
        Ok(())
    }

    #[test]
    fn whisper_selection_requires_a_mac_runner_manifest() -> Result<()> {
        let mac = Host::Mac {
            min_macos: "15".into(),
        };
        let cuda = Host::Cuda {
            min_nvidia_driver: "1".into(),
            min_glibc: "1".into(),
        };
        check_selection_host(&mac, Preparation::WhisperOnly)?;
        check_selection_host(&mac, Preparation::PocketSpeech)?;
        check_selection_host(&mac, Preparation::SpeechTranscription)?;
        check_selection_host(&mac, Preparation::Full)?;
        check_selection_host(&cuda, Preparation::Full)?;
        assert!(check_selection_host(&cuda, Preparation::WhisperOnly).is_err());
        check_selection_host(&cuda, Preparation::PocketSpeech)?;
        assert!(check_selection_host(&cuda, Preparation::SpeechTranscription).is_err());
        Ok(())
    }

    #[test]
    fn whisper_verified_paths_use_only_the_pinned_selection() -> Result<()> {
        let dir = env::temp_dir().join(format!("boubou-whisper-verified-{}", std::process::id()));
        fs::create_dir(&dir)?;
        let root = dir.join("qwen");
        let result = (|| -> Result<()> {
            let mut records = whisper_manifest_fixture();
            let digest = assets::sha256(&b"a"[..], None)?;
            for record in &mut records {
                record["sha256"] = json!(digest);
            }
            let files: Vec<ModelFile> = serde_json::from_value(json!(records))?;
            let owners = vec!["qwen3-tts:0.6b-customvoice-whisper".to_owned()];
            let selected = selected_model_files(&files, &owners, Preparation::WhisperOnly)?;
            for file in &selected {
                let path = root.join(&file.path);
                fs::create_dir_all(path.parent().unwrap())?;
                fs::write(path, b"a")?;
            }

            prefetch_models(&selected, &root, true)?;
            let paths = verified_model_paths(
                &owners,
                &root,
                &files,
                &selected,
                true,
                Preparation::WhisperOnly,
            )?;
            let expected: Vec<_> = selected.iter().map(|file| file.path.clone()).collect();
            assert_eq!(paths, expected);
            assert_eq!(paths.len(), 10);
            for file in files
                .iter()
                .filter(|file| !selected.iter().any(|f| std::ptr::eq(*f, *file)))
            {
                assert!(!root.join(&file.path).exists());
            }
            assert!(
                verified_model_paths(&owners, &root, &files, &selected, true, Preparation::Full)?
                    .is_empty()
            );
            fs::write(root.join(&paths[0]), b"b")?;
            assert!(
                verified_model_paths(
                    &owners,
                    &root,
                    &files,
                    &selected,
                    true,
                    Preparation::WhisperOnly
                )
                .is_err()
            );
            Ok(())
        })();
        fs::remove_dir_all(dir)?;
        result
    }

    #[test]
    fn selected_model_files_are_prefetched_and_verified_without_other_assets() -> Result<()> {
        let dir = env::temp_dir().join(format!("boubou-model-selection-{}", std::process::id()));
        fs::create_dir(&dir)?;
        let root = dir.join("qwen");
        let (url, server) = assets::tests::serve_sequence(&[
            "HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nfirst!",
            "HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nsecond",
        ]);
        let base = url.strip_suffix("/weights").unwrap();
        let snapshot = "hub/models--whisper/snapshots/revision";
        let entries = [
            ("whisper-config", b"first!" as &[u8]),
            ("whisper-weights", b"second"),
            ("tts", b"unused"),
            ("llm", b"unused"),
        ];
        let files: Vec<ModelFile> = entries
            .iter()
            .map(|(name, bytes)| {
                Ok(ModelFile {
                    path: Path::new(snapshot).join(name),
                    url: format!("{base}/{name}"),
                    size: bytes.len() as u64,
                    sha256: assets::sha256(*bytes, None)?,
                    profile: Some("main".to_owned()),
                    profiles: vec![],
                    components: None,
                })
            })
            .collect::<Result<_>>()?;
        let owners = vec!["main".to_owned()];
        let selected: Vec<_> = files
            .iter()
            .filter(|f| {
                matches!(
                    f.path.file_name().unwrap().to_str().unwrap(),
                    "whisper-config" | "whisper-weights"
                )
            })
            .collect();
        let result = (|| -> Result<()> {
            prefetch_models(&selected, &root, false)?;
            verified_models(&owners, &root, &files, &selected, false)?;
            let requests = server.join().unwrap();
            let requests: Vec<_> = requests
                .lines()
                .filter(|line| line.starts_with("GET "))
                .collect();
            assert_eq!(
                requests,
                [
                    "GET /whisper-config HTTP/1.1",
                    "GET /whisper-weights HTTP/1.1"
                ]
            );
            assert_eq!(fs::read(root.join(&files[0].path))?, b"first!");
            assert_eq!(fs::read(root.join(&files[1].path))?, b"second");
            assert!(!root.join(&files[2].path).exists());
            assert!(!root.join(&files[3].path).exists());

            prefetch_models(&selected, &root, true)?;
            verified_models(&owners, &root, &files, &selected, true)?;
            fs::write(root.join(&files[2].path), b"keep")?;
            verified_models(&owners, &root, &files, &selected, true)?;
            assert_eq!(fs::read(root.join(&files[2].path))?, b"keep");
            let error = verified_models(&owners, &root, &files, &[], true).unwrap_err();
            assert!(error.to_string().contains("contains no snapshots"));
            fs::write(root.join(&files[0].path), b"broken")?;
            assert!(verified_models(&owners, &root, &files, &selected, true).is_err());
            Ok(())
        })();
        fs::remove_dir_all(dir)?;
        result
    }

    #[test]
    fn asset_ownership_accepts_legacy_and_grouped_profiles() {
        let file = |ownership: &str| {
            serde_json::from_str::<ModelFile>(&format!(
                r#"{{"path":"hub/config.json","url":"https://example.invalid/config.json","size":1,"sha256":"digest"{ownership}}}"#
            )).unwrap()
        };
        assert!(file("").applies_to("chattts:whisper"));
        assert!(file(r#", "profile":"chattts:en""#).applies_to("chattts:en"));
        assert!(!file(r#", "profile":"chattts:en""#).applies_to("chattts:whisper"));
        let grouped =
            file(r#", "profiles":["chattts:whisper","qwen3-tts:0.6b-customvoice-whisper"]"#);
        assert!(grouped.applies_to("chattts:whisper"));
        assert!(grouped.applies_to("qwen3-tts:0.6b-customvoice-whisper"));
        assert!(!grouped.applies_to("chattts:en"));
    }

    #[test]
    fn a_pocket_preset_downloads_only_its_own_voice_state() -> Result<()> {
        let root = env::temp_dir().join(format!("boubou-pocket-voice-{}", std::process::id()));
        let cache = root.join("cache");
        fs::create_dir_all(&root)?;
        let id = "pocket-tts:french_24l";
        let file = |path: &str, profile: &str| {
            let url = format!("https://example.invalid/{path}");
            serde_json::json!({"path": path, "url": url, "size": 1, "sha256": "a".repeat(64), "profiles": [profile]})
        };
        let files = serde_json::json!([
            file("model", id),
            file("estelle", id),
            file("lola", "pocket-tts:french_24l/lola"),
            file("jean", "pocket-tts:french_24l/jean"),
            file("other", "pocket-tts:german/lola"),
        ]);
        fs::write(root.join("models.json"), files.to_string())?;
        let paths = |voice: Option<&str>| -> Result<Vec<String>> {
            let voice = voice.map(|name| (name.to_owned(), "French"));
            let files = needed(
                id,
                &Voices::serve(profiles::Model::Modular(id), voice, None, &[], &cache),
                &root,
            )?;
            Ok(files
                .into_iter()
                .map(|f| f.path.display().to_string())
                .collect())
        };
        let result = (|| -> Result<()> {
            assert_eq!(paths(None)?, ["model", "estelle"]);
            assert_eq!(paths(Some("estelle"))?, ["model", "estelle"]);
            assert_eq!(paths(Some("lola"))?, ["model", "estelle", "lola"]);
            let phonon = ("Zoey".to_owned(), "English");
            assert_eq!(
                owners(
                    "phonon:31m-en",
                    &Voices::local("phonon:31m-en", Some(phonon), &cache)
                ),
                ["phonon:31m-en"]
            );
            Ok(())
        })();
        fs::remove_dir_all(root)?;
        result
    }

    #[test]
    fn resource_estimates_select_only_the_requested_pipeline_without_downloading() -> Result<()> {
        let root = env::temp_dir().join(format!("boubou-modular-estimate-{}", std::process::id()));
        fs::create_dir(&root)?;
        let result = (|| -> Result<()> {
            let cache = root.join("cache");
            let digest = "a".repeat(64);
            let manifest = |url| serde_json::json!({"url": url, "size": 100, "sha256": digest, "tree_sha256": digest, "min_macos": "15.0"});
            fs::write(
                root.join("runtime.json"),
                manifest(serde_json::Value::Null).to_string(),
            )?;
            fs::write(root.join("models.json"), serde_json::json!([
                {"path":"shared", "url":"https://example.invalid/shared", "size":200, "sha256":digest},
                {"path":"whisper", "url":"https://example.invalid/whisper", "size":300, "sha256":digest, "profiles":["chinese"]},
                {"path":"parakeet", "url":"https://example.invalid/parakeet", "size":400, "sha256":digest, "profile":"english"}
            ]).to_string())?;
            let chinese = estimate("chinese", &cache, &root)?;
            assert_eq!(chinese.min_macos, (15, 0, 0));
            assert_eq!(chinese.download, 500);
            assert_eq!(chinese.disk, 1300);
            assert!(
                !cache.exists(),
                "Estimation must not create or download assets"
            );
            assert!(estimate("missing", &cache, &root).is_err());
            fs::create_dir_all(cache.join("qwen"))?;
            fs::write(cache.join("qwen/shared"), vec![0; 200])?;
            assert_eq!(estimate("chinese", &cache, &root)?.download, 300);
            assert_eq!(estimate("english", &cache, &root)?.download, 400);
            fs::write(
                root.join("runtime.json"),
                manifest(serde_json::json!("https://example.invalid/runner.tar.gz")).to_string(),
            )?;
            let remote = estimate("chinese", &cache, &root)?;
            assert_eq!(remote.download, 400);
            assert_eq!(remote.disk, 1200);
            // The Linux runner has no macOS version, and its archive is less compressed.
            let linux = serde_json::json!({"url": "https://example.invalid/runner.tar.gz", "size": 100, "sha256": digest, "tree_sha256": digest, "min_nvidia_driver": "580.65.06", "min_glibc": "2.39"});
            fs::write(root.join("runtime.json"), linux.to_string())?;
            let linux = estimate("english", &cache, &root)?;
            assert_eq!(linux.min_macos, (0, 0, 0));
            assert_eq!(linux.download, 500);
            assert_eq!(linux.disk, 700);
            fs::remove_file(root.join("runtime.json"))?;
            assert!(estimate("chinese", &cache, &root).is_err());
            Ok(())
        })();
        fs::remove_dir_all(root)?;
        result
    }
}
