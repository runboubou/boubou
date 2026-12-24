use super::super::tests::{audio, heard, receive, send, session};
use super::*;
use crate::{Recordings, from_files};
use std::{
    net::TcpStream, os::unix::process::CommandExt, path::PathBuf, process::Command, sync::Arc,
    thread,
};
use tungstenite::WebSocket;

type Socket = WebSocket<TcpStream>;
type Script = fn(&mut Socket);

/// Confirms the turn detection as the runner does.
fn set_up(socket: &mut Socket) {
    let update = receive(socket);
    assert_eq!(update["type"], "session.update");
    let audio = &update["session"]["audio"];
    let detection = &audio["input"]["turn_detection"];
    assert_eq!(detection["interrupt_response"], false);
    assert_eq!(detection["silence_duration_ms"], 30_000);
    send(
        socket,
        json!({"type":"session.updated","session":{"audio":audio}}),
    );
}

/// Takes one turn and returns how many appends it had.
fn turn(socket: &mut Socket) -> usize {
    let mut appends = 0;
    loop {
        match receive(socket)["type"].as_str().unwrap() {
            "input_audio_buffer.append" => appends += 1,
            "boubou.input_audio_boundary" => return appends,
            other => panic!("Unexpected {other}"),
        }
    }
}

fn created(id: &str) -> Value {
    json!({"type":"response.created","response":{"id":id}})
}

fn done(id: &str, status: &str) -> Value {
    json!({"type":"response.done","response":{"id":id,"status":status}})
}

/// Runs `turns` turns of 200 ms against a scripted runner that outlives them. `patience` is
/// how long the start and then each gap may take.
fn run(
    turns: usize,
    patience: (Duration, Duration),
    stopped: &AtomicBool,
    script: impl FnOnce(&mut Socket) + Send + 'static,
) -> Result<()> {
    let (mut session, runner) = session(script);
    let mut server = Server {
        address: session.connection.peer_addr().unwrap(),
        channel: None,
        child: Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap(),
        output: Arc::default(),
        readers: Vec::new(),
        stopped: false,
        stuck: Arc::default(),
    };
    let recordings = Recordings {
        turns: vec![vec![5; 3_200]; turns],
        output: None,
    };
    let result = FileTurns::new(&mut server, &mut session, stopped).and_then(|mut files| {
        (files.start, files.idle) = patience;
        from_files(&recordings, &mut files, stopped)
    });
    drop(session);
    runner.join().unwrap();
    result
}

const LONG: Duration = Duration::from_secs(10);
const SHORT: Duration = Duration::from_millis(300);

#[test]
fn each_recording_is_sent_after_the_reply_to_the_one_before() {
    run(2, (LONG, LONG), &AtomicBool::new(false), |socket| {
        set_up(socket);
        for id in ["r1", "r2"] {
            assert_eq!(turn(socket), 2);
            send(socket, json!({"type":"input_audio_buffer.speech_started"}));
            send(socket, heard("hello"));
            send(socket, created(id));
            send(socket, audio(id, &[1, 2]));
            // The next recording must not come before the reply is complete.
            socket
                .get_ref()
                .set_read_timeout(Some(Duration::from_millis(100)))
                .unwrap();
            assert!(socket.read().is_err());
            socket.get_ref().set_read_timeout(Some(LONG)).unwrap();
            send(socket, done(id, "completed"));
        }
    })
    .unwrap();
}

#[test]
fn a_turn_without_a_complete_spoken_reply_fails() {
    let reply = |status: &'static str| vec![created("r"), audio("r", &[1]), done("r", status)];
    let failed = json!({"type":"conversation.item.input_audio_transcription.failed",
        "error":{"message":"too noisy"}});
    for (events, problem) in [
        (vec![heard(" ")], NO_SPEECH),
        (vec![failed], "too noisy"),
        (reply("cancelled"), "status: cancelled"),
        (reply("incomplete"), "status: incomplete"),
        (reply("failed"), "status: failed"),
        (
            vec![created("r"), done("r", "completed")],
            "The reply has no speech",
        ),
        (
            vec![json!({"type":"error","error":{"type":"response_failed","message":"broken"}})],
            "broken",
        ),
    ] {
        let error = run(1, (LONG, LONG), &AtomicBool::new(false), move |socket| {
            set_up(socket);
            turn(socket);
            for event in events {
                send(socket, event);
            }
            // Until the conversation ends.
            let _ = socket.read();
        })
        .unwrap_err();
        assert!(error.to_string().contains(problem), "{error:#}");
    }
}

