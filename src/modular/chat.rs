//! Conversations with the modular Python runtime. The upstream pipeline serves the Realtime API
//! on loopback and owns turn-taking, except that Boubou ends push-to-talk turns. Boubou owns the
//! microphone, speakers and echo cancellation.

use crate::{
    Output,
    audio::CaptureFrame,
    gaps::{self, HEARD},
    live,
    voice::{FRAME, MAX_TURN_SAMPLES, Segment},
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::Value;
use std::{
    collections::VecDeque,
    io::{self, BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    os::unix::process::CommandExt,
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::AtomicBool,
        mpsc::{Receiver, RecvTimeoutError},
    },
    thread,
    time::{Duration, Instant},
};
mod connection;
mod files;
#[cfg(test)]
mod whisper_acceptance;

use connection::{Connection, audio_append, audio_boundary};
pub(super) use files::FileTurns;

/// One append per 100 ms bounds the message rate without noticeably delaying turns.
const APPEND_SAMPLES: usize = 1_600;
const OUTPUT_LINES: usize = 40;

/// Keep the same loopback socket bound from launch through the last request. Only the
/// runner calls listen(), after loading its models. The clone editor has its own server.
struct Channel {
    socket: Arc<socket2::Socket>,
    key: String,
}

impl Channel {
    fn new(command: &mut Command) -> Result<Self> {
        let socket = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None)?;
        socket.bind(&SocketAddr::from((Ipv4Addr::LOCALHOST, 0)).into())?;
        let mut bytes = [0; 32];
        std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
        let key = crate::assets::hex(&bytes);
        let (reader, mut writer) = io::pipe()?;
        writer.write_all(key.as_bytes())?;
        drop(writer);
        // The lifetime watcher uses fd 3. Stage both handles above their destinations so
        // mapping the first cannot overwrite the second, even with other threads opening files.
        for (name, source, target) in [
            ("BOUBOU_RUNNER_FD", reader.as_raw_fd(), 4),
            ("BOUBOU_RUNNER_SOCKET", socket.as_raw_fd(), 5),
        ] {
            let fd = unsafe { libc::fcntl(source, libc::F_DUPFD_CLOEXEC, 6) };
            if fd < 0 {
                return Err(io::Error::last_os_error().into());
            }
            // SAFETY: fcntl returned a new descriptor owned by the command. Only dup2
            // runs after fork, so no unrelated process inherits either handle.
            let fd = unsafe { OwnedFd::from_raw_fd(fd) };
            command.env(name, target.to_string());
            unsafe {
                command.pre_exec(move || {
                    if libc::dup2(fd.as_raw_fd(), target) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        Ok(Self {
            socket: Arc::new(socket),
            key,
        })
    }
}

#[derive(Clone, Copy)]
pub(super) enum PrivateApi {
    Transcription,
    Speech,
}

#[derive(Clone, Copy)]
enum LaunchMode {
    PositionalAddress,
    Private(PrivateApi),
}

// A single deadline covers the connect, every partial write and the entire status line.
fn private_ready(mut stream: TcpStream, key: &str, deadline: Instant, api: PrivateApi) -> bool {
    let path = match api {
        PrivateApi::Transcription => "/v1/audio/transcriptions",
        PrivateApi::Speech => "/v1/audio/speech",
    };
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: localhost\r\n\
         Content-Length: 0\r\nContent-Type: application/octet-stream\r\n\
         Connection: close\r\nBoubou-Runner-Key: {key}\r\n\r\n"
    );
    let mut remaining = request.as_bytes();
    while !remaining.is_empty() {
        let Some(left) = deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
        else {
            return false;
        };
        if stream.set_write_timeout(Some(left)).is_err() {
            return false;
        }
        match stream.write(remaining) {
            Ok(0) | Err(_) => return false,
            Ok(n) => remaining = &remaining[n..],
        }
    }

    let mut line = [0; 128];
    for i in 0..line.len() {
        let Some(left) = deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
        else {
            return false;
        };
        if stream.set_read_timeout(Some(left)).is_err()
            || stream.read_exact(&mut line[i..=i]).is_err()
        {
            return false;
        }
        if line[i] == b'\n' {
            let line = &line[..=i];
            return Instant::now() < deadline
                && (line.starts_with(b"HTTP/1.0 415 ")
                    || line.starts_with(b"HTTP/1.1 415 ")
                    || line == b"HTTP/1.0 415\r\n"
                    || line == b"HTTP/1.1 415\r\n")
                && line.ends_with(b"\r\n");
        }
    }
    false
}

/// Capture diagnostics only until the runner starts accepting conversations.
pub(crate) struct Server {
    pub(super) address: SocketAddr,
    channel: Option<Channel>,
    child: Child,
    output: Arc<Mutex<Option<VecDeque<String>>>>,
    readers: Vec<thread::JoinHandle<()>>,
    /// Every process of the runner was told to exit, by force if needed. Its group number may
    /// belong to others from then on, so nothing is signalled again.
    stopped: bool,
    /// The gateway found that the runner did not finish with its last owner.
    stuck: Arc<AtomicBool>,
}

impl Server {
    pub(super) fn command(executable: impl AsRef<std::ffi::OsStr>) -> Command {
        // Watch from a separate process, even while Python is loading or stuck in native code.
        // The shell execs Python as group leader. Only the watcher reads the lifetime pipe;
        // Python still gets /dev/null, and the watcher cannot hold its log pipes open.
        // The watcher survives SIGTERM in case Rust dies while waiting for graceful shutdown.
        let mut command = Command::new("/bin/sh");
        command
            .args([
                "-c",
                r#"
exec 3<&0
trap '' TERM
(
    while IFS= read -r line; do :; done
    kill -KILL "-$$"
) <&3 4<&- 5<&- >/dev/null 2>&1 &
trap - TERM
exec 3<&-
exec "$@" </dev/null
"#,
                "boubou-runner",
            ])
            .arg(executable);
        command
    }

    pub(super) fn start(
        mut command: Command,
        patience: Duration,
        push_to_talk: bool,
        stopped: &AtomicBool,
    ) -> Result<(Self, Session)> {
        let channel = Channel::new(&mut command)?;
        let (server, stream) = Self::spawn(
            command,
            Some(channel),
            LaunchMode::PositionalAddress,
            patience,
            stopped,
        )?;
        let session = Session::connect(
            stream,
            server.address,
            &server.channel()?.key,
            push_to_talk,
            stopped,
        )?;
        Ok((server, session))
    }

    pub(super) fn start_transcription(
        command: Command,
        patience: Duration,
        stopped: &AtomicBool,
    ) -> Result<Self> {
        Self::start_private(command, patience, stopped, PrivateApi::Transcription)
    }

    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64"),
        test
    ))]
    /// Starts a transcription runner without waiting for its models, so that its owner can already
    /// stop it together with another runner. [`Self::transcription_ready`] waits for them.
    pub(super) fn begin_transcription(mut command: Command) -> Result<Self> {
        let channel = Channel::new(&mut command)?;
        Self::begin(
            command,
            Some(channel),
            LaunchMode::Private(PrivateApi::Transcription),
        )
    }

    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64"),
        test
    ))]
    pub(super) fn transcription_ready(
        &mut self,
        patience: Duration,
        stopped: &AtomicBool,
        health: impl FnMut() -> Result<()>,
    ) -> Result<()> {
        let mode = LaunchMode::Private(PrivateApi::Transcription);
        self.ready(mode, patience, stopped, health).map(|_| ())
    }

    #[allow(
        dead_code,
        reason = "The speech launcher is not yet exposed by the public service."
    )]
    pub(super) fn start_speech(
        command: Command,
        patience: Duration,
        stopped: &AtomicBool,
    ) -> Result<Self> {
        Self::start_private(command, patience, stopped, PrivateApi::Speech)
    }

    fn start_private(
        mut command: Command,
        patience: Duration,
        stopped: &AtomicBool,
        api: PrivateApi,
    ) -> Result<Self> {
        let channel = Channel::new(&mut command)?;
        let (server, _) = Self::spawn(
            command,
            Some(channel),
            LaunchMode::Private(api),
            patience,
            stopped,
        )?;
        Ok(server)
    }

    fn channel(&self) -> Result<&Channel> {
        self.channel
            .as_ref()
            .context("Missing private voice channel")
    }

    pub(super) fn api(
        &self,
        voices: Option<String>,
        profile: crate::serve::Profile,
    ) -> Result<crate::serve::Api> {
        let channel = self.channel()?;
        Ok(crate::serve::Api {
            address: self.address,
            reservation: Arc::downgrade(&channel.socket),
            runner_key: channel.key.clone(),
            voices,
            share: None,
            profile,
            confirms_idle: true,
            stuck: None,
        })
    }

    /// Like [`Self::api`], for a service that replaces this runner once [`Self::check`] fails.
    /// That then includes a runner that does not finish with its last owner.
    pub(super) fn replaceable_api(
        &self,
        voices: Option<String>,
        profile: crate::serve::Profile,
    ) -> Result<crate::serve::Api> {
        let mut api = self.api(voices, profile)?;
        api.stuck = Some(Arc::clone(&self.stuck));
        Ok(api)
    }

    /// The separate clone editor still binds its own port.
    pub(super) fn launch(
        command: Command,
        patience: Duration,
        stopped: &AtomicBool,
    ) -> Result<(Self, TcpStream)> {
        Self::spawn(
            command,
            None,
            LaunchMode::PositionalAddress,
            patience,
            stopped,
        )
    }

    /// Starts the runner and waits until it listens, which it does once its models are loaded.
    fn spawn(
        command: Command,
        channel: Option<Channel>,
        mode: LaunchMode,
        patience: Duration,
        stopped: &AtomicBool,
    ) -> Result<(Self, TcpStream)> {
        let mut server = Self::begin(command, channel, mode)?;
        let stream = server.ready(mode, patience, stopped, || Ok(()))?;
        Ok((server, stream))
    }

    fn begin(mut command: Command, channel: Option<Channel>, mode: LaunchMode) -> Result<Self> {
        let address = match &channel {
            Some(channel) => channel
                .socket
                .local_addr()?
                .as_socket()
                .context("Missing voice address")?,
            None => TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?.local_addr()?,
        };
        if matches!(mode, LaunchMode::PositionalAddress) {
            command.args(["--host", "127.0.0.1", "--port", &address.port().to_string()]);
        }
        let mut child = command
            .env("PYTHONUNBUFFERED", "1")
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("Cannot start the modular voice runner")?;
        drop(command);
        let output = Arc::new(Mutex::new(Some(VecDeque::new())));
        let pipes: [Option<Box<dyn Read + Send>>; 2] = [
            child.stdout.take().map(|pipe| Box::new(pipe) as _),
            child.stderr.take().map(|pipe| Box::new(pipe) as _),
        ];
        let readers = pipes
            .into_iter()
            .flatten()
            .map(|pipe| {
                let output = output.clone();
                thread::spawn(move || {
                    for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                        let mut log = output.lock().expect("runner output lock");
                        let Some(lines) = log.as_mut() else {
                            continue;
                        };
                        if lines.len() == OUTPUT_LINES {
                            lines.pop_front();
                        }
                        lines.push_back(line);
                    }
                })
            })
            .collect();
        Ok(Self {
            address,
            channel,
            child,
            output,
            readers,
            stopped: false,
            stuck: Arc::default(),
        })
    }

    /// Waits until the runner listens. `health` can end the wait early.
    fn ready(
        &mut self,
        mode: LaunchMode,
        patience: Duration,
        stopped: &AtomicBool,
        mut health: impl FnMut() -> Result<()>,
    ) -> Result<TcpStream> {
        let progress = crate::progress::Progress::new("Starting the local voice engine", None);
        let deadline = Instant::now() + patience;
        progress.status(&format!(
            "Loading voice models{} (up to {}s)",
            if patience > Duration::from_secs(300) {
                "; custom models may download"
            } else {
                " locally"
            },
            patience.as_secs()
        ));
        loop {
            crate::check_cancel(stopped)?;
            health()?;
            self.check()?;
            // The port opens once the models are loaded.
            let probe_deadline = match mode {
                LaunchMode::PositionalAddress => Instant::now() + Duration::from_millis(200),
                LaunchMode::Private(_) => {
                    ensure!(
                        Instant::now() < deadline,
                        "The modular voice runner did not become ready within {} seconds.{}",
                        patience.as_secs(),
                        self.output()
                    );
                    deadline.min(Instant::now() + Duration::from_millis(200))
                }
            };
            let remaining = match mode {
                LaunchMode::PositionalAddress => Duration::from_millis(200),
                LaunchMode::Private(_) => probe_deadline.saturating_duration_since(Instant::now()),
            };
            if !remaining.is_zero()
                && let Ok(stream) = TcpStream::connect_timeout(&self.address, remaining)
            {
                let ready = match mode {
                    LaunchMode::PositionalAddress => true,
                    LaunchMode::Private(api) => {
                        let probe = stream.try_clone()?;
                        private_ready(probe, &self.channel()?.key, probe_deadline, api)
                    }
                };
                if ready {
                    if matches!(mode, LaunchMode::Private(_)) {
                        crate::check_cancel(stopped)?;
                        health()?;
                        ensure!(
                            Instant::now() < deadline,
                            "The modular voice runner did not become ready within {} seconds.{}",
                            patience.as_secs(),
                            self.output()
                        );
                    }
                    // Keep draining both pipes, but never collect speech or print it on a later failure.
                    self.output.lock().expect("runner output lock").take();
                    progress.status("Models loaded");
                    return Ok(stream);
                }
            }
            ensure!(
                Instant::now() < deadline,
                "The modular voice runner did not become ready within {} seconds.{}",
                patience.as_secs(),
                self.output()
            );
            thread::sleep(match mode {
                LaunchMode::PositionalAddress => Duration::from_millis(200),
                LaunchMode::Private(_) => deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(200)),
            });
        }
    }

    /// A new conversation. The runner holds one at a time and takes a moment to let go of the
    /// last one, so this keeps trying for a while.
    pub(crate) fn session(&mut self, push_to_talk: bool, stopped: &AtomicBool) -> Result<Session> {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            self.check()?;
            let session = TcpStream::connect_timeout(&self.address, Duration::from_secs(1))
                .map_err(anyhow::Error::from)
                .and_then(|stream| {
                    Session::connect(
                        stream,
                        self.address,
                        &self.channel()?.key,
                        push_to_talk,
                        stopped,
                    )
                });
            match session {
                Err(error) if !error.is::<crate::Cancelled>() && Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(200));
                }
                session => return session,
            }
        }
    }

    pub(crate) fn check(&mut self) -> Result<()> {
        if let Some(status) = self.child.try_wait()? {
            // Collect its final lines, unless a descendant still holds the pipes.
            let deadline = Instant::now() + Duration::from_secs(1);
            while self.readers.iter().any(|reader| !reader.is_finished())
                && Instant::now() < deadline
            {
                thread::sleep(Duration::from_millis(10));
            }
            // Until the runner is ready, this is a failed start, whose output says more.
            let started = self.output.lock().expect("runner output lock").is_none();
            ensure!(
                !started || status.code() != Some(MODEL_STOPPED),
                ModelStopped
            );
            bail!(
                "The modular voice runner stopped ({status}).{}",
                self.output()
            );
        }
        ensure!(
            !self.stuck.load(std::sync::atomic::Ordering::SeqCst),
            "The voice runner did not finish its last work in time."
        );
        Ok(())
    }

    /// A runner's connections close a moment before it exits. Gives it that moment, so that
    /// [`Self::check`] tells a lost runner from one that still runs.
    fn await_exit(&mut self, stopped: &AtomicBool) {
        self.await_exit_for(Duration::from_secs(5), stopped);
    }

    fn await_exit_for(&mut self, limit: Duration, stopped: &AtomicBool) {
        let until = Instant::now() + limit;
        while self.check().is_ok() && Instant::now() < until && crate::check_cancel(stopped).is_ok()
        {
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// The error that ended a conversation, unless the runner lost its model, which is then the
    /// cause. Only the Linux runner has a model process to lose. It exits for that about 0.6
    /// seconds after the reply has failed.
    pub(super) fn explain(&mut self, error: anyhow::Error, stopped: &AtomicBool) -> anyhow::Error {
        if !cfg!(target_os = "linux") {
            return error;
        }
        if error.is::<ReplyFailed>() {
            self.await_exit_for(Duration::from_secs(2), stopped);
        } else if error.is::<tungstenite::Error>() {
            self.await_exit(stopped);
        }
        match self.check() {
            Err(lost) if lost.is::<ModelStopped>() => anyhow!("{lost} Start Boubou again."),
            _ => error,
        }
    }

    fn output(&self) -> String {
        let log = self.output.lock().expect("runner output lock");
        let Some(lines) = log.as_ref().filter(|lines| !lines.is_empty()) else {
            return String::new();
        };
        let lines: Vec<_> = lines.iter().map(String::as_str).collect();
        let output = format!("\nLast runner output:\n{}", lines.join("\n"));
        let redacted = match &self.channel {
            Some(channel) => output.replace(&channel.key, "[redacted]"),
            None => output,
        };
        crate::talk::plain_lines(&redacted, "\n")
    }
}

impl Server {
    /// Ends the runner and every process it started, by force if needed. Fails if it cannot
    /// confirm that they are gone.
    pub(super) fn stop(&mut self) -> Result<()> {
        // Release the port first: from now on the gateway reports the runner as unavailable.
        self.channel = None;
        // Keep the lifetime pipe open during orderly shutdown so the EOF watcher
        // does not bypass SIGTERM. Stop descendants even if the group leader exited.
        let group = self.child.id() as libc::pid_t;
        unsafe { libc::kill(-group, libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline && matches!(self.child.try_wait(), Ok(None)) {
            thread::sleep(Duration::from_millis(50));
        }
        unsafe { libc::kill(-group, libc::SIGKILL) };
        self.stopped = true;
        let deadline = Instant::now() + EXITING;
        loop {
            if matches!(self.child.try_wait(), Ok(Some(_))) && group_gone(group) {
                return Ok(());
            }
            ensure!(
                Instant::now() < deadline,
                "Some processes of the voice runner did not exit."
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// Stops a runner that was not stopped yet, and only prints a failure.
    pub(super) fn end(&mut self) {
        if !self.stopped
            && let Err(error) = self.stop()
        {
            eprintln!("{error}\r");
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.end();
    }
}

/// How long processes can take to exit after SIGKILL. Native threads can hold on to the model's
/// memory for a moment.
const EXITING: Duration = Duration::from_secs(3);

/// Whether no process of this group still runs. Only a clear answer counts: macOS can refuse to
/// signal a group whose last members are about to disappear.
fn group_gone(group: libc::pid_t) -> bool {
    let missing = || {
        let answer = unsafe { libc::kill(-group, 0) };
        answer != 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    };
    #[cfg(target_os = "linux")]
    // The last exited process can be collected before the scan, which then finds none.
    return missing() || only_zombies(group) || missing();
    #[cfg(not(target_os = "linux"))]
    missing()
}

/// In a container, PID 1 may never collect the processes that the runner left behind. They have
/// exited once no thread is left: the main thread can be a zombie while others still run.
#[cfg(target_os = "linux")]
fn only_zombies(group: libc::pid_t) -> bool {
    let Ok(processes) = std::fs::read_dir("/proc") else {
        return false;
    };
    let mut found = false;
    for process in processes.flatten() {
        let Ok(stat) = std::fs::read_to_string(process.path().join("stat")) else {
            continue;
        };
        // The name, in parentheses, can contain spaces and parentheses.
        let Some((_, fields)) = stat.rsplit_once(')') else {
            continue;
        };
        let fields: Vec<_> = fields.split_whitespace().collect();
        if fields.get(2).and_then(|field| field.parse().ok()) != Some(group) {
            continue;
        }
        let threads = fields.get(17).and_then(|field| field.parse::<u32>().ok());
        if !matches!(fields[0], "Z" | "X") || threads.is_none_or(|threads| threads > 1) {
            return false;
        }
        found = true;
    }
    found
}

/// `MODEL_STOPPED` in `packaging/qwen/cuda.py`.
const MODEL_STOPPED: i32 = 71;

/// The runner ended because its model process ended by itself.
#[derive(Debug)]
struct ModelStopped;

impl std::fmt::Display for ModelStopped {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("The local model stopped.")
    }
}

impl std::error::Error for ModelStopped {}

/// The runner itself reported a failure. It can take another conversation after this one.
#[derive(Debug)]
struct ReplyFailed(String);

impl std::fmt::Display for ReplyFailed {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for ReplyFailed {}

pub(crate) struct Session {
    connection: Connection,
    outgoing: Vec<i16>,
    response: Option<String>,
    /// A reply the user talked over. Its late audio and text are discarded.
    muted: Option<String>,
    /// The conversation item of the last speech that `poll` returned.
    item: Option<String>,
    /// Turns end when the held audio does, not when the runner hears a pause.
    push_to_talk: bool,
    /// The key is held. A reply created now answers an earlier turn, which key-down cancelled.
    held: bool,
    /// A failed reply is an error, as for a phone page or recordings. The terminal goes on, unless
    /// the conversation no longer fits. A runner that lost its language model exits by itself.
    ends_on_failure: bool,
}

// Opening a fresh runner session can take longer than the microphone queue.
// Keep the device clocked, but never carry speech across owners. Only the
// handshake runs on the scoped worker and its normal deadline still applies.
fn handoff<T: Send>(
    captured: &Receiver<CaptureFrame>,
    connect: impl FnOnce() -> Result<T> + Send,
) -> Result<T> {
    thread::scope(|scope| {
        let opening = scope.spawn(connect);
        while !opening.is_finished() {
            match captured.recv_timeout(Duration::from_millis(10)) {
                Ok(CaptureFrame::Error(message)) => bail!("{message}"),
                Err(RecvTimeoutError::Disconnected) => bail!("The microphone stopped."),
                Ok(_) | Err(RecvTimeoutError::Timeout) => {}
            }
        }
        opening
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    })
}

impl Session {
    fn connect(
        stream: TcpStream,
        address: SocketAddr,
        key: &str,
        push_to_talk: bool,
        stopped: &AtomicBool,
    ) -> Result<Self> {
        // A held turn ends at MAX_TURN_SAMPLES, at 16 samples a millisecond.
        let silence = push_to_talk.then_some(MAX_TURN_SAMPLES / 16);
        let connection = Connection::connect(stream, address, key, silence, None, || {
            crate::check_cancel(stopped)
        })?;
        Ok(Self {
            connection,
            outgoing: Vec::new(),
            response: None,
            muted: None,
            item: None,
            push_to_talk,
            held: false,
            ends_on_failure: false,
        })
    }

    /// Keep server VAD clocked with silence when the local speech gate is shut or no key is held.
    /// With push to talk, the end of the held audio ends the turn.
    pub(crate) fn capture(&mut self, segment: Option<Segment>) -> Result<()> {
        match segment {
            Some(Segment::End(pcm)) if self.push_to_talk => {
                self.send(&pcm)?;
                self.end_input()
            }
            Some(Segment::Start(pcm)) => {
                self.held = self.push_to_talk;
                self.send(&pcm)
            }
            Some(Segment::Continue(pcm) | Segment::End(pcm)) => self.send(&pcm),
            None => self.send(&[0; FRAME]),
        }
    }

    pub(crate) fn pause(&mut self) -> Result<()> {
        self.outgoing.clear();
        if self.push_to_talk {
            // Speech held before the pause must not join the next turn.
            self.end_input()?;
        }
        self.interrupt(true).map(drop)
    }

    pub(crate) fn push_to_talk(&self) -> bool {
        self.push_to_talk
    }

    /// Ends this conversation and starts a new one on the same runner.
    pub(crate) fn restart(
        &mut self,
        server: &mut Server,
        push_to_talk: bool,
        stopped: &AtomicBool,
        captured: &Receiver<CaptureFrame>,
    ) -> Result<()> {
        // The runner lets go of this conversation once its connection ends.
        self.connection.shutdown();
        *self = handoff(captured, || server.session(push_to_talk, stopped))?;
        Ok(())
    }

    fn send(&mut self, pcm: &[i16]) -> Result<()> {
        self.outgoing.extend_from_slice(pcm);
        while self.outgoing.len() >= APPEND_SAMPLES {
            self.append(APPEND_SAMPLES)?;
        }
        Ok(())
    }

    fn append(&mut self, samples: usize) -> Result<()> {
        let event = audio_append(self.outgoing.drain(..samples));
        self.send_event(event)
    }

    /// Ends the input at a microphone change or a push-to-talk release. The runner makes the
    /// speech it heard one turn at once.
    pub(crate) fn end_input(&mut self) -> Result<()> {
        self.held = false;
        if !self.outgoing.is_empty() {
            self.append(self.outgoing.len())?;
        }
        self.send_event(audio_boundary())
    }

    /// Cancels the reply being generated, if any. Playback is cleared by the caller. `stopped`
    /// is as in `gaps::cancel`.
    pub(crate) fn interrupt(&mut self, stopped: bool) -> Result<bool> {
        let Some(id) = self.response.clone() else {
            return Ok(false);
        };
        if self.muted.as_ref() == Some(&id) {
            return Ok(false);
        }
        self.muted = Some(id);
        self.send_event(gaps::cancel(stopped))?;
        Ok(true)
    }

    pub(crate) fn item(&self) -> Option<&str> {
        self.item.as_deref()
    }

    pub(crate) fn poll(&mut self) -> Result<Option<Output>> {
        let Some(event) = self.read()? else {
            return Ok(None);
        };
        self.process(&event)
    }

    fn process(&mut self, event: &Value) -> Result<Option<Output>> {
        let id = event["response_id"]
            .as_str()
            .or_else(|| event["response"]["id"].as_str());
        let muted = id.is_some() && id == self.muted.as_deref();
        Ok(match event["type"].as_str().unwrap_or_default() {
            // The runner keeps its own estimate of what was heard.
            "error" if event["error"]["event_id"] == HEARD => None,
            "error" => {
                let error = &event["error"];
                let mut message = format!("Modular runtime: {}", error["message"]);
                // The next reply can work, also after one that did not fit the context.
                ensure!(error["type"] == "response_failed", ReplyFailed(message));
                if error["code"] == "input_too_long" {
                    // The runner's advice is for apps. It dropped the old turns before this failed, except
                    // for a vision model on a Mac.
                    message = "That did not fit. Say it in fewer words. If that does not help, start Boubou again.".into();
                }
                // It names no reply, but only the current one can fail. The end of that one follows.
                let muted = self.response.is_some() && self.muted == self.response;
                self.muted = self.response.clone();
                self.failed(message, muted)?
            }
            "input_audio_buffer.speech_started" => {
                if self.response.is_some() {
                    self.muted = self.response.clone();
                }
                Some(Output::SpeechStarted)
            }
            "conversation.item.input_audio_transcription.completed" => event["transcript"]
                .as_str()
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(|text| Output::Heard(text.to_owned())),
            "response.created" => {
                self.response = id.map(str::to_owned);
                if self.held {
                    self.interrupt(true)?;
                }
                None
            }
            "response.output_audio_transcript.delta" if !muted => event["delta"]
                .as_str()
                .map(|text| Output::Text(text.to_owned())),
            "response.output_audio.delta" if !muted => {
                let bytes =
                    STANDARD.decode(event["delta"].as_str().context("Invalid audio delta")?)?;
                ensure!(
                    bytes.len() % 2 == 0,
                    "The modular runtime returned an incomplete PCM16 sample"
                );
                self.item = event["item_id"].as_str().map(str::to_owned);
                let pcm = bytes.as_chunks::<2>().0.iter().copied();
                Some(Output::Audio(pcm.map(i16::from_le_bytes).collect()))
            }
            "response.done" => {
                // A late end must not end the reply that came after it.
                let late = self.response.is_some() && self.response.as_deref() != id;
                if !late {
                    self.response = None;
                }
                if muted {
                    self.muted = None;
                }
                let status = event["response"]["status"].as_str().unwrap_or_default();
                let message = format!("The modular runtime could not answer (status: {status})");
                match status {
                    "completed" | "cancelled" | "incomplete" => {
                        (!muted && !late).then_some(Output::Done)
                    }
                    "failed" => self.failed(message, muted || late)?,
                    _ => bail!(message),
                }
            }
            _ => None,
        })
    }

    /// One reply failed. `known` if the user stopped it or was already told.
    fn failed(&self, message: String, known: bool) -> Result<Option<Output>> {
        ensure!(!self.ends_on_failure, ReplyFailed(message));
        Ok((!known).then_some(Output::Failed(message)))
    }

    pub(crate) fn read(&mut self) -> Result<Option<Value>> {
        self.connection.read()
    }

    pub(crate) fn send_event(&mut self, value: Value) -> Result<()> {
        self.connection.send_event(value)
    }
}

/// Serves one visitor at a time until Ctrl+C: a browser page, which gets a conversation of its
/// own here, or a robot or program, which the door connects to the runner's own Realtime API.
pub(super) fn from_browser(
    server: &mut Server,
    door: &crate::serve::Door,
    stopped: &AtomicBool,
) -> Result<()> {
    while let Some(guest) = door.wait(stopped, || server.check())? {
        let mut session = match server.session(false, stopped) {
            Ok(session) => session,
            Err(error) if error.is::<crate::Cancelled>() => return Err(error),
            Err(error) => {
                // Turning this page away frees the seat; a runner that died is reported next.
                eprintln!("Could not start a conversation for the browser: {error:#}");
                continue;
            }
        };
        session.ends_on_failure = true;
        let (mut browser, captured) = guest.start();
        let result = live::converse(
            live::Model::Modular(server, &mut session),
            &mut browser,
            &captured,
            stopped,
            false,
            None,
            Some(door),
        );
        if let Err(error) = &result
            && error.is::<ReplyFailed>()
        {
            // If the runner exits after all, waiting for the next visitor notices.
            eprintln!("Could not continue the conversation with the browser: {error:#}");
            continue;
        }
        if !browser.left() {
            if result.is_err() {
                server.await_exit(stopped);
            }
            return result;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::ErrorKind;
    use std::sync::{Arc, atomic::Ordering};
    use tungstenite::{Message, WebSocket};

    #[test]
    fn transcription_probe_accepts_only_authenticated_media_refusal() {
        for (status, expected) in [
            ("HTTP/1.1 415 Unsupported Media Type\r\n", true),
            ("HTTP/1.0 415 Unsupported Media Type\r\n", true),
            ("HTTP/1.1 403 Forbidden\r\n", false),
            ("HTTP/1.1 4150 Wrong\r\n", false),
            ("HTTP/2 415 Wrong\r\n", false),
        ] {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let address = listener.local_addr().unwrap();
            let peer = thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    let mut byte = [0];
                    stream.read_exact(&mut byte).unwrap();
                    request.push(byte[0]);
                }
                assert_eq!(
                    request,
                    b"POST /v1/audio/transcriptions HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nContent-Type: application/octet-stream\r\nConnection: close\r\nBoubou-Runner-Key: test-key\r\n\r\n"
                );
                stream.write_all(status.as_bytes()).unwrap();
            });
            let stream = TcpStream::connect(address).unwrap();
            assert_eq!(
                private_ready(
                    stream,
                    "test-key",
                    Instant::now() + Duration::from_secs(1),
                    PrivateApi::Transcription
                ),
                expected
            );
            peer.join().unwrap();
        }
    }

    #[test]
    fn speech_probe_checks_path_key_and_refuses_wrong_status() {
        for (status, expected) in [
            ("HTTP/1.1 415 Unsupported Media Type\r\n", true),
            ("HTTP/1.1 403 Forbidden\r\n", false),
            ("HTTP/1.1 404 Not Found\r\n", false),
        ] {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let address = listener.local_addr().unwrap();
            let peer = thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    let mut byte = [0];
                    stream.read_exact(&mut byte).unwrap();
                    request.push(byte[0]);
                }
                assert_eq!(
                    request,
                    b"POST /v1/audio/speech HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nContent-Type: application/octet-stream\r\nConnection: close\r\nBoubou-Runner-Key: test-key\r\n\r\n"
                );
                stream.write_all(status.as_bytes()).unwrap();
            });
            let stream = TcpStream::connect(address).unwrap();
            assert_eq!(
                private_ready(
                    stream,
                    "test-key",
                    Instant::now() + Duration::from_secs(1),
                    PrivateApi::Speech
                ),
                expected
            );
            peer.join().unwrap();
        }
    }

    #[test]
    fn speech_start_uses_inherited_channel_without_address_arguments() {
        let mut command = Server::command("python3");
        command.args([
            "-I",
            "-B",
            "-c",
            r#"
import os, socket, sys, time
assert len(sys.argv) == 1
with os.fdopen(int(os.environ.pop("BOUBOU_RUNNER_FD")), "rb") as pipe:
    key = pipe.read()
listener = socket.socket(fileno=int(os.environ.pop("BOUBOU_RUNNER_SOCKET")))
listener.listen()
while True:
    with listener.accept()[0] as peer:
        request = b""
        while not request.endswith(b"\r\n\r\n") and (part := peer.recv(1024)):
            request += part
        assert request.startswith(b"POST /v1/audio/speech HTTP/1.1\r\n")
        assert b"Boubou-Runner-Key: " + key + b"\r\n" in request
        peer.sendall(b"HTTP/1.1 415 Unsupported Media Type\r\n\r\n")
"#,
        ]);
        let server =
            Server::start_speech(command, Duration::from_secs(5), &AtomicBool::new(false)).unwrap();
        drop(server);
    }

    #[test]
    fn transcription_probe_limits_stalled_and_trickled_status_lines() {
        for trickle in [false, true] {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let address = listener.local_addr().unwrap();
            let peer = thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                if trickle {
                    for byte in b"HTTP/1.1 415 Unsupported Media Type\r\n" {
                        if stream.write_all(&[*byte]).is_err() {
                            break;
                        }
                        thread::sleep(Duration::from_millis(30));
                    }
                } else {
                    thread::sleep(Duration::from_millis(300));
                }
            });
            let stream = TcpStream::connect(address).unwrap();
            let began = Instant::now();
            assert!(!private_ready(
                stream,
                "test-key",
                began + Duration::from_millis(120),
                PrivateApi::Transcription,
            ));
            assert!(began.elapsed() < Duration::from_millis(600));
            peer.join().unwrap();
        }
    }

    #[test]
    fn transcription_start_uses_inherited_channel_without_address_arguments() {
        let mut command = Server::command("python3");
        command.args([
            "-I",
            "-B",
            "-c",
            r#"
import os, socket, sys, time
assert len(sys.argv) == 1
with os.fdopen(int(os.environ.pop("BOUBOU_RUNNER_FD")), "rb") as pipe:
    key = pipe.read()
listener = socket.socket(fileno=int(os.environ.pop("BOUBOU_RUNNER_SOCKET")))
listener.listen()
while True:
    with listener.accept()[0] as peer:
        request = b""
        while not request.endswith(b"\r\n\r\n") and (part := peer.recv(1024)):
            request += part
        assert b"Boubou-Runner-Key: " + key + b"\r\n" in request
        peer.sendall(b"HTTP/1.1 415 Unsupported Media Type\r\n\r\n")
"#,
        ]);
        let server =
            Server::start_transcription(command, Duration::from_secs(5), &AtomicBool::new(false))
                .unwrap();
        drop(server);
    }

    #[test]
    fn transcription_start_rejects_tcp_and_wrong_status_until_deadline() {
        let mut command = Server::command("python3");
        command.args([
            "-I",
            "-B",
            "-c",
            r#"
import os, socket
os.close(int(os.environ.pop("BOUBOU_RUNNER_FD")))
listener = socket.socket(fileno=int(os.environ.pop("BOUBOU_RUNNER_SOCKET")))
listener.listen()
while True:
    with listener.accept()[0] as peer:
        request = b""
        while not request.endswith(b"\r\n\r\n"):
            part = peer.recv(256)
            if not part:
                break
            request += part
        peer.sendall(b"HTTP/1.1 403 Forbidden\r\n\r\n")
"#,
        ]);
        let began = Instant::now();
        let error = Server::start_transcription(
            command,
            Duration::from_millis(600),
            &AtomicBool::new(false),
        )
        .err()
        .expect("wrong status must not be ready");
        assert!(error.to_string().contains("did not become ready"));
        assert!(!error.to_string().contains("HTTP/"));
        assert!(began.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn transcription_start_honors_cancellation_while_probe_stalls() {
        let stopped = Arc::new(AtomicBool::new(false));
        let signal = stopped.clone();
        let cancel = thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            signal.store(true, Ordering::SeqCst);
        });
        let mut command = Server::command("python3");
        command.args([
            "-I",
            "-B",
            "-c",
            r#"
import os, socket, time
os.close(int(os.environ.pop("BOUBOU_RUNNER_FD")))
listener = socket.socket(fileno=int(os.environ.pop("BOUBOU_RUNNER_SOCKET")))
listener.listen()
with listener.accept()[0]:
    time.sleep(10)
"#,
        ]);
        let began = Instant::now();
        let error = Server::start_transcription(command, Duration::from_secs(5), &stopped)
            .err()
            .expect("cancelled startup must fail");
        cancel.join().unwrap();
        assert!(error.is::<crate::Cancelled>());
        assert!(began.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn opening_a_game_session_drains_more_than_one_microphone_queue() {
        let (tx, rx) = std::sync::mpsc::sync_channel(0);
        let result = handoff(&rx, || {
            for _ in 0..=crate::audio::CAPTURE_QUEUE {
                tx.send(CaptureFrame::Discontinuity).unwrap();
            }
            Ok("linked")
        });
        assert_eq!(result.unwrap(), "linked");
        assert!(rx.try_recv().is_err());
        let error = handoff(&rx, || -> Result<()> { bail!("runner unavailable") });
        assert_eq!(error.unwrap_err().to_string(), "runner unavailable");
    }

    #[test]
    fn a_device_error_during_handoff_is_not_discarded_as_stale_speech() {
        let (tx, rx) = std::sync::mpsc::sync_channel(0);
        let result = handoff(&rx, || {
            tx.send(CaptureFrame::Error("unplugged".into())).unwrap();
            Ok(())
        });
        assert_eq!(result.unwrap_err().to_string(), "unplugged");
    }

    #[test]
    fn failed_runner_does_not_leave_its_native_child_running() {
        let mut child = Command::new("sh")
            .args(["-c", "sleep 60 & echo $!; exit 7"])
            .process_group(0)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        let mut pipe = BufReader::new(child.stdout.take().unwrap());
        pipe.read_line(&mut line).unwrap();
        let descendant: libc::pid_t = line.trim().parse().unwrap();
        assert_eq!(child.wait().unwrap().code(), Some(7));
        drop(Server {
            address: (Ipv4Addr::LOCALHOST, 0).into(),
            channel: None,
            child,
            output: Arc::default(),
            readers: Vec::new(),
            stopped: false,
            stuck: Arc::default(),
        });
        // EOF proves the descendant stopped running even under a PID 1 that never reaps it.
        let (send, receive) = std::sync::mpsc::channel();
        let reader = thread::spawn(move || {
            send.send(pipe.read(&mut [0])).unwrap();
        });
        let result = receive.recv_timeout(Duration::from_secs(3));
        if result.is_err() {
            unsafe { libc::kill(descendant, libc::SIGKILL) };
        }
        assert_eq!(result.unwrap().unwrap(), 0);
        reader.join().unwrap();
    }

    #[test]
    fn stopping_a_runner_confirms_that_every_process_is_gone() {
        let mut command = Server::command("python3");
        // Takes a second to stop, and leaves a process that ignores SIGTERM.
        command.args([
            "-I",
            "-B",
            "-c",
            r#"
import os, signal, socket, subprocess, sys, time
os.close(int(os.environ.pop("BOUBOU_RUNNER_FD")))
listener = socket.socket(fileno=int(os.environ.pop("BOUBOU_RUNNER_SOCKET")))
left = "import signal, time; signal.signal(signal.SIGTERM, signal.SIG_IGN); print(flush=True); time.sleep(60)"
child = subprocess.Popen([sys.executable, "-I", "-c", left], stdout=subprocess.PIPE)
child.stdout.readline()
def stop(*_):
    time.sleep(1)
    os._exit(0)
signal.signal(signal.SIGTERM, stop)
listener.listen()
while True:
    with listener.accept()[0] as peer:
        peer.recv(1024)
        peer.sendall(b"HTTP/1.1 415 Unsupported Media Type\r\n\r\n")
"#,
        ]);
        let mut server =
            Server::start_transcription(command, Duration::from_secs(5), &AtomicBool::new(false))
                .unwrap();
        let reservation = Arc::downgrade(&server.channel().unwrap().socket);
        let group = server.child.id() as libc::pid_t;
        assert!(!group_gone(group));
        let stopping = thread::spawn(move || {
            server.stop().unwrap();
            server
        });
        // The gateway knows at once, while the runner still has time to finish.
        let deadline = Instant::now() + Duration::from_millis(700);
        while reservation.strong_count() > 0 {
            assert!(Instant::now() < deadline, "still reserved");
            thread::sleep(Duration::from_millis(5));
        }
        assert!(!group_gone(group) && !stopping.is_finished());
        let server = stopping.join().unwrap();
        assert!(group_gone(group) && server.stopped);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_process_is_gone_only_when_its_last_thread_is() {
        // The main thread exits and leaves another one running.
        let mut child = Command::new("python3")
            .args([
                "-I",
                "-c",
                "import ctypes, sys, threading, time
threading.Thread(target=time.sleep, args=[60]).start()
print(flush=True)
ctypes.CDLL(None).pthread_exit(None)",
            ])
            .process_group(0)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let group = child.id() as libc::pid_t;
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut String::new())
            .unwrap();
        let state = || {
            let stat = std::fs::read_to_string(format!("/proc/{group}/stat")).unwrap();
            stat.rsplit_once(") ").unwrap().1[..1].to_owned()
        };
        let until = |done: &dyn Fn() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !done() {
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(5));
            }
        };
        until(&|| state() == "Z");
        assert!(!group_gone(group));
        // Finished, but nobody has collected it.
        unsafe { libc::kill(group, libc::SIGKILL) };
        until(&|| group_gone(group));
        assert_eq!(state(), "Z");
        child.wait().unwrap();
        assert!(group_gone(group));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_process_stays_gone_while_it_is_collected() {
        for _ in 0..50 {
            let mut child = Command::new("true").process_group(0).spawn().unwrap();
            let group = child.id() as libc::pid_t;
            let deadline = Instant::now() + Duration::from_secs(5);
            while !group_gone(group) {
                assert!(Instant::now() < deadline);
            }
            let collecting = thread::spawn(move || child.wait().unwrap());
            while !collecting.is_finished() {
                assert!(group_gone(group));
            }
            collecting.join().unwrap();
        }
    }

    #[test]
    fn runner_lifetime_follows_its_rust_parent() {
        const MODE: &str = "BOUBOU_TEST_RUNNER_LIFETIME";
        const OBSERVER: &str = "BOUBOU_TEST_RUNNER_OBSERVER";
        const TIMEOUT: Duration = Duration::from_secs(5);

        if let Ok(mode) = std::env::var(MODE) {
            let mut command = Server::command("python3");
            command.args([
                "-I",
                "-B",
                "-c",
                r#"
import os, runpy, signal, socket, subprocess, sys, time

entry, observer, mode, _, host, _, port = sys.argv[1:]
listener, key = runpy.run_path(entry)["private_channel"]()
assert listener.getsockname() == (host, int(port))
assert not listener.get_inheritable()
assert all(key.decode() not in value for value in [*sys.argv, *os.environ.values()])
assert "BOUBOU_RUNNER_FD" not in os.environ and "BOUBOU_RUNNER_SOCKET" not in os.environ
address, observer_port = observer.split(":")
observer = (address, int(observer_port))
assert sys.stdin.read() == ""  # The runner itself should still see /dev/null.
runner = socket.create_connection(observer)
def terminate(*_):
    runner.sendall(b"term")
    if mode != "dropping":
        sys.exit(0)

signal.signal(signal.SIGTERM, terminate)
runner.sendall(f"{os.getpid()}\n".encode())
with socket.create_connection(observer) as descendant:
    fd = descendant.fileno()
    subprocess.Popen([sys.executable, "-c", """
import os, signal, sys, time
signal.signal(signal.SIGTERM, signal.SIG_IGN)
os.write(int(sys.argv[1]), b"child")
time.sleep(20)
""", str(fd)], pass_fds=(fd,))
if mode != "loading":
    listener.listen()
time.sleep(20)
"#,
                concat!(env!("CARGO_MANIFEST_DIR"), "/packaging/qwen/voice.py"),
                &std::env::var(OBSERVER).unwrap(),
                &mode,
            ]);
            let channel = Channel::new(&mut command).unwrap();
            let (_server, _probe) = Server::spawn(
                command,
                Some(channel),
                LaunchMode::PositionalAddress,
                TIMEOUT * 2,
                &AtomicBool::new(false),
            )
            .unwrap();
            let _ready = TcpStream::connect(std::env::var(OBSERVER).unwrap()).unwrap();
            // Release the parent explicitly when testing orderly shutdown or interruption of it.
            std::io::stdin().read_exact(&mut [0]).unwrap();
            return;
        }

        struct Parent {
            child: Child,
            group: Option<libc::pid_t>,
        }
        impl Drop for Parent {
            fn drop(&mut self) {
                let _ = self.child.kill();
                let _ = self.child.wait();
                if let Some(group) = self.group {
                    unsafe { libc::kill(group, libc::SIGKILL) };
                }
            }
        }

        for mode in ["loading", "ready", "orderly", "dropping"] {
            let observer = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            observer.set_nonblocking(true).unwrap();
            let mut parent = Parent {
                child: Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "modular::chat::tests::runner_lifetime_follows_its_rust_parent",
                    ])
                    .env(MODE, mode)
                    .env(OBSERVER, observer.local_addr().unwrap().to_string())
                    .stdin(Stdio::piped())
                    .stdout(Stdio::null())
                    .spawn()
                    .unwrap(),
                group: None,
            };
            let accept = || {
                let deadline = Instant::now() + TIMEOUT;
                loop {
                    match observer.accept() {
                        Ok((socket, _)) => {
                            socket.set_nonblocking(false).unwrap();
                            socket.set_read_timeout(Some(TIMEOUT)).unwrap();
                            return socket;
                        }
                        Err(error)
                            if error.kind() == ErrorKind::WouldBlock
                                && Instant::now() < deadline =>
                        {
                            thread::sleep(Duration::from_millis(10));
                        }
                        Err(error) => panic!("{mode}: no connection from runner fixture: {error}"),
                    }
                }
            };
            let mut runner = BufReader::new(accept());
            let mut pid = String::new();
            runner.read_line(&mut pid).unwrap();
            parent.group = Some(-pid.trim().parse::<libc::pid_t>().unwrap());
            let mut descendant = accept();
            let mut marker = [0; 5];
            descendant.read_exact(&mut marker).unwrap();
            assert_eq!(&marker, b"child");
            if mode != "loading" {
                let _ready = accept();
            }
            if matches!(mode, "orderly" | "dropping") {
                use std::io::Write;
                let stdin = parent.child.stdin.as_mut().unwrap();
                stdin.write_all(b"x").unwrap();
                let mut marker = [0; 4];
                runner.read_exact(&mut marker).unwrap();
                assert_eq!(&marker, b"term");
            }
            if mode != "orderly" {
                parent.child.kill().unwrap();
            }
            assert_eq!(runner.read(&mut [0]).unwrap(), 0, "{mode}: Python survived");
            assert_eq!(
                descendant.read(&mut [0]).unwrap(),
                0,
                "{mode}: child survived"
            );
            let status = parent.child.wait().unwrap();
            parent.group = None;
            if mode == "orderly" {
                assert!(status.success(), "{status}");
            } else {
                use std::os::unix::process::ExitStatusExt;
                assert_eq!(status.signal(), Some(libc::SIGKILL));
            }
        }
    }

    pub(super) fn send(socket: &mut WebSocket<TcpStream>, value: Value) {
        socket
            .send(Message::Text(value.to_string().into()))
            .unwrap();
    }

    pub(super) fn receive(socket: &mut WebSocket<TcpStream>) -> Value {
        serde_json::from_str(socket.read().unwrap().to_text().unwrap()).unwrap()
    }

    pub(super) fn audio(id: &str, samples: &[i16]) -> Value {
        let bytes: Vec<u8> = samples.iter().copied().flat_map(i16::to_le_bytes).collect();
        json!({"type":"response.output_audio.delta","response_id":id,"delta":STANDARD.encode(bytes)})
    }

    pub(super) fn heard(text: &str) -> Value {
        json!({"type":"conversation.item.input_audio_transcription.completed","transcript":text})
    }

    #[allow(clippy::result_large_err)] // tungstenite fixes the callback's error type.
    fn accept(listener: &TcpListener) -> WebSocket<TcpStream> {
        let (stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        tungstenite::accept_hdr(
            stream,
            |request: &tungstenite::handshake::server::Request, reply| {
                let keys = request.headers().get_all("boubou-runner-key");
                assert!(keys.iter().eq(["private-test-key"]));
                assert_eq!(request.uri(), "/v1/realtime");
                Ok(reply)
            },
        )
        .unwrap()
    }

    /// Completes session setup as the runner does, and returns the turn detection asked for.
    fn set_up(socket: &mut WebSocket<TcpStream>) -> Value {
        send(
            socket,
            json!({"type":"session.created","event_id":"created","session":{"id":"session-1","type":"realtime"}}),
        );
        let update = receive(socket);
        let audio = &update["session"]["audio"];
        assert_eq!(audio["input"]["turn_detection"]["type"], "server_vad");
        assert_eq!(audio["input"]["turn_detection"]["interrupt_response"], true);
        send(
            socket,
            json!({"type":"session.updated","event_id":"updated","session":{"id":"session-1","type":"realtime","audio":audio}}),
        );
        audio["input"]["turn_detection"].clone()
    }

    /// Accepts one client, completes session setup, then runs `script`.
    pub(super) fn session(
        script: impl FnOnce(&mut WebSocket<TcpStream>) + Send + 'static,
    ) -> (Session, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let mut socket = accept(&listener);
            // Open-mic turns end at the runner's own pauses.
            assert!(set_up(&mut socket).get("silence_duration_ms").is_none());
            script(&mut socket);
        });
        let stream = TcpStream::connect(address).unwrap();
        let session = Session::connect(
            stream,
            address,
            "private-test-key",
            false,
            &AtomicBool::new(false),
        )
        .unwrap();
        (session, server)
    }

    fn next(session: &mut Session) -> Output {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(event) = session.poll().unwrap() {
                return event;
            }
            assert!(Instant::now() < deadline, "No event arrived");
        }
    }

    #[test]
    fn local_gate_streams_preroll_then_silence_after_thirty_seconds_of_speech() {
        use crate::voice::{MAX_TURN_SAMPLES, Voice};
        let (mut session, server) = session(|socket| {
            // Four held onset frames, the complete turn, then six frames of continuing noise.
            let mut heard = Vec::new();
            for _ in 0..(MAX_TURN_SAMPLES + 10 * FRAME) / APPEND_SAMPLES {
                let append = receive(socket);
                let bytes = STANDARD.decode(append["audio"].as_str().unwrap()).unwrap();
                heard.extend(
                    bytes
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .copied()
                        .map(i16::from_le_bytes),
                );
            }
            assert_eq!(heard.len(), MAX_TURN_SAMPLES + 10 * FRAME);
            assert!(heard[..4 * FRAME].iter().all(|&s| s == 0));
            assert!(
                heard[4 * FRAME..4 * FRAME + MAX_TURN_SAMPLES]
                    .iter()
                    .all(|&s| s == 9)
            );
            assert!(
                heard[4 * FRAME + MAX_TURN_SAMPLES..]
                    .iter()
                    .all(|&s| s == 0)
            );
        });
        let mut voice = Voice::new();
        for _ in 0..MAX_TURN_SAMPLES / FRAME + 6 {
            session
                .capture(voice.push(vec![9; FRAME], true).unwrap())
                .unwrap();
        }
        server.join().unwrap();
    }

    #[test]
    fn a_route_boundary_flushes_the_old_microphone_before_the_new_one() {
        let (mut session, server) = session(|socket| {
            let pcm = |socket: &mut WebSocket<TcpStream>| {
                let event = receive(socket);
                assert_eq!(event["type"], "input_audio_buffer.append");
                STANDARD.decode(event["audio"].as_str().unwrap()).unwrap()
            };
            assert_eq!(pcm(socket), [1, 0, 2, 0]);
            for _ in 0..2 {
                assert_eq!(receive(socket)["type"], "boubou.input_audio_boundary");
            }
            assert_eq!(pcm(socket), [3, 0].repeat(APPEND_SAMPLES));
        });
        session.capture(Some(Segment::End(vec![1, 2]))).unwrap();
        session.end_input().unwrap();
        session.end_input().unwrap();
        session.send(&[3; APPEND_SAMPLES]).unwrap();
        server.join().unwrap();
    }

    #[test]
    fn push_to_talk_sends_silence_until_the_key_is_held_and_ends_the_turn_on_release() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let runner = thread::spawn(move || {
            let mut socket = accept(&listener);
            // No pause can end a held turn, which lasts at most 30 s.
            assert_eq!(set_up(&mut socket)["silence_duration_ms"], 30_000);
            let next = |socket: &mut WebSocket<TcpStream>| {
                let event = receive(socket);
                let pcm = event["audio"]
                    .as_str()
                    .map(|audio| STANDARD.decode(audio).unwrap());
                (event["type"].as_str().unwrap().to_owned(), pcm)
            };
            let append = |pcm: Vec<u8>| ("input_audio_buffer.append".to_owned(), Some(pcm));
            let boundary = ("boubou.input_audio_boundary".to_owned(), None);
            assert_eq!(next(&mut socket), append(vec![0; 2 * APPEND_SAMPLES]));
            // The reply to an earlier turn, created after key-down.
            send(
                &mut socket,
                json!({"type":"response.created","response":{"id":"r1"}}),
            );
            send(&mut socket, audio("r1", &[1]));
            assert_eq!(next(&mut socket), ("response.cancel".to_owned(), None));
            assert_eq!(next(&mut socket), append([7, 0].repeat(FRAME)));
            assert_eq!(next(&mut socket), boundary, "Release ends the turn");
            assert_eq!(next(&mut socket), boundary, "Pausing ends a held turn too");
        });
        let stream = TcpStream::connect(address).unwrap();
        let mut session = Session::connect(
            stream,
            address,
            "private-test-key",
            true,
            &AtomicBool::new(false),
        )
        .unwrap();
        for _ in 0..APPEND_SAMPLES / FRAME {
            session.capture(None).unwrap();
        }
        session.capture(Some(Segment::Start(Vec::new()))).unwrap();
        for _ in 0..20 {
            assert!(session.poll().unwrap().is_none(), "Never heard");
        }
        session
            .capture(Some(Segment::Continue(vec![7; FRAME])))
            .unwrap();
        session.capture(Some(Segment::End(Vec::new()))).unwrap();
        session.pause().unwrap();
        runner.join().unwrap();
    }

    #[test]
    fn a_failed_reply_is_shown_and_closing_the_terminal_ends_the_conversation() {
        use std::os::unix::net::UnixStream;
        crate::tests::hang_up(
            "modular::chat::tests::a_failed_reply_is_shown_and_closing_the_terminal_ends_the_conversation",
            "The reply failed. Modular runtime: \"No voice.\"",
            || {
                let (mut session, runner) = session(|socket| {
                    send(socket, created("r1"));
                    send(socket, no_voice());
                    send(socket, done("r1", "failed"));
                    let _ = socket.read();
                });
                let mut server = Server {
                    address: session.connection.peer_addr()?,
                    channel: None,
                    child: Command::new("sleep").arg("15").process_group(0).spawn()?,
                    output: Arc::default(),
                    readers: Vec::new(),
                    stopped: false,
                    stuck: Arc::default(),
                };
                let (wire, _page) = UnixStream::pair()?;
                wire.set_read_timeout(Some(Duration::from_millis(10)))?;
                let socket =
                    WebSocket::from_raw_socket(wire, tungstenite::protocol::Role::Server, None);
                let (mut audio, captured) = crate::audio::Remote::start(socket, ());
                let result = live::converse(
                    live::Model::Modular(&mut server, &mut session),
                    &mut audio,
                    &captured,
                    &AtomicBool::new(false),
                    false,
                    None,
                    None,
                );
                drop(session);
                runner.join().unwrap();
                result
            },
        );
    }

    #[test]
    fn a_new_conversation_waits_for_the_runner_to_let_go_of_the_last_one() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let socket = listener.try_clone().unwrap().into();
        let runner = thread::spawn(move || {
            for busy in [true, true, false] {
                let mut socket = accept(&listener);
                if busy {
                    let slots = json!({"message":"All 1 session slots are in use."});
                    send(&mut socket, json!({"type":"error","error":slots}));
                } else {
                    set_up(&mut socket);
                }
            }
        });
        let child = Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        let mut server = Server {
            address,
            channel: Some(Channel {
                socket: Arc::new(socket),
                key: "private-test-key".into(),
            }),
            child,
            output: Arc::default(),
            readers: Vec::new(),
            stopped: false,
            stuck: Arc::default(),
        };
        server.session(false, &AtomicBool::new(false)).unwrap();
        runner.join().unwrap();
    }

    #[test]
    fn microphone_audio_is_streamed_in_100_ms_appends_and_replies_decoded() {
        let (mut session, server) = session(|socket| {
            let append = receive(socket);
            assert_eq!(append["type"], "input_audio_buffer.append");
            let bytes = STANDARD.decode(append["audio"].as_str().unwrap()).unwrap();
            assert_eq!(bytes.len(), APPEND_SAMPLES * 2);
            assert_eq!(&bytes[..4], &[5, 0, 5, 0]);
            for event in [
                heard(" What is two plus two? "),
                json!({"type":"response.created","response":{"id":"r1"}}),
                json!({"type":"response.output_audio_transcript.delta","response_id":"r1","delta":"Four."}),
                audio("r1", &[1, -2]),
                json!({"type":"response.done","response":{"id":"r1","status":"completed"}}),
            ] {
                send(socket, event);
            }
        });
        for _ in 0..4 {
            session.send(&[5; FRAME]).unwrap();
        }
        session.send(&[5; FRAME + 10]).unwrap();
        assert_eq!(session.outgoing.len(), 10);
        assert_eq!(
            next(&mut session),
            Output::Heard("What is two plus two?".into())
        );
        assert_eq!(next(&mut session), Output::Text("Four.".into()));
        assert_eq!(next(&mut session), Output::Audio(vec![1, -2]));
        assert_eq!(next(&mut session), Output::Done);
        assert!(
            !session.interrupt(false).unwrap(),
            "A finished reply cannot be cancelled"
        );
        server.join().unwrap();
    }

    #[test]
    fn interrupted_reply_is_cancelled_and_its_late_output_discarded() {
        let (mut session, server) = session(|socket| {
            send(
                socket,
                json!({"type":"response.created","response":{"id":"r1"}}),
            );
            send(socket, audio("r1", &[1]));
            assert_eq!(receive(socket)["type"], "response.cancel");
            for event in [
                audio("r1", &[2]),
                json!({"type":"response.output_audio_transcript.delta","response_id":"r1","delta":"late"}),
                json!({"type":"response.done","response":{"id":"r1","status":"cancelled"}}),
                json!({"type":"response.created","response":{"id":"r2"}}),
                audio("r2", &[3]),
            ] {
                send(socket, event);
            }
        });
        assert_eq!(next(&mut session), Output::Audio(vec![1]));
        assert!(session.interrupt(false).unwrap());
        assert!(
            !session.interrupt(false).unwrap(),
            "Cancel is sent once per reply"
        );
        assert_eq!(next(&mut session), Output::Audio(vec![3]));
        server.join().unwrap();
    }

    #[test]
    fn a_stop_tells_the_runner_what_was_heard_after_any_cancel() {
        use crate::{audio::Device, gaps::Stats, live::Intent, talk::Panel};
        use std::sync::atomic::AtomicUsize;

        /// Plays the first 100 ms and no more. The runner and the controls see how far it is.
        struct Slow {
            queued: usize,
            got: Arc<AtomicUsize>,
        }
        impl Device for Slow {
            fn enqueue(&mut self, pcm: &[i16]) -> Result<()> {
                self.queued += pcm.len();
                self.got.fetch_max(1, Ordering::SeqCst);
                Ok(())
            }
            fn finish(&mut self) -> Result<()> {
                self.got.store(2, Ordering::SeqCst);
                Ok(())
            }
            fn clear(&mut self) -> Result<usize> {
                let unplayed = self.pending_samples();
                self.queued = 0;
                Ok(unplayed)
            }
            fn pending_samples(&self) -> usize {
                self.queued.saturating_sub(2_400)
            }
            fn take_stats(&mut self) -> Option<Stats> {
                None
            }
            fn check_error(&self) -> Result<()> {
                Ok(())
            }
        }
        /// Gives one intent once the device got the speech, or its end.
        struct Once(Option<Intent>, usize, Arc<AtomicUsize>);
        impl live::Controls for Once {
            fn next(&mut self, _: &mut Panel) -> Result<Option<Intent>> {
                Ok(self.0.take_if(|_| self.2.load(Ordering::SeqCst) >= self.1))
            }
        }

        let mut server = Server {
            address: (Ipv4Addr::LOCALHOST, 0).into(),
            channel: None,
            child: Command::new("sleep")
                .arg("60")
                .process_group(0)
                .spawn()
                .unwrap(),
            output: Arc::default(),
            readers: Vec::new(),
            stopped: false,
            stuck: Arc::default(),
        };
        // Esc, Enter to talk, and speech that the runner heard itself.
        for intent in [Some(Intent::Pause), Some(Intent::Talk), None] {
            for done in [false, true] {
                let got = Arc::new(AtomicUsize::new(0));
                let stopped = Arc::new(AtomicBool::new(false));
                let (seen, stop, wait) = (got.clone(), stopped.clone(), 1 + usize::from(done));
                let (mut session, runner) = session(move |socket| {
                    let mut speech = audio("r1", &[1; 4_800]);
                    speech["item_id"] = json!("said");
                    send(
                        socket,
                        json!({"type":"response.created","response":{"id":"r1"}}),
                    );
                    send(socket, speech);
                    if done {
                        send(
                            socket,
                            json!({"type":"response.done","response":{"id":"r1","status":"completed"}}),
                        );
                    }
                    if intent.is_none() {
                        while seen.load(Ordering::SeqCst) < wait {
                            thread::sleep(Duration::from_millis(1));
                        }
                        send(socket, json!({"type":"input_audio_buffer.speech_started"}));
                    }
                    let mut events = Vec::new();
                    while events.last() != Some(&json!("conversation.item.truncate")) {
                        let event = receive(socket);
                        if event["type"] == "conversation.item.truncate" {
                            assert_eq!(event["item_id"], "said");
                            assert_eq!(event["audio_end_ms"], 100);
                        } else {
                            // Speech can also mean that the user goes on after a pause.
                            let stopped = intent == Some(Intent::Pause);
                            assert_eq!(event["event_id"] == "boubou-stopped", stopped);
                        }
                        events.push(event["type"].clone());
                    }
                    stop.store(true, Ordering::SeqCst);
                    // The runner cancels a reply itself when it hears speech.
                    let expected: &[&str] = if done || intent.is_none() {
                        &["conversation.item.truncate"]
                    } else {
                        &["response.cancel", "conversation.item.truncate"]
                    };
                    assert_eq!(events, expected, "{intent:?} {done}");
                    while socket.read().is_ok() {}
                });
                let (_frames, captured) = std::sync::mpsc::channel();
                live::drive(
                    live::Model::Modular(&mut server, &mut session),
                    &mut Slow {
                        queued: 0,
                        got: got.clone(),
                    },
                    &captured,
                    &stopped,
                    intent == Some(Intent::Talk),
                    None,
                    &mut Once(intent, wait, got),
                )
                .unwrap();
                drop(session);
                runner.join().unwrap();
            }
        }
    }

    #[test]
    fn a_refused_position_does_not_end_the_conversation() {
        let (mut session, server) = session(|socket| {
            let refused = json!({"message":"No such item.","event_id":HEARD});
            send(socket, json!({"type":"error","error":refused}));
            send(socket, heard("Go on."));
        });
        assert_eq!(next(&mut session), Output::Heard("Go on.".into()));
        server.join().unwrap();
    }

    #[test]
    fn removed_old_turns_do_not_end_the_conversation() {
        let (mut session, server) = session(|socket| {
            send(socket, heard("Go on."));
            for id in ["old-question", "old-answer"] {
                let removed = json!({"type":"conversation.item.deleted","item_id":id});
                send(socket, removed);
            }
            send(socket, created("r1"));
            send(socket, audio("r1", &[1]));
            send(socket, done("r1", "completed"));
        });
        assert_eq!(next(&mut session), Output::Heard("Go on.".into()));
        assert_eq!(next(&mut session), Output::Audio(vec![1]));
        assert_eq!(next(&mut session), Output::Done);
        server.join().unwrap();
    }

    #[test]
    fn server_detected_speech_silences_the_active_reply() {
        let (mut session, server) = session(|socket| {
            for event in [
                json!({"type":"response.created","response":{"id":"r1"}}),
                json!({"type":"input_audio_buffer.speech_started"}),
                audio("r1", &[1]),
                json!({"type":"response.done","response":{"id":"r1","status":"cancelled"}}),
                heard("Stop."),
            ] {
                send(socket, event);
            }
        });
        assert_eq!(next(&mut session), Output::SpeechStarted);
        assert_eq!(next(&mut session), Output::Heard("Stop.".into()));
        server.join().unwrap();
    }

    #[test]
    fn errors_that_the_next_reply_would_meet_too_end_the_session() {
        for (event, message, reported) in [
            (
                json!({"type":"error","error":{"message":"bad event"}}),
                "bad event",
                true,
            ),
            // Not a report but a broken protocol, so a service does not go on with this runner.
            (
                json!({"type":"response.done","response":{"id":"r1","status":"odd"}}),
                "status: odd",
                false,
            ),
            (
                json!({"type":"response.output_audio.delta","response_id":"r1","delta":"AA=="}),
                "incomplete PCM16",
                false,
            ),
        ] {
            let (mut session, server) = session(move |socket| send(socket, event));
            let deadline = Instant::now() + Duration::from_secs(3);
            let error = loop {
                match session.poll() {
                    Err(error) => break error,
                    Ok(_) => assert!(Instant::now() < deadline, "No error surfaced"),
                }
            };
            assert!(format!("{error:#}").contains(message), "{error:#}");
            assert_eq!(error.is::<ReplyFailed>(), reported, "{error:#}");
            server.join().unwrap();
        }
    }

    fn created(id: &str) -> Value {
        json!({"type":"response.created","response":{"id":id}})
    }

    fn done(id: &str, status: &str) -> Value {
        json!({"type":"response.done","response":{"id":id,"status":status}})
    }

    fn no_voice() -> Value {
        json!({"type":"error","error":{"type":"response_failed","message":"No voice."}})
    }

    #[test]
    fn a_failed_reply_is_told_once_and_the_next_one_works() {
        let told = "Modular runtime: \"No voice.\"";
        let long =
            "That did not fit. Say it in fewer words. If that does not help, start Boubou again.";
        let ended = "The modular runtime could not answer (status: failed)";
        let mut too_long = no_voice();
        too_long["error"]["code"] = "input_too_long".into();
        for (failure, message) in [
            (vec![no_voice(), done("r1", "failed")], told),
            (vec![too_long, done("r1", "failed")], long),
            (vec![done("r1", "failed")], ended),
            // The end comes late, during the next reply.
            (vec![no_voice(), created("r2"), done("r1", "failed")], told),
        ] {
            let (mut session, server) = session(move |socket| {
                let next = !failure.contains(&created("r2"));
                send(socket, created("r1"));
                for event in failure {
                    send(socket, event);
                }
                if next {
                    send(socket, created("r2"));
                }
                send(socket, audio("r2", &[2]));
                send(socket, done("r2", "completed"));
                // Speech that starts after the failure cancels nothing.
                assert_eq!(receive(socket)["type"], "input_audio_buffer.append");
            });
            assert_eq!(next(&mut session), Output::Failed(message.into()));
            if message != ended {
                assert!(!session.interrupt(false).unwrap());
            }
            assert_eq!(next(&mut session), Output::Audio(vec![2]));
            assert_eq!(next(&mut session), Output::Done);
            session.send(&[5; APPEND_SAMPLES]).unwrap();
            server.join().unwrap();
        }
    }

    #[test]
    fn a_stopped_reply_that_then_fails_says_nothing() {
        let (mut session, server) = session(|socket| {
            send(socket, created("r1"));
            send(socket, audio("r1", &[1]));
            assert_eq!(receive(socket)["type"], "response.cancel");
            for event in [no_voice(), done("r1", "failed"), heard("Go on.")] {
                send(socket, event);
            }
        });
        assert_eq!(next(&mut session), Output::Audio(vec![1]));
        assert!(session.interrupt(false).unwrap());
        assert_eq!(next(&mut session), Output::Heard("Go on.".into()));
        server.join().unwrap();

        // The reply that failed before the stopped one ends only now.
        let (mut session, server) = self::session(|socket| {
            for event in [created("r1"), no_voice(), created("r2"), audio("r2", &[2])] {
                send(socket, event);
            }
            assert_eq!(receive(socket)["type"], "response.cancel");
            for event in [
                done("r1", "failed"),
                done("r2", "cancelled"),
                heard("Go on."),
            ] {
                send(socket, event);
            }
        });
        assert_eq!(
            next(&mut session),
            Output::Failed("Modular runtime: \"No voice.\"".into())
        );
        assert_eq!(next(&mut session), Output::Audio(vec![2]));
        assert!(session.interrupt(false).unwrap());
        assert_eq!(next(&mut session), Output::Heard("Go on.".into()));
        server.join().unwrap();
    }

    /// The first reply fails after some speech. The user talks again before the runner has ended it.
    #[test]
    fn a_held_or_automatic_turn_works_after_a_failed_reply() {
        use crate::{
            audio::{CapturedAudio, Device},
            gaps::Stats,
            live::Intent,
            talk::Panel,
        };
        use std::sync::atomic::AtomicUsize;

        /// Plays nothing. `state` counts what it was told: speech, a stop, speech, its end.
        struct Queue {
            samples: Vec<i16>,
            state: Arc<AtomicUsize>,
            dropped: usize,
        }
        impl Device for Queue {
            fn enqueue(&mut self, pcm: &[i16]) -> Result<()> {
                self.samples.extend(pcm);
                self.state.fetch_max(1, Ordering::SeqCst);
                Ok(())
            }
            fn finish(&mut self) -> Result<()> {
                assert_eq!(self.samples, [2; 4_800], "only the second reply");
                self.state.store(3, Ordering::SeqCst);
                Ok(())
            }
            fn clear(&mut self) -> Result<usize> {
                if self.state.load(Ordering::SeqCst) == 1 {
                    self.dropped = self.samples.len();
                    self.state.store(2, Ordering::SeqCst);
                }
                Ok(self.samples.drain(..).count())
            }
            fn pending_samples(&self) -> usize {
                self.samples.len()
            }
            fn take_stats(&mut self) -> Option<Stats> {
                None
            }
            fn check_error(&self) -> Result<()> {
                Ok(())
            }
        }
        /// Talks once at the start and once after the failure. The microphone always runs.
        struct User {
            manual: bool,
            state: Arc<AtomicUsize>,
            turns: usize,
            /// Frames since the turn began.
            frames: Option<usize>,
            microphone: std::sync::mpsc::Sender<CaptureFrame>,
        }
        impl live::Controls for User {
            fn next(&mut self, _: &mut Panel) -> Result<Option<Intent>> {
                const SPOKEN: usize = 10;
                if self.state.load(Ordering::SeqCst) == 2 * self.turns && self.turns < 2 {
                    self.turns += 1;
                    self.frames = Some(0);
                    return Ok(self.manual.then_some(Intent::Talk));
                }
                let speaks = self.frames.is_some_and(|frames| frames < SPOKEN);
                let frame = CapturedAudio {
                    samples: vec![if speaks { 9 } else { 0 }; FRAME],
                    captured_at: Instant::now(),
                    near_end_speech: speaks,
                    playback: None,
                };
                self.microphone.send(CaptureFrame::Samples(frame))?;
                if let Some(frames) = &mut self.frames {
                    *frames += 1;
                    if *frames == SPOKEN {
                        return Ok(self.manual.then_some(Intent::Talk));
                    }
                }
                Ok(None)
            }
        }
        /// Reads until the user speaks, and until the key is released if there is one.
        fn turn(socket: &mut WebSocket<TcpStream>, manual: bool, mut spoken: impl FnMut()) {
            let mut heard = false;
            loop {
                let event = receive(socket);
                if event["type"] == "boubou.input_audio_boundary" {
                    assert!(manual && heard);
                    return;
                }
                assert_eq!(event["type"], "input_audio_buffer.append");
                let pcm = STANDARD.decode(event["audio"].as_str().unwrap()).unwrap();
                if !heard && pcm.contains(&9) {
                    heard = true;
                    spoken();
                    if !manual {
                        return;
                    }
                }
            }
        }

        for manual in [true, false] {
            let state = Arc::new(AtomicUsize::new(0));
            let stopped = Arc::new(AtomicBool::new(false));
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let (seen, stop) = (state.clone(), stopped.clone());
            let runner = thread::spawn(move || {
                let until = |wanted| {
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while seen.load(Ordering::SeqCst) < wanted {
                        assert!(Instant::now() < deadline, "state {wanted}");
                        thread::sleep(Duration::from_millis(1));
                    }
                };
                let mut socket = accept(&listener);
                set_up(&mut socket);
                turn(&mut socket, manual, || {});
                send(&mut socket, created("r1"));
                send(&mut socket, audio("r1", &[1; 4_800]));
                until(1);
                send(&mut socket, no_voice());
                until(2);
                let mut peer = WebSocket::from_raw_socket(
                    socket.get_ref().try_clone().unwrap(),
                    tungstenite::protocol::Role::Server,
                    None,
                );
                turn(&mut socket, manual, || {
                    send(&mut peer, audio("r1", &[1; 4_800]));
                    send(&mut peer, done("r1", "failed"));
                });
                send(&mut socket, created("r2"));
                send(&mut socket, audio("r2", &[2; 4_800]));
                send(&mut socket, done("r2", "completed"));
                until(3);
                stop.store(true, Ordering::SeqCst);
                while socket.read().is_ok() {}
            });
            let mut session = Session::connect(
                TcpStream::connect(address).unwrap(),
                address,
                "private-test-key",
                manual,
                &AtomicBool::new(false),
            )
            .unwrap();
            let mut server = Server {
                address,
                channel: None,
                child: Command::new("sleep")
                    .arg("60")
                    .process_group(0)
                    .spawn()
                    .unwrap(),
                output: Arc::default(),
                readers: Vec::new(),
                stopped: false,
                stuck: Arc::default(),
            };
            let (microphone, captured) = std::sync::mpsc::channel();
            let mut device = Queue {
                samples: Vec::new(),
                state: state.clone(),
                dropped: 0,
            };
            let mut user = User {
                manual,
                state: state.clone(),
                turns: 0,
                frames: None,
                microphone,
            };
            live::drive(
                live::Model::Modular(&mut server, &mut session),
                &mut device,
                &captured,
                &stopped,
                manual,
                None,
                &mut user,
            )
            .unwrap();
            assert_eq!(device.dropped, 4_800, "{manual}");
            drop(session);
            runner.join().unwrap();
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_packaged_language_model_is_private_to_its_linux_runner() {
        let output = Command::new("python3")
            .args([
                "-I",
                "-B",
                concat!(env!("CARGO_MANIFEST_DIR"), "/packaging/qwen/test_cuda.py"),
                "Launch",
            ])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        assert!(
            !stderr.contains("PRIVATE"),
            "Model stderr reached the runner"
        );
    }

    #[test]
    fn public_voice_overrides_never_reach_realtime_dispatch() {
        let output = Command::new("python3")
            .args([
                "-I",
                "-B",
                "-c",
                r#"
import asyncio, runpy, sys
from unittest.mock import AsyncMock, Mock
guard = runpy.run_path(sys.argv[1])["keep_startup_voice"]

async def check(kind, field):
    dispatch, unit, transport = AsyncMock(), Mock(), AsyncMock()
    route = guard(dispatch)
    for value in ("Luna", {"id": "custom"}, "", False, [], {}):
        for body in ({"voice": value}, {"audio": {"output": {"voice": value}}}):
            await route(unit, "visit", {"type": kind, field: body}, transport)
            transport.send_events.assert_awaited_once()
            transport.reset_mock()
    dispatch.assert_not_awaited()

    # Name a malformed container, and leave unrelated settings to the normal parser.
    for body, param in (({"audio": "pcm"}, ".audio"), ({"audio": {"output": []}}, ".audio.output")):
        await route(unit, "visit", {"type": kind, field: body}, transport)
        (event,), = transport.send_events.await_args.args
        assert event.error.param == field + param, event.error.param
        transport.reset_mock()
    dispatch.assert_not_awaited()
    for body in (None, [],
                 {"voice": None, "audio": {"output": {"voice": None}}}, {"metadata": {"voice": "data"}}):
        raw = {"type": kind, field: body}
        await route(unit, "visit", raw, transport)
        dispatch.assert_awaited_once_with(unit, "visit", raw, transport, transport_kind="websocket")
        dispatch.reset_mock()
    transport.send_events.assert_not_awaited()

asyncio.run(check("session.update", "session"))
asyncio.run(check("response.create", "response"))
"#,
                concat!(env!("CARGO_MANIFEST_DIR"), "/packaging/qwen/voice.py"),
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn a_missing_or_invalid_private_channel_stops_before_model_loading() {
        let output = Command::new("python3")
            .args([
                "-I",
                "-B",
                "-c",
                r#"
import os, runpy, socket, sys
run = runpy.run_path(sys.argv[1])["run"]
for key in (None, 2**31, b"", b"a"*63, b"b"*65, b"x"*64, b"a"*64):
    with socket.socket() as listener:
        if isinstance(key, int):
            os.environ["BOUBOU_RUNNER_FD"] = str(key)
        elif key is not None:
            reader, writer = os.pipe()
            with os.fdopen(writer, "wb") as stream:
                stream.write(key)
            os.environ["BOUBOU_RUNNER_FD"] = str(reader)
            if key != b"a"*64:
                listener.bind(("127.0.0.1", 0))
                os.environ["BOUBOU_RUNNER_SOCKET"] = str(listener.detach())
        try:
            run("serve", "model", "unused", "missing")
        except RuntimeError as error:
            assert "private voice channel" in str(error)
        else:
            raise AssertionError("The runner started without its private channel")
"#,
                concat!(env!("CARGO_MANIFEST_DIR"), "/packaging/qwen/voice.py"),
            ])
            .env_remove("BOUBOU_RUNNER_FD")
            .env_remove("BOUBOU_RUNNER_SOCKET")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn the_startup_probe_uses_the_bound_port_and_a_new_key_each_launch() {
        if crate::test_support::passed_alone() {
            return;
        }
        let mut previous = String::new();
        for _ in 0..2 {
            let mut command = Server::command("python3");
            command.args([
                "-I",
                "-B",
                "-c",
                r#"
import runpy, socket, sys
from http.client import parse_headers
entry, _, host, _, port = sys.argv[1:]
listener, key = runpy.run_path(entry)["private_channel"]()
with socket.socket() as other:
    try:
        other.bind((host, int(port)))
    except OSError:
        pass
    else:
        raise AssertionError("Another process could take the port before startup")
listener.listen()
with listener.accept()[0] as probe, probe.makefile("rb") as request:
    assert request.readline() == b"GET /v1/realtime HTTP/1.1\r\n"
    assert parse_headers(request).get_all("Boubou-Runner-Key") == [key.decode()]
    probe.sendall(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
"#,
                concat!(env!("CARGO_MANIFEST_DIR"), "/packaging/qwen/voice.py"),
            ]);
            let channel = Channel::new(&mut command).unwrap();
            assert!(channel.key != previous);
            previous.clone_from(&channel.key);
            let stopped = AtomicBool::new(false);
            let (server, stream) = Server::spawn(
                command,
                Some(channel),
                LaunchMode::PositionalAddress,
                Duration::from_secs(10),
                &stopped,
            )
            .unwrap();
            let error = Session::connect(
                stream,
                server.address,
                &server.channel().unwrap().key,
                false,
                &stopped,
            )
            .err()
            .expect("The runner refused the probe");
            let error = format!("{error:#}");
            assert!(error.contains("403") && !error.contains(&previous));
        }
    }

    #[test]
    fn a_runner_that_stops_after_startup_keeps_the_conversation_private() {
        if crate::test_support::passed_alone() {
            return;
        }
        let mut command = Server::command("python3");
        command.args([
            "-I",
            "-B",
            "-c",
            r#"
import socket, sys
_, host, _, port = sys.argv[1:]
with socket.create_server((host, int(port))) as listener:
    with listener.accept()[0] as probe:
        probe.settimeout(5)
        probe.recv(1)
print("spoken reply")
print("heard speech", file=sys.stderr)
sys.exit(1)
"#,
        ]);
        let (mut server, probe) =
            Server::launch(command, Duration::from_secs(10), &AtomicBool::new(false)).unwrap();
        drop(probe);
        // Child::wait closes stdin. Keep the runner's lifetime pipe open until it exits.
        let _lifetime = server.child.stdin.take().unwrap();
        assert_eq!(server.child.wait().unwrap().code(), Some(1));
        let error = server.check().unwrap_err().to_string();
        assert!(error.contains("exit status: 1"));
        assert!(!error.contains("spoken reply") && !error.contains("heard speech"));
    }

    #[test]
    fn only_a_runner_that_was_ready_reports_a_stopped_model() {
        if crate::test_support::passed_alone() {
            return;
        }
        for ready in [true, false] {
            let mut command = Server::command("python3");
            command.args([
                "-I",
                "-B",
                "-c",
                r#"
import socket, sys
ready, _, host, _, port = sys.argv[1:]
print("loading", flush=True)
if ready == "true":
    with socket.create_server((host, int(port))) as listener:
        listener.accept()[0].recv(1)
sys.exit(71)
"#,
                &ready.to_string(),
            ]);
            let stopped = AtomicBool::new(false);
            let started = Server::launch(command, Duration::from_secs(10), &stopped);
            if ready {
                let (mut server, probe) = started.unwrap();
                drop(probe);
                server.await_exit(&stopped);
                let error = server.check().unwrap_err();
                assert_eq!(error.to_string(), "The local model stopped.");
            } else {
                let error = started.err().expect("a failed start").to_string();
                assert!(error.contains("exit status: 71") && error.contains("loading"));
            }
        }
    }

    #[test]
    fn startup_reports_a_runner_that_exits_before_it_is_ready() {
        let mut command = Server::command("python3");
        command.args([
            "-I",
            "-B",
            "-c",
            r#"
import os, sys
with os.fdopen(int(os.environ["BOUBOU_RUNNER_FD"])) as pipe:
    key = pipe.read()
assert len(key) == 64
print("loading", key, "你好 \x1b[1mbright\u009b text\rhere")
print("missing weights", key, "é", file=sys.stderr)
sys.exit(3)
"#,
        ]);
        let error = Server::start(
            command,
            Duration::from_secs(30),
            false,
            &AtomicBool::new(false),
        )
        .err()
        .expect("startup must fail");
        let message = format!("{error:#}");
        assert!(message.contains("exit status: 3"), "{message}");
        assert!(message.contains("Last runner output:\n"));
        assert!(message.contains("loading [redacted] 你好  [1mbright  text here"));
        assert!(message.contains("missing weights [redacted] é"));
        assert!(message.contains("here\nmissing") || message.contains("é\nloading"));
        assert!(!message.contains('\x1b'));
        assert!(!message.contains('\u{9b}'));
        assert!(!message.contains('\r'));
    }

    #[test]
    fn startup_cancellation_stops_a_runner_that_never_becomes_ready() {
        let stopped = Arc::new(AtomicBool::new(false));
        let signal = stopped.clone();
        let cancel = thread::spawn(move || {
            thread::sleep(Duration::from_millis(200));
            signal.store(true, Ordering::SeqCst);
        });
        let mut command = Server::command("/bin/sh");
        command.args(["-c", "exec sleep 30"]);
        let began = Instant::now();
        let error = Server::start(command, Duration::from_secs(30), false, &stopped)
            .err()
            .unwrap();
        cancel.join().unwrap();
        assert!(error.is::<crate::Cancelled>(), "{error:#}");
        assert!(began.elapsed() < Duration::from_secs(5));
    }
}
