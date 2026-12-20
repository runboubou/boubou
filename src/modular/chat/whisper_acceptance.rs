use super::Server;
use std::{
    collections::BTreeSet,
    fs,
    io::Read,
    net::TcpStream,
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
    time::Duration,
};

// Create the fixture with:
//   say -o /tmp/boubou-words.aiff "Hello. Dinner is ready."
//   afconvert -f WAVE -d LEI16@16000 /tmp/boubou-words.aiff /tmp/boubou-words.wav
// Stage this test executable beside the package's qwen/ directory, then run:
//   BOUBOU_TEST_WHISPER_CACHE=/absolute/empty-cache \
//   BOUBOU_TEST_WHISPER_WAV=/absolute/boubou-words.wav \
//   ./boubou-test --exact modular::chat::whisper_acceptance::cold_and_warm_private_transcription --ignored --nocapture
fn entries(root: &Path) -> (BTreeSet<PathBuf>, BTreeSet<PathBuf>) {
    fn walk(root: &Path, dir: &Path, dirs: &mut BTreeSet<PathBuf>, files: &mut BTreeSet<PathBuf>) {
        for entry in fs::read_dir(dir).expect("cannot read cache directory") {
            let entry = entry.expect("cannot read cache entry");
            let path = entry.path();
            let kind = fs::symlink_metadata(&path)
                .expect("cannot inspect cache entry")
                .file_type();
            assert!(!kind.is_symlink(), "cache contains a symlink");
            assert!(
                fs::canonicalize(&path)
                    .expect("cannot resolve cache entry")
                    .starts_with(root),
                "cache entry escapes cache"
            );
            let relative = path
                .strip_prefix(root)
                .expect("cache entry outside cache")
                .to_owned();
            if kind.is_dir() {
                dirs.insert(relative);
                walk(root, &path, dirs, files);
            } else {
                assert!(kind.is_file(), "cache contains a non-file");
                files.insert(relative);
            }
        }
    }
    let mut dirs = BTreeSet::new();
    let mut files = BTreeSet::new();
    walk(root, root, &mut dirs, &mut files);
    (dirs, files)
}

fn inventory(cache: &Path) -> BTreeSet<PathBuf> {
    let hub = cache.join("qwen/hub");
    assert!(
        fs::symlink_metadata(&hub)
            .expect("missing model cache")
            .file_type()
            .is_dir()
    );
    let (_, files) = entries(&hub);
    files
        .into_iter()
        .map(|path| Path::new("hub").join(path))
        .collect()
}

fn check_status(response: &reqwest::blocking::Response, wanted: u16) {
    assert_eq!(
        response.status().as_u16(),
        wanted,
        "unexpected route status"
    );
}

fn launch_error(error: &anyhow::Error) -> &'static str {
    let details = format!("{error:#}").to_ascii_lowercase();
    if details.contains("manifest") || details.contains("package") {
        "check the staged qwen runtime.json, models.json and runner files"
    } else if details.contains("sha-256")
        || details.contains("verification")
        || details.contains("corrupted")
    {
        "asset verification failed; check the staged archive and model cache"
    } else if details.contains("offline") || details.contains("missing") {
        "required cache files are missing; check the cold preparation and package"
    } else if details.contains("download") || details.contains("http ") {
        "download failed; check network access and the pinned model sources"
    } else if details.contains("runner") || details.contains("engine") {
        "runner startup failed; check the packaged runtime and native prerequisites"
    } else {
        "preparation failed; check package, cache permissions and network access"
    }
}

fn check_routes(server: &Server, wav: &[u8]) {
    use reqwest::{Method, blocking::Client, redirect::Policy};
    let client = Client::builder()
        .no_proxy()
        .redirect(Policy::none())
        .connect_timeout(Duration::from_secs(2))
        .timeout(Duration::from_secs(180))
        .build()
        .expect("cannot build local client");
    let base = format!("http://{}", server.address);
    let key = &server.channel().expect("missing private channel").key;
    for (method, path, authorized, wanted) in [
        (Method::POST, "/v1/audio/transcriptions", false, 403),
        (Method::POST, "/v1/audio/speech", true, 404),
        (Method::GET, "/v1/realtime", true, 404),
    ] {
        let mut request = client.request(method, format!("{base}{path}"));
        if authorized {
            request = request.header("Boubou-Runner-Key", key.as_str());
        }
        let response = request
            .send()
            .unwrap_or_else(|_| panic!("route request failed"));
        check_status(&response, wanted);
    }
    let mut body = b"--boubou-test\r\nContent-Disposition: form-data; name=\"file\"; filename=\"speech.wav\"\r\nContent-Type: audio/wav\r\n\r\n".to_vec();
    body.extend_from_slice(wav);
    body.extend_from_slice(b"\r\n--boubou-test--\r\n");
    let response = client
        .post(format!("{base}/v1/audio/transcriptions"))
        .header("Boubou-Runner-Key", key.as_str())
        .header("Content-Type", "multipart/form-data; boundary=boubou-test")
        .body(body)
        .send()
        .unwrap_or_else(|_| panic!("transcription request failed"));
    check_status(&response, 200);
    let mut bytes = Vec::new();
    response
        .take(65_537)
        .read_to_end(&mut bytes)
        .expect("cannot read transcription");
    assert!(bytes.len() <= 65_536, "transcription response too large");
    let json: serde_json::Value =
        serde_json::from_slice(&bytes).expect("invalid transcription JSON");
    let text = json
        .get("text")
        .and_then(|value| value.as_str())
        .expect("missing transcription")
        .to_lowercase();
    assert!(
        ["hello", "dinner", "ready"]
            .iter()
            .all(|word| text.contains(word)),
        "fixture transcription did not contain the expected words"
    );
}

