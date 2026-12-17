//! The Windows owner. It claims this user's desktop lock before touching anything else, so a
//! second launch only asks the first one to show itself. It turns Start with Windows on at the
//! first launch, then waits in the notification area until Quit. Given a developer's runner, it
//! also answers games with it until Quit.

mod icon;
mod startup;
mod tray;

use clap::Parser;
use std::{
    fs::{self, File, OpenOptions},
    io,
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::ExitCode,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
};

pub fn main() -> ExitCode {
    // No console: standard handles may be closed, so failures only set the exit code.
    let Ok(developer) = Developer::try_parse() else {
        return ExitCode::from(2);
    };
    let _owner = match data_folder().and_then(|folder| Owner::claim(&folder)) {
        Ok(Some(owner)) => owner,
        // Another BouBou already runs for this user: show it instead.
        Ok(None) => {
            tray::reveal();
            return ExitCode::SUCCESS;
        }
        Err(_) => return ExitCode::FAILURE,
    };
    // Best effort: a registry failure must not keep BouBou out of the notification area.
    if let Ok(command) = startup::command() {
        let _ = startup::launch(&startup::Keys::user(), &command);
    }
    // Started after the claim, so a second launch never starts a runner.
    let link = match developer.into_runner().map(GameLink::start).transpose() {
        Ok(link) => link,
        Err(_) => return ExitCode::FAILURE,
    };
    let result = tray::run();
    if let Some(link) = link {
        link.stop();
    }
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

/// Options for a developer who installed a T1 runner by hand. Start with Windows passes none.
#[derive(Parser)]
#[command(name = "boubou-desktop")]
struct Developer {
    /// The installed T1 runner folder. Games are answered with it until Quit.
    #[arg(long, value_name = "DIR", requires_all = ["index", "index_sha256"])]
    runner: Option<PathBuf>,
    /// The runner's index file.
    #[arg(long, value_name = "FILE", requires = "runner")]
    index: Option<PathBuf>,
    /// The expected SHA-256 of the index file.
    #[arg(long, value_name = "DIGEST", requires = "runner")]
    index_sha256: Option<String>,
    /// Another folder where a game may keep its mailbox. Repeat for more.
    #[arg(long = "game-folder", value_name = "FOLDER", requires = "runner")]
    game_folders: Vec<PathBuf>,
}

/// A runner to answer games with.
#[derive(Debug, PartialEq)]
struct Runner {
    root: PathBuf,
    index: PathBuf,
    pin: String,
    game_folders: Vec<PathBuf>,
}

impl Developer {
    fn into_runner(self) -> Option<Runner> {
        Some(Runner {
            root: self.runner?,
            index: self.index?,
            pin: self.index_sha256?,
            game_folders: self.game_folders,
        })
    }
}

/// Answers games on its own thread, so the menu stays responsive while the runner loads.
struct GameLink {
    stop: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

impl GameLink {
    fn start(runner: Runner) -> io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let thread = thread::Builder::new()
            .name("game link".into())
            .spawn(move || {
                // No console to report to. `boubou run` with the same runner shows why it fails.
                let _ = crate::windows::console::serve(
                    &runner.root,
                    &runner.index,
                    &runner.pin,
                    runner.game_folders,
                    flag,
                );
            })?;
        Ok(Self { stop, thread })
    }

    /// Stops the runner, after the game's last messages are out.
    fn stop(self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.thread.join();
    }
}

/// The desktop's own per-user data, outside the replaceable program folder.
fn data_folder() -> io::Result<PathBuf> {
    let local = std::env::var_os("LOCALAPPDATA")
        .filter(|path| Path::new(path).is_absolute())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "LOCALAPPDATA is not set"))?;
    Ok(PathBuf::from(local).join("BouBou"))
}

/// Held for the life of the owner. Windows closes the handle, and so frees the claim, however
/// the process ends.
struct Owner {
    _lock: File,
}

impl Owner {
    /// Opens `desktop.lock` without sharing. `None` when another process holds it open.
    fn claim(folder: &Path) -> io::Result<Option<Self>> {
        const ERROR_SHARING_VIOLATION: i32 = 32;
        fs::create_dir_all(folder)?;
        match OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .open(folder.join("desktop.lock"))
        {
            Ok(lock) => Ok(Some(Self { _lock: lock })),
            Err(error) if error.raw_os_error() == Some(ERROR_SHARING_VIOLATION) => Ok(None),
            Err(error) => Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn without_options_no_runner_starts() {
        let developer = Developer::try_parse_from(["boubou-desktop"]).unwrap();
        assert_eq!(developer.into_runner(), None);
    }

    #[test]
    fn a_runner_needs_its_index_and_digest() {
        assert!(Developer::try_parse_from(["boubou-desktop", "--runner", "r"]).is_err());
        assert!(Developer::try_parse_from(["boubou-desktop", "--index", "i"]).is_err());
        assert!(Developer::try_parse_from(["boubou-desktop", "--game-folder", "g"]).is_err());
    }

    #[test]
    fn a_full_runner_is_read_with_its_game_folders() {
        let developer = Developer::try_parse_from([
            "boubou-desktop",
            "--runner",
            "r",
            "--index",
            "i",
            "--index-sha256",
            "d",
            "--game-folder",
            "g1",
            "--game-folder",
            "g2",
        ])
        .unwrap();
        assert_eq!(
            developer.into_runner(),
            Some(Runner {
                root: "r".into(),
                index: "i".into(),
                pin: "d".into(),
                game_folders: vec!["g1".into(), "g2".into()],
            })
        );
    }

    #[test]
    fn one_owner_per_folder_and_the_next_claims_after_it_ends() {
        let folder = std::env::temp_dir().join(format!("boubou-desktop-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        let first = Owner::claim(&folder).unwrap();
        assert!(first.is_some());
        assert!(Owner::claim(&folder).unwrap().is_none());
        drop(first);
        assert!(Owner::claim(&folder).unwrap().is_some());
        fs::remove_dir_all(&folder).unwrap();
    }
}
