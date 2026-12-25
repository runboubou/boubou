use super::*;
use crate::windows::verify::install::tests::link_folder;
use std::sync::atomic::{AtomicUsize, Ordering};

const ID: &str = "0123456789abcdef";

/// Everything that BouBou makes, and is gone after every uninstall.
const OURS: [&str; 30] = [
    "desktop.lock",
    "startup.lock",
    "link.lock",
    "setup.log",
    "velopack-setup.exe",
    "BouBou-Setup.exe",
    "previous/current/boubou-desktop.exe",
    "old/Update.exe",
    "logs/boubou.log",
    "logs/boubou.1.log",
    "logs/boubou.2.log",
    "reports/game-link-1766600000.txt",
    "cuda-cache/index",
    "cuda-cache/a/b/kernel",
    "runner/lock",
    "runner/tested",
    "runner/0123456789abcdef/runner/checked",
    "runner/0123456789abcdef/runner/py/python.exe",
    "runner/0123456789abcdef/runner/py/Lib/site.py",
    "runner/0123456789abcdef/runner/llm/llama-server.exe",
    "runner/fedcba9876543210.partial/index",
    "runner/fedcba9876543210.partial/index.etag",
    "runner/fedcba9876543210.partial/runner.tar.gz.64",
    "runner/fedcba9876543210.partial/runner.tar.gz.64.etag",
    "runner/fedcba9876543210.partial/runner/py/python.exe",
    "decision.download/lock",
    "decision.download/model.safetensors",
    "decision.download/model.safetensors.etag",
    "decision.download/tokenizer.json.bad",
    "decision.download/NOTICE",
];

/// Five bytes each, with the notices and the index that belong to them.
const MODELS: [&str; 8] = [
    "runner/0123456789abcdef/runner/model/qwen.gguf",
    "runner/0123456789abcdef/runner/stt/model.safetensors",
    "runner/0123456789abcdef/runner/tts/alba.safetensors",
    "runner/0123456789abcdef/runner/notices/LICENSE",
    "runner/fedcba9876543210.partial/runner/model/qwen.gguf",
    "decision/LICENSE",
    "decision/NOTICE",
    "decision/model.safetensors",
];
/// They stay with the models, but are no part of their size.
const TEXTS: [&str; 2] = [
    "runner/0123456789abcdef/runner/py/licenses/components.json",
    "runner/0123456789abcdef/runner/py/licenses/Qwen/LICENSE",
];
const INDEXES: [&str; 2] = [
    "runner/0123456789abcdef/index.json",
    "runner/fedcba9876543210.partial/index.json",
];

