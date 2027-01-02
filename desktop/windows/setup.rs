//! Installs or updates the desktop app while no game uses it. If the new version does not start,
//! the version before comes back.
//!
//! Setup holds the desktop's lock from before its first change until its last. It moves the app
//! folder to `previous` in the data folder, and Velopack installs into the empty place. As long as
//! `previous` exists, the switch is unfinished and going back is one rename. After a power cut, a
//! copy of this program does that at the next sign-in, or when the desktop starts. It then also
//! registers the `boubou` command of the version that is there. Start with Windows needs nothing: its
//! command is the same for every version, and no version changes it before the switch is over.

use crate::{
    command,
    owner::{
        AUTOMATIC, CHECK, CLAIM_WAIT, IN_USE, INSTALLED, Owner, RECOVER, RECOVERY, REGULAR, RUN,
        SETUP, Taken, data_folder, reserve,
    },
    startup,
};
use boubou_desktop::install;
use boubou_runtime::platform::files::{is_folder, ordinary};
use semver::Version;
use std::{
    env,
    fs::{self, File},
    io::{self, ErrorKind, Read, Write},
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Child, Command, ExitCode, Stdio},
    ptr, thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::ERROR_SUCCESS,
    System::{
        Diagnostics::Debug::{SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX, SetErrorMode},
        Registry::{HKEY_CURRENT_USER, RegFlushKey},
    },
    UI::WindowsAndMessaging::{MB_ICONINFORMATION, MB_SETFOREGROUND, MessageBoxW},
};

/// Velopack's own Setup with this version in it. It checks no game and is never published.
static VELOPACK: &[u8] = include_bytes!(env!("BOUBOU_VELOPACK_SETUP"));
/// Velopack replaces and removes the folder of this name beside the data folder `BouBou`.
const PACKAGE: &str = "BouBouApp";
const APP: &str = r"current\boubou-desktop.exe";
const CLI: &str = r"current\boubou-cli.exe";
/// The command has a console, which must not flash up. The Win32 name is `CREATE_NO_WINDOW`.
const NO_WINDOW: u32 = 0x0800_0000;
const PREVIOUS: &str = "previous";
const VELOPACK_SETUP: &str = "velopack-setup.exe";
/// Windows runs no longer command from `Run`.
const RUN_LIMIT: usize = 260;
/// Windows can scan a new program before its first start.
const CHECK_WAIT: Duration = Duration::from_secs(60);
/// How long Explorer or a virus scan may keep a file open.
const FILE_WAIT: Duration = Duration::from_secs(5);

/// Why this version is not installed. The number is the exit code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Trouble {
    Game = 1,
    Busy,
    Unchanged,
    WentBack,
    Removed,
    Unfinished,
    Verify,
    Elevated,
    Unrecognized,
    Unavailable,
}

impl Trouble {
    fn says(self) -> &'static str {
        match self {
            Self::Game => {
                "A game is using BouBou. Close the game, then open BouBou Setup again.\n\nNothing was changed."
            }
            Self::Busy => IN_USE,
            Self::Verify => install::VERIFY,
            Self::Elevated => REGULAR,
            Self::Unrecognized => {
                r"Setup cannot identify %LOCALAPPDATA%\BouBouApp. Close BouBou, rename that folder to keep its files, then run Setup again."
            }
            Self::Unavailable => install::DOWNLOAD,
            Self::Unchanged => {
                "BouBou could not be installed. Close every BouBou folder and file that is open, or restart Windows. Then open BouBou Setup again.\n\nNothing was changed."
            }
            Self::WentBack => "BouBou couldn’t start. Your previous version is ready.",
            Self::Removed => "BouBou did not start on this PC, so Setup removed it again.",
            Self::Unfinished => "Installation is incomplete. Run BouBou Setup again to recover.",
        }
    }
}

impl From<Taken> for Trouble {
    fn from(taken: Taken) -> Self {
        match taken {
            Taken::Game => Self::Game,
            Taken::Busy => Self::Busy,
            Taken::Failed => Self::Unchanged,
        }
    }
}

