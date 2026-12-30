//! Exercise record handling with isolated synthetic metadata and no Hub or workers.
use boubou_runtime::models::pin::{
    Manifest, Origin, Part, Record,
    hub::{Choice, Local},
};
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

fn run(home: &Path, args: &[&str], status: i32) -> Output {
    let out = Command::new(env!("CARGO_BIN_EXE_boubou"))
        .current_dir(home)
        .arg("--cache-dir")
        .arg(home.join("cache"))
        .args(args)
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(status), "{args:?}: {error}");
    assert!(!error.contains("private-user-input"), "{error}");
    out
}

fn record(reader: &str, variant: &str, files: &[(&str, &str)], voices: &[&str]) -> Record {
    Manifest {
        reader: reader.into(),
        variant: variant.into(),
        sources: vec![Origin {
            repo: "org/demo".into(),
            revision: "1".repeat(40),
        }],
        files: files
            .iter()
            .map(|&(role, path)| Part {
                role: role.into(),
                source: 0,
                path: path.into(),
                size: 1234,
                sha256: "a".repeat(64),
            })
            .collect(),
        voices: voices.iter().map(|s| s.to_string()).collect(),
    }
    .record()
    .unwrap()
}

fn vad() -> Record {
    record("silero", "16k", &[("graph", "silero_vad.onnx")], &[])
}

#[test]
fn reissue_is_local_deterministic_and_never_replaces_a_file() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let record = vad();
    // Seed the stored mapping by SHA-256 of the pin. No model download or launch is needed.
    let store = home.join("cache/qwen/records");
    fs::create_dir_all(&store).unwrap();
    let mapping = store.join("1a93ecc2a41ce9ecc286585232e28d8ac3c28a913dc622cad75a2ae9120f3a6a");
    fs::write(&mapping, serde_json::to_vec(&record).unwrap()).unwrap();
    let stdout = run(home, &["pin", &record.id], 0);
    assert_eq!(Record::parse(&stdout.stdout).unwrap(), record);
    assert!(String::from_utf8_lossy(&stdout.stderr).contains("Selected silero/16k"));
    assert_eq!(
        run(home, &["pin", &record.id, "-o", "-"], 0).stdout,
        stdout.stdout
    );
    let save = ["pin", &record.id, "-o", "frozen record.json"];
    assert!(run(home, &save, 0).stdout.is_empty());
    assert!(run(home, &save, 1).stdout.is_empty());
    assert_eq!(
        fs::read(home.join("frozen record.json")).unwrap(),
        stdout.stdout
    );
    assert!(
        run(home, &["pin", &record.id, "--voice", "new"], 2)
            .stdout
            .is_empty()
    );
    let before = run(home, &["list", "--pins"], 0);
    assert_eq!(String::from_utf8_lossy(&before.stdout).trim(), record.id);
    // A stored ID alone cannot identify which Hub request selected it.
    let source = "hf.co/org/demo";
    let page = "https://huggingface.co/ORG/Demo/tree/main";
    let miss = run(home, &["doctor", source], 1);
    assert!(miss.stdout.is_empty());
    let request = Choice {
        source: source.into(),
        voices: vec![],
    };
    let name = Local::open(&home.join("cache"), request).unwrap();
    name.remember(&record.id, &|| Ok(())).unwrap();
    let report = run(home, &["doctor", page], 1);
    assert!(String::from_utf8_lossy(&report.stdout).contains(&record.id));
    let bad = run(
        home,
        &["run", page, "--backend", "unknown", "private-user-input"],
        2,
    );
    assert!(String::from_utf8_lossy(&bad.stderr).contains("Unsupported backend"));

    run(home, &["forget", &record.id], 0);
    assert!(run(home, &["doctor", page], 1).stdout.is_empty());
    assert!(run(home, &["list", "--pins"], 0).stdout.is_empty());
    assert!(run(home, &["forget", "../bad"], 2).stdout.is_empty());
    assert!(!mapping.exists());
    let missing = run(home, &["doctor", &record.id], 1);
    assert!(String::from_utf8_lossy(&missing.stderr).contains("pull --offline @file"));
    let missing = run(
        home,
        &["run", &record.id, "private-user-input", "--offline"],
        1,
    );
    let error = String::from_utf8_lossy(&missing.stderr);
    assert!(!error.contains("Run online"));
    assert!(
        error.contains("pull --offline @file --cache-dir"),
        "{error}"
    );
    let inspected = run(home, &["doctor", "@frozen record.json"], 1);
    assert!(String::from_utf8_lossy(&inspected.stdout).contains("graph: [0] silero_vad.onnx"));
    assert!(!mapping.exists());
}