#[test]
#[ignore = "requires Apple Silicon, packaged runner, network and a synthetic WAV"]
fn cold_and_warm_private_transcription() {
    assert_eq!(
        (std::env::consts::OS, std::env::consts::ARCH),
        ("macos", "aarch64"),
        "this acceptance test requires an Apple Silicon Mac"
    );
    let cache = PathBuf::from(
        std::env::var_os("BOUBOU_TEST_WHISPER_CACHE").expect("set BOUBOU_TEST_WHISPER_CACHE"),
    );
    let wav_path = PathBuf::from(
        std::env::var_os("BOUBOU_TEST_WHISPER_WAV").expect("set BOUBOU_TEST_WHISPER_WAV"),
    );
    assert!(
        cache.is_absolute() && wav_path.is_absolute(),
        "fixture paths must be absolute"
    );
    assert!(
        fs::symlink_metadata(&cache)
            .expect("missing cache directory")
            .file_type()
            .is_dir(),
        "cache must be a directory"
    );
    assert!(
        fs::symlink_metadata(&wav_path)
            .expect("missing WAV")
            .file_type()
            .is_file(),
        "WAV must be a regular file"
    );
    let cache = fs::canonicalize(cache).expect("cannot resolve cache");
    let wav_file = fs::File::open(wav_path).expect("cannot open WAV");
    let mut wav = Vec::new();
    wav_file
        .take(25 * 1024 * 1024 + 1)
        .read_to_end(&mut wav)
        .expect("cannot read WAV");
    assert!(
        !wav.is_empty() && wav.len() <= 25 * 1024 * 1024,
        "invalid WAV size"
    );

    let dir = crate::modular::release_dir().expect("cannot locate package");
    assert!(
        crate::modular::packaged(),
        "package manifests are required beside the executable"
    );
    let runner = crate::modular::runner(&dir).expect("invalid runner manifest");
    let files = crate::modular::model_files(crate::modular::WHISPER_PROFILE, &dir)
        .expect("invalid model manifest");
    let owners = vec![crate::modular::WHISPER_PROFILE.to_owned()];
    let selected = crate::modular::selected_model_files(
        &files,
        &owners,
        crate::modular::Preparation::WhisperOnly,
    )
    .expect("invalid Whisper inventory");
    let expected: BTreeSet<PathBuf> = selected.iter().map(|file| file.path.clone()).collect();
    assert_eq!(expected.len(), 10, "expected ten Whisper files");

    let (dirs, present) = entries(&cache);
    let runtime = Path::new("qwen/runtimes").join(&runner.sha256);
    let archive = runtime.join("runner.tar.gz");
    let allowed_dirs: BTreeSet<PathBuf> = [
        PathBuf::from("qwen"),
        PathBuf::from("qwen/runtimes"),
        runtime,
    ]
    .into_iter()
    .collect();
    assert!(
        dirs.is_subset(&allowed_dirs),
        "cache contains unexpected directories"
    );
    assert!(
        present.is_empty() || present == BTreeSet::from([archive.clone()]),
        "cache contains unexpected files"
    );
    if present.contains(&archive) {
        assert!(
            crate::assets::verified(&cache.join(&archive), &runner.archive())
                .expect("cannot verify runtime archive"),
            "invalid runtime archive"
        );
    }

    let stopped = AtomicBool::new(false);
    println!("cold launch");
    let (server, _, _) = crate::modular::start_transcription(&cache, false, &stopped)
        .unwrap_or_else(|error| panic!("cold launch failed: {}", launch_error(&error)));
    assert_eq!(inventory(&cache), expected, "cold inventory mismatch");
    println!("verified model files: {}", expected.len());
    println!("cold transcription");
    check_routes(&server, &wav);
    assert_eq!(
        inventory(&cache),
        expected,
        "inventory changed after cold request"
    );
    let address = server.address;
    drop(server);
    assert!(
        TcpStream::connect_timeout(&address, Duration::from_secs(2)).is_err(),
        "cold listener survived"
    );

    println!("warm offline launch");
    let (server, _, _) = crate::modular::start_transcription(&cache, true, &stopped)
        .unwrap_or_else(|error| panic!("warm launch failed: {}", launch_error(&error)));
    assert_eq!(
        inventory(&cache),
        expected,
        "inventory changed after warm restart"
    );
    println!("warm transcription");
    check_routes(&server, &wav);
    assert_eq!(
        inventory(&cache),
        expected,
        "inventory changed after warm request"
    );
    let address = server.address;
    drop(server);
    assert!(
        TcpStream::connect_timeout(&address, Duration::from_secs(2)).is_err(),
        "warm listener survived"
    );
    println!("complete");
}