pub(crate) fn main() -> ExitCode {
    let has = |option: &str| env::args_os().skip(1).any(|given| given == option);
    // A new version that cannot start must not wait for someone to close an error window.
    // SAFETY: this only sets flags of this process, which the programs it starts inherit.
    unsafe { SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX) };
    let silent = has("--silent");
    let automatic = has(AUTOMATIC);
    let background = silent || has(startup::BACKGROUND);
    let result = match Setup::new(background, automatic) {
        _ if !command::ordinary_user().unwrap_or(false) => Err(Trouble::Elevated),
        Ok(setup) if has(RECOVER) => setup.recover(),
        Ok(setup) => {
            let result = setup.install();
            if let Err(trouble) = result {
                if let Ok(file) = env::current_exe() {
                    setup.allow_retry(&file, trouble);
                }
                // Only an automatic handoff made the launching desktop quit.
                if automatic {
                    setup.open();
                }
            }
            result
        }
        Err(_) => Err(Trouble::Unchanged),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(trouble) => {
            if !silent && !automatic {
                say(trouble.says());
            }
            ExitCode::from(trouble as u8)
        }
    }
}

struct Setup {
    /// Velopack's folder with the installed version.
    app: PathBuf,
    data: PathBuf,
    previous: PathBuf,
    /// Whether nobody asked for BouBou, so its window stays closed.
    background: bool,
    /// Whether a starting desktop handed over to this update and is quitting.
    automatic: bool,
}

impl Setup {
    fn new(background: bool, automatic: bool) -> io::Result<Self> {
        let local = dirs::data_local_dir().ok_or(ErrorKind::NotFound)?;
        let data = data_folder()?;
        if !data
            .to_string_lossy()
            .eq_ignore_ascii_case(&local.join("BouBou").to_string_lossy())
        {
            return Err(ErrorKind::InvalidInput.into());
        }
        Ok(Self {
            app: local.join(PACKAGE),
            previous: data.join(PREVIOUS),
            data,
            background,
            automatic,
        })
    }

    // Update Now can also lose connectivity after the desktop verified
    // the offer. Let the next launch retry, but keep real trial failures
    // suppressed. A separate installer cannot clear this download's marker.
    fn allow_retry(&self, file: &Path, trouble: Trouble) {
        if file
            .as_os_str()
            .eq_ignore_ascii_case(self.data.join("update.exe").as_os_str())
            && matches!(trouble, Trouble::Busy | Trouble::Game | Trouble::Verify)
        {
            let _ = fs::remove_file(self.data.join("update.failed"));
        }
    }

    fn install(&self) -> Result<(), Trouble> {
        let own = Version::parse(env!("CARGO_PKG_VERSION")).expect("Cargo checks its version");
        let mut owner = self
            .automatic
            .then(|| wait_for_desktop(&self.data))
            .transpose()?;
        let reserved = match reserve() {
            Ok(writer) => writer,
            Err(Taken::Busy) => {
                // A running command permits a read-only check of a healthy,
                // same or newer release. Never touch its registrations here.
                if let Ok(reader) = boubou_runtime::installation::admit(&self.data)
                    && let Ok(Some(version)) = installed(&self.app)
                    && version >= own
                    && self.starts(&version, &reader)
                {
                    self.open();
                    return Ok(());
                }
                return Err(Trouble::Busy);
            }
            Err(error) => return Err(error.into()),
        };
        let change = pending(&reserved).map_err(|_| Trouble::Unchanged)?;
        let replacing_first = change == Some(false);
        if let Some(update) = change {
            if owner.is_none() {
                owner = Some(Owner::take(&self.data)?);
            }
            if update {
                self.finish(&reserved)?;
            } else {
                // A fresh verified Setup can supersede a withdrawn first
                // install without ever admitting the uncommitted version.
                Self::authorize()?;
                // Secure the new recovery program before moving the pending tree.
                self.set_aside(&reserved, false)
                    .map_err(|_| Trouble::Unchanged)?;
                self.isolate().map_err(|_| Trouble::Unfinished)?;
            }
        }
        let before = installed(&self.app).map_err(|_| Trouble::Unchanged)?;
        if let Some(version) = before.as_ref().filter(|version| **version >= own) {
            if self.starts(version, &reserved) {
                self.register(version, false)
                    .map_err(|_| Trouble::Unchanged)?;
                drop((owner, reserved));
                self.open();
                return Ok(());
            }
            if *version > own {
                return Err(Trouble::Unchanged);
            }
        }
        let update = before.is_some();
        if self.previous.try_exists().unwrap_or(true) {
            return Err(Trouble::Unchanged);
        }
        if !update && self.app.exists() && !self.is_leftover() {
            return Err(Trouble::Unrecognized);
        }
        if !replacing_first {
            Self::authorize()?;
        }
        let owner = match owner {
            Some(owner) => owner,
            None => Owner::take(&self.data)?,
        };
        if !update && self.app.exists() {
            fs::remove_dir(&self.app).map_err(|_| Trouble::Unchanged)?;
        }
        let result = if !replacing_first && self.set_aside(&reserved, update).is_err() {
            Err(Trouble::Unchanged)
        } else if update {
            self.deploy(&reserved, &own, Trouble::WentBack)
                .and_then(|()| self.retire(&self.previous).map_err(|_| Trouble::WentBack))
        } else {
            self.first(&reserved, &own)?;
            Ok(())
        };
        if result.is_ok() {
            self.complete(&reserved)?;
        } else {
            self.finish(&reserved)?;
        }
        drop((owner, reserved));
        // `main` reopens BouBou after any failed automatic update.
        if result.is_ok() || !self.automatic {
            self.open();
        }
        result
    }

