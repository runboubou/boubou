// The desktop's uninstall tests also build this, without the tests that use the rest.
#![cfg_attr(not(test), allow(dead_code, unused_imports))]

use super::*;
use flate2::{Compression, write::GzEncoder};
use serde_json::json;
use std::{
    collections::BTreeMap,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
};
use tar::EntryType;

type Packed = fn(&str, &[u8]) -> Vec<u8>;
type Files = BTreeMap<&'static str, Vec<u8>>;

/// Longer than the 100 bytes that a tar header holds, like some names in the T1 archive.
const LONG: &str = "py/Lib/site-packages/a_package_with_a_long_name/and_a_folder_with_a_long_name/a_module_with_a_long_name.py";

fn files() -> Files {
    // The stand-in model does not compress, so that a transfer can end inside of it.
    let mut state = 1u32;
    let model = std::iter::repeat_with(|| {
        state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        (state >> 16) as u8
    });
    BTreeMap::from([
        ("llm/llama-server.exe", b"server".to_vec()),
        ("model/qwen.gguf", model.take(300_000).collect()),
        (LONG, b"module".to_vec()),
        ("py/empty.py", Vec::new()),
        ("py/python.exe", b"python".to_vec()),
        ("stt/model.safetensors", b"speech".to_vec()),
        ("tts/alba.safetensors", b"voice".to_vec()),
        ("vad/smart-turn.onnx", b"detector".to_vec()),
    ])
}

fn member(files: &[(&str, &[u8], EntryType)]) -> Vec<u8> {
    let mut archive = tar::Builder::new(Vec::new());
    for &(path, data, kind) in files {
        let mut header = tar::Header::new_ustar();
        header.set_entry_type(kind);
        header.set_mode(0o644);
        header.set_size(data.len() as u64);
        archive.append_data(&mut header, path, data).unwrap();
    }
    let mut member = GzEncoder::new(Vec::new(), Compression::fast());
    // Without the end of the archive, like all members but the last.
    member.write_all(archive.get_ref()).unwrap();
    member.finish().unwrap()
}

fn regular(path: &str, data: &[u8]) -> Vec<u8> {
    member(&[(path, data, EntryType::Regular)])
}

/// What the server holds, and what it has been asked for.
#[derive(Default)]
struct Site {
    archive: Vec<u8>,
    index: Vec<u8>,
    tag: &'static str,
    ignores_ranges: bool,
    /// The connection is lost after this many bytes of the archive.
    limit: Option<usize>,
    log: Vec<String>,
}

impl Site {
    fn publish(&mut self, files: &Files, packed: impl Fn(&str, &[u8]) -> Vec<u8>) {
        self.archive.clear();
        let mut entries = Vec::new();
        for (path, data) in files {
            let member = packed(path, data);
            entries.push(json!({
                "path": path, "size": data.len(), "sha256": hex(&Sha256::digest(data)),
                "offset": self.archive.len(), "compressed_size": member.len(),
                "compressed_sha256": hex(&Sha256::digest(&member)),
            }));
            self.archive.extend(member);
        }
        self.index = serde_json::to_vec(&json!({
            "version": 1, "profile": "T1", "entries": entries,
            "size": self.archive.len(), "sha256": hex(&Sha256::digest(&self.archive)),
            "installed_size": files.values().map(Vec::len).sum::<usize>(),
        }))
        .unwrap();
    }

    fn entry(&self, path: &str) -> (usize, usize) {
        let index: serde_json::Value = serde_json::from_slice(&self.index).unwrap();
        let entries = index["entries"].as_array().unwrap();
        let entry = entries.iter().find(|entry| entry["path"] == path).unwrap();
        let number = |name| entry[name].as_u64().unwrap() as usize;
        (number("offset"), number("compressed_size"))
    }

    /// The archive's range that a line of the log asks for, with both ends included.
    fn asked(&self, path: &str) -> String {
        let (offset, size) = self.entry(path);
        format!("/archive bytes={offset}-{}", offset + size - 1)
    }

