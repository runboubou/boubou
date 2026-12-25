//! The Windows owner. It claims this user's desktop lock before touching anything else, so a second
//! launch only asks the first one to show itself. It turns Start with Windows on at the first
//! launch, then waits in the notification area until Quit. A build that knows where to get the
//! runner prepares it, shows that in a small window, and then answers games with it until Quit.
//! Another build does that only with a developer's runner. When it can't, its menu says why, and
//! the person can try again from there.

mod assistance;
mod attempts;
mod icon;
mod owner;
mod pause;
mod startup;
mod tray;
mod uninstall;
mod voice;
mod window;

use crate::windows::{
    console::{self, Actions, Approvals, Approved, Source, Trouble},
    log,
    uninstall::DECISION,
    verify::install::{RUNNER, Release},
};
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

/// The runner that this build downloads, if all four are set. No workflow sets them yet.
const RELEASE: Option<Release<'static>> = match Release::read(
    option_env!("BOUBOU_WINDOWS_RUNNER_ARCHIVE_URL"),
    option_env!("BOUBOU_WINDOWS_RUNNER_INDEX_URL"),
    option_env!("BOUBOU_WINDOWS_RUNNER_INDEX_SIZE"),
    option_env!("BOUBOU_WINDOWS_RUNNER_INDEX_SHA256"),
) {
    Ok(release) => release,
    Err(wrong) => panic!("{}", wrong),
};

fn release() -> Option<Release<'static>> {
    // Lets CI use a small archive. The named file holds the four values, one on each line.
    #[cfg(debug_assertions)]
    if let Some(list) = std::env::var_os("BOUBOU_TEST_RELEASE") {
        let list = std::fs::read_to_string(list).expect("the test's release");
        let mut values = list.leak().lines();
        let mut next = || values.next();
        return Release::read(next(), next(), next(), next()).expect("a release");
    }
    RELEASE
}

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
    if let Some(request) = uninstall::request(std::env::args_os().skip(1)) {
        return uninstall::run(request);
    }
    // Setup holds the claim. It only wants to know whether this version starts.
    if std::env::args_os().skip(1).eq([owner::CHECK]) {
        return match tray::run(true, true) {
            Ok(()) => ExitCode::SUCCESS,
            Err(_) => ExitCode::FAILURE,
        };
    }
    // No console: standard handles may be closed, so failures only set the exit code.
    // With options that don't parse the app still starts, and its menu says how to correct them.
    let mut args: Vec<_> = std::env::args_os().collect();
    let background = take_background(&mut args);
    let runner = Developer::read(args);
    let claimed = data_folder().and_then(|folder| Ok((Owner::claim(&folder)?, folder)));
    let (_owner, folder) = match claimed {
        Ok((Some(owner), folder)) => (owner, folder),
        // Another BouBou already runs for this user: show it instead, if a person asked for it.
        Ok((None, _)) => {
            if !background {
                tray::reveal();
            }
            return ExitCode::SUCCESS;
        }
        Err(_) => return ExitCode::FAILURE,
    };
    // Setup was cut off while it switched versions. Its copy waits for the claim, finishes, and
    // then starts the right version.
    if folder.join(owner::PREVIOUS).exists()
        && Command::new(folder.join(owner::SETUP))
            .arg(owner::RECOVER)
            .args(background.then_some(startup::BACKGROUND))
            .spawn()
            .is_ok()
    {
        return ExitCode::SUCCESS;
    }
    // Until this works, Windows starts Velopack's uninstall, which leaves the data.
    let _ = uninstall::register();
    // Dropped last, so it also has what happens while the runner stops.
    let _log = log::open(&folder.join("logs"));
    let runner = match runner {
        Ok(Some(runner)) => Some(runner),
        Ok(None) => release().map(|release| Runner::download(folder.join("runner"), release)),
        Err(trouble) => {
            log::note(log::Event::Trouble(trouble));
            tray::explain(trouble);
            None
        }
    };
    // Best effort: a registry failure must not keep BouBou out of the notification area.
    if let Ok(command) = startup::command() {
        let _ = startup::launch(&startup::Keys::user(), &command);
    }
    let assistance = assistance::allowed(&startup::Keys::user());
    tray::ASSISTANCE.store(assistance, Ordering::Release);
    tray::PAUSED.store(pause::stored(&startup::Keys::user()), Ordering::Release);
    if let Some(Runner {
        source: Source::Download(home, release),
        ..
    }) = &runner
    {
        tray::CONTROLS.begin(home, release.index_sha256);
    }
    if let Some(runner) = &runner {
        let _ = tray::RUNNER_LICENSES.set(runner.licenses());
    }
    // Started after the claim, so a second launch never starts a runner.
    let actions = Actions::new(
        folder.join(DECISION),
        &tray::ASSISTANCE,
        &tray::RETRY_ACTIONS,
        &tray::ACTIONS,
    );
    let link = match runner
        .map(|runner| GameLink::start(runner, actions))
        .transpose()
    {
        Ok(link) => link,
        Err(_) => return failed(),
    };
    let result = tray::run(false, background);
    if let Some(link) = link {
        link.stop();
    }
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => failed(),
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

