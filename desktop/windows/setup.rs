//! Installs or updates the desktop app while no game uses it. If the new version does not start,
//! the version before comes back.
//!
//! Setup holds the desktop's lock from before its first change until its last. It moves the app
//! folder to `previous` in the data folder, and Velopack installs into the empty place. As long as
//! `previous` exists, the switch is unfinished and going back is one rename. After a power cut, a
//! copy of this program does that at the next sign-in, or when the desktop starts.

use crate::{
    owner::{CHECK, CLASS, LEAVE, LEAVING, Owner, PREVIOUS, RECOVER, SETUP, data_folder},
    startup,
};
use std::{
    env,
    fs::{self, File},
    io::{self, ErrorKind, Write},
    path::{Path, PathBuf},
    process::{Command, ExitCode},
    ptr, thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::ERROR_SUCCESS,
    System::{
        Diagnostics::Debug::{SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX, SetErrorMode},
        Registry::{HKEY_CURRENT_USER, RegFlushKey},
    },
    UI::WindowsAndMessaging::{
        FindWindowW, MB_ICONINFORMATION, MB_SETFOREGROUND, MessageBoxW, SMTO_ABORTIFHUNG,
        SendMessageTimeoutW,
    },
};

/// Velopack's own Setup with this version in it. It checks no game and is never published.
static VELOPACK: &[u8] = include_bytes!(env!("BOUBOU_VELOPACK_SETUP"));
/// Velopack replaces and removes the folder of this name beside the data folder `BouBou`.
const PACKAGE: &str = "BouBouApp";
const APP: &str = r"current\boubou-desktop.exe";
const VELOPACK_SETUP: &str = "velopack-setup.exe";
const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RECOVERY: &str = "BouBouRecovery";
/// Windows runs no longer command from `Run`.
const RUN_LIMIT: usize = 260;
/// A desktop that quits gives its runner up to 20 seconds to stop.
const CLAIM_WAIT: Duration = Duration::from_secs(30);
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
}

impl Trouble {
    fn says(self) -> &'static str {
        match self {
            Self::Game => {
                "A game is using BouBou. Close the game, then open BouBou Setup again.\n\nNothing was changed."
            }
            Self::Busy => {
                "BouBou is busy. Wait a moment, then open BouBou Setup again.\n\nNothing was changed."
            }
            Self::Unchanged => {
                "BouBou could not be installed. Close every BouBou folder and file that is open, or restart Windows. Then open BouBou Setup again.\n\nNothing was changed."
            }
            Self::WentBack => "The new version did not start. You have the version from before.",
            Self::Removed => "BouBou did not start on this PC, so Setup removed it again.",
            Self::Unfinished => {
                "BouBou could not finish. Restart Windows. It then brings back the version from before."
            }
        }
    }
}

