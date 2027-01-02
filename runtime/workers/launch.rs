//! A verified command owns its handles until the worker takes them.
#[cfg(windows)]
use super::windows::Guard;
use super::{Executor, Mode, Peak, Server, budget, job::receive_until};
use crate::{
    AfterVerification, InferenceError, Unavailable,
    activity::{Phase, phase},
    models::{
        cache::{Access, Verified},
        catalog::{Asset, Bound, Decoder, Generator, LanguageModel, Model, Reader, Speech, Synth},
        pin::Incompatible,
    },
    protocol::{candle, llama, onnx, pocket, whisper},
};
use anyhow::{Context, Result, bail, ensure};
#[cfg(windows)]
use std::os::windows::io::AsRawHandle;
use std::{
    collections::BTreeSet,
    env,
    fs::File,
    path::PathBuf,
    process::Command,
    time::{Duration, Instant},
};
#[cfg(unix)]
use std::{fs, os::fd::AsRawFd, path::Path};

/// Process startup alone, before any time to read weights.
const STARTUP: Duration = Duration::from_secs(30);
const UNPREPARED: &str = "Prepare this selection before opening it";

impl Model {
    // A Hub preview has a size estimate, but cannot claim a worker.
    pub(super) fn require_binding(&self) -> Result<()> {
        ensure!(!self.preview_only(), UNPREPARED);
        Ok(())
    }

    #[cfg(target_os = "macos")]
    fn needs_scratch(&self) -> bool {
        match self {
            Self::Speech(b) => b.reader == Synth::Omni,
            Self::Reference(b) => b.reader == Reader::OmniVoice,
            _ => false,
        }
    }

    pub(super) fn worker(&self) -> &'static str {
        match self {
            Self::Speech(b) => match b.reader {
                Synth::Pocket(_) | Synth::Phonon => "pocket",
                Synth::Qwen | Synth::Omni => "candle",
                Synth::Supertonic | Synth::Mms | Synth::Kitten | Synth::Kokoro | Synth::Chat => {
                    "onnx"
                }
            },
            Self::Recognition(b) => match b.decoder {
                Decoder::Whisper(_) => "whisper",
                Decoder::Parakeet | Decoder::Zipformer => "onnx",
            },
            Self::Generation(_) => "llama",
            Self::Reference(_) => "candle",
            Self::Detector(_) => "onnx",
        }
    }

    pub(crate) fn ready(&self) -> &'static [u8] {
        match self {
            Self::Speech(b) => match b.reader {
                Synth::Pocket(_) => pocket::READY,
                Synth::Phonon => pocket::PHONON,
                Synth::Supertonic => onnx::SUPERTONIC,
                Synth::Mms => onnx::MMS,
                Synth::Kitten => onnx::KITTEN,
                Synth::Kokoro => onnx::KOKORO,
                Synth::Chat => onnx::CHAT,
                Synth::Qwen => candle::CUSTOM,
                Synth::Omni => candle::STOCK,
            },
            Self::Recognition(b) => match b.decoder {
                Decoder::Whisper(_) => whisper::ready(b.pin().is_some()),
                Decoder::Parakeet => onnx::PARAKEET,
                Decoder::Zipformer => onnx::ZIPFORMER,
            },
            Self::Generation(b) => llama::ready(b.cuda),
            Self::Reference(b) => match b.reader {
                Reader::Qwen => candle::BASE,
                Reader::VoxCpm => candle::VOX,
                Reader::OmniVoice => candle::OMNI,
            },
            Self::Detector(b) => {
                if b.turn_completion {
                    onnx::TURN
                } else {
                    onnx::SILERO
                }
            }
        }
    }
}
impl Synth {
    fn family(self) -> &'static str {
        match self {
            Self::Pocket(_) => "pocket",
            Self::Phonon => "phonon",
            Self::Mms => "mms",
            Self::Supertonic => "supertonic",
            Self::Kitten => "kitten",
            Self::Kokoro => "kokoro",
            Self::Chat => "chattts",
            Self::Qwen => "qwen-custom",
            Self::Omni => "omni-stock",
        }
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

fn executable(model: &Model) -> Result<PathBuf> {
    let name = format!("boubou-{}{}", model.worker(), env::consts::EXE_SUFFIX);
    let exe = env::current_exe()?;
    #[cfg(unix)]
    let exe = exe.canonicalize()?;
    let exe = exe.with_file_name(&name);
    #[cfg(windows)]
    crate::platform::files::local(&exe).with_context(|| format!("Cannot access {name} worker"))?;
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

// Only startup settings participate in reuse. The pool compares file
// digests and sizes separately. Probes never enter the pool.
#[derive(PartialEq, Eq)]
pub(super) struct GenerationStart<'a> {
    billions: u32,
    maximum: u32,
    initial: u32,
    cuda: bool,
    reader: GenerationReader<'a>,
}

#[derive(PartialEq, Eq)]
enum GenerationReader<'a> {
    Builtin,
    Text(&'a str),
    Qwen35(&'a str, u32),
}

impl Bound<LanguageModel> {
    pub(super) fn startup(&self) -> Result<GenerationStart<'_>> {
        let reader = match (self.reader, self.pin()) {
            (Generator::Qwen35, None) => GenerationReader::Builtin,
            (Generator::Qwen35, Some(pin)) => GenerationReader::Qwen35(
                &pin.variant,
                crate::models::pin::quant(&pin.files[0].path)?,
            ),
            (Generator::Gguf, Some(pin)) => GenerationReader::Text(&pin.variant),
            (Generator::Gguf, None) => bail!(UNPREPARED),
        };
        Ok(GenerationStart {
            billions: self.billions,
            maximum: self.context_tokens,
            initial: self.defaults.total,
            cuda: self.cuda,
            reader,
        })
    }
}

impl GenerationStart<'_> {
    fn apply(self, command: &mut Command, probe: bool) {
        let Self {
            billions,
            maximum,
            initial,
            cuda,
            reader,
        } = self;
        command
            .arg(billions.to_string())
            .arg(maximum.to_string())
            .arg(initial.to_string())
            .arg(cuda.to_string());
        match reader {
            GenerationReader::Builtin => {}
            GenerationReader::Text(variant) => {
                command
                    .arg(if probe { "probe" } else { "text" })
                    .arg(variant)
                    .arg(llama::TEXT_VERSION.to_string());
            }
            GenerationReader::Qwen35(variant, quant) => {
                command.arg(variant).arg(quant.to_string());
            }
        }
    }
}

