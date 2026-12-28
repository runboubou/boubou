//! What the real binary offers, and refuses before it touches anything.

use std::{
    path::{Path, PathBuf},
    process::{Command, Output},
};

/// `boubou` with a cache that nothing here may create.
struct Boubou {
    cache: PathBuf,
}

impl Boubou {
    fn new(test: &str) -> Self {
        let cache = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("commands-{test}-{}", std::process::id()));
        Self { cache }
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_boubou"))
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
    for command in ["serve", "pull", "doctor", "list"] {
        assert!(help.contains(&format!("  {command} ")), "{help}");
    }
    for (command, available) in [("clone", cfg!(target_os = "macos")), ("voices", cfg!(unix))] {
        assert_eq!(help.contains(&format!("  {command} ")), available, "{help}");
    }
    for retired in ["run", "ask", "devices"] {
        assert!(!help.contains(&format!("  {retired} ")), "{help}");
    }
    for args in [
        &["run", "kokoro:82m"][..],
        &["ask", "kokoro:82m", "photo.png", "What is here?"],
        &["devices"],
        &["serve", "unknown"],
        &["serve", "--apis", "speech,speech"],
        &["pull", "unknown-model"],
        &["doctor"],
        &["serve", "--lan"],
        &["serve", "--apis", "generation"],
        &["serve", "--voice", "alba"],
        &["serve", "--language", "en"],
    ] {
        boubou.fails(args, 2);
    }
}

#[test]
fn the_cli_checks_each_model_and_has_no_conversation_profiles() {
    let boubou = Boubou::new("native");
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
        assert!(error.contains(&format!("`boubou pull {id}`")), "{error}");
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
