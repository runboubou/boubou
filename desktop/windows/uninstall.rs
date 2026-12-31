//! Uninstalls BouBou from the installed apps of Windows, and asks before that whether to keep the
//! models. Velopack's own uninstall cannot ask: its hook may show no window and cannot stop it. So
//! Windows starts this program instead, and Velopack only removes the program at the end.

use super::{
    command,
    owner::{INSTALLED, Owner, RECOVERY, RUN, Taken, data_folder, reserve},
    pause,
    startup::{self, Keys, delete, delete_empty, texts, wide},
    voice,
};
use crate::data::{claim_service, models, remove};
use std::{
    ffi::OsString,
    io::{self, ErrorKind, Write},
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
    ptr,
    time::Duration,
};
use windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    IDNO, IDOK, IDYES, MB_ICONINFORMATION, MB_ICONQUESTION, MB_OK, MB_OKCANCEL, MB_SETFOREGROUND,
    MB_YESNOCANCEL, MESSAGEBOX_STYLE, MessageBoxW,
};

const UNINSTALL: &str = "--uninstall";
/// Asks and shows nothing, and keeps the models unless told otherwise.
const SILENT: &str = "--silent";
const KEEP_MODELS: &str = "--keep-models";
const REMOVE_MODELS: &str = "--remove-models";
/// How long a worker or a virus scan may keep model files open.
const FILE_WAIT: Duration = Duration::from_secs(5);

/// How it ended, except for success. The number is the exit code.
#[derive(Clone, Copy)]
enum Ended {
    /// These two changed nothing.
    Game = 1,
    Unchanged,
    /// BouBou goes, except for files that could not be deleted.
    Left,
    /// Its data is gone, but not the program.
    Program,
    /// The person changed nothing.
    Cancelled,
    /// A command runs, or the owner declined to quit or is still closing.
    Busy,
    Elevated,
    Unrecognized,
}

