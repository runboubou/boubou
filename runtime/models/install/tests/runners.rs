use super::*;
use std::time::Duration;

#[test]
fn transcription_command_preserves_prepared_paths_and_is_offline() {
    let installed = Path::new("/installed runtime");
    let entry = Path::new("/package/qwen/mac.py");
    let cache = Path::new("/cache root");
    let paths: Vec<PathBuf> = (0..10)
        .map(|index| PathBuf::from(format!("hub/snapshot/file-{index}")))
        .collect();
    let backend = TranscriptionBackend::Whisper;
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
        TranscriptionBackend::Whisper,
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
            TranscriptionBackend::Whisper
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
        TranscriptionBackend::Parakeet,
    )?;
    let speech_args: Vec<_> = speech.get_args().collect();
    let stt_args: Vec<_> = transcription.get_args().collect();
    assert!(speech_args.contains(&speech_entry.as_os_str()));
    assert!(speech_args.ends_with(&paths[..3].iter().map(|p| p.as_os_str()).collect::<Vec<_>>()));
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
            TranscriptionBackend::Parakeet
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
            TranscriptionBackend::Whisper
        )
        .is_err()
    );
    Ok(())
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
            TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_millis(200))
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
fn speech_start_checks_cancellation_before_preparation() {
    let stopped = std::sync::atomic::AtomicBool::new(true);
    let error = start_speech(Path::new("/unused"), true, &stopped)
        .err()
        .expect("cancelled startup must fail");
    assert!(error.is::<crate::Cancelled>());
}

#[test]
fn speech_command_preserves_prepared_paths_and_is_offline() {
    let installed = Path::new("/installed runtime");
    let entry = Path::new("/package/qwen/mac.py");
    let cache = Path::new("/cache root");
    let paths: Vec<PathBuf> = (0..3)
        .map(|index| PathBuf::from(format!("hub/snapshot/file-{index}")))
        .collect();
    let command = private_command(installed, entry, cache, &paths, PrivateApi::Speech);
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