/// Whether Windows started BouBou at sign-in. If so, no option is left.
fn take_background(args: &mut Vec<OsString>) -> bool {
    let background = args.iter().skip(1).eq([startup::BACKGROUND]);
    if background {
        args.truncate(1);
    }
    background
}

/// Options for a developer who installed a T1 runner by hand.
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
    source: Source,
    game_folders: Vec<PathBuf>,
    /// Whether games get held speech. Only a developer's launch sets this (#695).
    held_speech: bool,
    approved: Approved,
}

impl Runner {
    /// What an ordinary launch answers games with.
    fn download(folder: PathBuf, release: Release<'static>) -> Self {
        Self {
            source: Source::Download(folder, release),
            game_folders: Vec::new(),
            held_speech: false,
            approved: Approved::new(),
        }
    }

    /// The license texts of its files, once those are installed. build_licenses.py wrote them.
    fn licenses(&self) -> PathBuf {
        let root = match &self.source {
            Source::Installed(root, ..) => root.clone(),
            Source::Download(home, release) => release.folder(home).join(RUNNER),
        };
        root.join("py").join("licenses")
    }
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
            source: Source::Installed(root, index, pin),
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
                    let served = console::serve(
                        &runner.source,
                        &tray::CONTROLS,
                        runner.game_folders.clone(),
                        runner.held_speech,
                        approvals,
                        flag.clone(),
                        typed,
                        &tray::VOICE_OFF,
                        &tray::STATE,
                        &mut actions,
                    );
                    served
                        .map_err(|trouble| match runner.source {
                            Source::Installed(..) => trouble,
                            Source::Download(..) => trouble.repairable(),
                        })
                        .inspect_err(|trouble| log::note(log::Event::Trouble(*trouble)))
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
    fn only_the_command_of_start_with_windows_is_a_background_launch() {
        let (nothing, wrong) = (Ok(None), Err(Trouble::Options));
        for (args, background, runner) in [
            (&["boubou-desktop"][..], false, &nothing),
            (&["boubou-desktop", "--background"], true, &nothing),
            (
                &["boubou-desktop", "--background", "--runner=r"],
                false,
                &wrong,
            ),
        ] {
            let mut args = args.iter().map(OsString::from).collect();
            assert_eq!(take_background(&mut args), background);
            assert_eq!(&Developer::read(args), runner);
        }
    }

    #[test]
    fn without_options_no_runner_starts() {
        let developer = Developer::try_parse_from(["boubou-desktop"]).unwrap();
        assert_eq!(developer.into_runner(), Ok(None));
    }

    #[test]
    fn an_ordinary_launch_offers_no_held_speech() {
        let digest = "0".repeat(64).leak();
        let address = Some("https://example.com/runner");
        let release = Release::read(address, address, Some("1"), Some(digest));
        let runner = Runner::download("home".into(), release.unwrap().unwrap());
        assert!(!runner.held_speech && runner.approved.is_empty());
    }

    #[test]
    fn the_license_texts_are_those_of_the_runner_in_use() {
        let digest = "0123456789abcdef".repeat(4).leak();
        let address = Some("https://example.com/runner");
        let release = Release::read(address, address, Some("1"), Some(digest));
        let download = Runner::download("home".into(), release.unwrap().unwrap());
        assert_eq!(
            download.licenses(),
            PathBuf::from(r"home\0123456789abcdef\runner\py\licenses")
        );
        let installed = Source::Installed("r".into(), "i".into(), "d".into());
        let developer = Runner {
            source: installed,
            ..download
        };
        assert_eq!(developer.licenses(), PathBuf::from(r"r\py\licenses"));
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
                source: Source::Installed("r".into(), "i".into(), "d".into()),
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
