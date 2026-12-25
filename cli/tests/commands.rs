//! What the real binary offers, and refuses before it touches anything.
#![cfg(unix)]

use std::{path::Path, process::Command};

#[test]
fn retired_commands_and_unknown_models_are_refused_without_a_cache() {
    let cache =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("commands-{}", std::process::id()));
    let boubou = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_boubou"))
            .arg("--cache-dir")
            .arg(&cache)
            .args(args)
            .output()
            .unwrap()
    };
    let version = boubou(&["--version"]);
    assert!(version.status.success() && version.stdout.starts_with(b"boubou "));
    let help = boubou(&[]);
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
        &["pull", "LFM3-Audio-2B"],
        &["doctor"],
    ] {
        assert_eq!(boubou(args).status.code(), Some(2), "{args:?}");
    }
    assert!(!cache.exists());
}
