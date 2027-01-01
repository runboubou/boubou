//! What the real binary offers, and refuses before it touches anything.

use boubou_runtime::test_support::passed_alone;
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

/// `boubou` with a cache that nothing here may create.
struct Boubou {
    program: PathBuf,
    cache: PathBuf,
}

impl Boubou {
    fn new(test: &str) -> Self {
        let cache = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("commands-{test}-{}", std::process::id()));
        Self {
            program: env!("CARGO_BIN_EXE_boubou").into(),
            cache,
        }
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(&self.program)
            .arg("--cache-dir")
            .arg(&self.cache)
            .args(args)
            .output()
            .unwrap()
    }

    /// Runs `args`, which has to fail with status `code`, and returns what it says.
    fn fails(&self, args: &[&str], code: i32) -> String {
        let output = self.run(args);
        let error = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(code), "{args:?}: {error}");
        assert!(!self.cache.exists(), "{args:?}");
        error
    }
}

#[test]
fn refused_commands_and_options_leave_no_cache() {
    let boubou = Boubou::new("refused");
    let version = boubou.run(&["--version"]);
    assert!(version.status.success() && version.stdout.starts_with(b"boubou "));
    let help = boubou.run(&[]);
    assert!(help.status.success());
    let help = String::from_utf8(help.stdout).unwrap();
    assert!(
        help.contains("Usage: boubou") && !help.contains('\u{1b}'),
        "{help}"
    );
    for command in [
        "run", "realtime", "pin", "forget", "serve", "pull", "doctor", "list",
    ] {
        assert!(help.contains(&format!("  {command} ")), "{help}");
    }
    // A redirected invocation must fail before preparing models or opening devices.
    assert!(
        boubou
            .fails(&["realtime"], 2)
            .contains("interactive terminal")
    );
    for retired in ["ask", "devices", "clone", "voices"] {
        assert!(!help.contains(&format!("  {retired} ")), "{help}");
    }
    for args in [
        &["clone"][..],
        &["voices"],
        &["--voices-dir", ".", "list"],
        &["run"],
        &["ask", "kokoro:82m", "photo.png", "What is here?"],
        &["devices"],
        &["serve", "unknown"],
        &["serve", "--apis", "speech,speech"],
        &["pull", "unknown-model"],
        &["doctor"],
        &["serve", "--lan"],
        &["serve", "--apis", "generation,generation"],
        &["serve", "--apis", "chat"],
        &["serve", "--voice", "alba"],
        &["serve", "--language", "en"],
    ] {
        boubou.fails(args, 2);
    }
}

#[test]
fn a_closed_pipe_is_a_write_error_for_list_and_bare_help() {
    for args in [&["list"][..], &[]] {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let out = Command::new(env!("CARGO_BIN_EXE_boubou"))
            .args(args)
            .stdout(writer)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        assert!(!String::from_utf8_lossy(&out.stderr).contains("panic"));
    }
}

#[test]
fn the_cli_checks_each_model_and_has_no_conversation_profiles() {
    if passed_alone() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let suffix = std::env::consts::EXE_SUFFIX;
    let boubou = Boubou {
        program: dir.path().join(format!("boubou{suffix}")),
        cache: dir.path().join("repair area"),
    };
    fs::copy(env!("CARGO_BIN_EXE_boubou"), &boubou.program).unwrap();
    let error = boubou.fails(&["doctor", "whisper-tiny"], 1);
    assert!(
        error.contains("boubou-whisper") && !error.contains("boubou pull"),
        "{error}"
    );

    // Doctor checks for sibling executables without launching them.
    for worker in ["onnx", "pocket", "whisper", "llama", "candle"] {
        let path = dir.path().join(format!("boubou-{worker}{suffix}"));
        #[cfg(unix)]
        boubou_runtime::test_support::write_program(&path, "#!/bin/sh\nexit 1\n");
        #[cfg(windows)]
        fs::write(path, b"unused").unwrap();
    }
    let listed = boubou.run(&["list"]);
    assert!(listed.status.success());
    let listed = String::from_utf8(listed.stdout).unwrap();
    let ids: Vec<_> = listed.lines().collect();
    for id in [
        "pocket-tts:english_2026-10",
        "whisper-large-v3-turbo",
        "whisper-base",
        "Qwen3.5-4B-Q4_K_M",
        "earshot:1.2",
        "silero-vad:5",
        "smart-turn:3.2",
    ] {
        assert!(ids.contains(&id), "{id}: {ids:?}");
    }
    for id in ids {
        if id == "earshot:1.2" {
            assert!(boubou.run(&["doctor", id]).status.success());
            assert!(boubou.run(&["pull", id, "--offline"]).status.success());
            assert!(!boubou.cache.exists());
            continue;
        }
        let error = boubou.fails(&["doctor", id], 1);
        assert!(
            error.contains(&format!("`boubou pull {id} --cache-dir "))
                && error.contains("repair area"),
            "{error}"
        );
    }
    for args in [
        &["doctor", "whisper-base", "--backend", "xn"][..],
        &["pull", "whisper-base", "--voice", "alba"],
        &["pull", "pocket-tts:english_2026-10", "--voice", "default"],
    ] {
        boubou.fails(args, 1);
    }
    let error = boubou.fails(
        &[
            "doctor",
            "pocket-tts:english_2026-10",
            "--backend",
            "xn",
            "--voice",
            "alba",
        ],
        1,
    );
    assert!(
        error.contains("boubou pull pocket-tts:english_2026-10 --backend xn --voice alba"),
        "{error}"
    );
    let voice = "The Thing Under the Stairs";
    let error = boubou.fails(&["doctor", "phonon:31m-en", "--voice", voice], 1);
    assert!(
        error.contains(&format!("boubou pull phonon:31m-en --voice \"{voice}\"")),
        "{error}"
    );
    for args in [
        &["serve", "pocket-tts:english_2026-10"][..],
        &["serve", "kokoro:82m", "--headless"],
        &["serve", "--runner", "bin"],
        &["serve", "--stt", "whisper"],
        &["serve", "--share-voice", "granny"],
    ] {
        boubou.fails(args, 2);
    }
}