    fn answer(&mut self, request: &[String]) -> Vec<u8> {
        let header = |name: &str| request.iter().find_map(|line| line.strip_prefix(name));
        let path = request[0].split(' ').nth(1).unwrap();
        let range = header("range: ");
        self.log.push(match range {
            Some(range) => format!("{path} {range}"),
            None => path.to_owned(),
        });
        let body = if path == "/index" {
            &self.index
        } else {
            &self.archive
        };
        let tag = format!("\"{}\"", self.tag);
        let valid = header("if-range: ").is_none_or(|sent| sent == tag);
        let (mut head, body) = match range.filter(|_| valid && !self.ignores_ranges) {
            None => ("200 OK".to_owned(), &body[..]),
            Some(range) => {
                let (start, end) = range.trim_start_matches("bytes=").split_once('-').unwrap();
                let (start, end): (usize, usize) = (start.parse().unwrap(), end.parse().unwrap());
                let total = body.len();
                (
                    format!("206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total}"),
                    &body[start..=end],
                )
            }
        };
        let mut sent = body;
        if let Some(left) = self.limit.as_mut().filter(|_| path == "/archive") {
            if *left == 0 {
                return b"HTTP/1.1 503 -\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into();
            }
            sent = &body[..body.len().min(*left)];
            *left -= sent.len();
        }
        head += &format!(
            "\r\nETag: {tag}\r\nContent-Length: {}\r\nConnection: close",
            body.len()
        );
        [format!("HTTP/1.1 {head}\r\n\r\n").as_bytes(), sent].concat()
    }
}

struct Fixture {
    home: PathBuf,
    address: String,
    site: Arc<Mutex<Site>>,
}

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let home = std::env::temp_dir().join(format!(
            "boubou-install-{}-{} 语音",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let site = Arc::new(Mutex::new(Site {
            tag: "a",
            ..Site::default()
        }));
        site.lock().unwrap().publish(&files(), regular);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let shared = site.clone();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let request: Vec<_> = BufReader::new(&stream)
                    .lines()
                    .map(|line| line.unwrap().to_ascii_lowercase())
                    .take_while(|line| !line.is_empty())
                    .collect();
                let answer = shared.lock().unwrap().answer(&request);
                // The client may have left.
                let _ = stream.write_all(&answer);
            }
        });
        Self {
            home,
            address,
            site,
        }
    }

    fn site(&self) -> std::sync::MutexGuard<'_, Site> {
        self.site.lock().unwrap()
    }

    fn pin(&self) -> String {
        hex(&Sha256::digest(&self.site().index))
    }

    fn installed(&self) -> PathBuf {
        self.home.join(&self.pin()[..16])
    }

    fn staging(&self) -> PathBuf {
        self.home.join(format!("{}.partial", &self.pin()[..16]))
    }

    fn install_with(
        &self,
        pin: &str,
        check: Check,
        progress: &dyn Fn(u64, u64),
    ) -> Result<PathBuf> {
        self.while_reading(pin, check, progress, || Ok(()))
    }

    fn while_reading(
        &self,
        pin: &str,
        check: Check,
        progress: &dyn Fn(u64, u64),
        before_repair: impl FnOnce() -> Result<()>,
    ) -> Result<PathBuf> {
        let index_size = self.site().index.len() as u64;
        self.site().log.clear();
        install(
            &self.home,
            &Release {
                archive_url: &format!("{}/archive", self.address),
                index_url: &format!("{}/index", self.address),
                index_size,
                index_sha256: pin,
            },
            check,
            progress,
            before_repair,
        )
    }

    fn install(&self) -> Result<PathBuf> {
        self.install_with(&self.pin(), &|| Ok(()), &|_, _| ())
    }

    /// Installs and compares the result with `files`.
    fn complete(&self, files: &Files) {
        let folder = self.install().unwrap();
        assert_eq!(folder, self.installed());
        for (path, data) in files {
            assert_eq!(&fs::read(folder.join(RUNNER).join(path)).unwrap(), data);
        }
        let (runner, index) = (folder.join(RUNNER), folder.join(INDEX));
        assert_eq!(
            super::super::runner(&runner, &index, &self.pin()).unwrap(),
            files.len()
        );
        assert!(!self.staging().exists());
    }

    fn asked(&self, path: &str) -> String {
        self.site().asked(path)
    }

    fn log(&self) -> Vec<String> {
        self.site().log.clone()
    }

    fn names(&self) -> Vec<String> {
        let names = fs::read_dir(&self.home).unwrap();
        let mut names: Vec<_> = names
            .map(|item| item.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.home);
    }
}

