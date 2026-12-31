use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

fn link_folder(target: &Path, link: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    {
        // `mklink` takes no "/" in a path.
        let native = |path: &Path| path.components().collect::<PathBuf>();
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .args([native(link), native(target)])
            .output()
            .unwrap();
        assert!(made.status.success());
    }
}

const OURS: [&str; 23] = [
    "serve/key",
    "serve/key.new",
    "serve/connection.json",
    "serve/connection.json.new",
    "serve/lock",
    "serve/127.0.0.1/lock",
    "serve/127.0.0.1/key.der",
    "serve/127.0.0.1/key.der.new",
    "serve/127.0.0.1/certificate.pem",
    "serve/127.0.0.1/certificate.pem.new",
    "desktop.lock",
    "startup.lock",
    "link.lock",
    "setup.log",
    "velopack-setup.exe",
    "BouBou-Setup.exe",
    "release.json",
    "logs/boubou.log",
    "logs/boubou.1.log",
    "logs/boubou.2.log",
    "reports/game-link-1766600000.txt",
    "cuda-cache/index",
    "cuda-cache/a/b/kernel",
];

const MODELS: [&str; 3] = [
    "models/hub/models--unsloth--Qwen3.5-4B-GGUF/snapshots/e87f176479d0855a907a41277aca2f8ee7a09523/Qwen3.5-4B-Q4_K_M.gguf",
    "models/hub/models--ggerganov--whisper.cpp/snapshots/5359861c739e955e79d9a303bcbc70fb988958b1/ggml-base.bin",
    "models/hub/models--ggerganov--whisper.cpp/snapshots/5359861c739e955e79d9a303bcbc70fb988958b1/ggml-tiny.bin.part",
];

// Other processes can be waiting on this lock during an uninstall.
const MODEL_LOCK: [&str; 1] = ["models/install.lock"];
const OTHERS: [&str; 19] = [
    "previous/mine.txt",
    "old/mine.txt",
    "old/setup.log",
    "api-key",
    "qwen/hub/models--ggerganov--whisper.cpp/snapshots/5359861c739e955e79d9a303bcbc70fb988958b1/ggml-base.bin",
    "serve/key.new.new",
    "serve/lock.new",
    "serve/127.0.0.1/lock.new",
    "serve/127.0.0.1/certificate.pem.new.new",
    "serve/other/key.der",
    "models/hub/other.gguf",
    "notes.txt",
    "BouBou-Setup.exe.txt",
    "voices/mine.wav",
    "models/proof.gguf",
    "apps/com.example.reader/to_game.json",
    "logs/mine.log",
    "reports/mine.txt",
    "reports/game-link-mine.txt",
];

/// A data folder, removed with its surroundings afterwards.
struct Data {
    outside: PathBuf,
    folder: PathBuf,
}

impl Data {
    fn new(files: &[&[&str]]) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let outside = std::env::temp_dir().join(format!(
            "boubou-uninstall-{}-{} 语音",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let data = Self {
            folder: outside.join("BouBou"),
            outside,
        };
        fs::create_dir_all(&data.folder).unwrap();
        for file in files.concat() {
            data.write(file);
        }
        data
    }

    fn write(&self, file: &str) {
        let path = self.folder.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"12345").unwrap();
    }

    fn service(&self) -> Option<File> {
        claim_service(&self.folder).unwrap()
    }

    fn remove(&self, keep_models: bool) -> Vec<PathBuf> {
        remove(
            &self.folder,
            if keep_models {
                None
            } else {
                ModelRemoval::reserve(&self.folder).unwrap()
            },
            Duration::ZERO,
            (),
            self.service(),
        )
    }

    /// Every file, with `/`, in order.
    fn files(&self) -> Vec<String> {
        fn walk(folder: &Path, found: &mut Vec<PathBuf>) {
            for path in items(folder) {
                if is_folder(&path).unwrap() {
                    walk(&path, found);
                } else {
                    found.push(path);
                }
            }
        }
        let mut found = Vec::new();
        walk(&self.folder, &mut found);
        let relative = |path: PathBuf| {
            let path = path.strip_prefix(&self.folder).unwrap().to_str().unwrap();
            path.replace('\\', "/")
        };
        let mut found: Vec<_> = found.into_iter().map(relative).collect();
        found.sort();
        found
    }
}

impl Drop for Data {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.outside);
    }
}

fn sorted(files: &[&[&str]]) -> Vec<String> {
    let mut files: Vec<_> = files.concat().into_iter().map(str::to_owned).collect();
    files.sort();
    files
}

