//! The notice for model weights that allow noncommercial use only, from the real binary.
#![cfg(unix)]

use std::{fs, path::Path, process::Command};

#[test]
fn noncommercial_terms_come_first_and_stay_out_of_stdout() {
    // Below the target folder, so that the binary can be a hard link, as in `packaging.rs`.
    let home = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("terms-{}", std::process::id()));
    let release = home.join("qwen");
    fs::create_dir_all(&release).unwrap();
    fs::write(release.join("runtime.json"), "{}").unwrap();
    fs::write(release.join("models.json"), "[]").unwrap();
    fs::hard_link(env!("CARGO_BIN_EXE_boubou"), home.join("boubou")).unwrap();

    let mut commands = vec![
        ("pull mms-tts:eng --offline", Some("MMS English")),
        ("run omnivoice:0.6b --offline", Some("OmniVoice")),
        (
            "serve mms-tts:eng --headless --offline",
            Some("MMS English"),
        ),
        ("voices --prepare omnivoice:clone", Some("OmniVoice")),
        ("pull kokoro:82m --offline", None),
    ];
    if cfg!(target_os = "macos") {
        commands.push(("pull chattts:en --offline", Some("ChatTTS")));
        // No voice is cloned here yet.
        commands.push(("clone", Some("OmniVoice")));
    }
    let boubou = |command: &str| {
        Command::new(home.join("boubou"))
            .args(command.split(' '))
            .env("HOME", &home)
            .env("BOUBOU_HOME", home.join("cache"))
            .env("BOUBOU_VOICES_DIR", home.join("voices"))
            .env("BOUBOU_NO_UPDATE_CHECK", "1")
            .output()
            .unwrap()
    };
    for (command, model) in commands {
        let output = boubou(command);
        let said = String::from_utf8(output.stderr).unwrap();
        assert!(!output.status.success(), "{command}");
        assert!(output.stdout.is_empty(), "{command}");
        // The empty manifest, or for `run` the missing terminal, stops every command before it
        // downloads or loads anything.
        let stopped = said.find("boubou: ");
        assert!(stopped.is_some(), "{command}: {said}");
        let notices: Vec<_> = said
            .match_indices("allows noncommercial use only")
            .collect();
        assert_eq!(
            notices.len(),
            usize::from(model.is_some()),
            "{command}: {said}"
        );
        if let Some(model) = model {
            let notice = said.find(&format!("{model} allows noncommercial use only"));
            assert!(notice.is_some() && notice < stopped, "{command}: {said}");
        }
    }
    // `doctor` reports the terms with the rest of the model's details.
    let report = String::from_utf8(boubou("doctor mms-tts:eng").stdout).unwrap();
    assert!(
        report.contains("MMS English allows noncommercial use only (CC BY-NC 4.0)"),
        "{report}"
    );
    fs::remove_dir_all(&home).unwrap();
}
