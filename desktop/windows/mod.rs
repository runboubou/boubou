//! One desktop owner shares Runtime between Game Link and the local API.

mod attempts;
// Only Setup registers it.
#[allow(dead_code)]
mod command;
mod icon;
mod owner;
mod package;
mod pause;
mod startup;
mod tray;
mod uninstall;
mod view;
mod voice;
mod window;

use boubou_game_link::windows::{self as console, Action, Approvals, Options, Trouble, log};
use boubou_runtime::{Runtime, activity::Listener};
use clap::Parser;
use owner::{AUTOMATIC, Owner, data_folder};
use std::{
    ffi::{OsStr, OsString},
    io,
    path::{Path, PathBuf},
    process::{Command, ExitCode},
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
                .and_then(|()| command::unregister(&data_folder()?))
            {
                Ok(()) => ExitCode::SUCCESS,
                Err(_) => ExitCode::FAILURE,
            };
        }
        None => {}
    }
    if let Some(request) = uninstall::request(std::env::args_os().skip(1)) {
        return uninstall::run(request);
    }
    // Setup holds the claim. It only wants to know whether this version starts.
    let mut check = std::env::args_os().skip(1);
    if check.next().is_some_and(|arg| arg == owner::CHECK) {
        if check
            .next()
            .is_none_or(|arg| arg != env!("CARGO_PKG_VERSION"))
        {
            return ExitCode::FAILURE;
        }
        if let Some(arg) = check.next() {
            use std::os::windows::io::AsHandle;
            // A trial launched by Setup keeps its reservation through the
            // last probe, even if Windows terminates the parent.
            if arg != "--reserved"
                || check.next().is_some()
                || std::io::stdin()
                    .as_handle()
                    .try_clone_to_owned()
                    .and_then(|h| boubou_runtime::installation::pin_desktop(&h.into()))
                    .is_err()
            {
                return ExitCode::FAILURE;
            }
        }
        return match boubou_desktop::install::trial() {
            Ok(()) if tray::run(true, true, false).is_ok() => ExitCode::SUCCESS,
            _ => ExitCode::FAILURE,
        };
    }
    // No console: standard handles may be closed, so failures only set the exit code.
    // With options that don't parse the app still starts, and its menu says how to correct them.
    let mut args: Vec<_> = std::env::args_os().collect();
    let (background, natural) = take_launch(&mut args);
    let options = Developer::try_parse_from(args);
    let installed = std::env::current_exe()
        .and_then(|p| p.canonicalize())
        .is_ok_and(|p| p.ends_with(r"BouBouApp\current\boubou-desktop.exe"));
    let claimed = data_folder().and_then(|folder| {
        // A redirected process environment must not split the ownership
        // lock from the one used by Setup and Installed apps.
        let control = if installed {
            owner::known_folder()?
        } else {
            folder.clone()
        };
        Ok((
            claim_or_reveal(&control, background, owner::ask)?,
            folder,
            control,
        ))
    });
    let (owner, folder, lock) = match claimed {
        Ok((Some(owner), folder, lock)) => (owner, folder, lock),
        Ok((None, _, _)) => return ExitCode::SUCCESS,
        Err(_) => return ExitCode::FAILURE,
    };
    // A tray launched after a power cut requests recovery instead of
    // starting the uncommitted release. A live writer excludes both entries.
    if installed {
        match boubou_runtime::installation::admit(&lock) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    && boubou_runtime::platform::files::open(&lock.join(owner::SETUP)).is_ok()
                    && std::fs::read(lock.join("command.lock")).is_ok_and(|bytes| {
                        matches!(bytes.as_slice(), b"BouBou update" | b"BouBou install")
                    }) =>
            {
                // The Start menu can set the working directory to current.
                // Keeping it open would prevent recovery from moving the tree.
                return if Command::new(lock.join(owner::SETUP))
                    .current_dir(&lock)
                    .arg(owner::RECOVER)
                    .args(background.then_some(startup::BACKGROUND))
                    .spawn()
                    .is_ok()
                {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::FAILURE
                };
            }
            Err(_) => return ExitCode::FAILURE,
        }
    }
    // Until this works, Windows starts Velopack's uninstall, which leaves the data.
    let managed = uninstall::register().is_ok() && installed && folder == lock;
    if managed && natural && crate::updates::on_launch(background) {
        return ExitCode::SUCCESS;
    }
    if boubou_runtime::installation::pin_desktop(&owner._lock).is_err() {
        return ExitCode::FAILURE;
    }
    let _log = log::open(&folder.join("logs"));
    // A registry failure must not keep BouBou out of the notification area.
    let keys = startup::Keys::user();
    let first = startup::command()
        .and_then(|command| startup::launch(&keys, &command))
        .unwrap_or(false);
    let (send, receive) = mpsc::channel();
    if pause::stored(&keys) {
        let _ = send.send(Action::Pause);
    }
    let _ = tray::COMMANDS.set(send);
    let stop = Arc::new(AtomicBool::new(false));
    let runtime = Arc::new(Runtime::desktop(&folder));
    let _ = tray::ACTIVITY.set(runtime.activity.clone());
    let game = match options {
        Ok(game) => {
            let runtime = runtime.clone();
            let stop = stop.clone();
            match thread::Builder::new()
                .name("game link".into())
                .spawn(move || {
                    let Some(approved) = console::approve(&game.voice_programs) else {
                        tray::explain(Trouble::VoiceProgram);
                        return;
                    };
                    let stored = console::restore(voice::stored(&startup::Keys::user()));
                    let approvals =
                        tray::APPROVALS.get_or_init(|| Approvals::new(approved, stored).into());
                    attempts::run(&tray::TROUBLE, &stop, Trouble::Failed, || {
                        let options = Options {
                            game_folders: game.game_folders.clone(),
                            approvals: approvals.clone(),
                            voice_off: &tray::VOICE_OFF,
                            state: &tray::STATE,
                        };
                        console::run(&runtime, &receive, tray::show, options)
                            .map_err(|_| Trouble::Failed)
                    });
                }) {
                Ok(game) => Some(game),
                Err(_) => return failed(),
            }
        }
        Err(_) => {
            tray::explain(Trouble::Options);
            None
        }
    };
    let flag = stop.clone();
    let api = thread::Builder::new()
        .name("local service".into())
        .spawn(move || {
            if boubou_server::desktop(&folder, runtime, &flag).is_err() {
                boubou_runtime::trace::trace("local_server_failed", format_args!(""));
                tray::activity().set_listener(Listener::Failed);
            }
        });
    if api.is_err() {
        tray::activity().set_listener(Listener::Failed);
    }
    if managed {
        crate::updates::start();
    }
    let result = tray::run(false, background, first);
    let deadline = Instant::now() + QUIT_WAIT;
    stop.store(true, Ordering::Release);
    tray::send(Action::Quit);
    if let Some(game) = game {
        join_until(game, deadline);
    }
    if let Ok(api) = api {
        join_until(api, deadline);
    }
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => failed(),
    }
}

