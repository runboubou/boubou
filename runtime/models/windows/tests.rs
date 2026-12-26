// The desktop's tests also build this, without the tests that use the rest.
#![cfg_attr(not(test), allow(dead_code, unused_imports))]

use super::*;
use serde_json::{Value, json};
use std::{
    cell::{Cell, RefCell},
    io::{self, BufRead, BufReader, ErrorKind, Write},
    net::{TcpListener, TcpStream},
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

const FILES: [(&str, &[u8]); 7] = [
    ("llm/llama-server.exe", b"server"),
    ("model/qwen.gguf", b"GGUF"),
    ("py/Lib/.libs/script (dev)+.tmpl", b""),
    ("py/python.exe", b"python"),
    ("stt/model.safetensors", b"speech"),
    ("tts/alba.safetensors", b"voice"),
    ("vad/smart-turn.onnx", b"detector"),
];

fn index() -> Value {
    // Exercise offsets above 4 GiB without needing an archive or model.
    let mut offset = 0u64;
    let mut installed = 0;
    let mut entries = Vec::new();
    for (path, data) in FILES {
        let size = data.len();
        let compressed = 1u64 << 30;
        entries.push(json!({
            "path": path, "size": size, "sha256": hex(&Sha256::digest(data)),
            "offset": offset, "compressed_size": compressed, "compressed_sha256": "a".repeat(64),
        }));
        installed += size;
        offset += compressed;
    }
    json!({
        "version": 1, "profile": "T1", "installed_size": installed,
        "size": offset, "sha256": "b".repeat(64), "entries": entries,
    })
}

fn valid(value: Value) -> bool {
    serde_json::from_value::<Index>(value).is_ok_and(|index| expected(&index).is_ok())
}

fn speech_index() -> Value {
    let mut result = index();
    result["profile"] = json!("speech");
    let entries = result["entries"].as_array_mut().unwrap();
    entries.retain(|entry| {
        let path = entry["path"].as_str().unwrap();
        path.starts_with("py/") || path.starts_with("tts/")
    });
    for entry in entries.iter_mut() {
        if entry["path"] == "py/python.exe" {
            entry["path"] = json!("py/pythonw.exe");
        }
    }
    for (path, data) in [
        ("tts/model.safetensors", b"model".as_slice()),
        ("tts/tokenizer.json", b"tokenizer".as_slice()),
    ] {
        entries.push(json!({
            "path": path, "size": data.len(), "sha256": hex(&Sha256::digest(data)),
            "offset": 0, "compressed_size": 1u64 << 30, "compressed_sha256": "a".repeat(64),
        }));
    }
    recalculate(&mut result);
    result
}

fn recalculate(value: &mut Value) {
    let entries = value["entries"].as_array_mut().unwrap();
    entries.sort_by(|a, b| a["path"].as_str().cmp(&b["path"].as_str()));
    let (mut offset, mut installed) = (0u64, 0u64);
    for entry in entries {
        entry["offset"] = json!(offset);
        offset += entry["compressed_size"].as_u64().unwrap();
        installed += entry["size"].as_u64().unwrap();
    }
    value["size"] = json!(offset);
    value["installed_size"] = json!(installed);
}

fn add_voice(index: &mut Value) {
    let mut entry = index["entries"][0].clone();
    entry["path"] = json!("tts/another.safetensors");
    index["entries"].as_array_mut().unwrap().push(entry);
    recalculate(index);
}

/// Adds files whose data are their paths.
fn add_files(index: &mut Value, paths: &[&str]) {
    for path in paths {
        index["entries"].as_array_mut().unwrap().push(json!({
            "path": path, "size": path.len(), "sha256": hex(&Sha256::digest(path)),
            "offset": 0, "compressed_size": 1u64 << 30, "compressed_sha256": "a".repeat(64),
        }));
    }
    recalculate(index);
}

/// What T1 adds to `FILES` for launching speech and transcription.
const T1_LAUNCH: [&str; 5] = [
    "py/pythonw.exe",
    "stt/manifest.json",
    "stt/tokenizer.model",
    "tts/model.safetensors",
    "tts/tokenizer.json",
];

fn valid_speech(value: Value) -> bool {
    serde_json::from_value::<Index>(value).is_ok_and(|index| speech_expected(&index).is_ok())
}

fn valid_component(value: &Value, component: Component) -> bool {
    serde_json::from_value::<Index>(value.clone())
        .is_ok_and(|index| component_expected(&index, component).is_ok())
}

#[test]
fn long_and_compressed_recordings_reserve_more_than_the_model() {
    use Component::Transcription;
    let bytes = |seconds: u32| {
        let mut header =
            *b"RIFF....WAVEfmt \x10\0\0\0\x01\0\x01\0\x80\x3e\0\0\0\x7d\0\0\x02\0\x10\0data....";
        let size = seconds * 32_000;
        header[4..8].copy_from_slice(&(size + 36).to_le_bytes());
        header[40..].copy_from_slice(&size.to_le_bytes());
        Transcription.memory(&header)
    };
    assert!(bytes(60) < bytes(540));
    assert!(bytes(540) > 13 << 30);
    assert_eq!(Transcription.memory(b"fLaC"), bytes(600));
}

#[test]
fn a_component_uses_any_layout_whose_pinned_index_holds_all_its_files() {
    use Component::{Speech, Transcription};
    let mut t1 = index();
    add_files(&mut t1, &T1_LAUNCH);
    let mut transcription = speech_index();
    transcription["profile"] = json!("transcription");
    transcription["entries"]
        .as_array_mut()
        .unwrap()
        .retain(|entry| !entry["path"].as_str().unwrap().starts_with("tts/"));
    add_files(&mut transcription, &TRANSCRIPTION[1..]);
    let mut combined = speech_index();
    combined["profile"] = json!("speech-transcription");
    add_files(&mut combined, &TRANSCRIPTION[1..]);
    for (value, speech, transcribe) in [
        (&t1, true, true),
        // A valid T1 index without the interpreter and the component files.
        (&index(), false, false),
        (&speech_index(), true, false),
        (&transcription, false, true),
        (&combined, true, true),
    ] {
        assert_eq!(
            valid_component(value, Speech),
            speech,
            "{}",
            value["profile"]
        );
        assert_eq!(
            valid_component(value, Transcription),
            transcribe,
            "{}",
            value["profile"]
        );
    }
    for component in [Speech, Transcription] {
        for missing in component.files() {
            let mut changed = t1.clone();
            changed["entries"]
                .as_array_mut()
                .unwrap()
                .retain(|entry| entry["path"] != missing);
            recalculate(&mut changed);
            assert!(!valid_component(&changed, component), "{missing}");
        }
    }
    // Each layout stays exactly the one that the index names.
    for (mut value, profile) in [
        (t1, "speech-transcription"),
        (combined, "speech"),
        (transcription, "speech"),
        (speech_index(), "T1"),
    ] {
        value["profile"] = json!(profile);
        assert!(!valid_component(&value, Speech), "{profile}");
        assert!(!valid_component(&value, Transcription), "{profile}");
    }
}

#[test]
fn a_component_check_hashes_the_whole_t1_layout() {
    use Component::{Speech, Transcription};
    let f = Fixture::new();
    let check =
        |pin: &str, component| component_until(&f.root, &f.index, pin, || Ok(()), component);
    assert!(!installed(&f.root, &f.index, &f.pin, Speech));
    assert!(check(&f.pin, Speech).is_err());

    for path in T1_LAUNCH {
        fs::write(f.root.join(path), path).unwrap();
    }
    let mut value = index();
    add_files(&mut value, &T1_LAUNCH);
    let bytes = serde_json::to_vec(&value).unwrap();
    fs::write(&f.index, &bytes).unwrap();
    let pin = hex(&Sha256::digest(&bytes));
    assert!(installed(&f.root, &f.index, &pin, Speech));
    assert!(installed(&f.root, &f.index, &pin, Transcription));
    assert!(!installed(&f.root, &f.index, "0", Speech));
    assert!(!installed(&f.root, &f.home.join("absent"), &pin, Speech));
    assert!(!installed(&f.home, &f.index, &pin, Speech));

    // Both first uses at once hash everything and leave one listing.
    let count = FILES.len() + T1_LAUNCH.len();
    thread::scope(|scope| {
        let speech = scope.spawn(|| check(&pin, Speech));
        assert_eq!(check(&pin, Transcription).unwrap(), count);
        assert_eq!(speech.join().unwrap().unwrap(), count);
    });
    assert!(f.root.join(CHECKED).exists());
    assert_eq!(runner(&f.root, &f.index, &pin).unwrap(), count);
    assert!(check(&"0".repeat(64), Speech).is_err());

    let extra = f.root.join("tts/extra");
    fs::write(&extra, b"").unwrap();
    assert!(check(&pin, Speech).unwrap_err().is::<Unverified>());
    assert!(!f.root.join(CHECKED).exists());
    fs::remove_file(&extra).unwrap();
    check(&pin, Speech).unwrap();
    // A file that the component does not use still has to match.
    fs::write(f.root.join("llm/llama-server.exe"), b"servers").unwrap();
    assert!(check(&pin, Transcription).is_err());
    fs::remove_file(f.root.join("tts/tokenizer.json")).unwrap();
    assert!(!installed(&f.root, &f.index, &pin, Speech));
    assert!(installed(&f.root, &f.index, &pin, Transcription));
}

#[test]
fn combined_index_requires_exact_selected_components_and_files() {
    assert!(
        selected_until(
            Path::new("."),
            Path::new("absent"),
            "",
            || anyhow::bail!("cancelled"),
            SelectedMode::SpeechTranscription
        )
        .is_err()
    );
    let mut good = speech_index();
    good["profile"] = json!("speech-transcription");
    add_files(&mut good, &TRANSCRIPTION[1..]);
    let valid_combined = |value: Value| {
        serde_json::from_value::<Index>(value)
            .is_ok_and(|index| speech_transcription_expected(&index).is_ok())
    };
    assert!(valid_combined(good.clone()));
    assert!(!valid_speech(good.clone()));
    for missing in [
        "py/pythonw.exe",
        "stt/manifest.json",
        "stt/model.safetensors",
        "stt/tokenizer.model",
        "tts/model.safetensors",
        "tts/alba.safetensors",
        "tts/tokenizer.json",
    ] {
        let mut changed = good.clone();
        changed["entries"]
            .as_array_mut()
            .unwrap()
            .retain(|entry| entry["path"] != missing);
        recalculate(&mut changed);
        assert!(!valid_combined(changed), "{missing}");
    }
    for extra in [
        "stt/extra",
        "stt/nested/extra",
        "tts/extra",
        "tts/nested/extra",
        "llm/extra",
    ] {
        let mut changed = good.clone();
        let mut entry = changed["entries"][0].clone();
        entry["path"] = json!(extra);
        changed["entries"].as_array_mut().unwrap().push(entry);
        recalculate(&mut changed);
        assert!(!valid_combined(changed), "{extra}");
    }
    let mut voices = good.clone();
    add_voice(&mut voices);
    assert!(valid_combined(voices));
    let mut duplicate = good.clone();
    let entry = duplicate["entries"][0].clone();
    duplicate["entries"].as_array_mut().unwrap().push(entry);
    recalculate(&mut duplicate);
    assert!(!valid_combined(duplicate));
    good["profile"] = json!("speech");
    assert!(!valid_combined(good));
}

#[test]
fn transcription_index_requires_exact_stt_files_and_profile() {
    assert!(
        selected_until(
            Path::new("."),
            Path::new("absent"),
            "",
            || anyhow::bail!("cancelled"),
            SelectedMode::Transcription
        )
        .is_err()
    );
    let mut good = speech_index();
    good["profile"] = json!("transcription");
    let entries = good["entries"].as_array_mut().unwrap();
    entries.retain(|entry| !entry["path"].as_str().unwrap().starts_with("tts/"));
    add_files(&mut good, &TRANSCRIPTION[1..]);
    let valid_transcription = |value: Value| {
        serde_json::from_value::<Index>(value)
            .is_ok_and(|index| transcription_expected(&index).is_ok())
    };
    assert!(valid_transcription(good.clone()));
    assert!(!valid_speech(good.clone()));
    for missing in [
        "py/pythonw.exe",
        "stt/manifest.json",
        "stt/model.safetensors",
        "stt/tokenizer.model",
    ] {
        let mut changed = good.clone();
        changed["entries"]
            .as_array_mut()
            .unwrap()
            .retain(|entry| entry["path"] != missing);
        recalculate(&mut changed);
        assert!(!valid_transcription(changed), "{missing}");
    }
    for extra in ["stt/extra", "stt/nested/extra", "tts/extra", "llm/extra"] {
        let mut changed = good.clone();
        let mut entry = changed["entries"][0].clone();
        entry["path"] = json!(extra);
        changed["entries"].as_array_mut().unwrap().push(entry);
        recalculate(&mut changed);
        assert!(!valid_transcription(changed), "{extra}");
    }
    good["profile"] = json!("speech");
    assert!(!valid_transcription(good));
}

#[test]
fn speech_index_requires_only_the_complete_pinned_component_shapes() {
    let good = speech_index();
    assert!(valid_speech(good.clone()));
    assert!(!valid(good.clone()));
    assert!(!valid_speech(index()));

    for missing in [
        "py/pythonw.exe",
        "tts/model.safetensors",
        "tts/alba.safetensors",
        "tts/tokenizer.json",
    ] {
        let mut changed = good.clone();
        changed["entries"]
            .as_array_mut()
            .unwrap()
            .retain(|entry| entry["path"] != missing);
        recalculate(&mut changed);
        assert!(!valid_speech(changed), "{missing}");
    }
    for extra in ["tts/extra", "tts/nested/extra", "stt/extra", "llm/extra"] {
        let mut changed = good.clone();
        let mut entry = changed["entries"][0].clone();
        entry["path"] = json!(extra);
        changed["entries"].as_array_mut().unwrap().push(entry);
        recalculate(&mut changed);
        assert!(!valid_speech(changed), "{extra}");
    }
    let mut voices = good.clone();
    add_voice(&mut voices);
    assert!(valid_speech(voices));
    let mut changed = good;
    changed["profile"] = json!("T1");
    assert!(!valid_speech(changed));
}

#[test]
fn speech_verification_pins_index_and_checks_installed_bytes() {
    let f = Fixture::new();
    let root = f.home.join("speech");
    let value = speech_index();
    for entry in value["entries"].as_array().unwrap() {
        let name = entry["path"].as_str().unwrap();
        let data = match name {
            "py/Lib/.libs/script (dev)+.tmpl" => b"".as_slice(),
            "py/pythonw.exe" => b"python",
            "tts/alba.safetensors" => b"voice",
            "tts/model.safetensors" => b"model",
            "tts/tokenizer.json" => b"tokenizer",
            _ => panic!("unexpected fixture path"),
        };
        let path = root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, data).unwrap();
    }
    let bytes = serde_json::to_vec(&value).unwrap();
    let path = f.home.join("speech-index.json");
    fs::write(&path, &bytes).unwrap();
    let pin = hex(&Sha256::digest(&bytes));
    let verify_speech =
        |pin: &str| selected_until(&root, &path, pin, || Ok(()), SelectedMode::Speech);
    assert_eq!(verify_speech(&pin).unwrap(), 5);
    let verify = |component| component_until(&root, &path, &pin, || Ok(()), component);
    assert_eq!(verify(Component::Speech).unwrap(), 5);
    assert!(verify(Component::Transcription).is_err());
    assert!(installed(&root, &path, &pin, Component::Speech));
    assert!(!installed(&root, &path, &pin, Component::Transcription));
    assert!(runner(&root, &path, &pin).is_err());
    assert!(verify_speech(&"0".repeat(64)).is_err());
    recheck(&root);
    fs::write(root.join("tts/model.safetensors"), b"MODEL").unwrap();
    assert!(verify_speech(&pin).is_err());
    fs::write(root.join("tts/model.safetensors"), b"model").unwrap();
    fs::remove_file(root.join("tts/tokenizer.json")).unwrap();
    assert!(verify_speech(&pin).is_err());
    fs::write(root.join("tts/tokenizer.json"), b"tokenizer").unwrap();
    fs::write(root.join("tts/extra"), b"extra").unwrap();
    assert!(verify_speech(&pin).is_err());
}

