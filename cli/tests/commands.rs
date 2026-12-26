//! What the real binary offers, and refuses before it touches anything.
#![cfg(unix)]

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
    for command in ["serve", "pull", "doctor", "clone", "voices", "list"] {
        assert!(help.contains(&format!("  {command} ")), "{help}");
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
        &["pull", "LFM3-Audio-2B"],
        &["doctor"],
        &["serve", "--lan"],
    ] {
        boubou.fails(args, 2);
    }
    // Options of a conversation. Apple silicon has none, so it does not know them.
    for args in [
        &["serve", "--apis", "realtime"][..],
        &["serve", "--voice", "alba"],
        &["serve", "--language", "en"],
        &["serve", "--decision-model", "--offline"],
    ] {
        if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            boubou.fails(args, 2);
        } else {
            let error = boubou.fails(args, 1);
            assert!(error.contains("without a model"), "{args:?}: {error}");
        }
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn apple_silicon_checks_each_native_model_and_has_no_conversation_profiles() {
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
    ] {
        assert!(ids.contains(&id), "{id}: {ids:?}");
    }
    for id in ids {
        let error = boubou.fails(&["doctor", id], 1);
        assert!(error.contains(&format!("`boubou pull {id}`")), "{error}");
    }
    // A profile, and the private reader that `clone` and voice registration prepare themselves.
    for id in ["kokoro:82m", "qwen3-tts:0.6b-base"] {
        for command in ["pull", "doctor"] {
            boubou.fails(&[command, id], 2);
        }
    }
    for args in [
        &["serve", "pocket-tts:english_2026-10"][..],
        &["serve", "kokoro:82m", "--headless"],
        &["serve", "--stt", "whisper"],
        &["serve", "--share-voice", "granny"],
    ] {
        boubou.fails(args, 2);
    }
}