impl From<Taken> for Ended {
    fn from(taken: Taken) -> Self {
        match taken {
            Taken::Game => Self::Game,
            Taken::Busy => Self::Busy,
            Taken::Failed => Self::Unchanged,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Request {
    silent: bool,
    /// `None` if the person has to choose.
    keep_models: Option<bool>,
}

/// The uninstall that these arguments ask for, if any. `Err` if an option is wrong.
pub(super) fn request(args: impl Iterator<Item = OsString>) -> Option<Result<Request, ()>> {
    let mut args = args.peekable();
    args.next_if(|first| first == UNINSTALL)?;
    let mut request = Request {
        silent: false,
        keep_models: None,
    };
    for option in args {
        match option.to_str() {
            Some(SILENT) => request.silent = true,
            Some(KEEP_MODELS) if request.keep_models != Some(false) => {
                request.keep_models = Some(true);
            }
            Some(REMOVE_MODELS) if request.keep_models != Some(true) => {
                request.keep_models = Some(false);
            }
            _ => return Some(Err(())),
        }
    }
    if request.silent {
        request.keep_models.get_or_insert(true);
    }
    Some(Ok(request))
}

/// Makes Windows start this program to uninstall it. Velopack registers its own command each time
/// that Setup installs a version, so every launch does this. A copy that is not installed does not.
pub(super) fn register() -> io::Result<()> {
    installed()?;
    super::owner::register_uninstall(&std::env::current_exe()?)
}

/// The folder that this program is installed in.
fn installed() -> io::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let root = exe.ancestors().nth(2).ok_or(ErrorKind::NotFound)?;
    let known = texts(INSTALLED)?.into_iter();
    let known = known.filter(|(name, _)| name == "InstallLocation");
    let root = root.canonicalize()?;
    for (_, known) in known {
        if PathBuf::from(known).canonicalize()? == root && root.join("Update.exe").is_file() {
            return Ok(root);
        }
    }
    Err(ErrorKind::NotFound.into())
}

pub(super) fn run(request: Result<Request, ()>) -> ExitCode {
    // Only a script gives a wrong option, and nobody may be there to close a window.
    let silent = !matches!(request, Ok(Request { silent: false, .. }));
    match request.map_err(|()| Ended::Unchanged).and_then(uninstall) {
        Ok(()) => ExitCode::SUCCESS,
        Err(ended) => {
            let text = match ended {
                Ended::Busy => Some(super::owner::IN_USE),
                Ended::Elevated => Some(super::owner::REGULAR),
                Ended::Unrecognized => Some(
                    r"Check %LOCALAPPDATA%\BouBouApp. Move any files you added out of that folder, then try again. If needed, run Setup to repair BouBou.",
                ),
                Ended::Game => Some(
                    "A game is using BouBou. Close the game, then uninstall BouBou again.\n\nNothing was changed.",
                ),
                Ended::Unchanged => Some(
                    "BouBou could not be uninstalled. Restart Windows, then try again.\n\nNothing was changed.",
                ),
                // The person knows.
                Ended::Left | Ended::Cancelled => None,
                Ended::Program => Some(
                    "BouBou removed its data, but Windows could not remove the program. Try to uninstall it again.",
                ),
            };
            if let Some(text) = text.filter(|_| !silent) {
                ask(text, MB_OK | MB_ICONINFORMATION);
            }
            ExitCode::from(ended as u8)
        }
    }
}

fn uninstall(request: Request) -> Result<(), Ended> {
    if !command::ordinary_user().unwrap_or(false) {
        return Err(Ended::Elevated);
    }
    let root = installed().map_err(|_| Ended::Unchanged)?;
    let data = data_folder().map_err(|_| Ended::Unchanged)?;
    let keep_models = (request.keep_models)
        .or_else(|| choose(models(&data)))
        .ok_or(Ended::Cancelled)?;
    // Keeps commands out until Velopack has started. Its hook then removes the lock.
    let reserved = reserve()?;
    if reserved.metadata().map_err(|_| Ended::Unchanged)?.len() != 0 {
        return Err(Ended::Busy);
    }
    super::package::check(&root, env!("CARGO_PKG_VERSION"), true)
        .map_err(|_| Ended::Unrecognized)?;
    let removal = crate::Removal::reserve(&data, keep_models).map_err(|error| {
        if crate::Removal::busy(&error) {
            Ended::Busy
        } else {
            Ended::Unchanged
        }
    })?;
    let owner = Owner::take(&super::owner::known_folder().map_err(|_| Ended::Unchanged)?)?;
    let service = claim_service(&data).map_err(|error| {
        if error.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32) {
            Ended::Busy
        } else {
            Ended::Unchanged
        }
    })?;
    drop(removal.manual);
    command::unregister(&data).map_err(|_| Ended::Unchanged)?;
    let keys = Keys::user();
    // Without these, the program must not go either, or Windows would look for it at each sign-in.
    startup::command()
        .and_then(|command| startup::remove_if_current(&keys, &command))
        .map_err(|_| Ended::Unchanged)?;
    delete(RUN, RECOVERY).map_err(|_| Ended::Unchanged)?;
    forget(&keys);
    let left = remove(&data, removal.models, FILE_WAIT, owner, service);
    if !left.is_empty() {
        report(&left, &data, request.silent);
    }
    // It ends every program in this folder, so this one cannot wait for it.
    boubou_runtime::installation::remove_on_close(&reserved).map_err(|_| Ended::Program)?;
    let velopack = Command::new(root.join("Update.exe"))
        // By default it leaves a log in the user's folder and writes the same to our output.
        .args(["--uninstall", "--silent", "--log", "NUL"])
        // Windows duplicates stdin into the child. The handle keeps new
        // commands and setups out even when Velopack terminates this process.
        .stdin(Stdio::from(reserved))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        // The working directory cannot be deleted.
        .current_dir(root.parent().ok_or(Ended::Program)?)
        .spawn();
    velopack.map_err(|_| Ended::Program)?;
    if left.is_empty() {
        Ok(())
    } else {
        Err(Ended::Left)
    }
}

/// Removes the settings. What Windows Startup apps itself keeps about BouBou stays.
fn forget(keys: &Keys) {
    for name in [startup::OFFERED, pause::NAME] {
        let _ = delete(&keys.own, name);
    }
    for (app_id, _) in voice::stored(keys) {
        let _ = voice::store(keys, &app_id, None);
    }
    for key in [&voice::key(keys), &keys.own] {
        let _ = delete_empty(key);
    }
}

/// Rounded up, so that a small file is not "0 MB" and enough space is freed.
fn size(bytes: u64) -> String {
    let megabytes = bytes.div_ceil(1_000_000);
    if megabytes < 1000 {
        return format!("{megabytes} MB");
    }
    let tenths = megabytes.div_ceil(100);
    format!("{}.{} GB", tenths / 10, tenths % 10)
}

/// Whether to keep the models, or `None` to change nothing.
fn choose(models: u64) -> Option<bool> {
    const REST: &str = "BouBou and its settings, logs and reports are removed.\n\nYour games, saves and personal voices stay in place.";
    if models == 0 {
        let answer = ask(
            &format!("Uninstall BouBou?\n\n{REST}"),
            MB_OKCANCEL | MB_ICONQUESTION,
        );
        // A zero count can mean an empty, unavailable or redirected library.
        return (answer == IDOK).then_some(true);
    }
    let text = format!(
        "Keep the downloaded models ({})?\n\nYes: they stay on this PC, and BouBou needs a smaller download if you install it again.\nNo: they are deleted too.\n\n{REST}",
        size(models)
    );
    match ask(&text, MB_YESNOCANCEL | MB_ICONQUESTION) {
        IDYES => Some(true),
        IDNO => Some(false),
        _ => None,
    }
}

/// Names what could not be deleted.
fn report(left: &[PathBuf], data: &Path, silent: bool) {
    const SHOWN: usize = 5;
    if silent {
        let mut out = io::stdout().lock();
        for path in left {
            let _ = writeln!(out, "Not deleted: {}", path.display());
        }
        return;
    }
    if left == [data] {
        let text = format!(
            "BouBou's data is in another folder, and this is a link to it:\n\n{}\n\nNothing in that folder was deleted.",
            data.display()
        );
        ask(&text, MB_OK | MB_ICONINFORMATION);
        return;
    }
    let mut text = "BouBou could not delete these files. Restart Windows after BouBou is gone, then delete them:\n".to_owned();
    for path in left.iter().take(SHOWN) {
        text += &format!("\n{}", path.display());
    }
    if left.len() > SHOWN {
        text += &format!("\nand {} more", left.len() - SHOWN);
    }
    ask(&text, MB_OK | MB_ICONINFORMATION);
}

fn ask(text: &str, style: MESSAGEBOX_STYLE) -> i32 {
    let (text, title) = (wide(text), wide("BouBou"));
    let style = style | MB_SETFOREGROUND;
    // SAFETY: both texts are NUL-terminated and outlive the call.
    unsafe { MessageBoxW(ptr::null_mut(), text.as_ptr(), title.as_ptr(), style) }
}

#[cfg(test)]
mod tests {
    use super::super::startup::{read, tests::Scratch, write};
    use super::*;
    use windows_sys::Win32::System::Registry::{REG_DWORD, RRF_RT_ANY};

