use super::*;
use crate::{stt::transcription_command, voices as library};
use std::time::Duration;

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
    let selected = selected_model_files(&files, &owners, Preparation::LinuxSpeechTranscription)?;
    assert_eq!(selected.len(), 4);
    assert_eq!(selected[3].path, Path::new(PARAKEET_ASSET));
    assert!(selected[..3].iter().all(|f| f.path != selected[3].path));
    let mut with_readme = records.clone();
    let mut readme = records.last().unwrap().clone();
    readme["path"] = json!(Path::new(PARAKEET_ASSET).with_file_name("README.md"));
    with_readme.push(readme);
    let parakeet = |records: &[serde_json::Value]| -> Result<usize> {
        Ok(selected_model_files(&parse(records)?, &owners, Preparation::ParakeetOnly)?.len())
    };
    assert_eq!(parakeet(&with_readme)?, 1);
    with_readme.remove(records.len() - 1);
    assert_eq!(
        parakeet(&with_readme).unwrap_err().to_string(),
        "Missing Parakeet asset"
    );
    with_readme.last_mut().unwrap()["components"] = json!(["stt", "tts"]);
    assert_eq!(
        parakeet(&with_readme).unwrap_err().to_string(),
        "Invalid Parakeet component tags"
    );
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
    let command = private_command(installed, &entry, cache, &paths, PrivateApi::Speech);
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
        let error = check_linux_requirements("2.39", "580.65.06", preparation, (2, 39, 0), || {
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
        assert!(selected_model_files(&parse(values)?, &owners, Preparation::ParakeetOnly).is_err());
    }
    let mut changed = asset.clone();
    changed["path"] = json!(PARAKEET_ASSET.replace("541d1f99", "00000000"));
    assert!(
        selected_model_files(&parse(vec![changed])?, &owners, Preparation::ParakeetOnly).is_err()
    );
    let mut changed = asset.clone();
    changed["profiles"] = json!(["other"]);
    assert!(
        selected_model_files(&parse(vec![changed])?, &owners, Preparation::ParakeetOnly).is_err()
    );
    for tags in [json!(null), json!("stt"), json!(["stt", "tts"])] {
        let mut changed = asset.clone();
        changed["components"] = tags;
        assert!(
            selected_model_files(&parse(vec![changed])?, &owners, Preparation::ParakeetOnly)
                .is_err()
        );
    }
    assert!(selected_model_files(&files, &["other".into()], Preparation::ParakeetOnly).is_err());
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
        TranscriptionBackend::Parakeet,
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
    assert_eq!(ids(small, None).len(), profiles::VOICES.len());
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
    let both = r#""languages":[{"code":"zh","title":"Chinese"},{"code":"en","title":"English"}]"#;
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
        let (model, selected) = profiles::Model(id).voiced(voice, language, &cache).unwrap();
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
    let model = profiles::Model("qwen3-tts:0.6b-customvoice");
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
        let (model, selected) = profiles::Model(id).voiced(voice, language, &cache).unwrap();
        let args = shlex::split(pipeline).unwrap();
        Voices::local(model.id(), selected, &cache).for_apps(model.id(), language.is_some(), &args)
    };
    let small = "qwen3-tts:0.6b-customvoice";
    let kitten = "kitten-tts:nano-0.8-int8";
    let qwen = profiles::VOICES.len();
    let kittens = profiles::KITTEN_VOICES.len() * 2;
    let catalog = profiles::catalog();
    let kokoro = |codes: &[char]| {
        catalog
            .kokoro
            .iter()
            .filter(|name| name.starts_with(codes))
            .count()
    };
    let en = kokoro(&['a', 'b']);
    let es = kokoro(&['e']);
    let phonon = catalog.phonon.len();
    for (id, voice, language, pipeline, startup, count) in [
        (small, None, None, "", "aiden", qwen),
        (small, Some("ONO_ANNA"), None, "", "ono_anna", qwen),
        (small, Some("ryan"), Some("de"), "", "ryan", qwen),
        (
            small,
            None,
            None,
            "--qwen3_tts_speaker serena",
            "serena",
            qwen,
        ),
        // Only the voices of the language that the run speaks, British English included.
        ("kokoro:82m", None, None, "", "default", en),
        ("kokoro:82m-9b", Some("bf_emma"), None, "", "bf_emma", en),
        ("kokoro:82m", Some("ef_dora"), None, "", "ef_dora", es),
        ("kokoro:82m-whisper", None, None, "", "default", en),
        (
            "kokoro:82m",
            None,
            None,
            "--kokoro_lang_code e",
            "default",
            0,
        ),
        // Each by its name and by its ID.
        (kitten, None, None, "", "default", kittens),
        (
            kitten,
            Some("Kiki"),
            None,
            "--kitten-voice=Luna",
            "luna",
            kittens,
        ),
        ("phonon:31m-en", None, None, "", "default", phonon),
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
    let model = profiles::Model("qwen3-tts:0.6b-customvoice");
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
            "../engines/mac.py",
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
    let list: serde_json::Value = serde_json::from_str(built_in.public.as_ref().unwrap()).unwrap();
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
            let (name, offered) = env.next().unwrap();
            assert_eq!(name, "BOUBOU_REALTIME_VOICES");
            let ids: Vec<(String, String)> =
                serde_json::from_str(offered.to_str().unwrap()).unwrap();
            assert_eq!(ids[0], ("ryan".into(), "Ryan".into()));
            assert_eq!(ids.len(), profiles::VOICES.len());
            assert!(ids.iter().all(|(id, name)| *id == name.to_lowercase()
                && profiles::VOICES.iter().any(|(given, _)| given == name)));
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
        let model = profiles::Model(id);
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
                "../engines/voice.py",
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
        let realtime = runner
            .get_envs()
            .find(|(key, _)| *key == "BOUBOU_REALTIME_VOICES")
            .unwrap()
            .1
            .unwrap()
            .to_str()
            .unwrap();
        assert!(!realtime.contains("granny"));
        assert!(!realtime.contains(voices.share.as_ref().unwrap().id()));
        let mut expected = [
            "BOUBOU_PUBLIC_VOICES",
            "BOUBOU_REALTIME_VOICES",
            "BOUBOU_SHARED_VOICE",
            reader,
        ];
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
                    "../engines/mac.py",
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
fn preset_and_explicit_voices_reach_the_packaged_runners() -> Result<()> {
    let cache = Path::new("");
    for (id, default, other) in [
        ("pocket-tts:english_2026-10", "marius", "lola"),
        ("kokoro:82m-9b", "bf_emma", "af_sky"),
    ] {
        let model = profiles::Model(id);
        for requested in [None, Some(other)] {
            let (_, selected) = match requested {
                Some(_) => model.voiced(requested, None, cache)?,
                None => model.stock_voice(default, None)?,
            };
            let voices = Voices::serve(model, selected, None, &[], cache);
            let expected = requested.unwrap_or(default);
            if let Some((_, stock)) = profiles::pocket(id) {
                assert_ne!(stock, expected);
                assert_eq!(
                    owners(id, &voices),
                    [id.to_owned(), format!("{id}/{expected}")]
                );
            }
            let mut worker = Command::new("python3");
            worker.args(["-I", "-B", "-c", r#"
import json, os, runpy, sys, tempfile
from pathlib import Path

model, default, expected, *extra = sys.argv[1:]
assert json.loads(os.environ["BOUBOU_PUBLIC_VOICES"])["voices"][0]["id"] == expected
assert not set(os.environ).intersection({"BOUBOU_KEY", "BOUBOU_LINK_KEY", "BOUBOU_VOICE", "BOUBOU_VOICES"})
cuda = runpy.run_path("../engines/cuda.py")
voice = cuda["voice"]
preset = next(p for p in json.loads(Path("../engines/runtimes.json").read_text()) if p["id"] == model)
pocket = preset["tts"].startswith("pocket-tts:")
def asset(repo, name="config.json"):
    return f"hub/{repo}/snapshots/pinned/{name}"

# The Mac runner also supports aliases. The CUDA runner ships only the base profiles.
for mac in (True, False):
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        profile = "reader" if mac else preset["tts"]
        voice.__file__ = str(root / "voice.py")
        (root / "runtimes.json").write_text(json.dumps([dict(preset, id=profile, voice=default)]))
        files = ([asset("models--mlx-community--" + preset["llm"]), asset("models--mlx-community--" + preset["stt"])]
                 if mac else [asset(cuda["LLM"], "model.gguf")])
        files.append(asset("models--kyutai--pocket-tts-without-voice-cloning",
                           "languages/english_2026-10/embeddings/alba.safetensors") if pocket else
                     asset("models--mlx-community--Kokoro-82M-bf16" if mac else "models--hexgrad--Kokoro-82M"))
        manifest = root / "models.json"
        manifest.write_text(json.dumps([dict(path=path, profiles=[profile]) for path in files]))
        args = (profile, root / "cache", manifest, root)
        options = voice.arguments(*args) if mac else cuda["arguments"](*args)[0]
        flag = "--pocket-tts-voice" if pocket else "--kokoro-voice"
        assert sum(arg.replace("_", "-") == flag for arg in options) == 1
        assert sum(arg.replace("_", "-") == flag for arg in extra) == 1
        assert voice.option([*options, *extra], flag) == expected
        if not pocket:
            assert voice.option([*options, *extra], "--kokoro-lang-code") == expected[0]
"#, id, default, expected]);
            for key in [
                "BOUBOU_KEY",
                "BOUBOU_LINK_KEY",
                "BOUBOU_VOICE",
                "BOUBOU_VOICES",
            ] {
                worker.env(key, "private");
            }
            voices.configure(&mut worker, id, cache, false, &[]);
            let output = worker.output()?;
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
    Ok(())
}

#[test]
fn a_voice_reaches_the_pipeline_with_its_language() {
    let cache = std::env::temp_dir().join(format!("boubou-speech-{}", std::process::id()));
    library::keep(&cache.join("voices"), "mom", "zh");
    library::keep(&cache.join("voices"), "nok", "th");
    let options = |id, name, language, expected| {
        let (model, voice) = profiles::Model(id)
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
    library::keep(&voices, "kat", "yue");
    assert!(clones(&cache).contains(&("kat".into(), "Cantonese")));
    assert_eq!(local(small), [small, VOXCPM, OMNIVOICE]);
    assert_eq!(
        ["Chinese", "Thai", "Cantonese"].map(reader),
        [Reader::Qwen, Reader::VoxCpm, Reader::OmniVoice]
    );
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
    let mut records: Vec<_> = paths
        .into_iter()
        .map(|path| {
            json!({
                "path": path, "url": "https://example.invalid/file", "size": 1, "sha256": "fake",
                "profiles": [POCKET_SPEECH_PROFILE], "components": ["tts"]
            })
        })
        .collect();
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
        assert!(selected_model_files(&parse(values)?, &owners, Preparation::PocketSpeech).is_err());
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
            assert!(selected_model_files(&files, &bad, Preparation::SpeechTranscription).is_err());
        }
        for index in [0, pocket_speech_manifest_fixture().len()] {
            let mut missing = records.clone();
            missing.remove(index);
            assert!(
                selected_model_files(&parse(&missing)?, &owners, Preparation::SpeechTranscription)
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
                selected_model_files(&parse(&extra)?, &owners, Preparation::SpeechTranscription)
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
        assert!(selected_model_files(&parse(values)?, &owners, Preparation::WhisperOnly).is_err());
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
    let (url, server) = crate::test_support::serve_sequence(&[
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
    let grouped = file(r#", "profiles":["chattts:whisper","qwen3-tts:0.6b-customvoice-whisper"]"#);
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
            &Voices::serve(profiles::Model(id), voice, None, &[], &cache),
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
