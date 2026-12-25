//! Reads which program is in front (#181 §3.6), and whether an app's program runs.
//! One that cannot be read does not count, which leaves typing only.

use super::approved::{self, Refused};
use super::{App, Approvals, Approved, Grant, Image, Programs};
use crate::shared::link::app::Button;
use crate::windows::runner::windows_folder;
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;
use windows_sys::Win32::Foundation::STILL_ACTIVE;
use windows_sys::Win32::System::ProcessStatus::K32EnumProcesses;
use windows_sys::Win32::System::Threading::{
    GetExitCodeProcess, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

/// The longest path Windows allows, in UTF-16 units with the terminating NUL.
const LONGEST: usize = 32_768;

/// What `raw::win::spawn` asks: the key of `grant` while it lasts and its app is in front.
pub(in crate::windows) fn allowed(
    grant: Arc<Grant>,
) -> impl FnMut() -> Option<Button> + Send + 'static {
    let mut last = None;
    move || grant.button(Instant::now(), || image(&mut last, in_front()))
}

/// What `DesktopGroup` asks: whether a known program of an app runs. It keeps the one it
/// found, so it searches again only once that has ended.
pub(in crate::windows) fn running(
    approvals: Arc<Approvals>,
) -> impl FnMut(App) -> bool + Send + 'static {
    let mut last: Option<Process> = None;
    move |app| {
        let Some(programs) = Programs::of(app, &approvals) else {
            return false;
        };
        let counts = |process: &Process| programs.count(&process.image) && process.runs();
        if !last.as_ref().is_some_and(counts) {
            last = processes()
                .into_iter()
                .filter_map(Process::open)
                .find(counts);
        }
        last.is_some()
    }
}

/// The programs that these `--voice-program` options approve, or `None` if one is wrong.
pub(crate) fn approve(options: &[OsString]) -> Option<Approved> {
    if options.is_empty() {
        return Some(Approved::new());
    }
    approved::from_options(options, Path::new(&windows_folder().ok()?))
}

/// Approves the program that the person chose for this app, and returns its real path.
#[allow(dead_code)] // Called only by the desktop app.
pub(crate) fn choose(
    approvals: &Approvals,
    app_id: &str,
    program: &Path,
) -> Result<PathBuf, Refused> {
    let windows = windows_folder().map_err(|_| Refused::System)?;
    approvals.approve(app_id, program, Path::new(&windows))
}

/// The stored approvals that still follow the rules.
#[allow(dead_code)] // Called only by the desktop app.
pub(crate) fn restore(stored: Vec<(String, PathBuf)>) -> Approved {
    windows_folder().map_or_else(
        |_| Approved::new(),
        |windows| approved::from_stored(stored, Path::new(&windows)),
    )
}

/// Every process, or none if Windows does not list them.
fn processes() -> Vec<u32> {
    let mut ids = vec![0; 4_096];
    let mut bytes = 0;
    // SAFETY: the call writes at most the size of `ids`, and to `bytes` how much that was.
    unsafe { K32EnumProcesses(ids.as_mut_ptr(), size_of_val(&ids[..]) as u32, &mut bytes) };
    ids.truncate(bytes as usize / size_of::<u32>());
    ids
}

/// The process that owns the window in front, or 0 while there is none.
fn in_front() -> u32 {
    let mut id = 0;
    // SAFETY: the calls only read window state. A null window leaves `id` at 0.
    unsafe { GetWindowThreadProcessId(GetForegroundWindow(), &mut id) };
    id
}

/// A process whose program has been read.
struct Process {
    id: u32,
    image: Image,
    /// While this is open, Windows gives `id` to no other process.
    handle: OwnedHandle,
}

/// The program of process `id`, if it can be read. `last` keeps the process asked
/// about before, so each one is read once while it stays in front. A failure
/// is not kept, and the next ask tries again.
fn image(last: &mut Option<Process>, id: u32) -> Option<&Image> {
    if last.as_ref().is_none_or(|process| process.id != id) {
        *last = Process::open(id);
    }
    last.as_ref().map(|process| &process.image)
}

