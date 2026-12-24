//! The Windows owner. It claims this user's desktop lock before touching anything else, so a
//! second launch only asks the first one to show itself. It turns Start with Windows on at the
//! first launch, then waits in the notification area until Quit. Given a developer's runner, it
//! also answers games with it until Quit. When it can't, its menu says why, and the person can
//! try again from there.

mod assistance;
mod attempts;
mod icon;
mod owner;
mod startup;
mod tray;
mod voice;

use crate::windows::console::{self, Actions, Approvals, Approved, Trouble};
use clap::Parser;
use owner::{Owner, data_folder};
use std::{
    ffi::{OsStr, OsString},
    io,
    path::PathBuf,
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
            {
                Ok(()) => ExitCode::SUCCESS,
                Err(_) => ExitCode::FAILURE,
            };
        }
        None => {}
    }
    // Setup holds the claim. It only wants to know whether this version starts.
    if std::env::args_os().skip(1).eq([owner::CHECK]) {
        return match tray::run(true) {
            Ok(()) => ExitCode::SUCCESS,
            Err(_) => ExitCode::FAILURE,
        };
    }
    // No console: standard handles may be closed, so failures only set the exit code.
    // With options that don't parse the app still starts, and its menu says how to correct them.
    let runner = Developer::read(std::env::args_os().collect()).unwrap_or_else(|trouble| {
        tray::explain(trouble);
        None
    });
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
    // Setup was cut off while it switched versions. Its copy waits for the claim, finishes, and
    // then starts the right version.
    if folder.join(owner::PREVIOUS).exists()
        && Command::new(folder.join(owner::SETUP))
            .arg(owner::RECOVER)
            .spawn()
            .is_ok()
    {
        return ExitCode::SUCCESS;
    }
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
    let result = tray::run(false);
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
    /// A folder that holds an app's mailbox, or a game's data folder. Repeat for more.
    #[arg(long = "game-folder", value_name = "FOLDER", requires = "runner")]
    game_folders: Vec<PathBuf>,
    /// The program in which an app in the shared folder can get voice, in this launch only. Repeat
    /// for more apps. The menu cannot change it.
    #[arg(
        long = "voice-program",
        value_name = "APP_ID=PATH",
        requires = "runner"
    )]
    voice_programs: Vec<OsString>,
}

/// A runner to answer games with.
#[derive(Debug, PartialEq)]
struct Runner {
    root: PathBuf,
    index: PathBuf,
    pin: String,
    game_folders: Vec<PathBuf>,
    /// Whether games get held speech. Only a developer's launch sets this (#695).
    held_speech: bool,
    approved: Approved,
}

impl Developer {
    /// The runner that these arguments ask for, if any, or which option to correct.
    fn read(args: Vec<OsString>) -> Result<Option<Runner>, Trouble> {
        if let Ok(developer) = Self::try_parse_from(&args) {
            return developer.into_runner();
        }
        // If the rest is a complete runner, only `--voice-program` can be wrong. A path without
        // its quotes leaves several values behind the option, so they go with it.
        let mut voice = false;
        let rest = args.iter().filter(|arg| {
            let arg = arg.as_encoded_bytes();
            if arg.starts_with(b"--") {
                voice = arg.starts_with(b"--voice-program");
            }
            !voice
        });
        match Self::try_parse_from(rest) {
            Ok(Self {
                runner: Some(_), ..
            }) => Err(Trouble::VoiceProgram),
            _ => Err(Trouble::Options),
        }
    }

    fn into_runner(self) -> Result<Option<Runner>, Trouble> {
        let (Some(root), Some(index), Some(pin)) = (self.runner, self.index, self.index_sha256)
        else {
            return Ok(None);
        };
        let approved = console::approve(&self.voice_programs).ok_or(Trouble::VoiceProgram)?;
        Ok(Some(Runner {
            root,
            index,
            pin,
            game_folders: self.game_folders,
            held_speech: true,
            approved,
        }))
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
                // Here, because looking for a program can wait for a disk or the network.
                let stored = console::restore(voice::stored(&startup::Keys::user()));
                let approvals =
                    tray::APPROVALS.get_or_init(|| Approvals::new(runner.approved, stored).into());
                attempts::run(&tray::TROUBLE, &flag, Trouble::Failed, || {
                    // The desktop types no lines. `flag` alone ends the host.
                    let (_typing, typed) = mpsc::channel();
                    console::serve(
                        &runner.root,
                        &runner.index,
                        &runner.pin,
                        runner.game_folders.clone(),
                        runner.held_speech,
                        approvals,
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
        assert_eq!(developer.into_runner(), Ok(None));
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
        assert!(refused(&["--voice-program", "a=b"]));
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
            Ok(Some(Runner {
                root: "r".into(),
                index: "i".into(),
                pin: "d".into(),
                game_folders: vec!["g1".into(), "g2".into()],
                held_speech: true,
                approved: Approved::new(),
            }))
        );
    }

    #[test]
    fn a_wrong_voice_program_starts_no_runner() {
        let read = |args: &[&str]| Developer::read(args.iter().map(OsString::from).collect());
        let full = [
            "boubou-desktop",
            "--runner=r",
            "--index=i",
            "--index-sha256=d",
        ];
        let runner = |voice: &[&str]| read(&[&full, voice].concat());
        let program = std::env::current_exe().unwrap();
        let of = |id: &str| format!("--voice-program={id}={}", program.display());
        let (reader, writer) = (of("com.example.reader"), of("com.example.writer"));
        let approved = runner(&[&reader, &writer]).unwrap().unwrap().approved;
        let real = program.canonicalize().unwrap();
        for id in ["com.example.reader", "com.example.writer"] {
            assert_eq!(approved[id], real);
        }
        assert_eq!(approved.len(), 2);

        let windows = std::env::var("SystemRoot").unwrap();
        let system = format!(r"--voice-program=com.example.reader={windows}\explorer.exe");
        for wrong in [
            &[&*reader, &*reader][..],
            &[&of("Reader")],
            &[&system],
            &["--voice-program=com.example.reader"],
            &["--voice-program="],
            &["--voice-program"],
            &["--voice-program", "--game-folder=g"],
            // A path without its quotes.
            &["--voice-program", r"a.b=C:\Program", r"Files\R\R.exe"],
            &[
                r"--voice-program=a.b=C:\My",
                "-",
                r"Apps\R.exe",
                "--game-folder=g",
            ],
        ] {
            assert_eq!(runner(wrong), Err(Trouble::VoiceProgram), "{wrong:?}");
        }

        // Here the other options are wrong, whatever the voice program is.
        for wrong in [
            &[&*reader, "--game-folder", r"C:\My", "Games"][..],
            &[&reader, "--unknown"],
            &["--game-folder"],
        ] {
            assert_eq!(runner(wrong), Err(Trouble::Options), "{wrong:?}");
        }
        for args in [&full[..1], &full[..3]] {
            let args = [args, &["--voice-program", "a.b=C:", "R.exe"]].concat();
            assert_eq!(read(&args), Err(Trouble::Options), "{args:?}");
        }
    }
}