    fn authorize() -> Result<(), Trouble> {
        let setup = env::current_exe().map_err(|_| Trouble::Verify)?;
        let update = env::args_os()
            .skip(1)
            .any(|arg| arg == AUTOMATIC || arg == "--update");
        install::authorize(&setup, update).map_err(|error| {
            if error.is::<install::Unavailable>() {
                Trouble::Unavailable
            } else {
                Trouble::Verify
            }
        })
    }

    fn first(&self, reserved: &File, own: &Version) -> Result<(), Trouble> {
        let result = self.deploy(reserved, own, Trouble::Removed);
        if result.is_err() {
            self.reject_first().map_err(|_| Trouble::Unfinished)?;
            self.complete(reserved)?;
        }
        result
    }

    fn deploy(&self, reserved: &File, own: &Version, failure: Trouble) -> Result<(), Trouble> {
        if self.velopack(reserved).is_ok()
            // Velopack registers its own uninstaller last. Take over before
            // the bounded worker trial so Settings observes the pending lock.
            && crate::owner::register_uninstall(&self.app.join(APP)).is_ok()
            && installed(&self.app).is_ok_and(|version| version.as_ref() == Some(own))
            && self.starts(own, reserved)
            // A power cut before the flush could leave empty files.
            && patient(|| flush(&self.app)).is_ok()
        {
            // The offer can change during the trial. A damaged prior install
            // may have no launcher to put back, so check before replacing it.
            Self::authorize()?;
            self.register(own, false)
                .and_then(|()| flush_registry())
                .map_err(|_| failure)
        } else {
            Err(failure)
        }
    }

    /// Finishes a switch that was cut off, then starts BouBou. If BouBou runs already, only what
    /// is left for the next sign-in goes.
    fn recover(&self) -> Result<(), Trouble> {
        let deadline = Instant::now() + CLAIM_WAIT;
        loop {
            if let Ok(reserved) = reserve()
                && let Ok(owner) = Owner::claim(&self.data)
                && (owner.is_some() || matches!(pending(&reserved), Ok(None)))
            {
                self.finish(&reserved)?;
                let closed = owner.is_some();
                drop((owner, reserved));
                if closed {
                    self.open();
                }
                return Ok(());
            }
            if Instant::now() > deadline {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(200));
        }
    }

    /// Goes back if the switch did not get to its end. Then nothing is left for the next sign-in.
    fn finish(&self, reserved: &File) -> Result<(), Trouble> {
        match pending(reserved).map_err(|_| Trouble::Unfinished)? {
            Some(true) => self
                .settle()
                .and_then(|_| flush_registry())
                .map_err(|_| Trouble::Unfinished)?,
            Some(false) => {
                // First launch has no known good predecessor. The hook can
                // be interrupted before shortcuts, licenses or registration
                // are complete. Recheck the saved Setup and replay its payload.
                let saved = self.data.join(SETUP);
                if !saved
                    .symlink_metadata()
                    .is_ok_and(|m| ordinary(&m) && m.is_file())
                    || env::current_exe()
                        .and_then(|p| p.canonicalize())
                        .map_err(|_| Trouble::Verify)?
                        != saved.canonicalize().map_err(|_| Trouble::Verify)?
                {
                    return Err(Trouble::Verify);
                }
                Self::authorize()?;
                self.isolate().map_err(|_| Trouble::Unfinished)?;
                let own =
                    Version::parse(env!("CARGO_PKG_VERSION")).expect("Cargo checks its version");
                self.first(reserved, &own)?;
            }
            None => {}
        }
        self.complete(reserved)
    }

    fn complete(&self, reserved: &File) -> Result<(), Trouble> {
        mark(reserved, None).map_err(|_| Trouble::Unfinished)?;
        self.forget();
        Ok(())
    }

    /// A cut can come between any two of these steps, so each run does all that apply.
    fn settle(&self) -> io::Result<()> {
        if installed(&self.previous)?.is_some() {
            self.put_back()?;
        }
        if let Some(version) = installed(&self.app)? {
            self.register(&version, true)?;
        }
        Ok(())
    }

