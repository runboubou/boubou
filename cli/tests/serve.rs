//! What `boubou serve` checks before it prepares or loads a model.
#![cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]

use std::{
    fs,
    net::TcpListener,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Output},
};

#[test]
fn a_service_checks_its_port_and_key_before_its_models() {
    // Below the target folder, so that the binary can be a hard link, as in `packaging.rs`.
    let home = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("serve-{}", std::process::id()));
    let release = home.join("qwen");
    fs::create_dir_all(&release).unwrap();
    fs::write(release.join("runtime.json"), "{}").unwrap();
    fs::write(release.join("models.json"), "[]").unwrap();
    fs::hard_link(env!("CARGO_BIN_EXE_boubou"), home.join("boubou")).unwrap();
    let folder = home.join("cache/serve");
    let key = folder.join("key");
    fs::create_dir_all(&folder).unwrap();
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port();
    let pocket = "pocket-tts:english_2026-10";
    let hears = if cfg!(target_os = "macos") {
        "qwen3-tts:0.6b-customvoice-whisper"
    } else {
        pocket
    };
    for options in [
        [pocket, "--apis=speech"],
        [pocket, "--apis=speech,transcription"],
        ["--apis", "speech"],
        ["--apis", "speech,transcription"],
        [hears, "--apis=transcription"],
        ["kokoro:82m", "--headless"],
    ] {
        // The empty manifest stops a start that gets as far as preparing its models.
        let serve = |port: u16| -> Output {
            Command::new(home.join("boubou"))
                .env("HOME", &home)
                .env("BOUBOU_HOME", home.join("cache"))
                .arg("serve")
                .args(options)
                .args(["--offline", "--port", &port.to_string()])
                .output()
                .unwrap()
        };
        let fails = |port, step: &str| {
            let output = serve(port);
            let error = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.code(), Some(1), "{error}");
            assert!(error.contains(step), "{options:?}: {error}");
        };
        if options[1].starts_with("--apis=speech") {
            fails(port, "without a model");
            assert!(!key.exists());
            continue;
        }
        fails(port, &format!("Cannot listen on port {port}."));
        fs::write(&key, "short").unwrap();
        fs::set_permissions(&key, fs::Permissions::from_mode(0o600)).unwrap();
        fails(0, &format!("The key in {} is damaged.", key.display()));
        fs::set_permissions(&key, fs::Permissions::from_mode(0o644)).unwrap();
        fails(0, &format!("Run `chmod 600 {}`", key.display()));
        fs::remove_file(&key).unwrap();
        if options[0] == "--apis" {
            // File filters use the local service, which starts with no models.
            continue;
        }
        let output = serve(0);
        let error = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{error}");
        assert!(
            error.contains("Invalid packaged modular runtime manifest"),
            "{options:?}: {error}"
        );
        assert!(!key.exists());
    }
    fs::remove_dir_all(home).unwrap();
}