#[test]
fn only_complete_v1_t1_objects_with_consistent_sizes_and_ranges() {
    assert!(valid(index()));
    for (pointer, value) in [
        ("/profile", json!("T2")),
        ("/version", json!(2)),
        ("/size", json!(0)),
        ("/installed_size", json!(0)),
        ("/sha256", json!("g".repeat(64))),
        ("/entries/0/sha256", json!("a".repeat(63))),
        ("/entries/1/compressed_sha256", json!("B".repeat(64))),
        ("/entries/1/offset", json!(1)),
        ("/entries/1/compressed_size", json!(0)),
        ("/entries/1/compressed_size", json!(u64::MAX)),
        ("/entries/1/size", json!(u64::MAX)),
        ("/entries/1/path", json!("llm/model")),
        ("/entries/1/path", json!("other/model")),
        ("/entries/1/path", json!("model")),
        ("/entries/1/path", json!("llm/llama-server.exe")),
    ] {
        let mut changed = index();
        *changed.pointer_mut(pointer).unwrap() = value;
        assert!(!valid(changed), "{pointer}");
    }
    for pointer in ["", "/entries/0"] {
        let mut changed = index();
        changed.pointer_mut(pointer).unwrap()["unknown"] = json!(null);
        assert!(!valid(changed));
        let mut changed = index();
        changed
            .pointer_mut(pointer)
            .unwrap()
            .as_object_mut()
            .unwrap()
            .remove("sha256");
        assert!(!valid(changed));
    }
    let mut changed = index();
    let item = &changed["entries"][0];
    changed["entries"][0] = json!([
        item["path"],
        item["size"],
        item["sha256"],
        item["offset"],
        item["compressed_size"],
        item["compressed_sha256"]
    ]);
    assert!(!valid(changed));
    let i = index();
    assert!(!valid(json!([
        i["version"],
        i["profile"],
        i["size"],
        i["sha256"],
        i["installed_size"],
        i["entries"]
    ])));
}