/// Starts a verified Setup. If the person asked, it behaves as when they open it themselves. An
/// automatic update needs this process to exit now, and Setup reopens BouBou whatever happens.
/// `false` if this is not the time.
pub(crate) fn apply_update(file: &Path, automatic: bool, background: bool) -> anyhow::Result<bool> {
    let data = owner::known_folder()?;
    let mut setup = Command::new(file);
    // The Start menu can set ours to the folder that Setup has to move.
    setup.current_dir(&data);
    if automatic {
        // Setup refuses both of these, and then could not reopen BouBou.
        if !command::ordinary_user()? || data_folder()? != data {
            return Ok(false);
        }
        // Do not close the launching desktop for a known live command.
        // Setup must independently reserve the real writer lock at handoff.
        if owner::reserve().is_err() {
            return Ok(false);
        }
        setup.arg(AUTOMATIC);
        setup
            .args(background.then_some(startup::BACKGROUND))
            .spawn()?;
        return Ok(true);
    }
    // We are on the update thread. A refused handoff must put the action
    // back and permit the next natural launch to try again.
    match setup.args(["--silent", "--update"]).status()?.code() {
        Some(0) => Ok(true),
        Some(1 | 2) => Ok(false),
        Some(10) => Err(boubou_desktop::install::Unavailable.into()),
        _ => anyhow::bail!("Update did not complete"),
    }
}