impl Process {
    fn open(id: u32) -> Option<Self> {
        // SAFETY: OpenProcess takes no pointers.
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, id) };
        if handle.is_null() {
            return None;
        }
        // SAFETY: OpenProcess returned a new handle, which is ours to close.
        let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
        let mut path = vec![0; LONGEST];
        let mut length = LONGEST as u32;
        // SAFETY: the process handle is open, and `length` is the size of the
        // buffer. It becomes the length of the path without its NUL.
        let read = unsafe {
            QueryFullProcessImageNameW(
                handle.as_raw_handle(),
                PROCESS_NAME_WIN32,
                path.as_mut_ptr(),
                &mut length,
            )
        };
        (read != 0).then(|| Self {
            id,
            image: Image::new(OsString::from_wide(&path[..length as usize])),
            handle,
        })
    }

    fn runs(&self) -> bool {
        let mut code = 0;
        // SAFETY: the process handle is open, and the call only writes `code`.
        let read = unsafe { GetExitCodeProcess(self.handle.as_raw_handle(), &mut code) };
        read != 0 && code == STILL_ACTIVE as u32
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::{link, raw};
    use super::super::approved::tests::Folder;
    use super::*;
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::sync::mpsc;
    use std::time::Duration;
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

    #[test]
    fn the_program_is_read_once_for_each_process_in_turn() {
        let real = |path: std::path::PathBuf| path.canonicalize().unwrap();
        let ours = real(std::env::current_exe().unwrap());
        let shell = real(std::env::var_os("ComSpec").unwrap().into());
        // It waits for a command, and ends when its input closes.
        let mut other = Command::new("cmd.exe")
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let mut last = None;
        // Twice, so each is also read after the other and after a failure.
        for _ in 0..2 {
            for (id, program) in [(std::process::id(), &ours), (other.id(), &shell)] {
                let first = image(&mut last, id).unwrap();
                let counts = |program: &PathBuf| {
                    let real = first.real().unwrap().as_os_str();
                    real.eq_ignore_ascii_case(program)
                };
                assert!(counts(program), "{:?}", first.real());
                assert!(!counts(if program == &ours { &shell } else { &ours }));
                // The same text, not a second read of it.
                let first = first.path.as_os_str().as_encoded_bytes().as_ptr();
                let again = image(&mut last, id).unwrap().path.as_os_str();
                assert_eq!(again.as_encoded_bytes().as_ptr(), first);
            }
            // Never an ordinary process, and what no window in front gives.
            assert!(image(&mut last, 0).is_none());
        }
        other.kill().unwrap();
        other.wait().unwrap();
    }

    #[test]
    fn a_game_runs_until_its_program_ends() {
        let folder = std::env::temp_dir().join(format!("boubou-game-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let program = folder.join("ProjectZomboid64.exe");
        // It waits for a command, and ends when its input closes.
        std::fs::copy(std::env::var_os("ComSpec").unwrap(), &program).unwrap();
        let mut running = running(Arc::default());
        assert!(!running(App::Named("projectzomboid")));
        // Twice, since the player can start the game again.
        for _ in 0..2 {
            let mut game = Command::new(&program)
                .creation_flags(CREATE_NO_WINDOW)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            assert!(running(App::Named("projectzomboid")));
            assert!(
                running(App::Named("projectzomboid")),
                "the one it found before"
            );
            assert!(
                !running(App::Named("example")),
                "a game with no known program"
            );
            assert!(running(App::Named("projectzomboid")));
            game.kill().unwrap();
            game.wait().unwrap();
            assert!(!running(App::Named("projectzomboid")));
        }
        std::fs::remove_dir_all(folder).unwrap();
    }

    /// The approved path leads there through a junction, as a game library on another drive can.
    #[test]
    fn an_approved_program_runs_only_from_its_own_folder() {
        let folder = Folder::new();
        for name in ["real", "copy"] {
            let path = folder.add(&format!("{name}/Reader.exe"));
            std::fs::copy(std::env::var_os("ComSpec").unwrap(), path).unwrap();
        }
        let link = folder.0.join("link");
        let made = Command::new("cmd.exe")
            .args(["/C", "mklink", "/J"])
            .args([&link, &folder.0.join("real")])
            .creation_flags(CREATE_NO_WINDOW)
            .stdout(Stdio::null())
            .status()
            .unwrap();
        assert!(made.success());
        let mut option = OsString::from("com.example.reader=");
        option.push(link.join("reader.EXE"));
        let mut running = running(Arc::new(Approvals::new(
            approve(&[option]).unwrap(),
            Approved::new(),
        )));
        for (name, counts) in [("copy", false), ("real", true), ("link", true)] {
            // It waits for a command, and ends when its input closes.
            let mut reader = Command::new(folder.0.join(name).join("Reader.exe"))
                .creation_flags(CREATE_NO_WINDOW)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            let shared = running(App::Shared("com.example.reader"));
            let named = running(App::Named("com.example.reader"));
            reader.kill().unwrap();
            reader.wait().unwrap();
            assert_eq!((shared, named), (counts, false), "{name}");
            assert!(!running(App::Shared("com.example.reader")), "{name}");
        }
        std::fs::remove_dir(link).unwrap();
    }

    /// The test machine does not have the game in front.
    #[test]
    fn the_key_thread_can_ask_and_no_other_program_counts() {
        let grant = Arc::new(Grant::default());
        let mut asked = allowed(Arc::clone(&grant));
        assert_eq!(asked(), None);
        grant.set(Some((
            App::Named("projectzomboid"),
            Button::Key(157),
            Instant::now() + Duration::from_secs(60),
        )));
        assert_eq!(asked(), None);

        let (link, keys) = link();
        let mut allowed = allowed(grant);
        let (answered, answers) = mpsc::channel();
        let thread = raw::win::spawn(link, move || {
            let answer = allowed();
            let _ = answered.send(answer);
            answer
        })
        .unwrap();
        let answer = answers.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(answer, None);
        drop(keys);
        thread.join().unwrap();
    }
}