#[test]
fn invalid_option_or_input_never_stages_a_pin_or_publishes_output() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let speech = record(
        "kokoro",
        "en",
        &[
            ("graph", "onnx/model_int8.onnx"),
            ("tokenizer", "tokenizer.json"),
            ("voice", "voices/af_sol.bin"),
            ("voice", "voices/bm_bob.bin"),
        ],
        &["First Voice", "Second Voice"],
    );
    let mut bad = vad();
    bad.id = speech.id.clone();
    for (name, record) in [
        ("bad", bad),
        (
            "text",
            record(
                "gguf",
                "new:4096:2048:16:16:4:128:128:32000:15:256:0:0",
                &[("weights", "model-Q4_K_M.gguf")],
                &[],
            ),
        ),
        ("vad", vad()),
        ("speech", speech),
        (
            "stt",
            record("whisper", "tiny", &[("weights", "ggml-tiny.bin")], &[]),
        ),
        (
            "llm",
            record("qwen35", "2b", &[("weights", "model-Q4_K_M.gguf")], &[]),
        ),
    ] {
        fs::write(home.join(name), serde_json::to_vec(&record).unwrap()).unwrap();
    }
    fs::write(home.join("private-user-input"), b"not audio").unwrap();
    fs::write(home.join("existing.wav"), b"keep").unwrap();
    for args in [
        &["doctor", "@bad"][..],
        &["pull", "--offline", "@bad"],
        &["run", "@bad", "private-user-input"],
        &["run", "@llm", "  "],
        &["run", "@text", "  "],
        &["run", "@llm", "--backend", "wrong", "private-user-input"],
        &["run", "@speech", "--voice", "unknown", "private-user-input"],
        &[
            "run",
            "@speech",
            "--voice",
            "Second Voice",
            &"声".repeat(4097),
        ],
        &["run", "@vad", "--voice", "invalid", "private-user-input"],
        &["run", "@vad", "private-user-input"],
        &["run", "@vad", "private-user-input", "-o", "out.wav"],
        &["run", "@stt", "private-user-input"],
        &[
            "run",
            "qwen3.5:2b",
            "--backend",
            "wrong",
            "private-user-input",
        ],
        &["run", "qwen3.5:2b", "--voice", "alba", "private-user-input"],
        &["pin", "unknown"],
        &["pin", "phonon:31m-en", "--voice", "Missing="],
        &["pin", "phonon:31m-en", "--voice", "Name=http://invalid"],
        &["pin", "http://huggingface.co/org/Export"],
        &["pin", "hf.co/org/Export@main"],
        &["pin", "hf.co/org/Export:Q99_K"],
        &["run", "hf.co/org/Export:latest", "private-user-input"],
        &["pin", "phonon"],
        &[
            "pin",
            "phonon",
            "--voice",
            "hf.co/org/voices/voices/a.safetensors",
        ],
        &[
            "pin",
            "phonon",
            "--voice",
            "A=hf.co/org/one/voices/a.safetensors",
            "--voice",
            "B=hf.co/org/two/voices/b.safetensors",
        ],
        &[
            "pin",
            "hf.co/org/Export",
            "--voice",
            "A=af_sol",
            "--voice",
            "A=bm_bob",
        ],
        &["run", "phonon", "--voice", "A=af_sol", "private-user-input"],
        &["doctor", "phonon", "--voice", "A=af_sol"],
        &["pull", "phonon", "--offline", "--voice", "Missing="],
        &["doctor", "@"],
        &["pull", "hf.co/org/Export@main"],
    ] {
        assert!(run(home, args, 2).stdout.is_empty(), "{args:?}");
    }
    for args in [
        &["run", "hf.co/org/Export", "--offline", "private-user-input"][..],
        &["pull", "hf.co/org/Export", "--offline"],
        &["doctor", "hf.co/org/Export"],
    ] {
        let result = run(home, args, 1);
        assert!(result.stdout.is_empty());
        assert!(String::from_utf8_lossy(&result.stderr).contains("boubou pull hf.co/org/Export"));
    }
    let output = run(
        home,
        &["run", "@speech", "private-user-input", "-o", "existing.wav"],
        1,
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("already exists"));
    assert_eq!(fs::read(home.join("existing.wav")).unwrap(), b"keep");
    assert!(!home.join("out.wav").exists());

    let doctor = run(home, &["doctor", "@speech", "--voice", "Second Voice"], 1);
    let info = String::from_utf8(doctor.stdout).unwrap();
    assert!(info.contains("Reader: speech"));
    assert!(info.contains("hf.co/org/demo@"));
    assert!(info.contains("Speakers: First Voice (default), Second Voice"));
    let alias = run(home, &["doctor", "qwen3.5:2b"], 1);
    let report = String::from_utf8(alias.stdout).unwrap();
    assert!(report.contains("Qwen3.5-2B-Q4_K_M"));
    assert!(report.contains("Chat: text and function calls"));
    let text = run(home, &["doctor", "@text"], 1);
    let report = String::from_utf8(text.stdout).unwrap();
    assert!(report.contains("gguf/new") && report.contains("Chat: text only"));
    assert!(!home.join("cache").exists());
}