    fn register(&self, version: &Version, recovering_update: bool) -> io::Result<()> {
        // The files and shortcut can survive a cut before Velopack writes
        // Installed apps. Restore the entry before reopening admission.
        let exe = self.app.join(APP);
        crate::owner::register_uninstall(&exe)?;
        startup::write_text(INSTALLED, "InstallLocation", &self.app)?;
        startup::write_text(INSTALLED, "DisplayIcon", exe)?;
        let number = format!("{}.{}.{}", version.major, version.minor, version.patch);
        startup::write_text(INSTALLED, "DisplayVersion", number)?;
        for field in ["DisplayName", "Publisher"] {
            startup::write_text(INSTALLED, field, "BouBou")?;
        }
        for field in ["NoModify", "NoRepair"] {
            startup::write(
                INSTALLED,
                field,
                windows_sys::Win32::System::Registry::REG_DWORD,
                &1u32.to_le_bytes(),
            )?;
        }
        match command::register(&self.data, &self.app.join("current")) {
            Err(e) if e.kind() == ErrorKind::AlreadyExists => Ok(()),
            // An interrupted repair may return to a missing or damaged
            // launcher. Leave the existing PATH entry alone and allow retry.
            Err(e)
                if recovering_update
                    && matches!(e.kind(), ErrorKind::NotFound | ErrorKind::InvalidData) =>
            {
                Ok(())
            }
            result => result,
        }
    }

    /// Neither a familiar name nor a loose installer identifies an application tree.
    fn is_leftover(&self) -> bool {
        is_folder(&self.app).unwrap_or(false)
            && fs::read_dir(&self.app).is_ok_and(|mut entries| entries.next().is_none())
    }

    fn forget(&self) {
        let _ = startup::delete(RUN, RECOVERY);
        for file in [VELOPACK_SETUP, SETUP] {
            // The copy stays if it is what runs now.
            let _ = fs::remove_file(self.data.join(file));
        }
    }

    /// Moves the installed version out of Velopack's reach. What brings it back after a power cut
    /// must be on disk before that.
    fn set_aside(&self, reserved: &File, update: bool) -> io::Result<()> {
        let path = self.data.join(SETUP);
        // Only the bytes. `fs::copy` would keep the mark of a downloaded file, and Windows would
        // then ask at the next sign-in before it runs the copy.
        write_program(&path, File::open(env::current_exe()?)?)?;
        let command = format!("\"{}\" {RECOVER} {}", path.display(), startup::BACKGROUND);
        if command.encode_utf16().count() > RUN_LIMIT {
            return Err(ErrorKind::InvalidFilename.into());
        }
        startup::write_text(RUN, RECOVERY, &command)?;
        flush_registry()?;
        mark(reserved, Some(update))?;
        if update {
            patient(|| fs::rename(&self.app, &self.previous))?;
        }
        Ok(())
    }

    fn velopack(&self, reserved: &File) -> io::Result<()> {
        let setup = self.data.join(VELOPACK_SETUP);
        write_program(&setup, VELOPACK)?;
        let status = Command::new(&setup)
            // A child surviving its parent must still exclude recovery and commands.
            .stdin(Stdio::from(reserved.try_clone()?))
            .args(["--silent", "--log"])
            .arg(self.data.join("setup.log"))
            .status()?;
        if status.success() {
            Ok(())
        } else {
            Err(ErrorKind::Other.into())
        }
    }

    /// Whether the desktop in the app folder shows its icon and exits again, and its command is of
    /// this version too.
    fn starts(&self, version: &Version, reserved: &File) -> bool {
        if crate::package::check(&self.app, &version.to_string(), false).is_err() {
            return false;
        }
        let Ok(guard) = reserved.try_clone() else {
            return false;
        };
        let mut said = String::new();
        passes(
            Command::new(self.app.join(APP))
                .stdin(Stdio::from(guard))
                .arg(CHECK)
                .arg(version.to_string())
                .arg("--reserved"),
        )
        .is_some()
            && passes(
                Command::new(self.app.join(CLI))
                    .arg(CHECK)
                    .creation_flags(NO_WINDOW)
                    .stdout(Stdio::piped()),
            )
            .and_then(|cli| cli.stdout?.read_to_string(&mut said).ok())
            .is_some()
            && said == format!("boubou {version}\n")
    }

    fn put_back(&self) -> io::Result<()> {
        self.isolate()?;
        patient(|| fs::rename(&self.previous, &self.app))
    }

