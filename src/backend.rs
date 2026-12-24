mod audio;
mod peer;

pub use audio::AudioChannel;

use crate::{
    assets::Assets,
    profiles::{Profile, Protocol},
    progress::Progress,
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use http_body_util::{BodyExt, Full, Limited};
use hyper::{Request, StatusCode, body::Bytes, client::conn::http1};
use hyper_util::rt::TokioIo;
use std::{
    fs::{self, DirBuilder, File, Metadata},
    io::{self, BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, Shutdown, SocketAddrV4, TcpListener},
    os::fd::OwnedFd,
    os::unix::{
        fs::{DirBuilderExt, FileTypeExt, MetadataExt},
        net::UnixStream,
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{Arc, Mutex, OnceLock, Weak, atomic::AtomicBool},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use tokio::{net::UnixStream as AsyncStream, runtime, time::timeout};

/// Keep --host short and free of commas even with a long or unusual TMPDIR.
struct PrivateSocket {
    directory: PathBuf,
    original: Metadata,
    // A rejected first peer leaves its socket in place, even on shutdown.
    bound: OnceLock<Option<Metadata>>,
}

fn same_file(a: &Metadata, b: &Metadata) -> bool {
    a.dev() == b.dev() && a.ino() == b.ino()
}

impl PrivateSocket {
    fn new() -> io::Result<Self> {
        let mut bytes = [0; 16];
        File::open("/dev/urandom")?.read_exact(&mut bytes)?;
        let directory = PathBuf::from(format!("/tmp/boubou-{}", crate::assets::hex(&bytes)));
        DirBuilder::new().mode(0o700).create(&directory)?;
        Ok(Self {
            original: directory.symlink_metadata()?,
            directory,
            bound: OnceLock::new(),
        })
    }

    // Exec preserves the engine PID. The watcher sees EOF if the host dies
    // during loading or inference. Only the watcher reads the lifetime pipe.
    fn command(&self, server: &Path) -> Command {
        let mut command = Command::new("/bin/sh");
        command
            .args([
                "-c",
                r#"
umask 077
exec 3<&0
(
    cd "$1"
    # Removing an empty directory first closes the race with a late bind.
    if ! IFS= read -r inode && [ . -ef "$1" ] && ! /bin/rmdir "$1"; then
        # EOF before the first probe leaves inode empty. Never follow links
        # or descend into a directory in place of the engine socket.
        /usr/bin/find liquid.sock -prune -type s ${inode:+-inum "$inode"} -exec /bin/rm -f {} \;
        /bin/rmdir "$1"
    fi
    kill -KILL "-$$"
) <&3 >/dev/null 2>&1 &
exec 3<&-
shift
exec "$@" </dev/null
"#,
                "boubou-liquid",
            ])
            .arg(&self.directory)
            .arg(server)
            .arg("--host")
            .arg(self.path())
            .env_remove("LLAMA_ARG_HOST")
            .env_remove("LLAMA_ARG_PORT")
            .env_remove("LLAMA_ARG_LOG_FILE")
            .env_remove("LLAMA_ARG_LOG_VERBOSITY")
            .env_remove("LLAMA_API_KEY")
            .env_remove("LLAMA_ARG_API_KEY_FILE")
            .stdin(Stdio::piped());
        // A stopped process group gets SIGHUP when it becomes orphaned. Give
        // the engine and watcher their own session from the start, so losing
        // Boubou cannot hang up the watcher or let unrelated jobs join its group.
        // SAFETY: setsid is async-signal-safe and runs only in the forked child.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        command
    }

    fn path(&self) -> PathBuf {
        self.directory.join("liquid.sock")
    }

    fn check(&self) -> Result<Metadata> {
        let directory = self.directory.symlink_metadata()?;
        ensure!(
            directory.is_dir()
                && same_file(&self.original, &directory)
                && directory.uid() == self.original.uid()
                && directory.mode() & 0o077 == 0,
            "The private Liquid directory changed"
        );
        let socket = self.path().symlink_metadata()?;
        let expected = self
            .bound
            .get()
            .is_none_or(|bound| bound.as_ref().is_some_and(|file| same_file(file, &socket)));
        ensure!(
            socket.file_type().is_socket() && expected,
            "The private Liquid socket changed"
        );
        Ok(socket)
    }

    // If the engine died before the first probe, a live listener cannot be
    // ours. A full accept queue must not block cleanup or count as a refusal.
    fn abandoned_socket(&self) -> Option<Metadata> {
        let socket = self.check().ok()?;
        let probe =
            socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None).ok()?;
        probe.set_nonblocking(true).ok()?;
        let address = socket2::SockAddr::unix(self.path()).ok()?;
        let error = probe.connect(&address).err()?;
        (error.kind() == io::ErrorKind::ConnectionRefused).then_some(socket)
    }

    fn remove(&self) {
        if self.bound.get().is_none() {
            let _ = self.bound.set(self.abandoned_socket());
        }
        if self.check().is_ok() {
            let _ = fs::remove_file(self.path());
        }
        if self
            .directory
            .symlink_metadata()
            .is_ok_and(|dir| same_file(&self.original, &dir))
        {
            let _ = fs::remove_dir(&self.directory);
        }
    }
}

impl Drop for PrivateSocket {
    fn drop(&mut self) {
        self.remove();
    }
}

enum Owner {
    Engine(Weak<Mutex<Child>>),
    #[cfg(test)]
    InProcess,
}

/// Renewals borrow the original launch. They cannot keep the child alive or
/// use a new listener that has taken the same name.
pub struct Channel {
    socket: PrivateSocket,
    owner: Owner,
}

impl Channel {
    async fn connect(&self) -> Result<AsyncStream> {
        let socket = self.socket.check()?;
        let stream = timeout(
            Duration::from_secs(1),
            AsyncStream::connect(self.socket.path()),
        )
        .await??;
        // Check the connected stream, then check the child before sending even
        // a probe. A PID alone can be reused after a previous launch is reaped.
        let peer = stream.peer_cred()?.pid();
        let confirm = |pid: u32, watcher: Option<&mut ChildStdin>| -> Result<()> {
            let owned = peer == Some(pid as i32);
            let inode = socket.ino();
            if self.socket.bound.set(owned.then_some(socket)).is_ok()
                && let Some(watcher) = watcher
            {
                // Leave the line unfinished until normal shutdown. On EOF
                // the watcher can still distinguish a replacement by inode.
                if owned {
                    write!(watcher, "{inode}")?;
                } else {
                    watcher.write_all(b"\n")?;
                }
            }
            ensure!(owned, "Unexpected private Liquid peer");
            Ok(())
        };
        match &self.owner {
            Owner::Engine(child) => {
                let child = child.upgrade().context("Liquid backend has stopped")?;
                let mut child = child.lock().unwrap();
                ensure!(child.try_wait()?.is_none(), "Liquid backend has exited");
                confirm(child.id(), child.stdin.as_mut())?;
            }
            #[cfg(test)]
            Owner::InProcess => confirm(std::process::id(), None)?,
        }
        self.socket.check()?;
        Ok(stream)
    }

    fn runtime() -> io::Result<runtime::Runtime> {
        runtime::Builder::new_current_thread().enable_all().build()
    }

    pub fn stream(&self) -> Result<UnixStream> {
        Ok(Self::runtime()?.block_on(self.connect())?.into_std()?)
    }

    /// One HTTP exchange on the checked stream. No resolver, proxy, redirects
    /// or reconnects. Bound the entire read, including a slow response body.
    fn request(
        &self,
        request: Request<Full<Bytes>>,
        limit: usize,
        wait: Duration,
    ) -> Result<Option<serde_json::Value>> {
        Self::runtime()?.block_on(async {
            timeout(wait, async {
                let stream = self.connect().await?;
                let (mut client, connection) = http1::handshake(TokioIo::new(stream)).await?;
                tokio::spawn(connection);
                let response = client.send_request(request).await?;
                if response.status() == StatusCode::SERVICE_UNAVAILABLE {
                    return Ok(None);
                }
                ensure!(
                    response.status() == StatusCode::OK,
                    "Liquid returned HTTP {}",
                    response.status()
                );
                let body = Limited::new(response.into_body(), limit)
                    .collect()
                    .await
                    .map_err(|_| anyhow!("Invalid Liquid HTTP response"))?;
                Ok(Some(
                    serde_json::from_slice(&body.to_bytes())
                        .context("Invalid Liquid JSON response")?,
                ))
            })
            .await?
        })
    }

    pub fn ready(&self) -> Result<bool> {
        let request = Request::get("/health")
            .header("Host", "localhost")
            .body(Full::default())?;
        match self.request(request, 1024, Duration::from_secs(1)) {
            Ok(Some(body)) => {
                ensure!(body["status"] == "ok", "Liquid did not confirm readiness");
                Ok(true)
            }
            Ok(None) => Ok(false),
            Err(error) if error.is::<tokio::time::error::Elapsed>() => Ok(false),
            Err(error)
                if self.socket.bound.get().is_none()
                    && error.downcast_ref::<io::Error>().is_some_and(|e| {
                        matches!(
                            e.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                        )
                    }) =>
            {
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    #[cfg(test)]
    pub fn token_count(&self, prompt: &str) -> Result<usize> {
        let body = serde_json::json!({"content":prompt, "add_special":false}).to_string();
        let request = Request::post("/tokenize")
            .header("Host", "localhost")
            .header("Content-Type", "application/json")
            .body(Full::new(Bytes::from(body)))?;
        let response = self
            .request(request, 1024 * 1024, Duration::from_secs(10))?
            .context("Liquid tokenizer is unavailable")?;
        Ok(response["tokens"]
            .as_array()
            .context("Missing Liquid tokens")?
            .len())
    }

    #[cfg(test)]
    pub fn mock() -> (Arc<Self>, std::os::unix::net::UnixListener) {
        let socket = PrivateSocket::new().unwrap();
        let listener = std::os::unix::net::UnixListener::bind(socket.path()).unwrap();
        (
            Arc::new(Self {
                socket,
                owner: Owner::InProcess,
            }),
            listener,
        )
    }
}

enum Endpoint {
    Realtime(Arc<Channel>),
    LiquidAudio(AudioChannel),
}

/// The backend lives only as long as this CLI invocation.
pub struct Backend {
    profile: &'static Profile,
    child: Arc<Mutex<Child>>,
    endpoint: Endpoint,
    output: Option<(UnixStream, JoinHandle<bool>)>,
}

impl Backend {
    pub fn start(assets: &Assets, cache: &Path, stopped: &AtomicBool) -> Result<Self> {
        let profile = assets.profile;
        crate::check_cancel(stopped)?;
        let progress = Progress::new("Starting the local Liquid voice engine", None);
        let spawn = |command: &mut Command| -> Result<_> {
            command
                .arg("--model")
                .arg(&assets.model)
                .arg("--mmproj")
                .arg(&assets.projector)
                .args([
                    "--ctx-size",
                    &profile.context_tokens.to_string(),
                    "--parallel",
                    "1",
                    "--n-gpu-layers",
                    "99",
                    "--offline",
                ])
                .args(profile.backend_args);
            match profile.protocol {
                Protocol::Realtime => {
                    command.arg("--no-webui");
                }
                Protocol::LiquidAudio { tokenizer, vocoder } => {
                    let folder = cache.join(profile.model_directory);
                    command
                        .arg("--model-vocoder")
                        .arg(folder.join(vocoder.name))
                        .arg("--tts-speaker-file")
                        .arg(folder.join(tokenizer.name))
                        .arg("--log-disable");
                }
            }
            let child = command
                .spawn()
                .context("Cannot start the local Liquid backend")?;
            Ok(Arc::new(Mutex::new(child)))
        };

        let (child, endpoint, output) = match profile.protocol {
            Protocol::Realtime => {
                let socket = PrivateSocket::new()
                    .context("Cannot create the private Liquid socket directory")?;
                let (reader, writer) = UnixStream::pair()?;
                let output = thread::Builder::new()
                    .name("boubou-liquid-output".into())
                    .spawn(move || context_exhausted(reader))?;
                let child = spawn(
                    socket
                        .command(&assets.server)
                        .stdout(OwnedFd::from(writer.try_clone()?))
                        .stderr(OwnedFd::from(writer.try_clone()?)),
                )?;
                let owner = Owner::Engine(Arc::downgrade(&child));
                let channel = Arc::new(Channel { socket, owner });
                (child, Endpoint::Realtime(channel), Some((writer, output)))
            }
            Protocol::LiquidAudio { .. } => {
                let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?
                    .local_addr()?
                    .port();
                let child = spawn(
                    Command::new(&assets.server)
                        .args(["--host", "127.0.0.1", "--port", &port.to_string()])
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null()),
                )?;
                let channel = AudioChannel {
                    address: SocketAddrV4::new(Ipv4Addr::LOCALHOST, port),
                    child: Arc::downgrade(&child),
                };
                (child, Endpoint::LiquidAudio(channel), None)
            }
        };
        let backend = Self {
            profile,
            child,
            endpoint,
            output,
        };
        progress.status(&format!("Loading {} locally (up to 120s)", profile.id));
        match &backend.endpoint {
            Endpoint::Realtime(channel) => backend.wait(stopped, || channel.ready())?,
            Endpoint::LiquidAudio(channel) => backend.wait(stopped, || Ok(channel.ready()))?,
        }
        Ok(backend)
    }

    fn wait(&self, stopped: &AtomicBool, ready: impl Fn() -> Result<bool>) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            crate::check_cancel(stopped)?;
            self.check()?;
            if ready().with_context(|| self.diagnostic())? {
                crate::check_cancel(stopped)?;
                return self.check();
            }
            ensure!(
                Instant::now() < deadline,
                "Liquid did not become ready within 120 seconds. {}",
                self.diagnostic()
            );
            thread::sleep(Duration::from_millis(100));
        }
    }

    pub fn realtime(&self) -> Result<&Arc<Channel>> {
        match &self.endpoint {
            Endpoint::Realtime(channel) => Ok(channel),
            _ => bail!("Missing private Liquid channel"),
        }
    }

    pub fn audio(&self) -> Result<&AudioChannel> {
        match &self.endpoint {
            Endpoint::LiquidAudio(channel) => Ok(channel),
            _ => bail!("Missing Liquid Audio channel"),
        }
    }

    fn check(&self) -> Result<()> {
        if let Some(status) = self.child.lock().unwrap().try_wait()? {
            bail!("Liquid backend exited ({status}). {}", self.diagnostic());
        }
        Ok(())
    }

    fn diagnostic(&self) -> String {
        format!(
            "Check cached assets with `{} doctor {}`. Raw engine output is not saved.",
            crate::update::program(),
            self.profile.id
        )
    }

    pub fn stop(&mut self) -> Result<()> {
        let mut child = self.child.lock().unwrap();
        // Keep the watcher armed until both the process and its socket are gone.
        let watcher = child.stdin.take();
        if child.try_wait()?.is_none() {
            child
                .kill()
                .context("Cannot stop the owned Liquid backend")?;
        }
        child
            .wait()
            .context("Cannot reap the owned Liquid backend")?;
        if let Some(mut watcher) = watcher {
            self.realtime()?.socket.remove();
            let _ = watcher.write_all(b"\n");
        }
        Ok(())
    }

    fn finish_output(&mut self) -> bool {
        self.output.take().is_some_and(|(writer, reader)| {
            // Deliver EOF after the engine exits even if another process still
            // holds a copy of its stdout. The reader drains bytes already sent.
            let _ = writer.shutdown(Shutdown::Write);
            drop(writer);
            reader.join().unwrap_or(false)
        })
    }

    pub fn explain_failure(mut self, error: anyhow::Error) -> anyhow::Error {
        // b11960 can reset the socket while reporting context exhaustion. Drain
        // the final output before deciding whether to give recovery guidance.
        let _ = self.stop();
        if self.finish_output() {
            return context_error(self.profile);
        }
        error
    }
}

pub fn context_error(profile: &Profile) -> anyhow::Error {
    anyhow!(
        "This conversation reached Liquid's context capacity ({} tokens). Start a new conversation with `{} run {} --offline`.",
        profile.context_tokens,
        crate::update::program(),
        profile.id
    )
}

/// Drain both streams without retaining or printing any engine text.
fn context_exhausted(reader: impl Read) -> bool {
    let mut reader = BufReader::new(reader);
    let mut line = Vec::new();
    let mut exhausted = false;
    loop {
        line.clear();
        match reader.by_ref().take(4096).read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => return exhausted,
            Ok(_) => {
                exhausted |= str::from_utf8(&line).is_ok_and(|line| {
                    line.contains("send_error: task id =")
                        && line.contains("error: the conversation does not fit in the context")
                });
            }
        }
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        let _ = self.stop();
        self.finish_output();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profiles::{DEFAULT, LFM25, OMNI};
    use std::sync::atomic::{AtomicU64, Ordering};

    // Use a real child so the kernel must identify the launcher's exec'd peer.
    const SERVER: &str = r#"#!/usr/bin/env python3
import http.server, json, os, pathlib, socketserver, sys, time
root = pathlib.Path(__file__).parent
host = sys.argv[sys.argv.index('--host') + 1]
(root/'args').write_text('\n'.join(sys.argv[1:])+'\n')
(root/'pid').write_text(str(os.getpid()))
print('private startup https://example.invalid/?key=sentinel', flush=True)
mode = (root/'mode').read_text()
if mode == 'exit': sys.exit(3)
if mode == 'wait': time.sleep(30)
if mode == 'binding':
    (root/'armed').touch()
    while not (root/'bind').exists(): time.sleep(0.0001)
class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args): pass
    def reply(self, status, body):
        self.send_response_only(status)
        self.send_header('Content-Length', str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def do_GET(self):
        assert self.path == '/health'
        if not (root/'probed').exists():
            (root/'probed').touch()
            if mode == 'stall': time.sleep(30)
            self.reply(503, b'')
            return
        if mode == 'malformed': self.reply(200, b'{"status":"loading"}'); return
        if mode == 'redirect':
            self.send_response_only(307)
            self.send_header('Location', 'http://example.invalid/?key=sentinel')
            self.end_headers()
            return
        if mode == 'context':
            print('x' * 262144, flush=True)
            print('E srv    send_error: task id = 0, error: the conversation does not fit in the context', file=sys.stderr, flush=True)
        (root/'ready').touch()
        self.reply(200, b'{"status":"ok"}')
    def do_POST(self):
        assert self.path == '/tokenize'
        body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        assert body == {'content':'sample', 'add_special':False}
        self.reply(200, b'{"tokens":[3,4]}')
socketserver.UnixStreamServer(host, Handler).serve_forever()
"#;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new(mode: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "boubou-start-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            crate::test_support::write_program(&path.join("server"), SERVER);
            fs::write(path.join("mode"), mode).unwrap();
            Self(path)
        }

        fn start(&self, profile: &'static Profile, stopped: &AtomicBool) -> Result<Backend> {
            Backend::start(
                &Assets {
                    profile,
                    server: self.0.join("server"),
                    model: self.0.join(profile.model.name),
                    projector: self.0.join(profile.projector.name),
                },
                &self.0,
                stopped,
            )
        }

        fn args(&self) -> String {
            fs::read_to_string(self.0.join("args")).unwrap()
        }

        fn socket(&self) -> PathBuf {
            let arguments = self.args();
            let mut args = arguments.lines().skip_while(|&arg| arg != "--host");
            PathBuf::from(args.nth(1).unwrap())
        }

        fn assert_stopped(&self) {
            let pid = fs::read_to_string(self.0.join("pid"))
                .unwrap()
                .parse()
                .unwrap();
            assert_eq!(
                unsafe { libc::kill(pid, 0) },
                -1,
                "Backend survived cleanup"
            );
            assert!(!self.socket().parent().unwrap().exists());
            assert!(!self.0.join("logs").exists());
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn cancellation_reaps_a_backend_that_never_becomes_ready() {
        let fixture = Fixture::new("stall");
        let stopped = AtomicBool::new(false);
        let began = Instant::now();
        thread::scope(|scope| {
            scope.spawn(|| {
                while !fixture.0.join("probed").exists() {
                    assert!(began.elapsed() < Duration::from_secs(3));
                    thread::sleep(Duration::from_millis(10));
                }
                stopped.store(true, Ordering::SeqCst);
            });
            let error = fixture.start(&DEFAULT, &stopped).err().unwrap();
            assert!(error.is::<crate::Cancelled>());
        });
        assert!(began.elapsed() < Duration::from_secs(3));
        fixture.assert_stopped();
    }

    #[test]
    fn failed_launch_does_not_save_or_report_private_output() {
        for mode in ["exit", "malformed", "redirect"] {
            let fixture = Fixture::new(mode);
            let error = fixture
                .start(&DEFAULT, &AtomicBool::new(false))
                .err()
                .unwrap();
            let message = format!("{error:#}");
            assert!(message.contains("doctor LFM3-Audio-2B"));
            if mode == "exit" {
                assert!(message.contains("Liquid backend exited"));
            }
            assert!(!message.contains("sentinel"));
            assert!(!message.contains('/'));
            fixture.assert_stopped();
        }
    }

    #[test]
    fn backend_samples_reply_text_instead_of_decoding_greedily() {
        let fixture = Fixture::new("exit");
        assert!(fixture.start(&DEFAULT, &AtomicBool::new(false)).is_err());
        let arguments = fixture.args();
        let arguments: Vec<&str> = arguments.lines().collect();
        let value = |flag: &str| {
            let at = arguments.iter().rposition(|argument| *argument == flag)?;
            arguments.get(at + 1).copied()
        };
        assert_eq!(
            value("--temp"),
            Some("0.3"),
            "Greedy decoding loops replies"
        );
        assert_eq!(value("--min-p"), Some("0.15"));
        assert_eq!(value("--top-k"), Some("0"));
        assert_eq!(value("--top-p"), Some("1.0"));
        assert_eq!(value("--repeat-penalty"), Some("1.05"));
        assert_eq!(value("--ctx-size"), Some("32768"));
    }

    #[test]
    fn selected_profile_controls_backend_arguments() {
        let fixture = Fixture::new("exit");
        assert!(fixture.start(&OMNI, &AtomicBool::new(false)).is_err());
        let arguments = fixture.args();
        assert!(arguments.contains("--ctx-size\n32768\n"));
        assert!(arguments.contains("--temp\n0\n"));
        assert!(arguments.contains("--reasoning\noff\n"));
        assert!(arguments.contains(OMNI.model.name));
        assert!(arguments.contains(OMNI.projector.name));
        assert!(!arguments.contains(DEFAULT.model.name));
        assert!(!arguments.contains("--min-p"));
    }

    #[test]
    fn launches_have_private_channels_and_stale_clients_cannot_follow_a_restart() {
        let a = Fixture::new("ok");
        let b = Fixture::new("ok");
        let stopped = AtomicBool::new(false);
        let first = a.start(&DEFAULT, &stopped).unwrap();
        let second = b.start(&OMNI, &stopped).unwrap();
        for fixture in [&a, &b] {
            assert!(fixture.0.join("ready").exists());
            let path = fixture.socket();
            assert!(path.ends_with("liquid.sock"));
            assert_eq!(path.metadata().unwrap().mode() & 0o077, 0);
            assert_eq!(
                path.parent().unwrap().metadata().unwrap().mode() & 0o777,
                0o700
            );
            assert!(!fixture.args().contains("--port"));
            assert!(fixture.args().contains("--offline"));
        }
        let old = first.realtime().unwrap().clone();
        assert_ne!(a.socket(), b.socket());
        assert_eq!(old.token_count("sample").unwrap(), 2);
        let original = a.socket();
        drop(first);
        a.assert_stopped();
        let fresh = a.start(&DEFAULT, &stopped).unwrap();
        assert_ne!(a.socket(), original);
        assert!(old.token_count("sample").is_err());
        assert!(old.stream().is_err());
        assert!(fresh.realtime().unwrap().ready().unwrap());
        assert!(second.realtime().unwrap().ready().unwrap());
        drop((fresh, second));
        a.assert_stopped();
        b.assert_stopped();
    }

    #[test]
    fn no_probe_or_input_goes_to_another_process_during_startup() {
        use std::os::unix::net::UnixListener;
        let fixture = Fixture::new("wait");
        let stopped = AtomicBool::new(false);
        thread::scope(|scope| {
            let launch = scope.spawn(|| fixture.start(&DEFAULT, &stopped));
            let deadline = Instant::now() + Duration::from_secs(3);
            while !fixture.0.join("pid").exists() {
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(10));
            }
            let listener = UnixListener::bind(fixture.socket()).unwrap();
            listener.set_nonblocking(true).unwrap();
            while !launch.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            stopped.store(true, Ordering::SeqCst);
            let error = launch.join().unwrap().err().unwrap();
            assert!(format!("{error:#}").contains("Unexpected private Liquid peer"));
            let (mut stream, _) = listener.accept().unwrap();
            // Expect EOF after joining the launcher. A program that another test is
            // starting can keep a copy of the connection open for a moment. macOS can
            // reject a read timeout on an already disconnected socket.
            stream.set_nonblocking(true).unwrap();
            let deadline = Instant::now() + Duration::from_secs(3);
            let read = loop {
                match stream.read(&mut [0]) {
                    Err(error)
                        if error.kind() == io::ErrorKind::WouldBlock
                            && Instant::now() < deadline =>
                    {
                        thread::sleep(Duration::from_millis(10));
                    }
                    read => break read.unwrap(),
                }
            };
            assert_eq!(read, 0);
            let path = fixture.socket();
            assert!(path.exists(), "Cleanup removed the unexpected listener");
            fs::remove_file(&path).unwrap();
            fs::remove_dir(path.parent().unwrap()).unwrap();
        });
        fixture.assert_stopped();
    }

    /// LFM2.5 Audio's engine takes its port only once it has loaded.
    #[test]
    fn no_probe_goes_to_a_program_that_took_the_port_during_startup() {
        if crate::test_support::passed_alone() {
            return;
        }
        let fixture = Fixture::new("wait");
        let stopped = AtomicBool::new(false);
        thread::scope(|scope| {
            let launch = scope.spawn(|| fixture.start(&LFM25, &stopped));
            let deadline = Instant::now() + Duration::from_secs(3);
            while !fixture.0.join("pid").exists() {
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(10));
            }
            let arguments = fixture.args();
            let mut port = arguments.lines().skip_while(|&arg| arg != "--port");
            let port: u16 = port.nth(1).unwrap().parse().unwrap();
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).unwrap();
            // The second probe shows that the first one did not count as ready.
            for _ in 0..2 {
                let mut received = Vec::new();
                let (mut stream, _) = listener.accept().unwrap();
                stream.read_to_end(&mut received).unwrap();
                assert!(received.is_empty(), "{received:?}");
            }
            assert!(!launch.is_finished());
            stopped.store(true, Ordering::SeqCst);
            let error = launch.join().unwrap().err().unwrap();
            assert!(error.is::<crate::Cancelled>(), "{error:#}");
        });
    }

    fn lose_owner(backend: &Backend) {
        drop(backend.child.lock().unwrap().stdin.take());
        let deadline = Instant::now() + Duration::from_secs(3);
        while backend.check().is_ok() {
            assert!(Instant::now() < deadline, "Liquid survived its owner");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn losing_the_host_pipe_stops_the_engine_and_removes_its_socket() {
        let fixture = Fixture::new("ok");
        let backend = fixture.start(&DEFAULT, &AtomicBool::new(false)).unwrap();
        lose_owner(&backend);
        fixture.assert_stopped();
    }

    #[test]
    fn a_stopped_engine_cannot_hang_up_its_watcher_on_owner_loss() {
        let fixture = Fixture::new("ok");
        let backend = fixture.start(&DEFAULT, &AtomicBool::new(false)).unwrap();
        let pid = backend.child.lock().unwrap().id() as libc::pid_t;
        assert_eq!(unsafe { libc::getsid(pid) }, pid);
        assert_eq!(unsafe { libc::kill(pid, libc::SIGSTOP) }, 0);
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut status = 0;
        while unsafe { libc::waitpid(pid, &mut status, libc::WUNTRACED | libc::WNOHANG) } == 0 {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
        assert!(libc::WIFSTOPPED(status));
        lose_owner(&backend);
        fixture.assert_stopped();
    }

    #[test]
    fn cleanup_before_the_first_probe_leaves_a_live_listener_alone() {
        use std::os::unix::net::UnixListener;
        if crate::test_support::passed_alone() {
            return;
        }
        let socket = PrivateSocket::new().unwrap();
        let path = socket.path();
        let listener = UnixListener::bind(&path).unwrap();
        socket.remove();
        assert!(path.exists());
        drop(listener);
        drop(socket);
        fs::remove_file(&path).unwrap();
        fs::remove_dir(path.parent().unwrap()).unwrap();

        let socket = PrivateSocket::new().unwrap();
        let path = socket.path();
        drop(UnixListener::bind(&path).unwrap());
        drop(socket);
        assert!(!path.parent().unwrap().exists());
    }

    #[test]
    fn cleanup_preserves_a_replaced_socket_and_its_neighbors() {
        use std::os::unix::{fs::symlink, net::UnixListener};
        for crash in [false, true] {
            for link in [false, true] {
                let fixture = Fixture::new("ok");
                let backend = fixture.start(&DEFAULT, &AtomicBool::new(false)).unwrap();
                let path = fixture.socket();
                let other = path.with_file_name("other.sock");
                fs::remove_file(&path).unwrap();
                let _neighbor = UnixListener::bind(&other).unwrap();
                let _replacement = if link {
                    symlink(&other, &path).unwrap();
                    None
                } else {
                    Some(UnixListener::bind(&path).unwrap())
                };
                if crash {
                    lose_owner(&backend);
                }
                drop(backend);
                let preserved = path.exists();
                if preserved {
                    fs::remove_file(&path).unwrap();
                }
                fs::remove_file(&other).unwrap();
                fs::remove_dir(path.parent().unwrap()).unwrap();
                assert!(
                    preserved,
                    "Removed a replacement (crash={crash}, link={link})"
                );
                fixture.assert_stopped();
            }
        }
    }

    #[test]
    fn host_loss_during_bind_leaves_no_socket() {
        let fixture = Fixture::new("binding");
        let socket = PrivateSocket::new().unwrap();
        let mut child = socket
            .command(&fixture.0.join("server"))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while !fixture.0.join("armed").exists() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
        drop(child.stdin.take());
        File::create(fixture.0.join("bind")).unwrap();
        while child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
        // Check before dropping the Rust guard. Only the watcher can clean up.
        fixture.assert_stopped();
    }

    #[test]
    fn context_abort_reports_its_cause_and_other_failures_keep_theirs() {
        let fixture = Fixture::new("context");
        let backend = fixture.start(&DEFAULT, &AtomicBool::new(false)).unwrap();
        let error = thread::scope(|scope| {
            let _inherited_output = backend.output.as_ref().unwrap().0.try_clone().unwrap();
            let (send, receive) = std::sync::mpsc::channel();
            scope.spawn(move || {
                let error = backend.explain_failure(tungstenite::Error::ConnectionClosed.into());
                let _ = send.send(error);
            });
            receive.recv_timeout(Duration::from_secs(3)).unwrap()
        });
        assert!(
            error
                .to_string()
                .contains("context capacity (32768 tokens)")
        );
        assert!(
            error
                .to_string()
                .contains("boubou run LFM3-Audio-2B --offline")
        );
        assert!(!error.to_string().contains('/'));
        fixture.assert_stopped();
        assert!(!context_exhausted(
            &b"unrelated text: the conversation does not fit in the context"[..]
        ));
        let fixture = Fixture::new("ok");
        let backend = fixture.start(&DEFAULT, &AtomicBool::new(false)).unwrap();
        let error = backend.explain_failure(anyhow!("Microphone disconnected"));
        assert_eq!(error.to_string(), "Microphone disconnected");
        let backend = fixture.start(&DEFAULT, &AtomicBool::new(false)).unwrap();
        let error = backend.explain_failure(tungstenite::Error::ConnectionClosed.into());
        assert!(error.is::<tungstenite::Error>());
    }
}
