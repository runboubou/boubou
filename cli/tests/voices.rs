//! Exercise the real CLI with a private home and a generated three-second recording.
#![cfg(unix)]

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
    process::{Command, Output},
};

struct Home(PathBuf);

fn checksum(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

impl Home {
    fn new(test: &str) -> Self {
        let root =
            std::env::temp_dir().join(format!("boubou-inspect-{test}-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        Self(root)
    }

    fn data(&self) -> PathBuf {
        self.0.join(if cfg!(target_os = "macos") {
            "Library/Application Support/boubou"
        } else {
            ".local/share/boubou"
        })
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_boubou"))
            .env_clear()
            .env("HOME", &self.0)
            .env("BOUBOU_HOME", self.0.join("cache"))
            .arg("voices")
            .args(args)
            .output()
            .unwrap()
    }

    fn inspect(&self, name: &str) -> Value {
        let out = self.run(&["--inspect", name, "--json"]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.stderr.is_empty());
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn rejects(&self, args: &[&str]) {
        let out = self.run(args);
        assert!(!out.status.success() && out.stdout.is_empty(), "{args:?}");
        let message = String::from_utf8(out.stderr).unwrap();
        assert!(!message.trim().is_empty());
        assert!(!message.contains(self.0.to_str().unwrap()) && !message.contains("private"));
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn tone(folder: &Path) {
    fs::create_dir_all(folder).unwrap();
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: 16000,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut wav = hound::WavWriter::create(folder.join("sample.wav"), spec).unwrap();
    for i in 0..48000 {
        wav.write_sample(((i as f32 * 0.1).sin() * 8000.0) as i16)
            .unwrap();
    }
    wav.finalize().unwrap();
    fs::write(
        folder.join("sample.json"),
        r#"{"text":"private","language":"en"}"#,
    )
    .unwrap();
}

#[test]
fn inspection_reports_the_reader_without_changing_the_library() {
    let home = Home::new("reader");
    let cache = home.0.join("cache/voices");
    tone(&cache);
    // A cache left by an old installation is never imported or granted.
    let list = home.run(&[]);
    assert!(list.status.success());
    assert!(!String::from_utf8_lossy(&list.stdout).contains("sample"));
    home.rejects(&["--inspect", "sample"]);
    assert!(cache.join("sample.wav").exists() && cache.join("sample.json").exists());
    assert!(!home.data().exists());

    let folder = home.0.join("private library");
    tone(&folder);
    fs::create_dir_all(home.data()).unwrap();
    fs::write(
        home.data().join("voices-folder"),
        format!("{}\n", folder.display()),
    )
    .unwrap();
    let checksum = checksum(&fs::read(folder.join("sample.wav")).unwrap());
    for (code, reader) in [("en", "Qwen3-TTS"), ("th", "VoxCPM2"), ("yue", "OmniVoice")] {
        let words = json!({"text":"private", "language":code}).to_string();
        fs::write(folder.join("sample.json"), &words).unwrap();
        let inspected = home.inspect("sample");
        assert_eq!(inspected["language"], code);
        assert_eq!(inspected["reader"], reader);
        assert_eq!(inspected["grants_access"], false);
        assert_eq!(
            inspected["export_includes"],
            json!(["recording", "reference_words"])
        );
        assert_eq!(inspected.as_object().unwrap().len(), 6);
        let out = home.run(&["--inspect=sample"]);
        assert!(out.status.success() && out.stderr.is_empty());
        let shown = String::from_utf8(out.stdout).unwrap();
        assert!(shown.contains(reader) && shown.contains("grants no access"));
        assert!(shown.contains("recording and reference words"));
        for field in ["entry_id", "revision"] {
            let id = inspected[field].as_str().unwrap();
            assert!(!id.is_empty() && shown.contains(id));
        }
        assert_ne!(inspected["entry_id"], inspected["revision"]);
        for display in [&shown, &inspected.to_string()] {
            assert!(!display.contains("private") && !display.contains(&checksum));
        }
        assert_eq!(
            fs::read_to_string(folder.join("sample.json")).unwrap(),
            words
        );
    }
    assert_eq!(fs::read_dir(folder).unwrap().count(), 2);
}

#[test]
fn a_damaged_setting_never_selects_a_same_named_default() {
    let home = Home::new("setting");
    let folder = home.data().join("voices");
    tone(&folder);
    let setting = home.data().join("voices-folder");
    for bad in [b"private".as_slice(), b"", b"/\xff"] {
        fs::write(&setting, bad).unwrap();
        home.rejects(&["--inspect", "sample"]);
    }
    fs::remove_file(&setting).unwrap();
    fs::create_dir(&setting).unwrap();
    home.rejects(&["--inspect", "sample"]);
    let out = home.run(&[
        "--voices-dir",
        folder.to_str().unwrap(),
        "--inspect",
        "sample",
    ]);
    assert!(out.status.success());
}

#[test]
fn copies_edits_and_identical_restores_do_not_reuse_a_selection() {
    let home = Home::new("revision");
    let folder = home.data().join("voices");
    tone(&folder);
    let original = home.inspect("sample");
    for ext in ["wav", "json"] {
        fs::copy(
            folder.join(format!("sample.{ext}")),
            folder.join(format!("copy.{ext}")),
        )
        .unwrap();
    }
    assert_eq!(home.inspect("sample"), original);
    let copy = home.inspect("copy");
    assert_ne!(original["entry_id"], copy["entry_id"]);
    assert_ne!(original["revision"], copy["revision"]);

    let wav = folder.join("sample.wav");
    let mut changed = fs::read(&wav).unwrap();
    changed[44] ^= 1;
    fs::write(&wav, changed).unwrap();
    let mut previous = home.inspect("sample");
    assert_ne!(previous["revision"], original["revision"]);
    for (text, language) in [("private ", "en"), ("private ", "fr"), ("private ", "th")] {
        fs::write(
            folder.join("sample.json"),
            json!({ "text": text, "language": language }).to_string(),
        )
        .unwrap();
        let edited = home.inspect("sample");
        assert_eq!(edited["entry_id"], original["entry_id"]);
        assert_ne!(edited["revision"], previous["revision"]);
        previous = edited;
    }
    for ext in ["json", "wav"] {
        let path = folder.join(format!("sample.{ext}"));
        fs::copy(&path, folder.join("restored")).unwrap();
        fs::rename(folder.join("restored"), path).unwrap();
        let restored = home.inspect("sample");
        assert_ne!(restored["revision"], previous["revision"]);
        previous = restored;
    }
    for ext in ["wav", "json"] {
        fs::rename(
            folder.join(format!("copy.{ext}")),
            folder.join(format!("sample.{ext}")),
        )
        .unwrap();
    }
    let restored = home.inspect("sample");
    assert_ne!(restored["entry_id"], original["entry_id"]);
    assert_ne!(restored["revision"], original["revision"]);
}

#[test]
fn inspection_requires_unambiguous_lowercase_filenames() {
    let home = Home::new("case");
    let folder = home.data().join("voices");
    tone(&folder);
    for extension in ["wav", "json"] {
        let lower = folder.join(format!("sample.{extension}"));
        let upper = lower.with_extension(extension.to_ascii_uppercase());
        let bytes = fs::read(&lower).unwrap();
        fs::remove_file(&lower).unwrap();
        fs::write(&upper, &bytes).unwrap();
        home.rejects(&["--inspect", "sample"]);
        if !lower.exists() {
            // A case-sensitive folder can also hold both spellings at once.
            fs::write(&lower, &bytes).unwrap();
            home.rejects(&["--inspect", "sample"]);
        }
        fs::remove_file(upper).unwrap();
        fs::write(lower, bytes).unwrap();
        home.inspect("sample");
    }
}

#[test]
fn inspection_requires_one_complete_recording_even_with_extra_wav_chunks() {
    let home = Home::new("chunks");
    let folder = home.data().join("voices");
    tone(&folder);
    let path = folder.join("sample.wav");
    let original = fs::read(&path).unwrap();
    let append = |suffix: &[u8]| {
        let mut wav = original.clone();
        wav.extend_from_slice(suffix);
        let size = (wav.len() - 8) as u32;
        wav[4..8].copy_from_slice(&size.to_le_bytes());
        fs::write(&path, wav).unwrap();
    };
    append(b"LIST\x04\x00\x00\x00INFO");
    home.inspect("sample");
    for suffix in [b"LIST\x04\x00\x00\x00IN".as_slice(), &original[36..]] {
        append(suffix);
        home.rejects(&["--inspect", "sample"]);
    }

    // Two 16-bit channels at half the sample rate still give three seconds,
    // but five bytes per frame would require more data than the file holds.
    let mut wav = original;
    wav[22..24].copy_from_slice(&2_u16.to_le_bytes());
    wav[24..28].copy_from_slice(&8000_u32.to_le_bytes());
    wav[28..32].copy_from_slice(&40000_u32.to_le_bytes());
    wav[32..34].copy_from_slice(&5_u16.to_le_bytes());
    fs::write(path, wav).unwrap();
    home.rejects(&["--inspect", "sample"]);
}

#[test]
fn inspection_rejects_partial_sync_invalid_input_and_other_actions() {
    let home = Home::new("reject");
    let folder = home.data().join("voices");
    tone(&folder);
    let inspect = || home.rejects(&["--inspect", "sample", "--json"]);
    let wav = folder.join("sample.wav");
    let words = folder.join("sample.json");
    let complete = fs::read(&wav).unwrap();
    for size in [44, 84, complete.len() - 2] {
        fs::write(&wav, &complete[..size]).unwrap();
        inspect();
    }
    fs::write(&wav, &complete).unwrap();
    let sum = checksum(&complete);
    fs::write(
        &words,
        json!({"text":"private", "language":"en", "sha256":sum}).to_string(),
    )
    .unwrap();
    home.inspect("sample");
    fs::rename(&wav, folder.join("renamed.wav")).unwrap();
    home.rejects(&["--inspect", "renamed"]);
    assert!(words.exists() && !folder.join("renamed.json").exists());
    symlink("renamed.wav", &wav).unwrap();
    inspect();
    fs::remove_file(&wav).unwrap();
    fs::rename(folder.join("renamed.wav"), &wav).unwrap();
    for invalid in [
        r#"{"text":"private""#,
        r#"{"text":" ","language":"en"}"#,
        r#"{"text":"private","language":"zu"}"#,
        r#"{"text":"private","language":"en","sha256":"wrong"}"#,
    ] {
        fs::write(&words, invalid).unwrap();
        inspect();
    }
    for args in [
        &["--inspect", "../private"][..],
        &["--inspect", "ryan"],
        &["--inspect", "sample", "--export", "private"],
        &["--inspect", "sample", "--folder", "private"],
    ] {
        home.rejects(args);
    }
}

#[test]
fn choosing_a_folder_reports_source_files_separately_from_destination_problems() {
    let home = Home::new("move-report");
    let source = home.data().join("voices");
    let target = home.0.join("chosen");
    tone(&source);
    tone(&target);
    let existing = fs::read(target.join("sample.json")).unwrap();
    let wav = source.join("sample.wav");
    let sum = checksum(&fs::read(&wav).unwrap());
    let words = json!({"text":"Corrected.", "language":"zh", "sha256":sum}).to_string();
    fs::write(source.join("sample.json"), &words).unwrap();
    fs::rename(wav, source.join("renamed.wav")).unwrap();
    let manifest = json!({"sha256":sum, "track":3}).to_string();
    fs::write(source.join("manifest.json"), &manifest).unwrap();
    fs::write(target.join("broken.wav"), b"invalid").unwrap();

    let choose = || {
        let out = home.run(&["--folder", target.to_str().unwrap(), "--json"]);
        assert!(out.status.success() && out.stderr.is_empty());
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    let report = choose();
    assert_eq!(report["moved"], json!(["renamed"]));
    assert_eq!(report["kept"], json!([]));
    let skipped = report["skipped"].as_array().unwrap();
    assert_eq!(skipped.len(), 1);
    assert_eq!(skipped[0]["file"], "manifest.json");
    assert!(skipped[0]["why"].as_str().is_some_and(|s| !s.is_empty()));
    assert_eq!(report["attention"][0]["file"], "broken.wav");
    assert_eq!(choose()["skipped"], json!([]));
    assert_eq!(
        fs::read_to_string(source.join("manifest.json")).unwrap(),
        manifest
    );
    assert!(!target.join("manifest.json").exists());
    assert_eq!(fs::read(target.join("sample.json")).unwrap(), existing);
    assert_eq!(
        fs::read_to_string(target.join("renamed.json")).unwrap(),
        words
    );
}
