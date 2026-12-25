//! Start and supervise a private inference process on Unix.
use super::connection::{Connection, audio_append, audio_boundary};
use crate::{
    gaps::{self, HEARD},
    realtime::Output,
    voice::{FRAME, MAX_TURN_SAMPLES, Segment},
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::Value;
use std::{
    collections::VecDeque,
    io::{self, BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    os::unix::process::CommandExt,
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex, atomic::AtomicBool},
    thread,
    time::{Duration, Instant},
};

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
        for (name, source, target) in [
            ("BOUBOU_RUNNER_FD", reader.as_raw_fd(), 4),
            ("BOUBOU_RUNNER_SOCKET", socket.as_raw_fd(), 5),
        ] {
            inherit(command, source, target)?;
            command.env(name, target.to_string());
        }
        Ok(Self {
            socket: Arc::new(socket),
            key,
        })
    }
}

/// Gives the process that `command` starts a copy of `source` as `target`. The lifetime watcher
/// uses fd 3, a [`Channel`] 4 and 5, and the memory record 6. Staging every handle above them
/// keeps one mapping from overwriting another, even with other threads opening files.
pub(super) fn inherit(command: &mut Command, source: RawFd, target: RawFd) -> io::Result<()> {
    let fd = unsafe { libc::fcntl(source, libc::F_DUPFD_CLOEXEC, 7) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fcntl returned a new descriptor owned by the command. Only dup2
    // runs after fork, so no unrelated process inherits the handle.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    unsafe {
        command.pre_exec(move || {
            if libc::dup2(fd.as_raw_fd(), target) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub enum PrivateApi {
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
pub struct Server {
    pub address: SocketAddr,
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
    pub fn command(executable: impl AsRef<std::ffi::OsStr>) -> Command {
        // Watch from a separate process, even while Python is loading or stuck in native code.
        // The shell execs Python as group leader. Only the watcher reads the lifetime pipe;
        // Python still gets /dev/null, and the watcher cannot hold its log pipes open.
        // The watcher survives SIGTERM in case Rust dies while waiting for graceful shutdown.
        // It keeps fd 6, so the memory stays reserved until the whole group is killed.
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

    pub fn start(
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

    pub fn start_transcription(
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
    pub fn begin_transcription(mut command: Command) -> Result<Self> {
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
    pub fn transcription_ready(
        &mut self,
        patience: Duration,
        stopped: &AtomicBool,
        health: impl FnMut() -> Result<()>,
    ) -> Result<()> {
        let mode = LaunchMode::Private(PrivateApi::Transcription);
        self.ready(mode, patience, stopped, health).map(|_| ())
    }

    pub fn start_speech(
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

    /// Keep the worker's reservation alive through connect, even on a late request.
    pub fn endpoint(&self) -> Result<Endpoint> {
        let channel = self.channel()?;
        Ok(Endpoint {
            address: self.address,
            reservation: Arc::downgrade(&channel.socket),
            key: channel.key.clone(),
            stuck: Arc::clone(&self.stuck),
        })
    }
    /// The separate clone editor still binds its own port.
    pub fn launch(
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
    pub fn session(&mut self, push_to_talk: bool, stopped: &AtomicBool) -> Result<Session> {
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

    pub fn check(&mut self) -> Result<()> {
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
    pub fn explain(&mut self, error: anyhow::Error, stopped: &AtomicBool) -> anyhow::Error {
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
        redacted
            .lines()
            .map(|line| line.replace(char::is_control, " "))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

impl Server {
    /// Ends the runner and every process it started, by force if needed. Fails if it cannot
    /// confirm that they are gone.
    pub fn stop(&mut self) -> Result<()> {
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
            if self.exited() {
                return Ok(());
            }
            ensure!(
                Instant::now() < deadline,
                "Some processes of the voice runner did not exit."
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    pub(super) fn exited(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(Some(_))) && group_gone(self.child.id() as libc::pid_t)
    }

    /// Stops a runner that was not stopped yet, and only prints a failure.
    pub fn end(&mut self) {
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

/// `MODEL_STOPPED` in `engines/cuda.py`.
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

pub struct Session {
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
        })
    }

    /// Keep server VAD clocked with silence when the local speech gate is shut or no key is held.
    /// With push to talk, the end of the held audio ends the turn.
    pub fn capture(&mut self, segment: Option<Segment>) -> Result<()> {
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

    pub fn pause(&mut self) -> Result<()> {
        self.outgoing.clear();
        if self.push_to_talk {
            // Speech held before the pause must not join the next turn.
            self.end_input()?;
        }
        self.interrupt(true).map(drop)
    }

    pub fn push_to_talk(&self) -> bool {
        self.push_to_talk
    }

    /// End the current session before the worker starts the next one.
    pub fn restart(
        &mut self,
        server: &mut Server,
        manual: bool,
        stopped: &AtomicBool,
    ) -> Result<()> {
        self.connection.shutdown();
        *self = server.session(manual, stopped)?;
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
    pub fn end_input(&mut self) -> Result<()> {
        self.held = false;
        if !self.outgoing.is_empty() {
            self.append(self.outgoing.len())?;
        }
        self.send_event(audio_boundary())
    }

    /// Cancels the reply being generated, if any. Playback is cleared by the caller. `stopped`
    /// is as in `gaps::cancel`.
    pub fn interrupt(&mut self, stopped: bool) -> Result<bool> {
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

    pub fn item(&self) -> Option<&str> {
        self.item.as_deref()
    }

    pub fn poll(&mut self) -> Result<Option<Output>> {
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
        Ok((!known).then_some(Output::Failed(message)))
    }

    pub fn read(&mut self) -> Result<Option<Value>> {
        self.connection.read()
    }

    pub fn send_event(&mut self, value: Value) -> Result<()> {
        self.connection.send_event(value)
    }
}

/// Connection state for a server bound to this worker generation.
pub struct Endpoint {
    pub address: SocketAddr,
    pub reservation: std::sync::Weak<socket2::Socket>,
    pub key: String,
    pub stuck: Arc<AtomicBool>,
}

#[cfg(test)]
mod tests;