#[test]
fn names_and_directory_aliases_follow_the_builder_on_every_host() {
    for name in [
        "",
        ".",
        "..",
        "aux.dat",
        "CON .txt",
        "prn",
        "NuL",
        "COM1  .md",
        "lpt9.py",
        "COM¹",
        "CONOUT$",
        "a.",
        "a ",
        "a?",
        "PROGRA~1",
        "name:stream",
        "a\\b",
        "a/b",
        "名字",
        &"a".repeat(256),
    ] {
        assert!(!safe_name(name), "{name}");
    }
    for name in [
        "context.py",
        "auxiliary.dll",
        "COM10",
        ".libs",
        &"a".repeat(255),
    ] {
        assert!(safe_name(name));
    }
    for path in [
        "py/Lib/.libs/script (dev)+.tmpl/x",
        "py/lib/other",
        "py/Lib/.libs/SCRIPT (dev)+.tmpl",
        "py//x",
        "py/../x",
        "py/./x",
        "/py/x",
        "C:/py/x",
        &format!("py/{}x", "a/".repeat(32)),
    ] {
        let mut changed = index();
        changed["entries"][3]["path"] = json!(path);
        assert!(!valid(changed), "{path}");
    }
}

struct Fixture {
    home: PathBuf,
    root: PathBuf,
    index: PathBuf,
    pin: String,
}

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let home = std::env::temp_dir().join(format!(
            "boubou-t1-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&home).unwrap();
        let stage = home.join("stage");
        for (path, data) in FILES {
            let path = stage.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, data).unwrap();
        }
        let bytes = serde_json::to_vec_pretty(&index()).unwrap();
        let index = home.join("index.json");
        fs::write(&index, &bytes).unwrap();
        let pin = hex(&Sha256::digest(&bytes));
        let root = home.join("Moved 语音");
        fs::rename(stage, &root).unwrap();
        Self {
            home,
            root,
            index,
            pin,
        }
    }

    fn verify(&self) -> Result<usize> {
        runner(&self.root, &self.index, &self.pin)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.home).unwrap();
    }
}