pub(super) struct Launch {
    #[cfg(target_os = "macos")]
    scratch: Option<tempfile::TempDir>,
    pub(super) command: Command,
    #[cfg(windows)]
    files: Vec<File>,
    #[cfg(windows)]
    guard: Option<Guard>,
}

fn worker_command(exe: PathBuf) -> Result<Command> {
    #[cfg(target_os = "macos")]
    if let Some(pin) = crate::installation::pin() {
        return bundle_command(&exe, pin);
    }
    Ok(Server::command(exe))
}

/// Homebrew and Finder can move a bundle while a server is running. Resolve
/// the worker relative to the approved directory, even if the path is reused.
#[cfg(target_os = "macos")]
fn bundle_command(exe: &Path, pin: &File) -> Result<Command> {
    use crate::installation::same_file;
    use std::os::unix::process::CommandExt;
    let folder = exe.parent().context("Missing worker directory")?;
    let dir = File::open(folder)?;
    if pin.metadata()?.is_dir() {
        same_file(folder, pin)?; // CLI
    } else {
        same_file(&folder.join("BouBou"), pin)?; // Desktop or its startup test
    }
    same_file(folder, &dir)?;
    let mut command = Server::command(Path::new(".").join(exe.file_name().unwrap()));
    // SAFETY: Command owns the directory until exec. fchdir is async-signal-safe.
    unsafe {
        command.pre_exec(move || {
            if libc::fchdir(dir.as_raw_fd()) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok(command)
}

impl Launch {
    pub(super) fn verify(
        model: &Model,
        probe: bool,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Self> {
        let exe = Executor::check_executable(model, check)?;
        let mut command = worker_command(exe)?;
        command.env_clear();
        if model.pin().is_some() {
            command.arg("--bb1");
            #[cfg(unix)]
            command.env(super::unix::FILES, "");
            // A graph can compute the size of a new tensor at run time.
            if model.worker() == "onnx" {
                command.arg(model.peak().to_string());
            }
        }
        if model.worker() == "candle" {
            let threads = std::thread::available_parallelism().map_or(1, |n| n.get().min(6));
            command
                .env("RAYON_NUM_THREADS", threads.to_string())
                .env("VECLIB_MAXIMUM_THREADS", threads.to_string());
        }
        match model {
            Model::Speech(b) => {
                command.arg(b.reader.family());
                match b.reader {
                    Synth::Pocket(layout) => {
                        command.arg(layout).arg(b.languages().next().unwrap());
                    }
                    Synth::Kitten | Synth::Kokoro => {
                        command.arg(b.worker_voice());
                    }
                    _ => (),
                }
            }
            Model::Generation(b) => b.startup()?.apply(&mut command, probe),
            Model::Detector(b) => {
                command.arg(if b.turn_completion {
                    "smart-turn"
                } else {
                    "silero"
                });
            }
            Model::Recognition(b) => {
                command.arg(match b.decoder {
                    Decoder::Whisper(count) => count.to_string(),
                    Decoder::Parakeet => "parakeet".into(),
                    Decoder::Zipformer => "zipformer2".into(),
                });
            }
            Model::Reference(b) => {
                command.arg(match b.reader {
                    Reader::Qwen => "qwen-base",
                    Reader::VoxCpm => "voxcpm",
                    Reader::OmniVoice => "omni",
                });
            }
        }
        Ok(Self {
            #[cfg(windows)]
            guard: Guard::verify(model, &command)?,
            command,
            #[cfg(windows)]
            files: Vec::new(),
            #[cfg(target_os = "macos")]
            scratch: None,
        })
    }

    fn attach(&mut self, asset: Asset<&str>, file: File) -> Result<()> {
        #[cfg(unix)]
        let fd = super::unix::inherit(&mut self.command, file.as_raw_fd(), None)?;
        #[cfg(windows)]
        let fd = {
            let handle = file.as_raw_handle() as usize;
            self.files.push(file);
            handle
        };
        self.command
            .arg(fd.to_string())
            .arg(asset.size.to_string())
            .arg(asset.sha256);
        Ok(())
    }

    pub(super) fn start(self, record: File) -> Result<Server> {
        let server = Server::native(
            self.command,
            record,
            #[cfg(windows)]
            self.files,
            #[cfg(windows)]
            self.guard,
        );
        #[cfg(target_os = "macos")]
        let server = server.map(|mut worker| {
            worker.scratch = self.scratch;
            worker
        });
        server
    }
}

pub(super) fn ready(server: &Server, model: &Model, check: &dyn Fn() -> Result<()>) -> Result<()> {
    phase(Phase::Loading);
    banner(server, model, false, check)?;
    #[cfg(windows)]
    if let Some(guard) = &server.guard {
        guard.loaded();
    }
    Ok(())
}

/// Reject a shorter worker banner at the first mismatch.
fn expect(
    server: &Server,
    banner: &[u8],
    deadline: Instant,
    check: &dyn Fn() -> Result<()>,
) -> Result<()> {
    for &byte in banner {
        let mut status = [0];
        receive_until(server.stream(), &mut status, deadline, check)?;
        ensure!(status[0] == byte, "Incompatible inference worker");
    }
    Ok(())
}

/// Start each worker installed beside this program once, without a model.
/// An installation trial fails if one is missing, damaged or from another version.
pub fn verify_workers() -> Result<()> {
    verify_within(STARTUP)
}

fn verify_within(limit: Duration) -> Result<()> {
    let mut seen = BTreeSet::new();
    // Live workers share their verified libraries. Stop them together.
    let mut workers = Vec::new();
    for model in Model::catalogued() {
        if seen.insert(model.worker())
            && let Some(worker) = start_probe(&model, limit)
                .with_context(|| format!("Cannot verify boubou-{}", model.worker()))?
        {
            workers.push(worker);
        }
    }
    workers.iter_mut().try_for_each(Server::stop)
}

fn start_probe(model: &Model, limit: Duration) -> Result<Option<Server>> {
    let check = || Ok(());
    let mut command = worker_command(Executor::check_executable(model, &check)?)?;
    command.env_clear().arg("--probe");
    let launch = Launch {
        #[cfg(windows)]
        guard: Guard::verify(model, &command)?,
        command,
        #[cfg(windows)]
        files: Vec::new(),
        #[cfg(target_os = "macos")]
        scratch: None,
    };
    // Verify the shipped executable and all libraries even when this
    // Windows device cannot run CUDA. Audio remains available without it.
    #[cfg(all(windows, feature = "cuda"))]
    if model.uses_vram()
        && let Err(error) = crate::platform::device()
    {
        eprintln!("{}", crate::platform::cuda_error(&error));
        return Ok(None);
    }
    let server = launch.start(unreserved()?)?;
    let identity = format!("boubou-{} {}\n", model.worker(), env!("CARGO_PKG_VERSION"));
    expect(&server, identity.as_bytes(), Instant::now() + limit, &check)?;
    #[cfg(windows)]
    if let Some(guard) = &server.guard {
        guard.loaded();
    }
    Ok(Some(server))
}

/// A worker that never loads a model needs no memory claim in the account.
fn unreserved() -> Result<File> {
    #[cfg(unix)]
    let record = File::open("/dev/null")?;
    #[cfg(windows)]
    let record = {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_DELETE_ON_CLOSE;
        let name = format!("boubou-{}.probe", crate::platform::random_hex::<16>()?);
        File::options()
            .create_new(true)
            .write(true)
            .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
            .open(env::temp_dir().join(name))?
    };
    Ok(record)
}

fn banner(
    server: &Server,
    model: &Model,
    probe: bool,
    check: &dyn Fn() -> Result<()>,
) -> Result<()> {
    // Readiness includes hashing and loading the selected weights. Allow
    // 128 MiB/s of cold I/O on top of startup, once for the entire banner.
    let bytes = model.assets().iter().map(|a| a.size).sum::<u64>();
    let deadline = Instant::now() + STARTUP + Duration::from_secs(bytes.div_ceil(128 << 20));
    let socket = server.stream();
    if model.pin().is_some() {
        expect(server, b"bb1\n", deadline, check)?;
    }
    let ready = if probe {
        llama::PROBE_READY
    } else {
        model.ready()
    };
    let mut reply = Vec::with_capacity(ready.len());
    while reply != ready {
        let mut status = [0];
        receive_until(socket, &mut status, deadline, check)?;
        reply.push(status[0]);
        if probe {
            if reply == llama::PROBE_INVALID {
                return Err(Incompatible)
                    .context("The installed reader rejected the GGUF or its chat template");
            }
            if reply == llama::PROBE_AMBIGUOUS {
                return Err(llama::AmbiguousReasoning).context(Incompatible);
            }
            if llama::PROBE_INVALID.starts_with(&reply)
                || llama::PROBE_AMBIGUOUS.starts_with(&reply)
            {
                continue;
            }
        }
        ensure!(ready.starts_with(&reply), "Incompatible inference worker");
    }
    Ok(())
}

impl Executor {
    pub(crate) fn installed(&self, model: &Model, any_voice: bool) -> bool {
        matches!(model, Model::Detector(d) if d.embedded())
            || (executable(model).is_ok() && self.files.present(model, any_voice))
    }

    /// Keep the ordered session thread on presence checks only.
    pub(crate) fn missing_voice(&self, voice: &Bound<Speech>) -> bool {
        let model = Model::Speech(voice.clone());
        // Online content may fetch built-ins, but launches a pin in inspect-only mode.
        if self.mode == Mode::Online && model.pin().is_none() {
            return false;
        }
        executable(&model).is_err() || !self.files.can_reuse(&model)
    }

    pub(crate) fn check_executable(
        model: &Model,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<PathBuf> {
        phase(Phase::Verifying);
        check()?;
        if model.pin().is_some() {
            crate::models::pin::require_isolation(model.uses_vram())?;
        }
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
            #[cfg(target_os = "linux")]
            crate::installation::verify_linux(&exe, false)?;
            let receipt = exe.with_file_name("BUILD.json");
            if receipt.try_exists()? || exe.with_file_name("SHA256SUMS").try_exists()? {
                let build: serde_json::Value = serde_json::from_slice(&fs::read(receipt)?)?;
                ensure!(
                    build[format!("{}_sha256", model.worker())]
                        == crate::digest::sha256(File::open(&exe)?)?,
                    "The inference worker does not match this build."
                );
            }
        }
        Ok(exe)
    }

    pub(crate) fn check_runner(model: &Model, check: &dyn Fn() -> Result<()>) -> Result<()> {
        if matches!(model, Model::Detector(d) if d.embedded()) {
            return check();
        }
        model.require_binding()?;
        let _launch = Launch::verify(model, false, check)?;
        #[cfg(windows)]
        if let Some(guard) = &_launch.guard {
            guard.loaded();
        }
        Ok(())
    }

    pub(crate) fn check_preparation(
        &self,
        models: &[Model],
        check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        // Desktop retries under pressure. Check the whole group before
        // reporting verification or hashing any executable or weights.
        if self.mode == Mode::Desktop {
            for model in models {
                if self.files.check_probe(model).is_err() && self.files.can_reuse(model) {
                    self.pool.reap_finished();
                    budget::check(
                        Peak::new(model, llama::PROBE_MEMORY),
                        budget::Target::default(),
                        None,
                        check,
                    )
                    .with_context(|| model.clone())?;
                }
            }
        }
        models
            .iter()
            .try_for_each(|model| Self::check_runner(model, check).with_context(|| model.clone()))
    }

    /// File preparation never evicts an application's idle worker.
    pub(crate) fn probe(
        &self,
        model: &Model,
        file: &File,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        self.launch_probe(model, file, None, check)
    }

    fn launch_probe(
        &self,
        model: &Model,
        mut file: &File,
        request: Option<Peak>,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        let idle = request.and_then(|_| self.idle_pool());
        let owner = idle.as_deref().unwrap_or(&self.pool);
        owner.reap_finished();
        // Before reclaiming for a probe, check that the full request could fit.
        if let (Some(needed), Some(pool)) = (request, idle.as_deref()) {
            budget::check(
                needed,
                budget::Target::default(),
                Some(budget::Recovery::Preview(pool)),
                check,
            )
            .context(AfterVerification)?;
        }
        let mut launch = Launch::verify(model, true, check)?;
        // Only inspect native dimensions, vocabulary and template. Compiling
        // Metal shaders here would pay the full startup cost a second time.
        #[cfg(target_os = "macos")]
        launch.command.env("GGML_METAL_DEVICES", "0");
        launch.attach(model.assets()[0], file.try_clone()?)?;
        let peak = Peak::new(model, llama::PROBE_MEMORY);
        let record =
            budget::reserve_all(&mut [(&mut launch.command, peak)], idle.as_deref(), check)
                .context(AfterVerification)?
                .pop()
                .unwrap();
        check()?;
        let mut worker = launch.start(record)?;
        let result = banner(&worker, model, true, check);
        let stopped = worker.stop();
        if stopped.is_err() {
            // Keep the charge until the whole process group has exited.
            owner.retiring_probes.lock().unwrap().push(worker);
        }
        result.and(stopped)?;
        // On macOS the inspector and the next reader share the file offset.
        std::io::Seek::rewind(&mut file)?;
        Ok(())
    }

    pub(super) fn attach_files(
        &self,
        model: &Model,
        launch: &mut Launch,
        needed: Peak,
        ready: &Verified,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        // A content request must not wait for another consumer's download.
        let (access, wait) = match self.mode {
            Mode::Desktop => (Access::Reuse, Duration::ZERO),
            Mode::Offline => (Access::Reuse, Duration::from_secs(300)),
            Mode::Online if model.pin().is_some() => (Access::Inspect, Duration::ZERO),
            Mode::Online => (Access::Download, Duration::from_secs(300)),
        };
        let files = match self.files.open_with(model, access, wait, ready, check) {
            Err(e)
                if self.mode == Mode::Desktop
                    && matches!(e.downcast_ref(), Some(Unavailable::Busy)) =>
            {
                bail!(InferenceError::MissingFiles)
            }
            result => result?,
        };
        // A direct offline caller may own an exact pin without a stored ID.
        // Check the inherited file without publishing or downloading anything.
        self.files.probe_new(model, &files, &|m, file| {
            self.launch_probe(m, file, Some(needed), check)
        })?;
        for (i, (asset, file)) in files.into_iter().enumerate() {
            // The publisher's speaker index is a host-side pairing check.
            if !model.startup_asset(i) {
                continue;
            }
            launch.attach(asset, file)?;
        }
        #[cfg(target_os = "macos")]
        if model.needs_scratch() {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::Builder::new()
                .permissions(std::fs::Permissions::from_mode(0o700))
                .tempdir()?;
            launch.command.env("BOUBOU_MODEL_SCRATCH", dir.path());
            launch.scratch = Some(dir);
        }
        Ok(())
    }
}
#[cfg(any(test, feature = "test-support"))]
pub(crate) fn test_worker(
    command: Command,
    generator: Option<(Model, &std::path::Path)>,
) -> Result<Server> {
    let launch = Launch {
        command,
        #[cfg(windows)]
        files: Vec::new(),
        #[cfg(target_os = "macos")]
        scratch: None,
        #[cfg(windows)]
        guard: None,
    };
    if let Some((model, path)) = generator {
        let server = launch.start(super::budget::test_record(path, &model)?)?;
        ready(&server, &model, &|| Ok(()))?;
        return Ok(server);
    }
    launch.start(unreserved()?)
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) fn ready_reader(server: &Server, check: &dyn Fn() -> Result<()>) -> Result<()> {
    ready(
        server,
        &Model::Speech(crate::models::catalog::POCKET),
        check,
    )
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::{
        Runtime,
        models::{catalog::POCKET, pin},
        test_support,
        workers::{Pool, reserved_reader},
    };

    #[cfg(target_os = "macos")]
    #[test]
    fn a_moved_bundle_cannot_launch_its_replacements_workers() -> Result<()> {
        let root = tempfile::tempdir()?;
        let dir = root.path().join("MacOS");
        let exe = dir.join("worker");
        fs::create_dir(&dir)?;
        let host = File::create(dir.join("BouBou"))?;
        let cli = File::open(&dir)?;
        test_support::write_program(&exe, "#!/bin/sh\necho old >&4\n");
        let commands = [bundle_command(&exe, &host)?, bundle_command(&exe, &cli)?];
        fs::rename(&dir, root.path().join("old"))?;
        fs::create_dir(&dir)?;
        File::create(dir.join("BouBou"))?;
        test_support::write_program(&exe, "#!/bin/sh\necho new >&4\n");
        for command in commands {
            let server = Server::native(command, unreserved()?)?;
            expect(&server, b"old\n", Instant::now() + STARTUP, &|| Ok(()))?;
        }
        assert!(bundle_command(&exe, &host).is_err());
        assert!(bundle_command(&exe, &cli).is_err());
        Ok(())
    }

    #[test]
    fn only_active_probe_admission_can_reclaim_idle_workers() -> Result<()> {
        if !pin::supported() || test_support::responding_to_speech()? {
            return Ok(());
        }
        let Some(dir) = test_support::isolated_host()? else {
            return Ok(());
        };
        let host = Runtime::desktop(&dir);
        let executor = &host.executor;
        let model = test_support::gguf().record()?.model(None, None)?;
        let path = executor
            .files
            .root
            .join("blobs")
            .join(model.assets()[0].sha256);
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(&path, b"gguf")?;
        test_support::write_program(
            &dir.join("boubou-llama"),
            "#!/bin/sh\nprintf 'bb1\\ngguf/1 ready\\n' >&4\nread -r line <&4\n",
        );
        let idle = Model::Speech(POCKET);
        let worker = reserved_reader(&idle, 1)?;
        budget::shrink(worker.reservation(), u64::MAX)?;
        executor.pool.acquire(&idle, 1, || Ok(worker))?.release();
        // The invalid fixture would fail inspection if preparation read it.
        let operation = host
            .activity
            .admit(crate::activity::Source::Game, None)
            .unwrap();
        let file = File::open(&path)?;
        let check = || Ok(());
        let group = [idle.clone(), model.clone()];
        let retry = host.prepare_for(&group, &operation, &|| {
            assert_ne!(operation.phase(), Phase::Verifying);
            Ok(())
        });
        for (result, late) in [
            (host.prepare(&model, &check), false),
            (retry, false),
            (executor.probe(&model, &file, &check), true),
        ] {
            let error = result.unwrap_err();
            assert!(
                matches!(error.downcast_ref(), Some(Unavailable::Capacity)),
                "{error:#}"
            );
            assert_eq!(error.is::<AfterVerification>(), late);
        }
        let active =
            |bytes| executor.launch_probe(&model, &file, Some(Peak::new(&model, bytes)), &check);
        assert!(matches!(
            active(u64::MAX).unwrap_err().downcast_ref(),
            Some(Unavailable::Limit(_))
        ));
        assert!(executor.pool.loaded(&idle));
        active(model.peak())?;
        assert!(!executor.pool.loaded(&idle));

        // A dead idle worker still owns a reservation until the pool reaps it.
        let mut exited = reserved_reader(&idle, 1)?;
        budget::shrink(exited.reservation(), u64::MAX)?;
        exited.stop()?;
        executor.pool.acquire(&idle, 1, || Ok(exited))?.release();
        executor.check_preparation(std::slice::from_ref(&model), &check)?;
        executor.probe(&model, &file, &check)?;
        Ok(())
    }

    #[test]
    fn an_installation_starts_every_worker_of_this_version() -> Result<()> {
        let Some(dir) = test_support::isolated_host()? else {
            return Ok(());
        };
        let install = |name: &str, version: &str| {
            test_support::write_program(
                &dir.join(format!("boubou-{name}")),
                &format!(
                    "#!/bin/sh\n[ \"$*\" = --probe ] || exit 1\n\
                     printf 'boubou-{name} {version}\\n' >&4\nread -r line <&4\n"
                ),
            );
        };
        let current = env!("CARGO_PKG_VERSION");
        let workers = ["candle", "llama", "onnx", "pocket", "whisper"];
        for name in workers {
            install(name, current);
        }
        verify_workers()?;
        let refused = |limit| format!("{:#}", verify_within(limit).unwrap_err());
        for name in workers {
            fs::remove_file(dir.join(format!("boubou-{name}")))?;
            let error = refused(STARTUP);
            assert!(error.contains(&format!("Missing boubou-{name}")), "{error}");
            install(name, current);
        }
        install("onnx", "0.0.0");
        let error = refused(STARTUP);
        assert!(error.contains("Incompatible"), "{error}");
        // A loader that cannot find a library exits before the worker runs.
        let onnx = dir.join("boubou-onnx");
        test_support::write_program(&onnx, "#!/bin/sh\nexit 127\n");
        let error = refused(STARTUP);
        assert!(error.contains("worker exited"), "{error}");
        test_support::write_program(&onnx, "#!/bin/sh\nread -r line <&4\n");
        let error = refused(Duration::from_secs(1));
        assert!(error.contains("stopped making progress"), "{error}");
        // No probe left a claim, a model or any other account data.
        assert!(!dir.join(".boubou").exists());
        Ok(())
    }

    #[test]
    fn admission_rechecks_a_delayed_probe_exit() -> Result<()> {
        if test_support::responding_to_speech()? || test_support::passed_alone() {
            return Ok(());
        }
        let pool = Pool::default();
        let model = Model::Speech(POCKET);
        let mut probe = reserved_reader(&model, 1)?;
        budget::shrink(probe.reservation(), u64::MAX)?;
        probe.stop()?;
        pool.retiring_probes.lock().unwrap().push(probe);
        budget::check(
            Peak::new(&model, 1),
            budget::Target::default(),
            Some(budget::Recovery::Preview(&pool)),
            &|| Ok(()),
        )
    }
}
