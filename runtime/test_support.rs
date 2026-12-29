//! Helpers shared by unit tests.

pub use crate::tts::fixture::{loaded as loaded_reader, responding as responding_to_speech};
pub use crate::workers::Server;

use std::{
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

/// Run the test beside its own isolated worker files.
pub fn isolated_host() -> anyhow::Result<Option<std::path::PathBuf>> {
    use std::{env, fs, process};
    let exe = env::current_exe()?;
    let name = format!("test-host{}", env::consts::EXE_SUFFIX);
    if !exe.ends_with(&name) {
        let dir = env::temp_dir().join(format!(
            "boubou-assets-{}-{:?}",
            process::id(),
            std::thread::current().id()
        ));
        fs::create_dir(&dir)?;
        let test = dir.join(name);
        #[cfg(windows)]
        fs::copy(&exe, &test)?;
        // Never let parallel forks inherit a writable handle to the executable.
        #[cfg(unix)]
        assert!(
            process::Command::new("/bin/cp")
                .arg(exe)
                .arg(&test)
                .status()?
                .success()
        );
        let output = process::Command::new(test)
            .args(["--exact", std::thread::current().name().unwrap()])
            .env("HOME", &dir)
            .env("XDG_DATA_HOME", &dir)
            .env("XDG_CACHE_HOME", dir.join("cache"))
            .output()?;
        fs::remove_dir_all(dir)?;
        let log = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && log.contains("1 passed"), "{log}");
        return Ok(None);
    }
    Ok(Some(exe.parent().unwrap().to_owned()))
}

/// A preparation checks for a local worker, but must never start it.
pub fn isolated_whisper() -> anyhow::Result<Option<std::path::PathBuf>> {
    let Some(dir) = isolated_host()? else {
        return Ok(None);
    };
    #[cfg(unix)]
    write_program(&dir.join("boubou-whisper"), "#!/bin/sh\nexit 1\n");
    #[cfg(windows)]
    std::fs::write(dir.join("boubou-whisper.exe"), b"unused")?;
    Ok(Some(dir))
}

/// Write a program that a test then runs.
///
/// A child process writes the file, so the test process never holds it open
/// for writing. A program that another test thread starts at that moment would
/// inherit such a handle, and running the file would fail with "Text file
/// busy" until that program had started.
pub fn write_program(path: &Path, text: &str) {
    let mut writer = Command::new("/bin/sh")
        .args(["-c", r#"cat > "$1" && chmod 700 "$1""#, "sh"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    writer
        .stdin
        .take()
        .unwrap()
        .write_all(text.as_bytes())
        .unwrap();
    assert!(
        writer.wait().unwrap().success(),
        "Could not write {}",
        path.display()
    );
}

/// Runs the calling test again in a process of its own. True once it has passed there, and false
/// inside that process, where the test goes on.
///
/// A program that another test starts holds copies of this process's open files and sockets until
/// it has started. On macOS it can even keep a new socket for as long as it runs. So a test that
/// needs a lock, a port or a connection to be gone once it is closed cannot share its process.
pub fn passed_alone() -> bool {
    const ALONE: &str = "BOUBOU_TEST_ALONE";
    if std::env::var_os(ALONE).is_some() {
        return false;
    }
    // A different PID isolates descriptors, but worker claims are per user.
    // Keep this test's reservations separate from other tests and live apps.
    let thread = std::thread::current();
    let home = std::env::temp_dir().join(format!(
        "boubou-home-{}-{:?}",
        std::process::id(),
        thread.id()
    ));
    std::fs::create_dir(&home).unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", thread.name().unwrap()])
        .env(ALONE, "1")
        .env("HOME", &home)
        .env("XDG_DATA_HOME", &home)
        .output()
        .unwrap();
    std::fs::remove_dir_all(home).unwrap();
    let log = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success() && log.contains("1 passed"), "{log}");
    true
}

use std::{io::BufRead, net::TcpListener, thread, time::Duration};
pub fn serve_sequence(responses: &[&'static str]) -> (String, thread::JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}/weights", listener.local_addr().unwrap());
    let responses = responses.to_vec();
    let worker = thread::spawn(move || {
        let mut request = String::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        for response in responses {
            let mut socket = loop {
                match listener.accept() {
                    Ok((socket, _)) => break socket,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(std::time::Instant::now() < deadline, "missing HTTP request");
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("{error}"),
                }
            };
            // macOS hands an accepted socket the listener's non-blocking mode, and a read
            // before the request arrives would fail instead of waiting.
            socket.set_nonblocking(false).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = std::io::BufReader::new(&mut socket);
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                request.push_str(&line);
                if line == "\r\n" || line.is_empty() {
                    break;
                }
            }
            socket.write_all(response.as_bytes()).unwrap();
        }
        request
    });
    (url, worker)
}