#[test]
fn everything_of_boubou_goes_and_the_models_only_if_the_person_does_not_keep_them() {
    #[cfg(unix)]
    if boubou_runtime::test_support::passed_alone() {
        return;
    }
    for others in [&[][..], &OTHERS] {
        let data = Data::new(&[&OURS, &MODEL_LOCK, &MODELS, others]);
        assert_eq!(models(&data.folder), 5 * MODELS.len() as u64);
        assert!(data.remove(true).is_empty());
        assert_eq!(data.files(), sorted(&[&MODEL_LOCK, &MODELS, others]));
        assert_eq!(models(&data.folder), 5 * MODELS.len() as u64);

        assert!(data.remove(false).is_empty());
        assert_eq!(data.files(), sorted(&[&MODEL_LOCK, others]));
        assert_eq!(models(&data.folder), 0);
        // Again, without anything to do.
        assert!(data.remove(false).is_empty());
        assert_eq!(data.files(), sorted(&[&MODEL_LOCK, others]));
    }
}

#[test]
fn without_models_there_is_nothing_to_keep() {
    let data = Data::new(&[&OURS]);
    assert_eq!(models(&data.folder), 0);
    assert!(data.remove(true).is_empty());
    assert!(!data.folder.exists());
}

#[test]
fn an_unmanaged_models_folder_stays_unchanged() {
    let files = [
        "models/proof.gguf",
        "models/records/notes",
        "models/hub/custom.gguf",
        "models/blobs/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "models/records/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
    ];
    let data = Data::new(&[&files]);
    let proof = data.folder.join(files[0]);
    let original = fs::read(&proof).unwrap();
    assert_eq!(models(&data.folder), 0);
    assert!(data.remove(false).is_empty());
    assert_eq!(data.files(), sorted(&[&files]));
    assert_eq!(fs::read(proof).unwrap(), original);
}

#[test]
fn a_link_goes_and_what_it_leads_to_stays() {
    // In place of each folder that BouBou makes, and inside of those that go as a whole.
    for link in [
        "logs",
        "serve",
        "serve/127.0.0.1",
        "reports",
        "cuda-cache",
        "cuda-cache/a/b",
    ] {
        let data = Data::new(&[&OURS]);
        let target = data.outside.join("target");
        fs::rename(data.folder.join(link), &target).unwrap();
        let before: Vec<_> = items(&target).collect();
        assert!(!before.is_empty());
        link_folder(&target, &data.folder.join(link));
        assert_eq!(models(&data.folder), 0);
        assert!(data.remove(false).is_empty(), "{link}");
        assert!(!data.folder.exists(), "{link}");
        assert_eq!(items(&target).collect::<Vec<_>>(), before, "{link}");
    }
}

#[test]
fn a_data_folder_that_is_a_link_is_left_alone_and_reported() {
    let data = Data::new(&[&OURS, &MODELS]);
    let link = data.outside.join("link");
    link_folder(&data.folder, &link);
    assert_eq!(models(&link), 0);
    let left = remove(&link, None, Duration::ZERO, (), None);
    assert_eq!(left.iter().collect::<Vec<_>>(), [&link]);
    assert!(link.symlink_metadata().is_ok());
    assert_eq!(data.files(), sorted(&[&OURS, &MODELS]));
}

#[test]
fn files_in_use_are_reported_and_stop_nothing_else() {
    let locked = [
        "cuda-cache/a/b/kernel",
        "logs/boubou.log",
        "reports/game-link-1766600000.txt",
    ];
    let data = Data::new(&[&OURS]);
    let paths = locked.map(|file| data.folder.join(file));
    #[cfg(windows)]
    let _open = {
        use std::os::windows::fs::OpenOptionsExt;
        paths
            .each_ref()
            .map(|path| File::options().read(true).share_mode(0).open(path).unwrap())
    };
    let wait = Duration::from_millis(300);
    let begun = Instant::now();
    #[cfg(windows)]
    let mut left = remove(&data.folder, None, wait, (), data.service());
    #[cfg(unix)]
    let mut left = remove_with(&data.folder, None, wait, (), data.service(), |path| {
        if paths.iter().any(|locked| locked == path) {
            return Err(ErrorKind::PermissionDenied.into());
        }
        fs::remove_file(path).or_else(|_| fs::remove_dir(path))
    });
    left.sort();
    assert_eq!(left, paths);
    assert_eq!(data.files(), locked);
    // It waits once, not for each file.
    let took = begun.elapsed();
    assert!(took >= wait && took < 3 * wait, "{took:?}");
}

#[test]
fn a_file_that_is_free_soon_goes() {
    let data = Data::new(&[&OURS]);
    let tries = std::cell::Cell::new(0);
    let wait = Duration::from_secs(20);
    let left = remove_with(&data.folder, None, wait, (), data.service(), |path| {
        if path.ends_with("serve/lock") {
            assert!(!data.folder.join("logs/boubou.log").exists());
        }
        if name(path) == "boubou.log" && tries.replace(tries.get() + 1) < 2 {
            return Err(ErrorKind::PermissionDenied.into());
        }
        fs::remove_file(path).or_else(|_| fs::remove_dir(path))
    });
    assert!(left.is_empty() && tries.get() == 3);
    assert!(!data.folder.exists());
}