    // Only a durable transaction can reach this point. A torn manifest
    // cannot prove which files belong to us. Preserve the whole candidate
    // outside Velopack's path, including any unrelated files or links.
    fn isolate(&self) -> io::Result<()> {
        if !self.app.try_exists()? {
            return Ok(());
        }
        self.retire(&self.app)
    }

    // Moving `previous` commits a switch. Retire a failed candidate the
    // same way. Only a recognized, unmixed tree can be discarded.
    fn retire(&self, source: &Path) -> io::Result<()> {
        if !is_folder(source)? {
            return Err(ErrorKind::InvalidData.into());
        }
        let folder = tempfile::Builder::new()
            .prefix("incomplete-")
            .tempdir_in(&self.data)?;
        let target = folder.path().join(PACKAGE);
        patient(|| fs::rename(source, &target))?;
        let old = folder.keep();
        if let Ok(Some(version)) = installed(&target)
            && crate::package::check(&target, &version.to_string(), true).is_ok()
        {
            let _ = fs::remove_dir_all(old);
        }
        Ok(())
    }

    fn reject_first(&self) -> io::Result<()> {
        if !matches!(installed(&self.app), Ok(Some(version))
            if crate::package::check(&self.app, &version.to_string(), true).is_ok())
        {
            // A failed replay can leave earlier registrations. Keep recovery pending
            // until Setup can reinstall or remove a known package.
            return Err(ErrorKind::InvalidData.into());
        }
        command::unregister(&self.data)?;
        let removed = Command::new(self.app.join("Update.exe"))
            .args(["--uninstall", "--silent", "--log"])
            .arg(self.data.join("setup.log"))
            .status()?;
        if !removed.success() {
            return Err(ErrorKind::Other.into());
        }
        // Velopack removes the folder again three seconds later, with whatever is in it then.
        let deadline = Instant::now() + 2 * FILE_WAIT;
        while self.app.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(100));
        }
        self.isolate()
    }

    fn open(&self) {
        let _ = Command::new(self.app.join(APP))
            .current_dir(&self.data)
            .stdin(Stdio::null())
            // Setup's own launch must never re-enter the update it just tried.
            .arg(AUTOMATIC)
            .args(self.background.then_some(startup::BACKGROUND))
            .spawn();
    }
}

/// Unlike `Owner::take`, this never asks a running desktop to quit.
fn wait_for_desktop(data: &Path) -> Result<Owner, Taken> {
    let deadline = Instant::now() + CLAIM_WAIT;
    loop {
        match Owner::claim(data) {
            Ok(Some(owner)) => return Ok(owner),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(200)),
            Ok(None) => return Err(Taken::Busy),
            Err(_) => return Err(Taken::Failed),
        }
    }
}

// An empty lock admits commands. Preserve the type of interruption
// through recovery, including before a fresh install has a version.
fn pending(mut file: &File) -> io::Result<Option<bool>> {
    use io::Seek;
    file.rewind()?;
    let mut entry = Vec::new();
    file.take(32).read_to_end(&mut entry)?;
    match entry.as_slice() {
        b"" => Ok(None),
        b"BouBou install" => Ok(Some(false)),
        b"BouBou update" => Ok(Some(true)),
        _ => Err(ErrorKind::InvalidData.into()),
    }
}

fn mark(mut file: &File, pending: Option<bool>) -> io::Result<()> {
    use io::Seek;
    file.rewind()?;
    match pending {
        Some(true) => file.write_all(b"BouBou update")?,
        Some(false) => file.write_all(b"BouBou install")?,
        None => file.set_len(0)?,
    }
    file.sync_all()
}

// Never truncate a link or leave half a recovery program behind.
fn write_program(path: &Path, mut program: impl Read) -> io::Result<()> {
    let mut next = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
    io::copy(&mut program, &mut next)?;
    next.as_file().sync_all()?;
    next.persist(path).map_err(|e| e.error)?;
    Ok(())
}

fn say(text: &str) {
    let (text, title) = (wide(text), wide("BouBou Setup"));
    let style = MB_ICONINFORMATION | MB_SETFOREGROUND;
    // SAFETY: both texts are NUL-terminated and outlive the call.
    unsafe { MessageBoxW(ptr::null_mut(), text.as_ptr(), title.as_ptr(), style) };
}