/// The owner creates its window after claiming the lock and destroys it before draining work.
/// A manual launch must either find that window or become the next owner.
fn claim_or_reveal(
    folder: &Path,
    background: bool,
    mut ask: impl FnMut(u32) -> Option<isize>,
) -> io::Result<Option<Owner>> {
    // The previous owner can spend all of QUIT_WAIT draining its workers.
    let deadline = Instant::now() + owner::CLAIM_WAIT;
    loop {
        if let Some(owner) = Owner::claim(folder)? {
            return Ok(Some(owner));
        }
        if background || ask(owner::REVEAL) == Some(1) {
            return Ok(None);
        }
        // Do not keep an executable open while Setup is trying to replace it.
        if let Err(error) = boubou_runtime::installation::admit(folder)
            && !matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::WouldBlock
            )
        {
            return Err(error);
        }
        if Instant::now() >= deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        thread::sleep(Duration::from_millis(100));
    }
}

/// Without this line, the log would show an ordinary Quit.
fn failed() -> ExitCode {
    log::note(log::Event::Trouble(Trouble::Failed));
    ExitCode::FAILURE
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

/// Whether BouBou starts in the background, as at sign-in, and whether an update may go first. Only
/// developer options are left. Setup could not repeat those, and its own launch must not loop.
fn take_launch(args: &mut Vec<OsString>) -> (bool, bool) {
    let reopened = args.get(1).is_some_and(|arg| arg == AUTOMATIC);
    if reopened {
        args.remove(1);
    }
    let background = args.iter().skip(1).eq([startup::BACKGROUND]);
    if background {
        args.truncate(1);
    }
    (background, !reopened && args.len() == 1)
}

/// Give an app a mailbox or per-launch microphone approval. Models come from the app.
#[derive(Parser)]
#[command(name = "boubou-desktop")]
struct Developer {
    #[arg(long = "game-folder", value_name = "FOLDER")]
    game_folders: Vec<PathBuf>,
    #[arg(long = "voice-program", value_name = "APP_ID=PATH")]
    voice_programs: Vec<OsString>,
}

const QUIT_WAIT: Duration = Duration::from_secs(20);

fn join_until(thread: JoinHandle<()>, deadline: Instant) {
    while !thread.is_finished() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(50));
    }
    if thread.is_finished() {
        let _ = thread.join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_manual_reopen_can_outlive_the_window_of_the_closing_owner() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let folder = temp.path();
        let mut closing = Owner::claim(folder)?;
        assert!(claim_or_reveal(folder, true, |_| panic!("background reveal"))?.is_none());
        assert!(claim_or_reveal(folder, false, |_| Some(1))?.is_none());
        let setup = boubou_runtime::installation::reserve(folder)?;
        let blocked = claim_or_reveal(folder, false, |_| None);
        assert!(matches!(blocked, Err(error) if error.raw_os_error() == Some(32)));
        drop(setup);
        let next = claim_or_reveal(folder, false, |message| {
            assert_eq!(message, owner::REVEAL);
            assert!(closing.take().is_some());
            Some(0) // The window is already closing and declined the launch.
        })?;
        assert!(next.is_some() && Owner::claim(folder)?.is_none());
        Ok(())
    }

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
    fn only_a_launch_that_setup_can_repeat_updates_first_and_only_once() {
        for (args, launch, left) in [
            (&[][..], (false, true), 0),
            (&["--background"], (true, true), 0),
            (&["--background", "--runner=r"], (false, false), 2),
            (&["--game-folder=g"], (false, false), 1),
            (&[AUTOMATIC], (false, false), 0),
            (&[AUTOMATIC, "--background"], (true, false), 0),
        ] {
            let mut given = ["boubou-desktop"]
                .iter()
                .chain(args)
                .map(OsString::from)
                .collect();
            assert_eq!(take_launch(&mut given), launch, "{args:?}");
            assert_eq!(given.len(), 1 + left, "{args:?}");
        }
    }

    #[test]
    fn game_folders_and_approvals_never_select_what_runs() {
        let args = [
            "boubou-desktop",
            "--game-folder=g1",
            "--game-folder=g2",
            "--voice-program=com.example.reader=path",
        ];
        let developer = Developer::try_parse_from(args).unwrap();
        assert_eq!(
            developer.game_folders,
            [PathBuf::from("g1"), PathBuf::from("g2")]
        );
        assert_eq!(developer.voice_programs, ["com.example.reader=path"]);
        for flag in ["--runner=r", "--index=i", "--index-sha256=d", "--model=m"] {
            assert!(Developer::try_parse_from(["boubou-desktop", flag]).is_err());
        }
    }
}