    #[test]
    fn a_silent_uninstall_keeps_the_models_unless_told_otherwise() {
        let read = |args: &[&str]| request(args.iter().map(OsString::from));
        let asks = |silent, keep_models| {
            Some(Ok(Request {
                silent,
                keep_models,
            }))
        };
        for (args, expected) in [
            (&["--uninstall"][..], asks(false, None)),
            (&["--uninstall", "--keep-models"], asks(false, Some(true))),
            (
                &["--uninstall", "--remove-models"],
                asks(false, Some(false)),
            ),
            (&["--uninstall", "--silent"], asks(true, Some(true))),
            (
                &["--uninstall", "--silent", "--keep-models"],
                asks(true, Some(true)),
            ),
            (
                &["--uninstall", "--remove-models", "--silent"],
                asks(true, Some(false)),
            ),
            // A wrong option must not delete the models.
            (&["--uninstall", "--remove-model"], Some(Err(()))),
            (
                &["--uninstall", "--keep-models", "--remove-models"],
                Some(Err(())),
            ),
            (
                &["--uninstall", "--remove-models", "--keep-models"],
                Some(Err(())),
            ),
            (&[], None),
            (&["--silent", "--uninstall"], None),
            (&["--veloapp-uninstall", "1.0.0"], None),
        ] {
            assert_eq!(read(args), expected, "{args:?}");
        }
    }

    #[test]
    fn every_setting_goes_and_a_foreign_value_stays() {
        let scratch = Scratch::new("forget");
        let keys = &scratch.keys;
        for foreign in [false, true] {
            startup::write_text(&keys.own, startup::OFFERED, startup::command().unwrap()).unwrap();
            write(&keys.own, pause::NAME, REG_DWORD, &1u32.to_ne_bytes()).unwrap();
            voice::store(keys, "com.example.reader", Some(Path::new("C:\\r.exe"))).unwrap();
            if foreign {
                startup::write_text(&keys.own, "Foreign", "x").unwrap();
            }
            forget(keys);
            for name in [startup::OFFERED, pause::NAME] {
                assert!(read(&keys.own, name, RRF_RT_ANY).unwrap().is_none());
            }
            assert!(voice::stored(keys).is_empty());
            assert_eq!(texts(&keys.own).unwrap().len(), usize::from(foreign));
        }
    }

    #[test]
    fn a_copy_that_is_not_installed_does_not_register_itself() {
        assert!(register().is_err());
    }
}