/// A link to a folder that needs no special right on Windows.
pub fn link_folder(target: &Path, link: &Path) {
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

// On Unix another test's child can inherit the install lock until it starts. Tests that need
// the same folder unlocked for their next install run in a process of their own.
#[test]
fn a_new_runner_is_downloaded_once() {
    #[cfg(unix)]
    if crate::test_support::passed_alone() {
        return;
    }
    let f = Fixture::new();
    let seen = Mutex::new(Vec::new());
    f.install_with(&f.pin(), &|| Ok(()), &|bytes, total| {
        seen.lock().unwrap().push((bytes, total));
    })
    .unwrap();
    let size = f.site().archive.len() as u64;
    assert_eq!(f.log(), ["/index", "/archive"]);
    let seen = seen.into_inner().unwrap();
    assert_eq!(seen[0], (0, size));
    assert_eq!(seen.last(), Some(&(size, size)));
    assert!(seen.is_sorted());
    // The first launch does not hash the files again.
    let root = f.installed().join(RUNNER);
    assert!(root.join("checked").exists());
    let reading = hold(&root, &f.pin()).unwrap().unwrap();
    f.complete(&files());
    assert_eq!(f.log(), [""; 0]);
    fs::remove_file(root.join("model/qwen.gguf")).unwrap();
    assert!(f.install().is_err());
    assert!(f.log().is_empty());
    f.while_reading(&f.pin(), &|| Ok(()), &|_, _| (), || {
        drop(reading);
        Ok(())
    })
    .unwrap();
    assert!(root.join("model/qwen.gguf").exists());
    f.complete(&files());
}

#[test]
fn a_lost_connection_continues_and_a_new_file_on_the_server_starts_again() {
    #[cfg(unix)]
    if crate::test_support::passed_alone() {
        return;
    }
    for (tag, damaged) in [("a", false), ("b", false), ("b", true)] {
        let f = Fixture::new();
        f.site().limit = Some(200_000);
        let error = f.install().unwrap_err().to_string();
        assert!(error.ends_with("HTTP 503 Service Unavailable"), "{error}");
        assert!(!f.installed().exists());
        let last = f.site().archive.len() - 1;
        let resumed = format!("/archive bytes=200000-{last}");
        // Five new tries after the first one.
        let mut expected = vec!["/index", "/archive"];
        expected.extend([resumed.as_str(); 5]);
        assert_eq!(f.log(), expected);

        f.site().limit = None;
        f.site().tag = tag;
        if damaged {
            f.site().archive[100_000] ^= 1;
            let error = f.install().unwrap_err().to_string();
            assert_eq!(error, "The downloaded runner files failed verification.");
            assert!(!f.installed().exists());
            // The bad bytes are not used by the next call.
            f.site().archive[100_000] ^= 1;
            f.complete(&files());
            assert_eq!(f.log(), ["/archive"]);
        } else {
            f.complete(&files());
            // The request with the old tag is answered with the whole new file.
            assert_eq!(f.log(), [resumed]);
        }
    }
}

#[test]
fn a_range_starts_again_at_its_own_start() {
    #[cfg(unix)]
    if crate::test_support::passed_alone() {
        return;
    }
    let f = Fixture::new();
    f.complete(&files());
    let model = f.installed().join(RUNNER).join("model/qwen.gguf");
    fs::remove_file(model).unwrap();
    f.site().limit = Some(1000);
    f.install().unwrap_err();
    f.site().limit = None;
    f.site().tag = "b";
    f.complete(&files());
    let whole = f.asked("model/qwen.gguf");
    let (offset, size) = f.site().entry("model/qwen.gguf");
    let rest = format!("/archive bytes={}-{}", offset + 1000, offset + size - 1);
    assert_eq!(f.log(), [rest, whole]);
}

#[test]
fn a_server_without_ranges_cannot_repair() {
    #[cfg(unix)]
    if crate::test_support::passed_alone() {
        return;
    }
    let f = Fixture::new();
    f.complete(&files());
    fs::remove_file(f.installed().join(RUNNER).join("py/python.exe")).unwrap();
    f.site().ignores_ranges = true;
    let error = f.install().unwrap_err().to_string();
    assert!(error.ends_with(" does not send ranges."), "{error}");
}

#[test]
fn an_index_with_another_digest_is_refused_before_the_archive() {
    #[cfg(unix)]
    if crate::test_support::passed_alone() {
        return;
    }
    let f = Fixture::new();
    let good = f.pin();
    f.site().index[0] = b' ';
    for _ in 0..2 {
        let error = f
            .install_with(&good, &|| Ok(()), &|_, _| panic!("reported progress"))
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "The downloaded T1 index does not match the trusted digest."
        );
        assert_eq!(f.log(), ["/index"]);
    }
    f.site().index[0] = b'{';
    f.complete(&files());
    for bad in ["", &good.to_uppercase(), &"../".repeat(22)[..64]] {
        let error = f.install_with(bad, &|| Ok(()), &|_, _| ()).unwrap_err();
        assert_eq!(error.to_string(), "Expected a SHA-256 index digest.");
    }
}