pub fn install_fixture(root: &Path) -> super::super::decision::Package {
    let mut package = super::super::decision::package();
    // Exercise the real file list without downloading any weights.
    for file in &mut package.files {
        let data = file.path.as_bytes();
        fs::write(root.join(&file.path), data).unwrap();
        file.size = data.len() as u64;
        file.sha256 = hex(&Sha256::digest(data));
    }
    package
}

#[test]
fn decision_package_is_pinned_and_separate_from_the_base_installation() {
    let f = Fixture::new();
    let root = f.home.join("Action 语音");
    assert!(decision(&root).is_err());
    fs::create_dir(&root).unwrap();
    let mut link = DecisionTarget::new(root.clone());
    let quiet = |_, _| panic!("offline verification attempted a transfer");
    assert!(!link.take_ready());
    assert!(link.prepare(true)(&super::super::decision::package(), &quiet).is_err());
    let package = install_fixture(&root);
    assert!(decision(&root).is_err());
    let verify = || decision_until(&root, &package, || Ok(()));
    assert_eq!(verify().unwrap(), package.files.len());
    assert_eq!(link.root(), root);
    let cancelled = link.prepare(true);
    link.cancel();
    assert!(cancelled(&package, &quiet).is_err());
    let stale = link.prepare(true);
    let current = link.prepare(true);
    assert!(stale(&package, &quiet).is_err());
    assert!(!link.take_ready());
    current(&package, &quiet).unwrap();
    assert!(link.take_ready());
    assert!(!link.take_ready());
    let weights = root.join("model.safetensors");
    fs::write(&weights, b"Model.safetensors").unwrap();
    assert!(verify().is_err());
    assert!(link.prepare(true)(&package, &quiet).is_err());
    assert!(!link.take_ready());
    fs::write(&weights, b"model.safetensors").unwrap();
    fs::remove_file(root.join("NOTICE")).unwrap();
    assert!(verify().is_err());
    f.verify().unwrap();
    fs::rename(&root, f.root.join("decision")).unwrap();
    assert!(f.verify().is_err());
}