#[test]
fn a_silent_runner_does_not_hang_the_command() {
    let cases: [(Script, (Duration, Duration), &str); 3] = [
        (
            |socket| {
                receive(socket);
            },
            (SHORT, LONG),
            "did not get ready",
        ),
        (
            |socket| {
                set_up(socket);
                turn(socket);
            },
            (SHORT, LONG),
            NO_SPEECH,
        ),
        (
            |socket| {
                set_up(socket);
                turn(socket);
                send(socket, heard("hello"));
            },
            (LONG, SHORT),
            "The reply stalled",
        ),
    ];
    for (script, patience, problem) in cases {
        let began = Instant::now();
        let error = run(1, patience, &AtomicBool::new(false), move |socket| {
            script(socket);
            let _ = socket.read();
        })
        .unwrap_err();
        assert!(error.to_string().contains(problem), "{error:#}");
        assert!(began.elapsed() < LONG / 2, "{problem}");
    }
}

#[test]
fn a_long_reply_may_take_longer_than_one_gap() {
    let gap = Duration::from_secs(1);
    run(1, (LONG, gap), &AtomicBool::new(false), |socket| {
        set_up(socket);
        turn(socket);
        send(socket, created("r"));
        for _ in 0..4 {
            thread::sleep(Duration::from_millis(350));
            send(socket, audio("r", &[1]));
        }
        send(socket, done("r", "completed"));
    })
    .unwrap();
}

#[test]
fn cancelling_stops_the_reply() {
    let stopped = Arc::new(AtomicBool::new(false));
    let cancel = Arc::clone(&stopped);
    let error = run(1, (LONG, LONG), &stopped, move |socket| {
        set_up(socket);
        turn(socket);
        send(socket, created("r"));
        // Read before the flag is set.
        thread::sleep(Duration::from_millis(200));
        cancel.store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(receive(socket)["type"], "response.cancel");
    })
    .unwrap_err();
    assert!(error.is::<crate::Cancelled>());
}

#[test]
fn a_runner_that_keeps_its_own_turn_detection_is_refused() {
    let error = run(1, (LONG, LONG), &AtomicBool::new(false), |socket| {
        receive(socket);
        let audio =
            json!({"input":{"turn_detection":{"type":"server_vad","interrupt_response":true}}});
        send(
            socket,
            json!({"type":"session.updated","session":{"audio":audio}}),
        );
        let _ = socket.read();
    })
    .unwrap_err();
    assert!(error.to_string().contains("did not accept"), "{error:#}");
}

/// A whole runner process that answers every turn with its number, 2,400 samples long.
const RUNNER: &str = r#"
import base64, hashlib, json, os, socket, struct, subprocess, sys, time
mode, pid_file = sys.argv[1:3]
with os.fdopen(int(os.environ.pop("BOUBOU_RUNNER_FD")), "rb") as pipe:
    pipe.read()
listener = socket.socket(fileno=int(os.environ.pop("BOUBOU_RUNNER_SOCKET")))
# A native helper that must not stay behind.
helper = subprocess.Popen(["sleep", "60"])
with open(pid_file, "w") as file:
    file.write(f"{os.getpid()} {helper.pid}")
listener.listen()
peer = listener.accept()[0]
stream = peer.makefile("rb")
headers = {}
assert stream.readline().startswith(b"GET /v1/realtime")
while (line := stream.readline().strip()):
    name, value = line.split(b":", 1)
    headers[name.lower()] = value.strip()