pub(crate) fn main() -> ExitCode {
    let has = |option: &str| env::args_os().skip(1).any(|given| given == option);
    // A new version that cannot start must not wait for someone to close an error window.
    // SAFETY: this only sets flags of this process, which the programs it starts inherit.
    unsafe { SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX) };
    let silent = has("--silent");
    let background = silent || has(startup::BACKGROUND);
    let result = match Setup::new(background) {
        Ok(setup) if has(RECOVER) => setup.recover(),
        Ok(setup) => setup.install().inspect(|()| {
            if !silent {
                // A second launch opens the menu, which shows the player where BouBou is, or the
                // window of an unfinished setup.
                setup.open();
            }
        }),
        Err(_) => Err(Trouble::Unchanged),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(trouble) => {
            if !silent {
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
}

impl Setup {
    fn new(background: bool) -> io::Result<Self> {
        let local = dirs::data_local_dir().ok_or(ErrorKind::NotFound)?;
        let data = data_folder()?;
        Ok(Self {
            app: local.join(PACKAGE),
            previous: data.join(PREVIOUS),
            data,
            background,
        })
    }

    fn install(&self) -> Result<(), Trouble> {
        let owner = self.claim()?;
        self.finish()?;
        let update = self.app.exists();
        let result = if update && self.set_aside().is_err() {
            Err(Trouble::Unchanged)
        } else if self.velopack().is_ok()
            && self.starts()
            // A version counts only once it is on disk, or a power cut could leave empty files.
            && patient(|| flush(&self.app)).is_ok()
            && flush_registry().is_ok()
            && (!update || patient(|| self.commit()).is_ok())
        {
            Ok(())
        } else if update {
            Err(Trouble::WentBack)
        } else {
            self.uninstall();
            Err(Trouble::Removed)
        };
        self.finish()?;
        drop(owner);
        self.open();
        result
    }

    /// Finishes a switch that was cut off, then starts BouBou. If BouBou runs already, only what
    /// is left for the next sign-in goes.
    fn recover(&self) -> Result<(), Trouble> {
        let deadline = Instant::now() + CLAIM_WAIT;
        loop {
            if let Ok(Some(owner)) = Owner::claim(&self.data) {
                self.finish()?;
                drop(owner);
                self.open();
                return Ok(());
            }
            if !self.previous.exists() {
                self.forget();
                return Ok(());
            }
            if Instant::now() > deadline {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(200));
        }
    }

    /// Goes back if the switch did not get to its end. Then nothing is left for the next sign-in.
    fn finish(&self) -> Result<(), Trouble> {
        if self.previous.exists() {
            self.go_back().map_err(|_| Trouble::Unfinished)?;
        }
        self.forget();
        Ok(())
    }

    fn forget(&self) {
        let _ = startup::delete(RUN, RECOVERY);
        for file in [VELOPACK_SETUP, SETUP] {
            // The copy stays if it is what runs now.
            let _ = fs::remove_file(self.data.join(file));
        }
    }

    /// The desktop's lock, once a running desktop without a game has quit.
    fn claim(&self) -> Result<Owner, Trouble> {
        let deadline = Instant::now() + CLAIM_WAIT;
        loop {
            match Owner::claim(&self.data) {
                Ok(Some(owner)) => return Ok(owner),
                Ok(None) if stays() => return Err(Trouble::Game),
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(200)),
                Ok(None) => return Err(Trouble::Busy),
                Err(_) => return Err(Trouble::Unchanged),
            }
        }
    }

    /// Moves the installed version out of Velopack's reach. What brings it back after a power cut
    /// must be on disk before that.
    fn set_aside(&self) -> io::Result<()> {
        let path = self.data.join(SETUP);
        // Only the bytes. `fs::copy` would keep the mark of a downloaded file, and Windows would
        // then ask at the next sign-in before it runs the copy.
        let mut copy = File::create(&path)?;
        copy.write_all(&fs::read(env::current_exe()?)?)?;
        copy.sync_all()?;
        let command = format!("\"{}\" {RECOVER} {}", path.display(), startup::BACKGROUND);
        if command.encode_utf16().count() > RUN_LIMIT {
            return Err(ErrorKind::InvalidFilename.into());
        }
        startup::write_text(RUN, RECOVERY, &command)?;
        flush_registry()?;
        patient(|| fs::rename(&self.app, &self.previous))
    }

    fn velopack(&self) -> io::Result<()> {
        let setup = self.data.join(VELOPACK_SETUP);
        fs::write(&setup, VELOPACK)?;
        let status = Command::new(&setup)
            .args(["--silent", "--log"])
            .arg(self.data.join("setup.log"))
            .status()?;
        if status.success() {
            Ok(())
        } else {
            Err(ErrorKind::Other.into())
        }
    }

    /// Whether the installed version shows its icon and exits again.
    fn starts(&self) -> bool {
        let Ok(mut app) = Command::new(self.app.join(APP)).arg(CHECK).spawn() else {
            return false;
        };
        let deadline = Instant::now() + CHECK_WAIT;
        loop {
            match app.try_wait() {
                Ok(Some(status)) => return status.success(),
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(100)),
                _ => {
                    let _ = app.kill();
                    let _ = app.wait();
                    return false;
                }
            }
        }
    }

    /// From here on the new version counts.
    fn commit(&self) -> io::Result<()> {
        let old = self.data.join("old");
        let _ = fs::remove_dir_all(&old);
        fs::rename(&self.previous, &old)?;
        let _ = fs::remove_dir_all(&old);
        Ok(())
    }

    fn put_back(&self) -> io::Result<()> {
        patient(|| match fs::remove_dir_all(&self.app) {
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
            result => result,
        })?;
        patient(|| fs::rename(&self.previous, &self.app))
    }

    fn go_back(&self) -> io::Result<()> {
        self.put_back()?;
        // Installed apps in Windows Settings would keep the other version's number.
        if let Some(version) = version(&self.app.join(r"current\sq.version")) {
            let key = format!(r"Software\Microsoft\Windows\CurrentVersion\Uninstall\{PACKAGE}");
            let _ = startup::write_text(&key, "DisplayVersion", &version);
        }
        Ok(())
    }

    fn uninstall(&self) {
        let removed = Command::new(self.app.join("Update.exe"))
            .args(["--uninstall", "--silent"])
            .status()
            .is_ok();
        // Velopack removes the folder again three seconds later, with whatever is in it then.
        let deadline = Instant::now() + 2 * FILE_WAIT;
        while removed && self.app.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(100));
        }
        let _ = fs::remove_dir_all(&self.app);
    }

    fn open(&self) {
        let _ = Command::new(self.app.join(APP))
            .args(self.background.then_some(startup::BACKGROUND))
            .spawn();
    }
}