#[test]
fn paths_outside_the_folder_are_refused_before_the_archive() {
    for path in [
        "py/../../outside",
        "../outside",
        "/py/outside",
        "C:/py/outside",
        "C:outside",
        "py/python.exe:stream",
        "py/a\\outside",
        "py/NUL",
        "py/COM1.txt",
        "py/PYTHON.exe",
        "PY/python.exe",
        "py/outside.",
    ] {
        let f = Fixture::new();
        let mut files = files();
        files.insert(path, b"outside".to_vec());
        // The index alone decides. A tar header would not take some of these.
        f.site()
            .publish(&files, |_, data| regular("py/outside", data));
        let error = f.install().unwrap_err();
        assert_eq!(error.to_string(), "Invalid T1 index.", "{path}");
        assert_eq!(f.log(), ["/index"]);
        assert!(!f.installed().exists() && !f.home.join("outside").exists());
    }
}

#[test]
fn links_and_other_names_in_the_archive_are_refused() {
    let packed: [Packed; 4] = [
        |path, _| member(&[(path, b"", EntryType::Symlink)]),
        |path, _| member(&[(path, b"", EntryType::Directory)]),
        |_, data| regular("py/other", data),
        |path, data| {
            let kind = EntryType::Regular;
            member(&[(path, data, kind), ("py/other", data, kind)])
        },
    ];
    for packed in packed {
        let f = Fixture::new();
        f.site().publish(&files(), |path, data| {
            // An empty file differs from the first two in nothing but its kind.
            if path == "py/empty.py" {
                packed(path, data)
            } else {
                regular(path, data)
            }
        });
        assert_eq!(
            f.install().unwrap_err().to_string(),
            "Unexpected file in the T1 archive"
        );
        assert!(!f.installed().exists());
    }
}

#[test]
fn repair_fetches_only_what_is_damaged_or_missing() {
    #[cfg(unix)]
    if crate::test_support::passed_alone() {
        return;
    }
    let f = Fixture::new();
    f.complete(&files());
    let runner = f.installed().join(RUNNER);
    // The size stays, so only the content tells.
    fs::write(runner.join("py/python.exe"), b"PYTHON").unwrap();
    fs::remove_file(runner.join("llm/llama-server.exe")).unwrap();
    super::super::recheck(&runner);
    f.complete(&files());
    let site = |path| f.asked(path);
    assert_eq!(
        f.log(),
        [site("llm/llama-server.exe"), site("py/python.exe")]
    );

    // An additional file costs no transfer.
    fs::create_dir(runner.join("py/__pycache__")).unwrap();
    fs::write(runner.join("py/__pycache__/x.pyc"), b"x").unwrap();
    f.complete(&files());
    assert_eq!(f.log(), [""; 0]);

    // Neither does a crash just before the runner gets its final name.
    fs::rename(f.installed(), f.staging()).unwrap();
    f.complete(&files());
    assert_eq!(f.log(), [""; 0]);
}

#[test]
fn other_files_in_the_folder_do_not_stop_a_repair() {
    #[cfg(unix)]
    if crate::test_support::passed_alone() {
        return;
    }
    let f = Fixture::new();
    f.complete(&files());
    for name in ["desktop.ini", "notes.txt"] {
        fs::write(f.installed().join(name), name).unwrap();
    }
    fs::remove_file(f.installed().join(RUNNER).join("py/python.exe")).unwrap();
    f.complete(&files());
    assert_eq!(f.log(), [f.asked("py/python.exe")]);
    for name in ["desktop.ini", "notes.txt"] {
        assert_eq!(fs::read_to_string(f.installed().join(name)).unwrap(), name);
    }
}

