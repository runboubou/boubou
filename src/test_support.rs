//! Helpers shared by unit tests.

use std::{
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

/// Write a program that a test then runs.
///
/// A child process writes the file, so the test process never holds it open
/// for writing. A program that another test thread starts at that moment would
/// inherit such a handle, and running the file would fail with "Text file
/// busy" until that program had started.
pub(crate) fn write_program(path: &Path, text: &str) {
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
pub(crate) fn passed_alone() -> bool {
    const ALONE: &str = "BOUBOU_TEST_ALONE";
    if std::env::var_os(ALONE).is_some() {
        return false;
    }
    // The test harness names each thread after its test.
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", std::thread::current().name().unwrap()])
        .env(ALONE, "1")
        .output()
        .unwrap();
    let log = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success() && log.contains("1 passed"), "{log}");
    true
}