#[test]
fn a_job_makes_a_missing_folder_unless_it_is_cancelled_or_offline() {
    let f = Fixture::new();
    let root = f.home.join("decision/revision");
    let mut link = DecisionTarget::new(root.clone());
    // Nothing to download.
    let mut package = super::super::decision::package();
    package.files.clear();
    assert!(link.prepare(true)(&package, &|_, _| {}).is_err());
    let cancelled = link.prepare(false);
    link.cancel();
    assert!(cancelled(&package, &|_, _| {}).is_err());
    assert!(!root.exists());
    // A file in its place fails the job, and the next one succeeds without it.
    fs::write(f.home.join("decision"), "").unwrap();
    assert!(link.prepare(false)(&package, &|_, _| {}).is_err());
    assert!(!link.take_ready());
    fs::remove_file(f.home.join("decision")).unwrap();
    link.prepare(false)(&package, &|_, _| {}).unwrap();
    assert!(root.is_dir() && link.take_ready());
}

#[test]
fn files_that_explorer_adds_do_not_spoil_the_decision_package() {
    let f = Fixture::new();
    let root = f.home.join("decision");
    fs::create_dir(&root).unwrap();
    let package = install_fixture(&root);
    let verify = || decision_until(&root, &package, || Ok(()));
    for name in ["desktop.ini", "Thumbs.db", "DESKTOP.INI", "thumbs.db"] {
        let stray = root.join(name);
        fs::write(&stray, "anything").unwrap();
        assert_eq!(verify().unwrap(), package.files.len(), "{name}");
        // It does not stand in for a file of the package.
        fs::remove_file(root.join("NOTICE")).unwrap();
        assert!(verify().is_err(), "{name}");
        fs::write(root.join("NOTICE"), "NOTICE").unwrap();
        fs::remove_file(&stray).unwrap();
        // A folder of that name is not Explorer's.
        fs::create_dir(&stray).unwrap();
        assert!(verify().is_err(), "{name}");
        fs::remove_dir(&stray).unwrap();
        // The runner's own files stay exact.
        for folder in [&f.root, &f.root.join("py")] {
            fs::write(folder.join(name), "anything").unwrap();
            assert!(f.verify().is_err(), "{name}");
            fs::remove_file(folder.join(name)).unwrap();
        }
    }
    for name in ["desktop.ini.txt", "notes.txt", "config.json.bak"] {
        fs::write(root.join(name), "anything").unwrap();
        assert!(verify().is_err(), "{name}");
        fs::remove_file(root.join(name)).unwrap();
    }
    verify().unwrap();
    f.verify().unwrap();
}

