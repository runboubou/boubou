//! Start and supervise a private inference process on Unix.
use super::connection::Connection;
use crate::audio::MAX_TURN_SAMPLES;
use anyhow::{Context, Result, bail, ensure};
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
            inherit(command, source, Some(target))?;
            command.env(name, target.to_string());
        }
        Ok(Self {
            socket: Arc::new(socket),
            key,
        })
    }
}

/// Keep private handles above the watcher and channel descriptors (3 to 5). Only the
/// channel needs fixed numbers so the watcher can close both of its handles.
pub(crate) fn inherit(
    command: &mut Command,
    source: RawFd,
    target: Option<RawFd>,
) -> io::Result<RawFd> {
    let fd = unsafe { libc::fcntl(source, libc::F_DUPFD_CLOEXEC, 6) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the command owns this new descriptor. Only async-signal-safe operations
    // run after fork, so unrelated children cannot inherit it.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    unsafe {
        command.pre_exec(move || {
            let fd = owned.as_raw_fd();
            let result = match target {
                Some(to) => libc::dup2(fd, to),
                None => libc::fcntl(fd, libc::F_SETFD, 0),
            };
            if result < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok(target.unwrap_or(fd))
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

enum Transport {
    Http(SocketAddr, Option<Channel>),
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    Native(std::os::unix::net::UnixStream),
}

/// Supervise the same process group regardless of the private transport.
pub struct Server {
    transport: Option<Transport>,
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
        // Watch from a separate process, even while a model is loading or stuck in native code.
        // The shell execs the worker as group leader. Only the watcher reads the lifetime pipe;
        // The worker gets /dev/null, and the watcher cannot hold its log pipes open.
        // The watcher survives SIGTERM in case Rust dies while waiting for graceful shutdown.
        // It keeps the memory reservation until the group exits.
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
            server.address()?,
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
        match self.transport.as_ref() {
            Some(Transport::Http(_, Some(channel))) => Ok(channel),
            _ => bail!("Missing private voice channel"),
        }
    }

    pub fn address(&self) -> Result<SocketAddr> {
        match self.transport {
            Some(Transport::Http(address, _)) => Ok(address),
            _ => bail!("No HTTP listener for this worker"),
        }
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    pub(crate) fn native(mut command: Command) -> Result<Self> {
        let (host, child) = std::os::unix::net::UnixStream::pair()?;
        inherit(&mut command, child.as_raw_fd(), Some(4))?;
        host.set_read_timeout(Some(Duration::from_millis(40)))?;
        host.set_write_timeout(Some(Duration::from_secs(1)))?;
        command.stdout(Stdio::null()).stderr(Stdio::null());
        Self::begin(command, Transport::Native(host))
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    pub(crate) fn stream(&self) -> Result<&std::os::unix::net::UnixStream> {
        match self.transport.as_ref() {
            Some(Transport::Native(socket)) => Ok(socket),
            _ => bail!("Missing native worker channel"),
        }
    }

    /// Keep the worker's reservation alive through connect, even on a late request.
    pub fn endpoint(&self) -> Result<Endpoint> {
        let channel = self.channel()?;
        Ok(Endpoint {
            address: self.address()?,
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
        mut command: Command,
        channel: Option<Channel>,
        mode: LaunchMode,
        patience: Duration,
        stopped: &AtomicBool,
    ) -> Result<(Self, TcpStream)> {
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
        command
            .env("PYTHONUNBUFFERED", "1")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut server = Self::begin(command, Transport::Http(address, channel))?;
        let stream = server.ready(mode, patience, stopped)?;
        Ok((server, stream))
    }

    fn begin(mut command: Command, transport: Transport) -> Result<Self> {
        let mut child = command
            .process_group(0)
            .stdin(Stdio::piped())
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
            transport: Some(transport),
            child,
            output,
            readers,
            stopped: false,
            stuck: Arc::default(),
        })
    }

    /// Waits until the runner listens.
    fn ready(
        &mut self,
        mode: LaunchMode,
        patience: Duration,
        stopped: &AtomicBool,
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
                && let Ok(stream) = TcpStream::connect_timeout(&self.address()?, remaining)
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
            let session = TcpStream::connect_timeout(&self.address()?, Duration::from_secs(1))
                .map_err(anyhow::Error::from)
                .and_then(|stream| {
                    Session::connect(
                        stream,
                        self.address()?,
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

    pub(super) fn finished(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(Some(_)))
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
                "The local model stopped."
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

    fn output(&self) -> String {
        let log = self.output.lock().expect("runner output lock");
        let Some(lines) = log.as_ref().filter(|lines| !lines.is_empty()) else {
            return String::new();
        };
        let lines: Vec<_> = lines.iter().map(String::as_str).collect();
        let output = format!("\nLast runner output:\n{}", lines.join("\n"));
        let redacted = match self.channel() {
            Ok(channel) => output.replace(&channel.key, "[redacted]"),
            Err(_) => output,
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
        let grace = if matches!(self.transport.take(), Some(Transport::Http(..))) {
            Duration::from_secs(10)
        } else {
            // The native process has no files to flush or session to persist.
            Duration::from_millis(100)
        };
        // Keep the lifetime pipe open during orderly shutdown so the EOF watcher
        // does not bypass SIGTERM. Stop descendants even if the group leader exited.
        let group = self.child.id() as libc::pid_t;
        unsafe { libc::kill(-group, libc::SIGTERM) };
        let deadline = Instant::now() + grace;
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
        self.finished() && group_gone(self.child.id() as libc::pid_t)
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

/// The runner's model process ended by itself. `MODEL_STOPPED` in `engines/cuda.py`.
const MODEL_STOPPED: i32 = 71;

pub struct Session {
    connection: Connection,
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
        Ok(Self { connection })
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