/// Beside and between them, and not made by BouBou.
const OTHERS: [&str; 16] = [
    "notes.txt",
    "BouBou-Setup.exe.txt",
    "voices/mine.wav",
    "models/proof.gguf",
    "apps/com.example.reader/to_game.json",
    "logs/mine.log",
    "reports/mine.txt",
    "reports/game-link-mine.txt",
    "runner/notes.txt",
    "runner/0123456789ABCDEE/model.gguf",
    "runner/0123/model.gguf",
    "runner/0123456789abcdef.old/model.gguf",
    "runner/fedcba9876543210.partial/desktop.ini",
    "runner/0123456789abcdef/desktop.ini",
    "decision/mine.txt",
    "decision.download/mine.txt",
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

    fn remove(&self, keep_models: bool) -> Vec<PathBuf> {
        remove(&self.folder, keep_models, Duration::ZERO, ())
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

fn programs_of(data: &Data) -> PathBuf {
    data.folder.join("runner").join(ID).join("runner/py")
}

fn sorted(files: &[&[&str]]) -> Vec<String> {
    let mut files: Vec<_> = files.concat().into_iter().map(str::to_owned).collect();
    files.sort();
    files
}

#[test]
fn everything_of_boubou_goes_and_the_models_only_if_the_person_does_not_keep_them() {
    for others in [&[][..], &OTHERS] {
        let data = Data::new(&[&OURS, &MODELS, &TEXTS, &INDEXES, others]);
        assert_eq!(models(&data.folder), 5 * MODELS.len() as u64);
        assert!(data.remove(true).is_empty());
        assert_eq!(data.files(), sorted(&[&MODELS, &TEXTS, &INDEXES, others]));
        assert_eq!(models(&data.folder), 5 * MODELS.len() as u64);

        assert!(data.remove(false).is_empty());
        assert_eq!(data.files(), sorted(&[others]));
        assert_eq!(data.folder.exists(), !others.is_empty());
        assert_eq!(models(&data.folder), 0);
        // Again, without anything to do.
        assert!(data.remove(false).is_empty());
        assert_eq!(data.files(), sorted(&[others]));
    }
}

#[test]
fn without_models_there_is_nothing_to_keep() {
    let data = Data::new(&[&OURS, &TEXTS, &INDEXES]);
    assert_eq!(models(&data.folder), 0);
    assert!(data.remove(true).is_empty());
    assert!(!data.folder.exists());
}

#[test]
fn a_link_goes_and_what_it_leads_to_stays() {
    // In place of each folder that BouBou makes, and inside of those that go as a whole.
    for link in [
        "previous",
        "old",
        "logs",
        "reports",
        "cuda-cache",
        "cuda-cache/a/b",
        "runner",
        "runner/0123456789abcdef",
        "runner/0123456789abcdef/runner",
        "runner/0123456789abcdef/runner/model",
        "runner/fedcba9876543210.partial",
        "decision",
        "decision.download",
    ] {
        let data = Data::new(&[&OURS, &MODELS, &INDEXES]);
        let target = data.outside.join("target");
        fs::rename(data.folder.join(link), &target).unwrap();
        let before: Vec<_> = items(&target).collect();
        assert!(!before.is_empty());
        link_folder(&target, &data.folder.join(link));
        assert!(models(&data.folder) <= 5 * MODELS.len() as u64);
        assert!(data.remove(false).is_empty(), "{link}");
        assert!(!data.folder.exists(), "{link}");
        assert_eq!(items(&target).collect::<Vec<_>>(), before, "{link}");
    }

    // Keeping the models does not mean to look for them elsewhere.
    let data = Data::new(&[&OURS, &MODELS]);
    let target = data.outside.join("target");
    let programs = programs_of(&data);
    fs::rename(&programs, &target).unwrap();
    link_folder(&target, &programs);
    assert!(data.remove(true).is_empty());
    assert!(target.join("python.exe").exists() && programs.symlink_metadata().is_err());

    let data = Data::new(&[&OURS, &MODELS, &TEXTS]);
    let target = data.outside.join("target");
    let texts = programs_of(&data).join(LICENSES);
    fs::rename(&texts, &target).unwrap();
    link_folder(&target, &texts);
    assert!(data.remove(true).is_empty());
    assert!(target.join("components.json").exists() && !programs_of(&data).exists());
}

#[test]
fn a_data_folder_that_is_a_link_is_left_alone_and_reported() {
    let data = Data::new(&[&OURS, &MODELS]);
    let link = data.outside.join("link");
    link_folder(&data.folder, &link);
    assert_eq!(models(&link), 0);
    let left = remove(&link, false, Duration::ZERO, ());
    assert_eq!(left.iter().collect::<Vec<_>>(), [&link]);
    assert!(link.symlink_metadata().is_ok());
    assert_eq!(data.files(), sorted(&[&OURS, &MODELS]));
}

#[test]
fn files_in_use_are_reported_and_stop_nothing_else() {
    let locked = [
        "cuda-cache/a/b/kernel",
        "logs/boubou.log",
        "runner/0123456789abcdef/runner/py/python.exe",
    ];
    let data = Data::new(&[&OURS, &MODELS, &INDEXES]);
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
    let mut left = remove(&data.folder, false, wait, ());
    #[cfg(unix)]
    let mut left = remove_with(&data.folder, false, wait, (), |path| {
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
    let left = remove_with(&data.folder, false, wait, (), |path| {
        if name(path) == "llama-server.exe" && tries.replace(tries.get() + 1) < 2 {
            return Err(ErrorKind::PermissionDenied.into());
        }
        fs::remove_file(path).or_else(|_| fs::remove_dir(path))
    });
    assert!(left.is_empty() && tries.get() == 3);
    assert!(!data.folder.exists());
}

#[test]
fn what_a_running_command_line_copy_uses_stays() {
    let data = Data::new(&[&OURS, &MODELS]);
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
    remove(&data.folder, false, Duration::ZERO, Claim(&data.folder));
    assert!(!data.folder.exists());
}