/// Answers one request. Returns it in lower case with its connection, which ends when dropped.
fn answer(listener: &TcpListener, response: &str) -> (String, TcpStream) {
    let (mut stream, _) = listener.accept().unwrap();
    let request = BufReader::new(&stream)
        .lines()
        .map(Result::unwrap)
        .take_while(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
        .to_ascii_lowercase();
    let (status, rest) = response.split_once("\r\n").unwrap();
    write!(stream, "HTTP/1.1 {status}\r\nConnection: close\r\n{rest}").unwrap();
    (request, stream)
}

#[test]
fn interrupted_decision_repair_resumes_only_the_same_object() -> Result<()> {
    #[cfg(unix)]
    if crate::test_support::passed_alone() {
        return Ok(());
    }
    interrupted_decision_repair("decision", |_, _| {})
}

/// Repairs the package in the folder `decision` of a new home twice, then gives `after` the home
/// and the package.
pub fn interrupted_decision_repair(
    decision: &str,
    after: impl Fn(&Path, &super::super::decision::Package),
) -> Result<()> {
    for changed in [false, true] {
        let f = Fixture::new();
        let revision = super::super::decision::package().revision;
        let root = prepare::folder(&f.home.join(decision), &revision);
        fs::create_dir_all(&root)?;
        let package = install_fixture(&root);
        let notice = root.join("NOTICE");
        fs::write(&notice, b"BROKEN")?;
        // An earlier job has received this file, but it is damaged.
        let staging = prepare::staging(&root);
        fs::create_dir(&staging)?;
        fs::rename(root.join("LICENSE"), staging.join("LICENSE"))?;
        fs::write(staging.join("LICENSE"), b"DAMAGED")?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?;
        let server = std::thread::spawn(move || {
            let reply = |range, response: &str| {
                let (request, _) = answer(&listener, response);
                assert!(request.starts_with("get /notice "));
                assert_eq!(request.contains("range: bytes=3-"), range);
                assert_eq!(request.contains("if-range: \"a\""), range);
            };
            // Both files share five new tries. The sixth failure ends the first job.
            answer(&listener, "500 -\r\nContent-Length: 0\r\n\r\n");
            answer(&listener, "200 OK\r\nContent-Length: 7\r\n\r\nLICENSE");
            reply(
                false,
                "200 OK\r\nContent-Length: 6\r\nETag: \"a\"\r\n\r\nNOT",
            );
            for status in [502, 503, 504, 429] {
                reply(true, &format!("{status} -\r\nContent-Length: 0\r\n\r\n"));
            }
            if changed {
                reply(
                    true,
                    "206 Partial Content\r\nContent-Range: bytes 3-5/6\r\nETag: \"b\"\r\nContent-Length: 3\r\n\r\nBAD",
                );
                reply(
                    false,
                    "200 OK\r\nContent-Length: 6\r\nETag: \"b\"\r\n\r\nNOTICE",
                );
            } else {
                reply(
                    true,
                    "206 Partial Content\r\nContent-Range: bytes 3-5/6\r\nETag: \"a\"\r\nContent-Length: 3\r\n\r\nICE",
                );
            }
        });
        let seen = RefCell::new(Vec::new());
        let repair = || {
            prepare::install(
                &root,
                &package,
                &|| Ok(()),
                &|bytes, total| seen.borrow_mut().push((bytes, total)),
                |_, name| {
                    assert!(!seen.borrow().is_empty(), "no report before the request");
                    format!("http://{address}/{name}")
                },
                download::STALL,
            )
        };
        let error = repair().unwrap_err().to_string();
        assert!(error.ends_with("HTTP 429 Too Many Requests"), "{error}");
        let progress = seen.take();
        assert_eq!((progress[0], progress.last()), ((7, 13), Some(&(10, 13))));
        assert_eq!(fs::read(&notice)?, b"BROKEN");
        repair()?;
        server.join().unwrap();
        // The next job starts with the bytes it finds and goes back only to replace them.
        let progress = seen.take();
        assert_eq!(
            (&progress[..2], progress.last()),
            (&[(3, 6); 2][..], Some(&(6, 6)))
        );
        assert_eq!(progress.is_sorted(), !changed);
        assert_eq!(fs::read(&notice)?, b"NOTICE");
        assert_eq!(fs::read(staging.join("NOTICE.bad"))?, b"BROKEN");
        decision_until(&root, &package, || Ok(()))?;
        after(&f.home, &package);
    }
    Ok(())
}

#[test]
fn a_silent_download_is_tried_again() -> Result<()> {
    let f = Fixture::new();
    let root = f.home.join("Action");
    fs::create_dir(&root)?;
    let package = install_fixture(&root);
    fs::remove_file(root.join("NOTICE"))?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let address = listener.local_addr()?;
    let server = std::thread::spawn(move || {
        let (_, mut silent) = answer(&listener, "200 OK\r\nContent-Length: 6\r\n\r\nNOT");
        // Only the client ends this connection. The long limit is for one that never does.
        silent
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        let waits = silent
            .read(&mut [0])
            .is_err_and(|e| matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut));
        assert!(!waits, "the client did not give up");
        answer(&listener, "200 OK\r\nContent-Length: 6\r\n\r\nNOTICE");
    });
    prepare::install(
        &root,
        &package,
        &|| Ok(()),
        &|_, _| {},
        |_, name| format!("http://{address}/{name}"),
        Duration::from_secs(2),
    )?;
    server.join().unwrap();
    decision_until(&root, &package, || Ok(()))?;
    Ok(())
}

#[test]
fn a_transfer_that_cannot_recover_is_not_tried_again() -> Result<()> {
    let wrong = "200 OK\r\nContent-Length: 6\r\n\r\nWRONG!";
    let cut = "200 OK\r\nContent-Length: 6\r\n\r\nNOT";
    // One check after the request fails: the first, inside the transfer, like a full drive, or
    // the tenth, during the wait, like a cancelled job.
    for (response, failing, expected) in [
        (
            wrong,
            None,
            "The downloaded decision file failed verification.",
        ),
        (cut, Some(1), "Free up 1 MB, then try again."),
        (cut, Some(10), "no storage space"),
    ] {
        let f = Fixture::new();
        let root = f.home.join("Action");
        fs::create_dir(&root)?;
        let package = install_fixture(&root);
        fs::remove_file(root.join("NOTICE"))?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?;
        // Any further request would be refused.
        let server = std::thread::spawn(move || drop(answer(&listener, response)));
        let (requests, checks) = (Cell::new(0), Cell::new(0));
        let error = prepare::install(
            &root,
            &package,
            &|| {
                if requests.get() > 0 {
                    checks.set(checks.get() + 1);
                }
                ensure!(
                    Some(checks.get()) != failing,
                    io::Error::from(ErrorKind::StorageFull)
                );
                Ok(())
            },
            &|_, _| {},
            |_, name| {
                requests.set(requests.get() + 1);
                format!("http://{address}/{name}")
            },
            download::STALL,
        )
        .unwrap_err();
        server.join().unwrap();
        assert_eq!(error.to_string(), expected);
        assert_eq!(requests.get(), 1);
        assert!(!root.join("NOTICE").exists());
    }
    Ok(())
}