#[test]
fn what_a_running_command_line_copy_uses_stays() {
    let data = Data::new(&[&OURS]);
    let lock = File::create(data.folder.join(LINK_LOCK)).unwrap();
    lock.lock().unwrap();
    let shared = [REPORTS, GPU_CACHE].map(|name| data.folder.join(name));
    assert_eq!(data.remove(false), shared);
    let kept = [
        "link.lock",
        "reports/game-link-1766600000.txt",
        "cuda-cache/index",
        "cuda-cache/a/b/kernel",
    ];
    assert_eq!(data.files(), sorted(&[&kept]));
    // A program that another test is starting can still hold a copy of the file.
    lock.unlock().unwrap();
    drop(lock);
    assert!(data.remove(false).is_empty());
    assert!(!data.folder.exists());
}

#[test]
fn the_claim_ends_before_its_lock_goes() {
    struct Claim<'a>(&'a Path);
    impl Drop for Claim<'_> {
        fn drop(&mut self) {
            assert_eq!(items(self.0).count(), LOCKS.len());
        }
    }
    let data = Data::new(&[&OURS]);
    remove(
        &data.folder,
        None,
        Duration::ZERO,
        Claim(&data.folder),
        data.service(),
    );
    assert!(!data.folder.exists());
}

#[test]
fn removing_models_reserves_the_store_before_changing_desktop_or_credentials() {
    let data = Data::new(&[&MODEL_LOCK, &MODELS]);
    let active = File::open(data.folder.join("models/install.lock")).unwrap();
    active.try_lock_shared().unwrap();
    assert!(
        crate::Removal::reserve(&data.folder, true)
            .unwrap()
            .models
            .is_none()
    );
    let Err(error) = crate::Removal::reserve(&data.folder, false) else {
        panic!("active download")
    };
    assert!(crate::Removal::busy(&error));
    assert_eq!(data.files(), sorted(&[&MODEL_LOCK, &MODELS]));
    active.unlock().unwrap();
    drop(active);
    let guard = crate::Removal::reserve(&data.folder, false).unwrap();
    assert!(
        File::open(data.folder.join("models/install.lock"))
            .unwrap()
            .try_lock_shared()
            .is_err()
    );
    guard.models.unwrap().remove().unwrap();
    assert_eq!(data.files(), sorted(&[&MODEL_LOCK]));
}

#[test]
fn a_redirected_model_cache_is_never_followed() {
    let data = Data::new(&[&MODEL_LOCK, &MODELS]);
    let target = data.outside.join("other");
    let cache = data.folder.join("models");
    fs::rename(&cache, &target).unwrap();
    link_folder(&target, &cache);
    assert_eq!(models(&data.folder), 0);
    let Err(error) = crate::Removal::reserve(&data.folder, false) else {
        panic!("redirected library");
    };
    assert!(!crate::Removal::busy(&error));
    assert!(
        crate::Removal::reserve(&data.folder, true)
            .unwrap()
            .models
            .is_none()
    );
    for model in MODELS {
        assert!(target.join(model.strip_prefix("models/").unwrap()).exists());
    }
}

#[test]
fn a_linked_hub_is_not_counted_or_cleaned() {
    let data = Data::new(&[&MODEL_LOCK, &MODELS]);
    let hub = data.folder.join("models/hub");
    let target = data.outside.join("user models");
    fs::rename(&hub, &target).unwrap();
    link_folder(&target, &hub);
    assert_eq!(models(&data.folder), 0);
    assert!(data.remove(false).is_empty());
    for model in MODELS {
        assert!(
            target
                .join(model.strip_prefix("models/hub/").unwrap())
                .is_file()
        );
    }
}

#[test]
fn a_service_that_starts_after_the_claim_keeps_its_identity() {
    let data = Data::new(&[]);
    let claim = data.service();
    data.write("serve/lock");
    data.write("serve/key");
    assert!(remove(&data.folder, None, Duration::ZERO, (), claim).is_empty());
    assert_eq!(data.files(), ["serve/key", "serve/lock"]);
}

#[cfg(windows)]
#[test]
fn a_live_service_blocks_removal_but_not_other_services() -> io::Result<()> {
    let data = Data::new(&[&["serve/lock", "serve/key", "serve/manual.lock"]]);
    let path = data.folder.join("serve/lock");
    let start = || boubou_runtime::platform::files::open(&path);
    let first = start().unwrap();
    let second = start().unwrap();
    drop(first);
    assert!(claim_service(&data.folder).is_err());
    assert!(data.folder.join("serve/key").exists());
    drop(second);
    let claim = claim_service(&data.folder)?;
    assert!(start().is_err());
    assert!(remove(&data.folder, None, Duration::ZERO, (), claim).is_empty());
    assert!(!data.folder.exists());
    Ok(())
}
