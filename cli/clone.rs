//! Open the local voice editor without printing the link or putting its secret in argv.
use anyhow::{Context, Result, ensure};
use std::{
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

pub fn clone(cache: &Path, voices: &Path) -> Result<()> {
    let stopped = crate::interrupted()?;
    boubou_server::http::edit_voices(cache, voices, &stopped, |url| {
        let mut open = Command::new("/usr/bin/osascript")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        writeln!(
            open.stdin.take().context("Cannot open the browser")?,
            "open location \"{url}\""
        )?;
        ensure!(open.wait()?.success(), "Cannot open the browser");
        eprintln!("Opened the voice page in your browser. Press Ctrl+C when you are done.");
        Ok(())
    })
}