#[test]
fn a_full_drive_is_reported_with_the_missing_space_before_any_request() -> Result<()> {
    let f = Fixture::new();
    let root = f.home.join("Action");
    fs::create_dir(&root)?;
    let mut package = install_fixture(&root);
    let size = 1 << 60;
    package.files[0].size = size;
    let error = prepare::install(
        &root,
        &package,
        &|| Ok(()),
        &|_, _| panic!("reported progress"),
        |_, _| panic!("sent a request"),
        download::STALL,
    )
    .unwrap_err();
    let free = size - error.downcast_ref::<NoSpace>().unwrap().0;
    assert!((1..=fs2::total_space(&root)?).contains(&free));
    for (lacking, size) in [
        (1, "1 MB"),
        (1_000_001, "2 MB"),
        (999_000_000, "999 MB"),
        (999_000_001, "1.0 GB"),
        (3_200_000_001, "3.3 GB"),
    ] {
        assert_eq!(
            NoSpace(lacking).to_string(),
            format!("Free up {size}, then try again.")
        );
    }
    Ok(())
}

#[test]
fn cancelling_an_installation_check_leaves_it_untouched() {
    let f = Fixture::new();
    // While listing the files and while hashing them.
    for allowed in [4, 20] {
        let checks = AtomicUsize::new(0);
        let result = runner_until(&f.root, &f.index, &f.pin, || {
            ensure!(
                checks.fetch_add(1, Ordering::Relaxed) < allowed,
                "Cancelled"
            );
            Ok(())
        });
        assert_eq!(result.unwrap_err().to_string(), "Cancelled");
    }
    f.verify().unwrap();
}

#[test]
fn pins_the_exact_index_bytes_before_reading_the_installation() {
    let f = Fixture::new();
    assert_eq!(f.verify().unwrap(), FILES.len());
    assert_eq!(
        runner(&f.root, &f.index, &f.pin.to_uppercase()).unwrap(),
        FILES.len()
    );
    for bad in ["", "invalid", &"g".repeat(64), &"0".repeat(64)] {
        assert!(runner(&f.root, &f.index, bad).is_err());
    }
    let absent = f.home.join("absent");
    let error = runner(&absent, &f.index, &"0".repeat(64)).unwrap_err();
    assert!(error.to_string().contains("trusted digest"));
    let mut data = fs::read(&f.index).unwrap();
    data.push(b'\n');
    fs::write(&f.index, &data).unwrap();
    assert!(f.verify().is_err());
    runner(&f.root, &f.index, &hex(&Sha256::digest(data))).unwrap();
}

#[test]
fn each_refusal_of_the_files_has_its_text_and_their_type() {
    let f = Fixture::new();
    let other = f.home.join("other.json");
    let refused = |root: &Path, index: &Path, pin: &str, text: &str| {
        let error = runner(root, index, pin).unwrap_err();
        assert_eq!(error.to_string(), text);
        assert!(error.is::<Unverified>(), "{text}");
    };
    // A folder is no index.
    refused(&f.root, &f.root, &f.pin, "Cannot open the T1 index.");
    // Address zero of this process cannot be read.
    #[cfg(target_os = "linux")]
    refused(
        &f.root,
        Path::new("/proc/self/mem"),
        &f.pin,
        "Cannot read the T1 index.",
    );
    // Closed at once, because Windows refuses a file that another handle may still write.
    File::create(&other)
        .unwrap()
        .set_len(32 * 1024 * 1024 + 1)
        .unwrap();
    refused(&f.root, &other, &f.pin, "The T1 index exceeds 32 MiB.");
    refused(
        &f.root,
        &f.index,
        &"0".repeat(64),
        "The T1 index does not match the trusted digest.",
    );
    let mut unknown = index();
    unknown["version"] = json!(2);
    for (bytes, text) in [
        ("{}".to_owned(), "Cannot parse the T1 index."),
        (unknown.to_string(), "Invalid T1 index."),
    ] {
        fs::write(&other, &bytes).unwrap();
        refused(&f.root, &other, &hex(&Sha256::digest(&bytes)), text);
    }
    refused(
        &f.home,
        &f.index,
        &f.pin,
        "The installed T1 runner does not match the index.",
    );
    #[cfg(windows)]
    {
        let share = Path::new(r"\\server\share");
        refused(&f.root, share, &f.pin, "Expected a local T1 index.");
        refused(share, &f.index, &f.pin, "Expected a local T1 runner.");
    }
    // A malformed digest is wrong in the start options, not in the files.
    let error = runner(&f.root, &f.index, "0").unwrap_err();
    assert_eq!(error.to_string(), "Expected a SHA-256 index digest.");
    assert!(!error.is::<Unverified>());
}

#[test]
fn rejects_changed_missing_additional_and_aliased_files() {
    let f = Fixture::new();
    let exe = f.root.join("py/python.exe");
    for data in ["PYTHON", "short", "longer!"] {
        fs::write(&exe, data).unwrap();
        assert!(f.verify().is_err());
        assert_eq!(fs::read(&exe).unwrap(), data.as_bytes());
    }
    fs::remove_file(&exe).unwrap();
    assert!(f.verify().is_err());
    fs::write(&exe, b"python").unwrap();
    let extra = f.root.join("py/unexpected");
    fs::create_dir(&extra).unwrap();
    assert!(f.verify().is_err());
    fs::remove_dir(&extra).unwrap();
    fs::write(&extra, b"").unwrap();
    assert!(f.verify().is_err());
    fs::remove_file(&extra).unwrap();
    f.verify().unwrap();
    // A case-only rename can succeed without changing the directory entry.
    let moved = f.home.join("other");
    fs::rename(&exe, &moved).unwrap();
    fs::rename(moved, f.root.join("py/PYTHON.exe")).unwrap();
    assert!(f.verify().is_err());
}

