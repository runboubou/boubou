use super::*;
use crate::{library, profiles};
use std::{env, fs};
#[test]
fn speech_catalog_contains_only_default_alba() {
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&speech_catalog()).unwrap(),
        json!({"voices": [{"id": "default", "name": "Alba", "languages": [{"code": "en", "title": "English"}]}]})
    );
}

/// A voice runner without a model. It starts as `modes` says, one letter per start: `r`eady,
/// `w`ait for the file `go`, `e`xit at once, `b`usy for ever, `s`low to say that it is busy, or `h`ung when asked. It leaves behind a process
/// that ignores SIGTERM and holds a lock, so that a second runner sees whether it has gone. The
/// runner itself does not exit on SIGTERM while the file `hold` exists.
pub(crate) const FAKE_RUNNER: &str = r#"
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
        elif peer.recv(int(fields.get(b"content-length", 4)), socket.MSG_WAITALL).startswith(b"hang"):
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
        let profile = crate::http::Profile {
            id: POCKET_SPEECH_PROFILE,
            tools: false,
            decision_model: false,
            beside: crate::http::Beside::ALL,
        };
        let voices = (offer != Offer::Transcription).then(|| r#"["alba"]"#.into());
        let api = chat::api(server, voices, profile, true)?;
        Ok(match offer {
            Offer::Transcription => crate::http::Service::Transcription(
                api,
                crate::http::TranscriptionBackend::Parakeet,
            ),
            _ => crate::http::Service::Modular(api),
        })
    };
    let mut server = launch().unwrap();
    let (door, link) = crate::http::Door::here(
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
            _ => door.wait(&stopped, || server.check()),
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
    let root = env::temp_dir().join(format!("boubou-copy-{}", std::process::id()));
    let library = root.join("voices");
    library::keep(&library, "granny", "en");
    let id = "qwen3-tts:0.6b-customvoice";
    let model = profiles::Model(id);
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
    let runtime = json!({"size": 1, "sha256": digest, "tree_sha256": digest, "min_macos": "15"});
    fs::write(root.join("runtime.json"), runtime.to_string()).unwrap();
    fs::create_dir(root.join("bin")).unwrap();
    let python = "#!/bin/sh\nexec python3 \"$@\"\n";
    crate::test_support::write_program(&root.join("bin/python3"), python);
    use crate::http::{Beside, Door, Options};
    use std::sync::atomic::AtomicBool;
    struct Headless;
    impl Front for Headless {
        fn announce(&self, _: &Door) -> Result<()> {
            Ok(())
        }
        fn wait(
            &self,
            door: &Door,
            stopped: &AtomicBool,
            idle: &mut dyn FnMut() -> Result<()>,
        ) -> Result<()> {
            door.wait(stopped, idle)
        }
    }
    let door = Options {
        port: 0,
        local: true,
        require_key: false,
        self_signed: true,
        headless: true,
        lan: false,
        beside: Beside::ALL,
        ink: Default::default(),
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
        serve_with(
            id,
            &root.join("cache"),
            true,
            &door,
            false,
            &voices,
            false,
            &[],
            &stopped,
            &Headless,
            || Ok((root.clone(), root.clone())),
        )
    });
    result.unwrap();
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