#[test]
fn a_damaged_file_is_gone_before_its_replacement_needs_space() {
    #[cfg(unix)]
    if crate::test_support::passed_alone() {
        return;
    }
    let f = Fixture::new();
    f.complete(&files());
    let runner = f.installed().join(RUNNER);
    fs::write(runner.join("model/qwen.gguf"), b"damaged").unwrap();
    f.install_with(&f.pin(), &|| Ok(()), &|_, _| assert!(!runner.exists()))
        .unwrap();
    f.complete(&files());
}

/// Installs, lets `keep_models` uninstall a data folder that holds the home as `releases`, and
/// installs again with what stays.
pub fn models_that_an_uninstall_kept_are_checked_and_reused(
    releases: &str,
    keep_models: impl Fn(&Path),
) {
    let f = Fixture::new();
    f.complete(&files());
    let data = f.home.with_added_extension("data");
    let uninstall = || {
        fs::create_dir(&data).unwrap();
        fs::rename(&f.home, data.join(releases)).unwrap();
        keep_models(&data);
        fs::rename(data.join(releases), &f.home).unwrap();
        fs::remove_dir(&data).unwrap();
    };
    uninstall();
    assert_eq!(f.names(), [&f.pin()[..16]]);
    let runner = f.installed().join(RUNNER);
    assert!(!runner.join("py").exists() && !runner.join("llm").exists());
    // The size stays, so only the content tells.
    fs::write(runner.join("vad/smart-turn.onnx"), b"DETECTOR").unwrap();
    f.complete(&files());
    let (start, _) = f.site().entry(LONG);
    let (last, size) = f.site().entry("py/python.exe");
    let programs = format!("/archive bytes={start}-{}", last + size - 1);
    let missing = [f.asked("llm/llama-server.exe"), programs];
    assert_eq!(
        f.log(),
        [&missing[..], &[f.asked("vad/smart-turn.onnx")]].concat()
    );

    // They also stay if the next installation did not finish, and another version takes them too.
    uninstall();
    f.site().limit = Some(0);
    f.install().unwrap_err();
    uninstall();
    assert_eq!(f.names(), [format!("{}.partial", &f.pin()[..16])]);
    f.site().limit = None;
    let mut new = files();
    new.insert("py/python.exe", b"another python".to_vec());
    f.site().publish(&new, regular);
    f.complete(&new);
    let asked = f.log().join(" ");
    assert!(!asked.contains(&f.asked("model/qwen.gguf")), "{asked}");
}

#[test]
fn an_update_reuses_an_unfinished_download() {
    #[cfg(unix)]
    if crate::test_support::passed_alone() {
        return;
    }
    let f = Fixture::new();
    f.complete(&files());
    let ended = f.staging();
    fs::rename(f.installed(), &ended).unwrap();
    fs::remove_file(ended.join(RUNNER).join("tts/alba.safetensors")).unwrap();
    fs::write(ended.join("runner.tar.gz.0"), b"piece").unwrap();
    let mut new = files();
    new.insert("vad/smart-turn.onnx", b"another detector".to_vec());
    f.site().publish(&new, regular);
    f.complete(&new);
    let (start, _) = f.site().entry("tts/alba.safetensors");
    let last = f.site().archive.len() - 1;
    assert_eq!(
        f.log(),
        [
            "/index".to_owned(),
            format!("/archive bytes={start}-{last}")
        ]
    );
    assert!(!ended.exists());
}

#[test]
fn a_second_setup_is_refused_while_one_runs() {
    let f = Fixture::new();
    f.install_with(&f.pin(), &|| Ok(()), &|_, _| {
        let release = Release {
            archive_url: "",
            index_url: "",
            index_size: 0,
            index_sha256: &"0".repeat(64),
        };
        let error = install(&f.home, &release, &|| Ok(()), &|_, _| (), || Ok(())).unwrap_err();
        assert_eq!(error.to_string(), "Another setup is still stopping.");
    })
    .unwrap();
}