/// The version in this folder, if it is BouBou's from Velopack. Setup moves, replaces or removes no
/// other folder and no link.
fn installed(root: &Path) -> io::Result<Option<Version>> {
    let read = || {
        if !is_folder(root)? || !is_folder(&root.join("current"))? {
            return Err(ErrorKind::InvalidData.into());
        }
        let receipt = root.join(r"current\sq.version");
        let info = receipt.symlink_metadata()?;
        if !ordinary(&info) || !info.is_file() {
            return Err(ErrorKind::InvalidData.into());
        }
        fs::read_to_string(receipt)
    };
    let text = match read() {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        text => text?,
    };
    let field = |name: &str| {
        let (_, rest) = text.split_once(&format!("<{name}>"))?;
        rest.split_once("</").map(|(value, _)| value)
    };
    Ok(field("version")
        .filter(|_| field("id") == Some(PACKAGE))
        .and_then(|version| Version::parse(version).ok()))
}

/// The program, once it has ended well.
fn passes(command: &mut Command) -> Option<Child> {
    let mut program = command.spawn().ok()?;
    let deadline = Instant::now() + CHECK_WAIT;
    loop {
        match program.try_wait() {
            Ok(Some(status)) => return status.success().then_some(program),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(100)),
            _ => {
                let _ = program.kill();
                let _ = program.wait();
                return None;
            }
        }
    }
}

fn patient(mut action: impl FnMut() -> io::Result<()>) -> io::Result<()> {
    let deadline = Instant::now() + FILE_WAIT;
    loop {
        match action() {
            Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(100)),
            result => return result,
        }
    }
}

fn flush_registry() -> io::Result<()> {
    // SAFETY: the key is always open.
    match unsafe { RegFlushKey(HKEY_CURRENT_USER) } {
        ERROR_SUCCESS => Ok(()),
        error => Err(io::Error::from_raw_os_error(error as i32)),
    }
}

