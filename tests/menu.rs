//! The menu on Linux, in a terminal of its own. `tests/packaging.rs` covers the Mac.
#![cfg(target_os = "linux")]

use std::{
    fs,
    io::{ErrorKind, Read, Write},
    os::fd::{AsRawFd, FromRawFd},
    path::Path,
    process::{Child, Command, ExitStatus},
    thread,
    time::{Duration, Instant},
};

struct Terminal {
    master: fs::File,
    output: String,
}

impl Terminal {
    /// Collects what the program has printed. False once it has closed the terminal.
    fn read(&mut self) -> bool {
        let mut buffer = [0; 8192];
        match self.master.read(&mut buffer) {
            Ok(n) => self.output.push_str(&String::from_utf8_lossy(&buffer[..n])),
            Err(error) if error.kind() == ErrorKind::WouldBlock => {}
            Err(_) => return false,
        }
        true
    }

    /// Waits for `text` among what was printed since the last keys.
    fn expect(&mut self, text: &str) {
        let deadline = Instant::now() + Duration::from_secs(15);
        while !self.output.contains(text) {
            assert!(
                self.read() && Instant::now() < deadline,
                "Missing {text:?}: {}",
                self.output
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn send(&mut self, keys: &[u8]) {
        self.output.clear();
        self.master.write_all(keys).unwrap();
    }
}

/// Opens the menu of `program` in an 80 by 24 terminal.
fn menu(program: &Path, cache: &Path) -> (Child, Terminal) {
    let (mut master, mut slave) = (-1, -1);
    let size = libc::winsize {
        ws_row: 24,
        ws_col: 80,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    assert_eq!(
        unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null(),
                &size,
            )
        },
        0
    );
    let (master, slave) = unsafe { (fs::File::from_raw_fd(master), fs::File::from_raw_fd(slave)) };
    let flags = unsafe { libc::fcntl(master.as_raw_fd(), libc::F_GETFL) };
    assert_eq!(
        unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) },
        0
    );
    // Without a display, the library row names its address instead of starting a browser.
    let child = Command::new(program)
        .arg("--cache-dir")
        .arg(cache)
        .env("TERM", "xterm-256color")
        .env("BOUBOU_NO_UPDATE_CHECK", "1")
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .stdin(slave.try_clone().unwrap())
        .stdout(slave.try_clone().unwrap())
        .stderr(slave)
        .spawn()
        .unwrap();
    let terminal = Terminal {
        master,
        output: String::new(),
    };
    (child, terminal)
}

/// Waits for the menu's program to exit.
fn finish(child: &mut Child, terminal: &mut Terminal) -> ExitStatus {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        terminal.read();
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        assert!(Instant::now() < deadline, "The menu did not exit");
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_start_without_arguments_opens_the_menu_and_runs_a_pasted_model() {
    let cache = std::env::temp_dir().join(format!("boubou-menu-{}", std::process::id()));
    let (mut child, mut terminal) = menu(Path::new(env!("CARGO_BIN_EXE_boubou")), &cache);
    // A busy computer may fit no voice; the library is the last row either way.
    terminal.expect("this computer");
    terminal.expect("More voices at runboubou.com/models");
    terminal.expect("ctrl+c exit");
    assert!(
        !terminal.output.contains("Device check unavailable"),
        "{}",
        terminal.output
    );
    terminal.send(b"\x1b[A\r");
    terminal.expect("Paste a run command");
    terminal.send(b"npx boubou@beta run LFM3-Audio-2B --offline\r");
    terminal.expect("offline mode is enabled");
    assert!(terminal.output.contains("recheck this computer"));
    let status = finish(&mut child, &mut terminal);
    assert_eq!(status.code(), Some(1));
    assert!(
        !cache.join("models").exists(),
        "An offline start must not download"
    );
    let _ = fs::remove_dir_all(cache);
}

// The packaged runner is for x86-64 only.
#[cfg(target_arch = "x86_64")]
#[test]
fn a_computer_without_what_the_packaged_voices_need_is_told_why() {
    let folder = std::env::temp_dir().join(format!("boubou-menu-package-{}", std::process::id()));
    let release = folder.join("qwen");
    fs::create_dir_all(&release).unwrap();
    let program = folder.join("boubou");
    fs::copy(env!("CARGO_BIN_EXE_boubou"), &program).unwrap();
    let file = |id: &str| {
        serde_json::json!({
            "profile": id, "path": id.replace(':', "-"), "size": 1, "sha256": "b".repeat(64),
            "url": "https://example.invalid/model.bin"
        })
    };
    fs::write(
        release.join("models.json"),
        serde_json::json!([file("pocket-tts:english_2026-10"), file("phonon:31m-en")]).to_string(),
    )
    .unwrap();
    // Whatever this computer has, no driver and no C library is this new.
    for (glibc, driver, reason) in [("2.0", "9999.0", "NVIDIA"), ("99.0", "1.0", "99.0")] {
        fs::write(
            release.join("runtime.json"),
            serde_json::json!({
                "url": "https://example.invalid/runner.tar.gz", "size": 1,
                "sha256": "a".repeat(64), "tree_sha256": "a".repeat(64),
                "min_glibc": glibc, "min_nvidia_driver": driver
            })
            .to_string(),
        )
        .unwrap();
        let (mut child, mut terminal) = menu(&program, &folder.join("cache"));
        terminal.expect("ctrl+c exit");
        let output = &terminal.output;
        assert!(output.contains("More voices are unavailable"), "{output}");
        assert!(output.contains(reason), "{output}");
        for absent in ["Pocket TTS", "Phonon", "Mandarin", "Qwen"] {
            assert!(!output.contains(absent), "{absent}: {output}");
        }
        terminal.send(b"\x03");
        assert_eq!(finish(&mut child, &mut terminal).code(), Some(130));
    }
    assert!(!folder.join("cache").exists());
    let _ = fs::remove_dir_all(folder);
}
