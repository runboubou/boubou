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
    let error =
        Server::start_transcription(command, Duration::from_millis(600), &AtomicBool::new(false))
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
            concat!(env!("CARGO_MANIFEST_DIR"), "/../engines/voice.py"),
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
                    "workers::unix::tests::runner_lifetime_follows_its_rust_parent",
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
                        if error.kind() == ErrorKind::WouldBlock && Instant::now() < deadline =>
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
    let mut voice = Voice::default();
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
#[cfg(target_os = "linux")]
#[test]
fn the_packaged_language_model_is_private_to_its_linux_runner() {
    let output = Command::new("python3")
        .args([
            "-I",
            "-B",
            concat!(env!("CARGO_MANIFEST_DIR"), "/../engines/test_cuda.py"),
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
                concat!(env!("CARGO_MANIFEST_DIR"), "/../engines/voice.py"),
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
            concat!(env!("CARGO_MANIFEST_DIR"), "/../engines/voice.py"),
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
            concat!(env!("CARGO_MANIFEST_DIR"), "/../engines/voice.py"),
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