#[test]
fn an_update_reuses_the_older_runner_and_keeps_it_until_the_next_call() {
    #[cfg(unix)]
    if crate::test_support::passed_alone() {
        return;
    }
    let f = Fixture::new();
    f.complete(&files());
    let old = f.installed();
    // Not ours, whatever they are called.
    let foreign = ["0123456789abcdef", "0123456789abcdef.partial", "notes"];
    for name in foreign {
        fs::create_dir_all(f.home.join(name).join(RUNNER)).unwrap();
        fs::write(f.home.join(name).join(INDEX), b"{}").unwrap();
    }
    let mut new = files();
    new.insert("py/python.exe", b"another python".to_vec());
    new.remove("py/empty.py");
    new.insert("stt/new", b"new".to_vec());
    f.site().publish(&new, regular);
    f.site().limit = Some(0);
    f.install().unwrap_err();
    let runner = |folder: &Path| folder.join(RUNNER).join("py/python.exe");
    assert_eq!(fs::read(runner(&old)).unwrap(), b"python");
    f.site().limit = None;
    f.complete(&new);
    assert_eq!(f.log(), [f.asked("py/python.exe"), f.asked("stt/new")]);
    assert_eq!(fs::read(runner(&old)).unwrap(), b"python");

    f.complete(&new);
    assert!(!old.exists());

    // What an ended job of yet another release left goes too.
    let mut stale = files();
    stale.remove("py/empty.py");
    let current = f.installed();
    let index = std::mem::take(&mut f.site().index);
    f.site().publish(&stale, regular);
    f.site().limit = Some(200_000);
    let kept = f.home.join("kept");
    fs::rename(&current, &kept).unwrap();
    f.install().unwrap_err();
    let staging = f.staging();
    assert!(staging.exists());
    fs::rename(&kept, &current).unwrap();
    f.site().index = index;
    f.complete(&new);
    assert!(!staging.exists());
    let id = &f.pin()[..16];
    let mut expected = foreign.to_vec();
    expected.extend([id, "lock"]);
    expected.sort_unstable();
    assert_eq!(f.names(), expected);
}

#[test]
fn a_full_drive_is_reported_before_the_archive() {
    let f = Fixture::new();
    let size = 1u64 << 60;
    let mut index: serde_json::Value = serde_json::from_slice(&f.site().index).unwrap();
    let entries = index["entries"].as_array_mut().unwrap();
    let installed = entries.iter().map(|entry| entry["size"].as_u64().unwrap());
    let last = entries.last().unwrap()["size"].as_u64().unwrap();
    let total = installed.sum::<u64>() - last + size;
    entries.last_mut().unwrap()["size"] = json!(size);
    index["installed_size"] = json!(total);
    f.site().index = serde_json::to_vec(&index).unwrap();
    let archive = f.site().archive.len() as u64;
    let error = f
        .install_with(&f.pin(), &|| Ok(()), &|_, _| panic!("reported progress"))
        .unwrap_err();
    // The unpacked files and the archive are on the drive together.
    let free = total + archive - error.downcast_ref::<NoSpace>().unwrap().0;
    assert!((1..=fs2::total_space(&f.home).unwrap()).contains(&free));
    assert_eq!(f.log(), ["/index"]);
}

#[test]
fn a_drive_that_fills_up_is_reported_and_the_job_continues_later() {
    #[cfg(unix)]
    if crate::test_support::passed_alone() {
        return;
    }
    let f = Fixture::new();
    let staged = f.staging().join(RUNNER).join("py/python.exe");
    let error = f
        .install_with(
            &f.pin(),
            &|| {
                ensure!(!staged.exists(), io::Error::from(ErrorKind::StorageFull));
                Ok(())
            },
            &|_, _| (),
        )
        .unwrap_err();
    assert_eq!(error.downcast_ref::<NoSpace>(), Some(&NoSpace(1)));
    f.complete(&files());
    // The files before that one are still there.
    let (offset, _) = f.site().entry("py/python.exe");
    let last = f.site().archive.len() - 1;
    assert_eq!(f.log(), [format!("/archive bytes={offset}-{last}")]);
}