/// Asks a running desktop to quit. `true` if a game keeps it.
fn stays() -> bool {
    let class = wide(CLASS);
    let mut answer = 0;
    // SAFETY: the class name is NUL-terminated, and `answer` is writable. Both outlive the calls.
    unsafe {
        let window = FindWindowW(class.as_ptr(), ptr::null());
        !window.is_null()
            && SendMessageTimeoutW(window, LEAVE, 0, 0, SMTO_ABORTIFHUNG, 5000, &mut answer) != 0
            && answer as isize != LEAVING
    }
}

fn say(text: &str) {
    let (text, title) = (wide(text), wide("BouBou Setup"));
    let style = MB_ICONINFORMATION | MB_SETFOREGROUND;
    // SAFETY: both texts are NUL-terminated and outlive the call.
    unsafe { MessageBoxW(ptr::null_mut(), text.as_ptr(), title.as_ptr(), style) };
}

/// The numeric part of the version in Velopack's manifest, as Velopack registers it.
fn version(manifest: &Path) -> Option<String> {
    let text = fs::read_to_string(manifest).ok()?;
    let (_, rest) = text.split_once("<version>")?;
    let (version, _) = rest.split_once("</version>")?;
    version.split(['-', '+']).next().map(str::to_owned)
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
        if path.is_dir() {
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

    /// `.github/scripts/check_windows_setup.py` runs whole installs with real packages.
    #[test]
    fn the_version_before_stays_until_the_new_one_counts() {
        let folder = env::temp_dir().join(format!("boubou-setup-{}", std::process::id()));
        let setup = Setup {
            app: folder.join(PACKAGE),
            data: folder.join("BouBou"),
            previous: folder.join("BouBou").join(PREVIOUS),
            background: true,
        };
        let write = |root: &Path, version: &str| {
            fs::create_dir_all(root.join("current")).unwrap();
            let manifest = format!("<version>{version}</version>");
            fs::write(root.join(r"current\sq.version"), manifest).unwrap();
        };
        let installed = || version(&setup.app.join(r"current\sq.version"));

        // Cut off before the new version was there, and with half of it there.
        for half in [false, true] {
            write(&setup.previous, "1.0.0-beta");
            if half {
                write(&setup.app, "2.0.0");
            }
            setup.put_back().unwrap();
            assert_eq!(installed().as_deref(), Some("1.0.0"));
            assert!(!setup.previous.exists());
            fs::remove_dir_all(&setup.app).unwrap();
        }

        write(&setup.previous, "1.0.0");
        write(&setup.app, "2.0.0");
        setup.commit().unwrap();
        assert_eq!(installed().as_deref(), Some("2.0.0"));
        assert!(!setup.previous.exists());
        fs::remove_dir_all(&folder).unwrap();
    }
}
