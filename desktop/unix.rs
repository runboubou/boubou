//! Shared startup and installation guards. Nothing starts a worker until its
//! release is selected and pinned, except the installer's isolated trial.
use anyhow::{Context, Result, ensure};
use boubou_desktop::install;
use std::{
    env, fmt,
    fs::File,
    io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

pub const BUSY: &str =
    "BouBou is in use. Finish active tasks or stop boubou serve, then try again.";
const REGULAR: &str = "Open BouBou as a regular user and try again.";
const VERIFY: &str = "BouBou could not verify this version. Connect to the internet and try again.";

pub fn authorize(payload: &Path) -> Result<()> {
    install::authorize(payload).map_err(|error| {
        if error.is::<install::Unavailable>() {
            error
        } else {
            error.context(VERIFY)
        }
    })
}

pub fn message(error: &anyhow::Error) -> String {
    if error.is::<Busy>()
        || error.is::<install::Unavailable>()
        || [REGULAR, VERIFY].contains(&error.to_string().as_str())
    {
        error.to_string()
    } else {
        format!("BouBou could not finish installing. {error:#}")
    }
}

#[derive(Debug)]
pub struct Busy;

impl fmt::Display for Busy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(BUSY)
    }
}
impl std::error::Error for Busy {}

pub fn home() -> Result<PathBuf> {
    let home = dirs::home_dir()
        .filter(|p| p.is_absolute())
        .context("Cannot locate the home directory.")?;
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    ensure!(uid != 0 && home.metadata()?.uid() == uid, REGULAR);
    Ok(home)
}

/// Runs inside a bounded child. The CLI only identifies itself, without
/// asking for admission to a release the installer still owns.
pub fn trial() -> Result<()> {
    let program = env::current_exe()?;
    #[cfg(target_os = "linux")]
    let trial = File::open(program.parent().unwrap())?;
    #[cfg(target_os = "macos")]
    let trial = File::open(&program)?;
    trial.try_lock_shared()?;
    boubou_runtime::installation::pin_desktop(&trial)?;
    let cli = program.with_file_name("boubou-cli");
    let output = Command::new(cli).arg("--setup-check").output()?;
    ensure!(
        output.status.success()
            && output.stdout == concat!("boubou ", env!("CARGO_PKG_VERSION"), "\n").as_bytes(),
        "The BouBou command does not match this version."
    );
    boubou_desktop::install::trial()
}

pub fn run(program: &Path, option: &str) -> Result<()> {
    let mut child = Command::new(program)
        .arg(option)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .with_context(|| format!("Cannot run {}", program.display()))?;
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(status) = child.try_wait()? {
            if status.code() == Some(2) {
                return Err(Busy.into());
            }
            ensure!(
                status.success(),
                "{} failed its {option} check.",
                program.display()
            );
            return Ok(());
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("Timed out waiting for {}.", program.display());
        }
        thread::sleep(Duration::from_millis(40));
    }
}

/// A command may have active work even when the API is idle. Never stop
/// the host first just to see who is using these files.
pub fn reserve(program: &Path) -> Result<File> {
    boubou_runtime::installation::reserve(program).map_err(|e| {
        if e.kind() == io::ErrorKind::WouldBlock {
            Busy.into()
        } else {
            e.into()
        }
    })
}

/// The host can have a hidden panel and workers. They release their pins
/// independently when the host closes.
pub fn wait(program: &Path) -> Result<File> {
    let deadline = Instant::now() + boubou_server::SHUTDOWN_WAIT;
    loop {
        match reserve(program) {
            Err(e) if e.is::<Busy>() && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(40));
            }
            result => return result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_superseded_installer_needs_a_new_download() {
        let error = anyhow::anyhow!(install::Unavailable);
        assert_eq!(message(&error), install::DOWNLOAD);
        assert_eq!(message(&anyhow::anyhow!("offline").context(VERIFY)), VERIFY);
    }
}