#[test]
fn a_cancelled_job_ends_and_continues_later() {
    #[cfg(unix)]
    if crate::test_support::passed_alone() {
        return;
    }
    let f = Fixture::new();
    let received = AtomicUsize::new(0);
    let part = f.staging().join("runner.tar.gz.0");
    let error = f
        .install_with(
            &f.pin(),
            &|| {
                ensure!(received.load(Ordering::Relaxed) == 0, "Cancelled");
                Ok(())
            },
            &|bytes, _| received.store(bytes as usize, Ordering::Relaxed),
        )
        .unwrap_err();
    assert_eq!(error.to_string(), "Cancelled");
    assert!(!f.installed().exists());
    let start = fs::metadata(part).unwrap().len();
    f.complete(&files());
    let last = f.site().archive.len() - 1;
    let resumed = format!("/archive bytes={start}-{last}");
    assert_eq!(f.log(), [resumed]);
}

#[test]
fn links_in_the_folders_are_never_followed() {
    #[cfg(unix)]
    if crate::test_support::passed_alone() {
        return;
    }
    let f = Fixture::new();
    f.complete(&files());
    let outside = f.home.with_added_extension("outside");
    fs::create_dir(&outside).unwrap();
    let python = f.installed().join(RUNNER).join("py");
    // In a damaged runner, then in the one that is being prepared.
    fs::rename(&python, outside.join("py")).unwrap();
    link_folder(&outside.join("py"), &python);
    f.complete(&files());
    fs::rename(f.installed(), f.staging()).unwrap();
    let staged = f.staging().join(RUNNER).join("py");
    fs::remove_dir_all(&staged).unwrap();
    link_folder(&outside.join("py"), &staged);
    f.complete(&files());
    // In place of the whole release.
    fs::rename(f.installed(), outside.join("release")).unwrap();
    fs::remove_file(outside.join("release").join(RUNNER).join("py/python.exe")).unwrap();
    link_folder(&outside.join("release"), &f.installed());
    let error = f.install().unwrap_err();
    assert_eq!(error.to_string(), FOREIGN);
    for path in ["py/python.exe", "release/runner/model/qwen.gguf"] {
        assert!(outside.join(path).exists(), "{path}");
    }
    remove(&f.installed()).unwrap();
    f.complete(&files());
    fs::remove_dir_all(outside).unwrap();
}

#[test]
fn neighbouring_files_share_a_request_up_to_the_limit() {
    let f = Fixture::new();
    let index: super::super::Index = serde_json::from_slice(&f.site().index).unwrap();
    let names = |limit, skip: &str| -> Vec<Vec<String>> {
        let entries = index.entries.iter().filter(|entry| entry.path != skip);
        let group = |batch: Vec<&Entry>| batch.iter().map(|entry| entry.path.clone()).collect();
        batches(entries, limit).into_iter().map(group).collect()
    };
    assert_eq!(names(u64::MAX, "").len(), 1);
    assert_eq!(names(u64::MAX, "py/empty.py").len(), 2);
    // The model exceeds the limit alone.
    let sizes: Vec<_> = names(1000, "").iter().map(Vec::len).collect();
    assert_eq!(sizes[..2], [1, 1]);
    assert!(sizes.len() < index.entries.len());
    assert_eq!(names(1, "").len(), index.entries.len());
}

#[test]
fn a_build_names_the_whole_release_or_none() {
    const PAGE: &str = "https://example.com/runner";
    let digest = "0a".repeat(32);
    let read = |values: [&str; 4]| {
        let [archive, index, size, digest] = values;
        Release::read(Some(archive), Some(index), Some(size), Some(digest)).map(|release| {
            release.map(|release| (release.index_url.to_owned(), release.index_size))
        })
    };
    let good = [PAGE, PAGE, "12", &digest];
    assert_eq!(read(good), Ok(Some((PAGE.to_owned(), 12))));
    assert_eq!(Release::read(None, None, None, None), Ok(None));
    // A workflow passes on a variable that is not set as an empty one.
    assert_eq!(read([""; 4]), Ok(None));
    for (at, wrong) in [
        (0, ""),
        (1, ""),
        (2, ""),
        (3, ""),
        (0, "https://"),
        (0, "ftp://example.com/runner"),
        (1, "https://example.com/a runner"),
        (2, "0"),
        (2, "-1"),
        (2, "33554433"),
        (3, &digest.to_uppercase()),
        (3, &digest[1..]),
    ] {
        let mut values = good;
        values[at] = wrong;
        assert!(read(values).is_err(), "{values:?}");
    }
    let mut local = good;
    local[0] = "http://127.0.0.1/runner";
    assert_eq!(read(local).is_ok(), cfg!(debug_assertions));
}
