//! What `boubou serve` checks before it listens, prepares or loads a model.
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

const POCKET: &str = "pocket-tts:english_2026-10";

#[test]
fn a_service_checks_its_port_and_key_before_its_models() {
    // Below the target folder, so that the binary can be a hard link.
    let home = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("serve-{}", std::process::id()));
    let release = home.join("qwen");
    fs::create_dir_all(&release).unwrap();
    fs::write(release.join("runtime.json"), "{}").unwrap();
    fs::write(release.join("models.json"), "[]").unwrap();
    fs::hard_link(env!("CARGO_BIN_EXE_boubou"), home.join("boubou")).unwrap();
    let folder = home.join("cache/serve");
    let key = folder.join("key");
    fs::create_dir_all(&folder).unwrap();
    let other = TcpListener::bind("127.0.0.1:0").unwrap();
    let taken = other.local_addr().unwrap().port();
    let serve = |options: &[&str], port: u16| -> Output {
        Command::new(home.join("boubou"))
            .env("HOME", &home)
            .env("BOUBOU_HOME", home.join("cache"))
            .arg("serve")
            .args(options)
            .args(["--offline", "--port", &port.to_string()])
            .output()
            .unwrap()
    };
    let fails = |options: &[&str], port, step: &str| {
        let output = serve(options, port);
        let error = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{options:?}: {error}");
        assert!(error.contains(step), "{options:?}: {error}");
    };
    let checks_port_and_key = |options: &[&str]| {
        fails(options, taken, &format!("Cannot listen on port {taken}."));
        fs::write(&key, "short").unwrap();
        fs::set_permissions(&key, fs::Permissions::from_mode(0o600)).unwrap();
        fails(
            options,
            0,
            &format!("The key in {} is damaged.", key.display()),
        );
        fs::set_permissions(&key, fs::Permissions::from_mode(0o644)).unwrap();
        fails(options, 0, &format!("Run `chmod 600 {}`", key.display()));
        fs::remove_file(&key).unwrap();
    };
    // The local service needs no model, so it would start once these pass.
    for options in [
        &["--headless"][..],
        &["--apis", "speech"],
        &["--apis", "speech,transcription"],
    ] {
        checks_port_and_key(options);
    }
    if cfg!(target_os = "linux") {
        for apis in ["--apis=speech", "--apis=speech,transcription"] {
            fails(&[POCKET, apis], taken, "without a model");
        }
        for options in [
            &[POCKET, "--apis=transcription"][..],
            &["kokoro:82m", "--headless"],
        ] {
            checks_port_and_key(options);
            // The empty manifest stops a start that gets as far as preparing its models.
            fails(options, 0, "Invalid packaged modular runtime manifest");
        }
    }
    assert!(!key.exists());
    fs::remove_dir_all(home).unwrap();
}
