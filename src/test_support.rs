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