accept = base64.b64encode(hashlib.sha1(
    headers[b"sec-websocket-key"] + b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11").digest())
peer.sendall(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n"
    b"Connection: Upgrade\r\nSec-WebSocket-Accept: " + accept + b"\r\n\r\n")

def send(event):
    data = json.dumps(event).encode()
    size = bytes([len(data)]) if len(data) < 126 else b"\x7e" + struct.pack(">H", len(data))
    peer.sendall(b"\x81" + size + data)

def receive():
    head = stream.read(2)
    if len(head) < 2 or head[0] & 15 == 8:
        sys.exit(0)
    size = head[1] & 127
    if size == 126:
        size = struct.unpack(">H", stream.read(2))[0]
    mask, data = stream.read(4), stream.read(size)
    return json.loads(bytes(byte ^ mask[i % 4] for i, byte in enumerate(data)))

session = {"id": "s", "audio": {"input": {}, "output": {}}}
send({"type": "session.created", "session": session})
turn = 0
while True:
    event = receive()
    if event["type"] == "session.update":
        for side, values in event["session"]["audio"].items():
            session["audio"][side].update(values)
        send({"type": "session.updated", "session": session})
    elif event["type"] == "boubou.input_audio_boundary":
        turn += 1
        send({"type": "conversation.item.input_audio_transcription.completed", "transcript": "hi"})
        send({"type": "response.created", "response": {"id": f"r{turn}"}})
        pcm = base64.b64encode(struct.pack("<h", turn) * 2400).decode()
        send({"type": "response.output_audio.delta", "response_id": f"r{turn}", "delta": pcm})
        if turn == 2 and mode == "die":
            print("out of memory", file=sys.stderr)
            helper.kill()
            # The connection closes a moment before the process exits.
            peer.shutdown(socket.SHUT_RDWR)
            time.sleep(0.5)
            os._exit(3)
        if turn == 2 and mode == "wait":
            open(pid_file + ".waiting", "w").close()
            time.sleep(60)
        send({"type": "response.done", "response": {"id": f"r{turn}", "status": "completed"}})
"#;

fn whole_run(mode: &str) -> (Result<()>, Option<Vec<i16>>) {
    let folder = std::env::temp_dir().join(format!("boubou-files-{mode}-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let (output, pids): (PathBuf, PathBuf) = (folder.join("reply.wav"), folder.join("pids"));
    std::fs::write(&output, "the reply of an earlier run").unwrap();
    let stopped = Arc::new(AtomicBool::new(false));
    let cancel = (mode == "wait").then(|| {
        let (stopped, waiting) = (Arc::clone(&stopped), folder.join("pids.waiting"));
        thread::spawn(move || {
            let until = Instant::now() + LONG;
            while !waiting.exists() && Instant::now() < until {
                thread::sleep(Duration::from_millis(10));
            }
            stopped.store(true, std::sync::atomic::Ordering::SeqCst);
        })
    });
    let mut command = Server::command("python3");
    command.args(["-I", "-B", "-c", RUNNER, mode]).arg(&pids);
    let (mut server, mut session) = Server::start(command, LONG, false, &stopped).unwrap();
    let recordings = Recordings {
        turns: vec![vec![5; 3_200]; 2],
        output: Some(output.clone()),
    };
    let result = FileTurns::new(&mut server, &mut session, &stopped)
        .and_then(|mut files| from_files(&recordings, &mut files, &stopped));
    server.stop().unwrap();
    for pid in std::fs::read_to_string(&pids).unwrap().split(' ') {
        let pid: libc::pid_t = pid.parse().unwrap();
        // A container may leave a zombie behind, which no longer runs.
        let gone = unsafe { libc::kill(pid, 0) } != 0
            || std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .is_ok_and(|stat| stat.contains(") Z "));
        assert!(gone, "{mode}: process {pid} still runs");
    }
    if let Some(cancel) = cancel {
        cancel.join().unwrap();
    }
    let saved = output.exists().then(|| {
        hound::WavReader::open(&output)
            .unwrap()
            .into_samples()
            .collect::<Result<_, _>>()
            .unwrap()
    });
    std::fs::remove_dir_all(&folder).unwrap();
    (result, saved)
}

#[test]
fn a_whole_run_saves_both_replies_in_order_and_leaves_no_process() {
    let (result, saved) = whole_run("answer");
    result.unwrap();
    assert_eq!(saved.unwrap(), [[1; 2_400], [2; 2_400]].concat());
}

#[test]
fn a_runner_that_dies_during_a_reply_is_reported_and_nothing_is_saved() {
    let (result, saved) = whole_run("die");
    let error = result.unwrap_err().to_string();
    assert!(error.contains("exit status: 3"), "{error}");
    assert_eq!(saved, None);
}

#[test]
fn cancelling_a_reply_saves_nothing_and_leaves_no_process() {
    let (result, saved) = whole_run("wait");
    assert!(result.unwrap_err().is::<crate::Cancelled>());
    assert_eq!(saved, None);
}