#[test]
fn launches_hash_the_files_once_and_again_after_a_change_or_a_failure() {
    let f = Fixture::new();
    let launch_with = |root: &Path, pin: &str| runner_until(root, &f.index, pin, || Ok(()));
    let launch = || launch_with(&f.root, &f.pin);
    let checked = f.root.join(CHECKED);
    let exe = f.root.join("py/python.exe");
    let time = fs::metadata(&exe).unwrap().modified().unwrap();
    // Keeps the size and sets the time. If neither differs, only hashing finds the change.
    let write = |path: &Path, data: &[u8], time| {
        let mut file = File::options().write(true).open(path).unwrap();
        file.write_all(data).unwrap();
        file.set_modified(time).unwrap();
    };

    // A launch does not rely on the command.
    f.verify().unwrap();
    write(&exe, b"PYTHON", time);
    assert!(launch().is_err());
    write(&exe, b"python", time);
    assert_eq!(launch().unwrap(), FILES.len());
    f.verify().unwrap();

    // Nothing is hashed while the listing is the same, except for another index.
    write(&exe, b"PYTHON", time);
    launch().unwrap();
    assert!(launch_with(&f.root, &f.pin.to_uppercase()).is_err());
    write(&exe, b"python", time);
    launch().unwrap();

    // Another time is enough to hash the files, once if they still match.
    let later = time + Duration::from_secs(1);
    write(&exe, b"PYTHON", later);
    assert!(launch().is_err());
    write(&exe, b"python", time);
    launch().unwrap();
    write(&exe, b"python", later);
    launch().unwrap();
    write(&exe, b"PYTHON", later);
    launch().unwrap();

    // The command does not rely on a launch, and the next launch finds what the command found.
    assert!(f.verify().is_err());
    assert!(launch().is_err());
    write(&exe, b"python", time);

    let extra = f.root.join("py/unexpected");
    type Change<'a> = &'a dyn Fn() -> std::io::Result<()>;
    let changes: [Change; 3] = [
        &|| fs::write(&exe, b"short"),
        &|| fs::remove_file(&exe),
        &|| fs::write(&extra, b""),
    ];
    for change in changes {
        launch().unwrap();
        change().unwrap();
        assert!(launch().is_err());
        assert!(!checked.exists());
        fs::write(&exe, b"python").unwrap();
        let _ = fs::remove_file(&extra);
    }

    // A game that leaves during the check is no failure.
    launch().unwrap();
    let checks = AtomicUsize::new(0);
    let cancelled = runner_until(&f.root, &f.index, &f.pin, || {
        ensure!(checks.fetch_add(1, Ordering::Relaxed) < 4, "Cancelled");
        Ok(())
    });
    assert_eq!(cancelled.unwrap_err().to_string(), "Cancelled");
    assert!(checked.exists());

    // A copy can keep the modification times and `checked`, but its files are new.
    thread::sleep(Duration::from_millis(20));
    let copy = f.home.join("copy");
    for (path, data) in FILES {
        let time = fs::metadata(f.root.join(path)).unwrap().modified().unwrap();
        let path = copy.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, data).unwrap();
        write(&path, data, time);
    }
    fs::copy(&checked, copy.join(CHECKED)).unwrap();
    let exe = copy.join("py/python.exe");
    let info = fs::metadata(&exe).unwrap();
    write(&exe, b"PYTHON", info.modified().unwrap());
    // Some Linux file systems have no creation time.
    assert_eq!(launch_with(&copy, &f.pin).is_err(), info.created().is_ok());
}

#[test]
fn rejects_hard_links_even_when_the_other_name_is_outside_the_runner() {
    let f = Fixture::new();
    let other = f.home.join("another");
    for path in [&f.root.join("py/python.exe"), &f.index] {
        fs::hard_link(path, &other).unwrap();
        assert!(f.verify().is_err());
        fs::remove_file(&other).unwrap();
        f.verify().unwrap();
    }
}

#[cfg(unix)]
#[test]
fn never_follows_symbolic_links() {
    use std::os::unix::fs::symlink;
    let f = Fixture::new();
    let original = f.home.join("original");
    for path in [
        &f.index,
        &f.root,
        &f.root.join("py"),
        &f.root.join("py/python.exe"),
    ] {
        fs::rename(path, &original).unwrap();
        symlink(&original, path).unwrap();
        assert!(f.verify().is_err());
        fs::remove_file(path).unwrap();
        fs::rename(&original, path).unwrap();
    }
    f.verify().unwrap();
}

#[cfg(windows)]
#[test]
fn rejects_remote_or_redirected_entries_in_directory_listings() {
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_ARCHIVE, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_OFFLINE,
        FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS, FILE_ATTRIBUTE_RECALL_ON_OPEN,
        FILE_ATTRIBUTE_REPARSE_POINT,
    };

    for kind in [FILE_ATTRIBUTE_ARCHIVE, FILE_ATTRIBUTE_DIRECTORY] {
        assert!(ordinary_attributes(kind));
        for flag in [
            FILE_ATTRIBUTE_OFFLINE,
            FILE_ATTRIBUTE_RECALL_ON_OPEN,
            FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
            FILE_ATTRIBUTE_REPARSE_POINT,
        ] {
            assert!(!ordinary_attributes(kind | flag));
        }
    }
}