// Built-in models already reuse the desktop app's verified files this way.
#[cfg(unix)]
#[test]
fn an_offline_run_imports_pinned_files_from_the_desktop_cache() {
    use std::os::unix::fs::PermissionsExt;
    if !boubou_runtime::models::pin::supported() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    let program = home.join("boubou");
    fs::copy(env!("CARGO_BIN_EXE_boubou"), &program).unwrap();
    let worker = home.join("boubou-onnx");
    fs::write(&worker, "#!/bin/sh\nexit 1\n").unwrap();
    fs::set_permissions(&worker, fs::Permissions::from_mode(0o700)).unwrap();

    let digest = "ca978112ca1bbdcafac231b39a23dc4da786eff8147c4e72b9807785afee48bb";
    let mut manifest = vad().manifest().unwrap();
    manifest.files[0].size = 1;
    manifest.files[0].sha256 = digest.into();
    let record = manifest.record().unwrap();
    fs::write(home.join("vad.json"), serde_json::to_vec(&record).unwrap()).unwrap();
    let (data, cache) = if cfg!(target_os = "macos") {
        ("Library/Application Support", "Library/Caches")
    } else {
        ("data", "cache")
    };
    let blobs = home.join(data).join("boubou/desktop/qwen/blobs");
    fs::create_dir_all(&blobs).unwrap();
    fs::write(blobs.join(digest), b"a").unwrap();
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: 16_000,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut wav = hound::WavWriter::create(home.join("speech.wav"), spec).unwrap();
    wav.write_sample(0i16).unwrap();
    wav.finalize().unwrap();

    let out = Command::new(program)
        .current_dir(&home)
        .env_remove("BOUBOU_HOME")
        .env("HOME", &home)
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .args(["run", "@vad.json", "speech.wav", "--offline"])
        .output()
        .unwrap();
    // The one-byte fixture is no graph. It fails inspection after the import.
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(error.contains("do not match this reader"), "{error}");
    let imported = home.join(cache).join("boubou/qwen/blobs").join(digest);
    assert!(imported.is_file());
}
