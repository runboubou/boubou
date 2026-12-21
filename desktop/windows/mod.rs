//! The Windows owner. It claims this user's desktop lock before touching anything else, so a
//! second launch only asks the first one to show itself. It turns Start with Windows on at the
//! first launch, then waits in the notification area until Quit. Given a developer's runner, it
//! also answers games with it until Quit. When it can't, its menu says why, and the person can
//! try again from there.

mod assistance;
mod attempts;
mod icon;
mod startup;
mod tray;

use crate::windows::console::{self, Actions, Trouble};
use clap::Parser;
use std::{
    ffi::{OsStr, OsString},
    fs::{self, File, OpenOptions},
    io,
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::ExitCode,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

pub fn main() -> ExitCode {
    // Velopack waits for its hooks to exit. Neither hook starts or reveals the desktop.
    match installer_hook(std::env::args_os().skip(1)) {
        Some(InstallerHook::Install) => return ExitCode::SUCCESS,
        Some(InstallerHook::Uninstall) => {
            return match startup::command()
                .and_then(|command| startup::remove_if_current(&startup::Keys::user(), &command))
            {
                Ok(()) => ExitCode::SUCCESS,
                Err(_) => ExitCode::FAILURE,
            };
        }
        None => {}
    }
    // No console: standard handles may be closed, so failures only set the exit code.
    // With options that don't parse the app still starts, and its menu says how to correct them.
    let runner = match Developer::try_parse() {
        Ok(developer) => developer.into_runner(),
        Err(_) => {
            tray::explain(Trouble::Options);
            None
        }
    };
    let claimed = data_folder().and_then(|folder| Ok((Owner::claim(&folder)?, folder)));
    let (_owner, folder) = match claimed {
        Ok((Some(owner), folder)) => (owner, folder),
        // Another BouBou already runs for this user: show it instead.
        Ok((None, _)) => {
            tray::reveal();
            return ExitCode::SUCCESS;
        }
        Err(_) => return ExitCode::FAILURE,
    };
    // Best effort: a registry failure must not keep BouBou out of the notification area.
    if let Ok(command) = startup::command() {
        let _ = startup::launch(&startup::Keys::user(), &command);
    }
    let assistance = assistance::allowed(&startup::Keys::user());
    tray::ASSISTANCE.store(assistance, Ordering::Release);
    // Started after the claim, so a second launch never starts a runner.
    let actions = Actions::new(
        folder.join("decision"),
        &tray::ASSISTANCE,
        &tray::RETRY_ACTIONS,
        &tray::ACTIONS,
    );
    let link = match runner
        .map(|runner| GameLink::start(runner, actions))
        .transpose()
    {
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

#[derive(Debug, PartialEq, Eq)]
enum InstallerHook {
    Install,
    Uninstall,
}

fn installer_hook(mut args: impl Iterator<Item = OsString>) -> Option<InstallerHook> {
    let hook = args.next()?;
    let parsed = if hook == "--veloapp-install" {
        InstallerHook::Install
    } else if hook == "--veloapp-uninstall" {
        InstallerHook::Uninstall
    } else {
        return None;
    };
    (args.next().as_deref() == Some(OsStr::new(env!("CARGO_PKG_VERSION"))) && args.next().is_none())
        .then_some(parsed)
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

/// How long Quit waits for the runner to stop. The process then exits anyway, and Windows ends
/// the runner tree with it.
const QUIT_WAIT: Duration = Duration::from_secs(20);

/// Answers games on its own thread, so the menu stays responsive while the runner loads.
struct GameLink {
    stop: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

impl GameLink {
    fn start(runner: Runner, mut actions: Actions) -> io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let thread = thread::Builder::new()
            .name("game link".into())
            .spawn(move || {
                attempts::run(&tray::TROUBLE, &flag, Trouble::Failed, || {
                    // The desktop types no lines. `flag` alone ends the host.
                    let (_typing, typed) = mpsc::channel();
                    console::serve(
                        &runner.root,
                        &runner.index,
                        &runner.pin,
                        runner.game_folders.clone(),
                        flag.clone(),
                        typed,
                        &tray::VOICE_OFF,
                        &tray::STATE,
                        &mut actions,
                    )
                });
            })?;
        Ok(Self { stop, thread })
    }

    /// Stops the runner, after the game's last messages are out, waiting at most `QUIT_WAIT`.
    fn stop(self) {
        self.stop.store(true, Ordering::Release);
        let deadline = Instant::now() + QUIT_WAIT;
        while !self.thread.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(50));
        }
        if self.thread.is_finished() {
            let _ = self.thread.join();
        }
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
    fn only_exact_install_and_uninstall_hooks_bypass_the_desktop() {
        let version = env!("CARGO_PKG_VERSION");
        let parse = |args: &[&str]| installer_hook(args.iter().map(OsString::from));
        assert_eq!(
            parse(&["--veloapp-install", version]),
            Some(InstallerHook::Install)
        );
        assert_eq!(
            parse(&["--veloapp-uninstall", version]),
            Some(InstallerHook::Uninstall)
        );
        for args in [
            &[][..],
            &["--veloapp-uninstall"],
            &["--veloapp-uninstall", "0.0.0"],
            &["--veloapp-uninstall", version, "--extra"],
            &[version, "--veloapp-install"],
            &["--veloapp-updated", version],
        ] {
            assert_eq!(parse(args), None, "{args:?}");
        }
    }

    #[test]
    fn without_options_no_runner_starts() {
        let developer = Developer::try_parse_from(["boubou-desktop"]).unwrap();
        assert_eq!(developer.into_runner(), None);
    }

    fn refused(args: &[&str]) -> bool {
        matches!(
            Developer::try_parse_from(std::iter::once("boubou-desktop").chain(args.iter().copied())),
            Err(error) if error.kind() == clap::error::ErrorKind::MissingRequiredArgument
        )
    }

    #[test]
    fn a_runner_needs_its_index_and_digest() {
        assert!(refused(&["--runner", "r"]));
        assert!(refused(&["--runner", "r", "--index", "i"]));
        assert!(refused(&["--runner", "r", "--index-sha256", "d"]));
        assert!(refused(&["--index", "i"]));
        assert!(refused(&["--index-sha256", "d"]));
        assert!(refused(&["--game-folder", "g"]));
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