fn flush(folder: &Path) -> io::Result<()> {
    for entry in fs::read_dir(folder)? {
        let path = entry?.path();
        let meta = path.symlink_metadata()?;
        if !ordinary(&meta) {
            return Err(ErrorKind::InvalidData.into());
        }
        if meta.is_dir() {
            flush(&path)?;
        } else {
            File::options().write(true).open(&path)?.sync_all()?;
        }
    }
    Ok(())
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup(test: &str) -> (PathBuf, Setup) {
        let folder = env::temp_dir().join(format!("boubou-setup-{}-{test}", std::process::id()));
        let data = folder.join("BouBou");
        let setup = Setup {
            app: folder.join(PACKAGE),
            previous: data.join(PREVIOUS),
            data,
            background: true,
            automatic: false,
        };
        (folder, setup)
    }

    #[test]
    fn a_lost_connection_during_update_now_still_allows_the_next_launch_to_retry() {
        let folder = tempfile::tempdir().unwrap();
        let (_, mut setup) = setup("retry");
        setup.data = folder.path().to_owned();
        let marker = setup.data.join("update.failed");
        let update = setup.data.join("update.exe");
        fs::write(&marker, "digest").unwrap();
        setup.allow_retry(&folder.path().join("other.exe"), Trouble::Verify);
        setup.allow_retry(&update, Trouble::WentBack);
        assert!(marker.exists());
        setup.allow_retry(&setup.data.join("Update.exe"), Trouble::Verify);
        assert!(!marker.exists());
    }

    fn write(root: &Path, id: &str, version: &str) {
        fs::create_dir_all(root.join("current")).unwrap();
        let manifest = format!("<id>{id}</id><version>{version}</version>");
        fs::write(root.join(r"current\sq.version"), manifest).unwrap();
    }

    fn found(root: &Path) -> Option<String> {
        installed(root).unwrap().map(|version| version.to_string())
    }

    #[test]
    fn a_pending_lock_outlives_setup_and_excludes_commands_until_commit() -> io::Result<()> {
        use boubou_runtime::installation::{admit, remove_on_close, reserve};
        let root = tempfile::tempdir()?;
        let data = root.path();
        for update in [true, false] {
            let first = reserve(data)?;
            assert_eq!(pending(&first)?, None);
            mark(&first, Some(update))?;
            let child = first.try_clone()?;
            drop(first);
            assert!(reserve(data).is_err());
            drop(child);
            assert!(admit(data).is_err());
            let resumed = reserve(data)?;
            assert_eq!(pending(&resumed)?, Some(update));
            mark(&resumed, None)?;
            drop(resumed);
            let reader = admit(data)?;
            assert!(reserve(data).is_err());
            drop(reader);
        }
        let guard = reserve(data)?;
        let velopack = guard.try_clone()?;
        remove_on_close(&guard)?;
        drop(guard);
        assert!(admit(data).is_err() && reserve(data).is_err());
        drop(velopack);
        assert!(!data.join("command.lock").exists());
        Ok(())
    }

    #[test]
    fn a_trial_process_keeps_the_writer_after_its_parent_closes_it() -> io::Result<()> {
        use boubou_runtime::installation::{admit, pin_desktop, reserve};
        use std::os::windows::io::AsHandle;

        const CHILD: &str = "BOUBOU_TRIAL_CHILD";
        if let Some(path) = env::var_os(CHILD) {
            let path = PathBuf::from(path);
            let stdin = io::stdin().as_handle().try_clone_to_owned()?;
            pin_desktop(&stdin.into())?;
            let deadline = Instant::now() + Duration::from_secs(10);
            while !path.join("parent-ended").exists() {
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(10));
            }
            assert!(reserve(&path).is_err() && admit(&path).is_err());
            return Ok(());
        }
        let root = tempfile::tempdir()?;
        let guard = reserve(root.path())?;
        let mut trial = Command::new(env::current_exe()?)
            .args([
                "--exact",
                "setup::tests::a_trial_process_keeps_the_writer_after_its_parent_closes_it",
            ])
            .env(CHILD, root.path())
            .stdin(Stdio::from(guard.try_clone()?))
            .stdout(Stdio::piped())
            .spawn()?;
        drop(guard);
        fs::write(root.path().join("parent-ended"), "")?;
        let mut output = String::new();
        trial.stdout.take().unwrap().read_to_string(&mut output)?;
        assert!(
            trial.wait()?.success() && output.contains("1 passed"),
            "{output}"
        );
        reserve(root.path())?;
        Ok(())
    }

    #[test]
    fn a_recovery_program_is_replaced_whole_and_without_the_mark_of_a_download() -> io::Result<()> {
        struct Cut;
        impl Read for Cut {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(ErrorKind::BrokenPipe.into())
            }
        }
        let root = tempfile::tempdir()?;
        let download = root.path().join("download.exe");
        fs::write(&download, "new")?;
        fs::write(root.path().join("download.exe:Zone.Identifier"), "mark")?;
        let saved = root.path().join(SETUP);
        fs::write(&saved, "old")?;
        assert!(write_program(&saved, (&b"half"[..]).chain(Cut)).is_err());
        assert_eq!(fs::read(&saved)?, b"old");
        assert_eq!(fs::read_dir(root.path())?.count(), 2);
        write_program(&saved, File::open(&download)?)?;
        assert_eq!(fs::read(&saved)?, b"new");
        assert!(fs::read(root.path().join(format!("{SETUP}:Zone.Identifier"))).is_err());
        Ok(())
    }

    #[test]
    fn the_installed_package_distinguishes_a_damaged_command_from_extra_files() -> anyhow::Result<()>
    {
        let folder = tempfile::tempdir()?;
        let app = folder.path();
        fs::create_dir(app.join("packages"))?;
        fs::create_dir(app.join("current"))?;
        let mut package = zip::ZipWriter::new(File::create(
            app.join("packages/BouBouApp-1.0.0-full.nupkg"),
        )?);
        for (member, name) in [
            ("Squirrel.exe", "Update.exe"),
            ("BouBou_ExecutionStub.exe", "BouBou.exe"),
            ("boubou-desktop.exe", APP),
            ("boubou-cli.exe", CLI),
            ("boubou-launcher.exe", r"current\boubou-launcher.exe"),
        ] {
            package.start_file(
                format!("lib/app/{member}"),
                zip::write::SimpleFileOptions::default(),
            )?;
            package.write_all(member.as_bytes())?;
            fs::write(app.join(name), member)?;
        }
        package.finish()?;
        let check = |removing| crate::package::check(app, "1.0.0", removing);
        fs::write(app.join("packages/.velopack_lock"), "")?;
        check(false)?;
        check(true)?;
        fs::write(app.join("current/my-save"), b"keep")?;
        check(false)?;
        assert!(check(true).is_err());
        fs::remove_file(app.join("current/my-save"))?;
        fs::remove_file(app.join(r"current\boubou-launcher.exe"))?;
        assert!(check(false).is_err());
        check(true)?;
        fs::write(app.join("Update.exe"), "damaged")?;
        assert!(check(true).is_err());
        Ok(())
    }

    #[test]
    fn a_link_in_a_release_is_never_flushed_or_deleted() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let other = root.path().join("other");
        fs::create_dir(&other)?;
        fs::write(other.join("save"), "keep")?;
        let app = root.path().join(PACKAGE);
        fs::create_dir(&app)?;
        assert!(
            Command::new("cmd")
                .args(["/D", "/C", "mklink", "/J"])
                .arg(app.join("current"))
                .arg(&other)
                .status()?
                .success()
        );
        assert_eq!(flush(&app).unwrap_err().kind(), ErrorKind::InvalidData);
        assert!(installed(&app).is_err());
        fs::remove_dir(app.join("current"))?;
        assert_eq!(fs::read(other.join("save"))?, b"keep");
        Ok(())
    }

    #[test]
    fn a_first_install_without_its_authorized_setup_stays_pending() -> io::Result<()> {
        let (folder, setup) = setup("unauthorized");
        let reserved = boubou_runtime::installation::reserve(&setup.data)?;
        mark(&reserved, Some(false))?;
        write(&setup.app, PACKAGE, env!("CARGO_PKG_VERSION"));
        assert_eq!(setup.finish(&reserved), Err(Trouble::Verify));
        assert_eq!(pending(&reserved)?, Some(false));
        assert!(setup.app.exists());
        drop(reserved);
        assert!(boubou_runtime::installation::admit(&setup.data).is_err());
        fs::remove_dir_all(folder)
    }

    #[test]
    fn a_cut_before_or_during_the_manifest_never_strands_an_install() -> io::Result<()> {
        let (folder, setup) = setup("partial");
        fs::create_dir_all(&setup.data)?;
        let reserved = boubou_runtime::installation::reserve(&setup.data)?;
        for update in [false, true] {
            fs::create_dir_all(setup.app.join("current"))?;
            fs::write(setup.app.join("Update.exe"), "incomplete")?;
            fs::write(setup.app.join("mine"), "private")?;
            mark(&reserved, Some(update))?;
            if update {
                write(&setup.previous, PACKAGE, "1.0.0");
                fs::write(setup.app.join(r"current\sq.version"), "<id>Bou")?;
                setup.put_back()?;
                assert_eq!(found(&setup.app).as_deref(), Some("1.0.0"));
            } else {
                assert!(setup.reject_first().is_err());
                assert!(setup.app.exists());
                setup.isolate()?;
                assert!(!setup.app.exists());
            }
            mark(&reserved, None)?;
        }
        let mut saved = 0;
        for entry in fs::read_dir(&setup.data)? {
            let entry = entry?;
            if entry
                .file_name()
                .to_string_lossy()
                .starts_with("incomplete-")
            {
                assert_eq!(
                    fs::read(entry.path().join(PACKAGE).join("mine"))?,
                    b"private"
                );
                saved += 1;
            }
        }
        assert_eq!(saved, 2);
        drop(reserved);
        fs::remove_dir_all(folder)
    }

    /// `.github/scripts/check_windows_setup.py` runs whole installs with real packages.
    #[test]
    fn the_version_before_stays_until_the_new_one_counts() {
        let (folder, setup) = setup("switch");
        // Cut off before the new version was there, and with half of it there.
        for half in [false, true] {
            write(&setup.previous, PACKAGE, "1.0.0-beta");
            if half {
                write(&setup.app, PACKAGE, "2.0.0");
            }
            setup.put_back().unwrap();
            assert_eq!(found(&setup.app).as_deref(), Some("1.0.0-beta"));
            assert!(!setup.previous.exists());
            fs::remove_dir_all(&setup.app).unwrap();
        }

        write(&setup.previous, PACKAGE, "1.0.0");
        write(&setup.app, PACKAGE, "2.0.0");
        setup.retire(&setup.previous).unwrap();
        assert_eq!(found(&setup.app).as_deref(), Some("2.0.0"));
        assert!(!setup.previous.exists());
        fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn only_a_folder_from_velopack_is_ours() {
        let (folder, setup) = setup("owned");
        assert_eq!(found(&setup.app), None);
        write(&setup.app, "Another", "1.0.0");
        assert_eq!(found(&setup.app), None);
        assert!(!setup.is_leftover());

        // Unrelated files with the names Setup normally uses are not proof of ownership.
        fs::create_dir_all(&setup.data).unwrap();
        fs::write(setup.data.join(VELOPACK_SETUP), "").unwrap();
        assert!(!setup.is_leftover());
        fs::remove_file(setup.data.join(VELOPACK_SETUP)).unwrap();

        // An uninstall has not deleted itself yet.
        fs::remove_dir_all(setup.app.join("current")).unwrap();
        fs::write(setup.app.join("Update.exe"), "").unwrap();
        assert!(!setup.is_leftover());
        fs::remove_dir_all(&folder).unwrap();
    }
}
