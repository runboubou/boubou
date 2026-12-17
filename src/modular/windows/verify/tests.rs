use super::*;
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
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

pub(in crate::windows) fn install_fixture(root: &Path) -> super::super::decision::Package {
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
    let mut link = DecisionTarget::new(root.clone()).unwrap();
    assert!(!link.take_ready());
    assert!(link.check()(&super::super::decision::package()).is_err());
    let package = install_fixture(&root);
    assert!(decision(&root).is_err());
    let verify = || decision_until(&root, &package, || Ok(()));
    assert_eq!(verify().unwrap(), package.files.len());
    assert_eq!(link.root(), root);
    let cancelled = link.check();
    link.cancel();
    assert!(cancelled(&package).is_err());
    let stale = link.check();
    let current = link.check();
    assert!(stale(&package).is_err());
    assert!(!link.take_ready());
    current(&package).unwrap();
    assert!(link.take_ready());
    assert!(!link.take_ready());
    let weights = root.join("model.safetensors");
    fs::write(&weights, b"Model.safetensors").unwrap();
    assert!(verify().is_err());
    assert!(link.check()(&package).is_err());
    assert!(!link.take_ready());
    fs::write(&weights, b"model.safetensors").unwrap();
    fs::remove_file(root.join("NOTICE")).unwrap();
    assert!(verify().is_err());
    f.verify().unwrap();
    fs::rename(&root, f.root.join("decision")).unwrap();
    assert!(f.verify().is_err());
}

#[test]
fn cancelling_an_installation_check_leaves_it_untouched() {
    let f = Fixture::new();
    let checks = std::cell::Cell::new(0);
    let result = runner_until(&f.root, &f.index, &f.pin, || {
        checks.set(checks.get() + 1);
        ensure!(checks.get() < 5, "Cancelled");
        Ok(())
    });
    assert_eq!(result.unwrap_err().to_string(), "Cancelled");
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
