//! Exercise the real macOS diagnostic without relying on any particular hardware.
#![cfg(target_os = "macos")]

use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
};

struct Home(PathBuf);

impl Home {
    fn new(name: &str) -> Self {
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("devices-{name}-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let home = Self(root);
        fs::hard_link(env!("CARGO_BIN_EXE_boubou"), home.0.join("boubou")).unwrap();
        home
    }

    fn cache(&self) -> PathBuf {
        self.0.join("cache")
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(self.0.join("boubou"))
            .env_clear()
            .env("HOME", &self.0)
            .env("BOUBOU_HOME", self.cache())
            .env("BOUBOU_NO_UPDATE_CHECK", "1")
            .args(args)
            .output()
            .unwrap()
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn stdout(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn inventory_is_diagnostic_and_does_not_move_legacy_voices() {
    let home = Home::new("inventory");
    let legacy = home.cache().join("voices/legacy.wav");
    fs::create_dir_all(legacy.parent().unwrap()).unwrap();
    fs::write(&legacy, b"legacy sentinel recording").unwrap();

    let help = stdout(home.run(&["--help"]));
    assert!(
        help.lines()
            .any(|line| line.trim_start().starts_with("devices ")
                && line.contains("diagnostic only"))
    );
    let help = stdout(home.run(&["devices", "--help"]));
    assert!(help.contains("diagnostic only") && help.contains("does not select devices"));
    assert!(
        !home.cache().join("native").exists(),
        "help extracted the audio helper"
    );

    let listing = stdout(home.run(&["devices"]));
    assert!(
        listing.starts_with("macOS audio devices (diagnostic only; does not select devices)\n")
    );
    assert!(listing.lines().any(|line| line == "Microphones:"));
    assert!(listing.lines().any(|line| line == "Speakers:"));
    assert_eq!(fs::read(legacy).unwrap(), b"legacy sentinel recording");
    assert!(!home.0.join("Library/Application Support/boubou").exists());
    let mut entries: Vec<_> = fs::read_dir(home.cache())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    entries.sort();
    assert_eq!(entries, ["native", "voices"].map(std::ffi::OsString::from));
}

#[test]
fn macos_still_rejects_routing_flags_before_starting_audio() {
    let home = Home::new("flags");
    // Make the modular model visible to the parser, without any runtime to start.
    let release = home.0.join("qwen");
    fs::create_dir(&release).unwrap();
    fs::write(release.join("runtime.json"), "{}").unwrap();
    fs::write(release.join("models.json"), "[]").unwrap();
    let help = stdout(home.run(&["run", "--help"]));
    for flag in ["--microphone", "--speaker"] {
        assert!(!help.contains(flag));
        let output = home.run(&["run", "kokoro:82m", "--offline", flag, "not-a-device"]);
        assert!(!output.status.success() && output.stdout.is_empty());
        assert!(
            String::from_utf8(output.stderr)
                .unwrap()
                .contains("Choosing a microphone or speaker works only on Linux.")
        );
    }
    assert!(!home.cache().exists());
}