#[test]
fn run_rejects_invalid_choices_and_input_before_fetching() {
    let boubou = Boubou::new("run");
    let speech = "kitten-tts:nano-0.8-int8";
    let chat = "Qwen3.5-2B-Q4_K_M";
    for args in [
        &["run", "unknown", "private"][..],
        &["run", chat, "--backend", "other", "private"],
        &["run", chat, "--voice", "alba", "private"],
        &["run", chat, "private", "-o", "-"],
        &["run", chat, "  "],
        &["run", chat, "extra", "private"],
        &["run", chat, "--private"],
        &["run", chat, "--offline=private"],
        &["run", chat, "--help=private"],
        &["run", speech, "--voice", "unknown", "private"],
        &["run", speech, &"声".repeat(4097)],
        &["run", speech, ""],
        &["run", speech, "private", "-o", ""],
        &["run", speech, "private", "-o", "folder/"],
        &["run", "whisper-tiny"],
        &["run", "silero-vad:5"],
    ] {
        assert!(!boubou.fails(args, 2).contains("private"));
    }
    let error = boubou.fails(&["run", "unknown", "--voice", "alba"], 2);
    assert!(error.contains("Unknown model"), "{error}");
    let error = boubou.fails(&["run", chat, "--voice", "alba"], 2);
    assert!(error.contains("Only speech models"), "{error}");
    let error = boubou.fails(&["run", "qwen3-tts:0.6b-base", "private"], 2);
    assert!(error.contains("/v1/audio/speech") && !error.contains("private"));
    let error = boubou.fails(&["run", speech, "private", "-o", "."], 1);
    assert!(error.contains("already exists") && !error.contains("private"));
}

#[test]
fn run_rejects_oversized_encoded_text_before_trying_the_model() {
    use std::{io::Write, process::Stdio};

    let boubou = Boubou::new("encoded");
    let mut child = Command::new(env!("CARGO_BIN_EXE_boubou"))
        .arg("--cache-dir")
        .arg(&boubou.cache)
        .args(["run", "Qwen3.5-2B-Q4_K_M", "--offline"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&vec![b'"'; 1 << 20])
        .unwrap();
    let out = child.wait_with_output().unwrap();
    let reason = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(2), "{reason}");
    assert!(reason.contains("Encoded chat input") && reason.len() < 200);
    assert!(out.stdout.is_empty() && !boubou.cache.exists());
}

#[test]
fn a_missing_worker_does_not_publish_speech_or_expose_input() {
    if passed_alone() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let exe = dir
        .path()
        .join(format!("boubou{}", std::env::consts::EXE_SUFFIX));
    fs::copy(env!("CARGO_BIN_EXE_boubou"), &exe).unwrap();
    let output = Command::new(exe)
        .current_dir(dir.path())
        .env("BOUBOU_HOME", dir.path().join("cache"))
        .args([
            "run",
            "kitten-tts:nano-0.8-int8",
            "--offline",
            "--",
            "-private",
        ])
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{error}");
    assert!(
        output.stdout.is_empty() && error.contains("boubou-onnx") && !error.contains("private"),
        "{error}"
    );
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}
