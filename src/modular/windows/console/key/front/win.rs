//! Reads which program is in front (#181 §3.6), and whether a game's program runs.
//! One that cannot be read does not count, which leaves typing only.

use super::{Grant, programs, runs};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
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

/// What `raw::win::spawn` asks: whether `grant` lasts and its game is in front.
pub(in crate::windows) fn allowed(grant: Arc<Grant>) -> impl FnMut() -> bool + Send + 'static {
    let mut last = None;
    move || grant.allows(Instant::now(), || path(&mut last, in_front()))
}

/// What `DesktopGroup` asks: whether a known program of a game runs. It keeps the one it
/// found, so it searches again only once that has ended.
pub(in crate::windows) fn running() -> impl FnMut(&str) -> bool + Send + 'static {
    let mut last: Option<Process> = None;
    move |game| {
        let Some(programs) = programs(game) else {
            return false;
        };
        let counts = |process: &Process| runs(programs, &process.path) && process.runs();
        if !last.as_ref().is_some_and(counts) {
            last = processes()
                .into_iter()
                .filter_map(Process::open)
                .find(counts);
        }
        last.is_some()
    }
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

/// A process whose path has been read.
struct Process {
    id: u32,
    path: String,
    /// While this is open, Windows gives `id` to no other process.
    handle: OwnedHandle,
}

/// The path of process `id`, if it can be read. `last` keeps the process asked
/// about before, so each one is opened once while it stays in front. A failure
/// is not kept, and the next ask tries again.
fn path(last: &mut Option<Process>, id: u32) -> Option<&str> {
    if last.as_ref().is_none_or(|process| process.id != id) {
        *last = Process::open(id);
    }
    last.as_ref().map(|process| process.path.as_str())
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
            path: String::from_utf16_lossy(&path[..length as usize]),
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
    use super::*;
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::sync::mpsc;
    use std::time::Duration;
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

    #[test]
    fn the_path_is_read_once_for_each_process_in_turn() {
        let ours = std::env::current_exe().unwrap();
        let ours = ours.file_name().unwrap().to_str().unwrap();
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
            for (id, name) in [(std::process::id(), ours), (other.id(), "cmd.exe")] {
                let first = path(&mut last, id).unwrap();
                assert!(runs(&[name.into()], first), "{first}");
                // The same text, not a second read of it.
                let first = first.as_ptr();
                assert_eq!(path(&mut last, id).unwrap().as_ptr(), first);
            }
            // Never an ordinary process, and what no window in front gives.
            assert_eq!(path(&mut last, 0), None);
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
        let mut running = running();
        assert!(!running("projectzomboid"));
        // Twice, since the player can start the game again.
        for _ in 0..2 {
            let mut game = Command::new(&program)
                .creation_flags(CREATE_NO_WINDOW)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            assert!(running("projectzomboid"));
            assert!(running("projectzomboid"), "the one it found before");
            assert!(!running("example"), "a game with no known program");
            assert!(running("projectzomboid"));
            game.kill().unwrap();
            game.wait().unwrap();
            assert!(!running("projectzomboid"));
        }
        std::fs::remove_dir_all(folder).unwrap();
    }

    /// The test machine does not have the game in front.
    #[test]
    fn the_key_thread_can_ask_and_no_other_program_counts() {
        let grant = Arc::new(Grant::default());
        let mut asked = allowed(Arc::clone(&grant));
        assert!(!asked());
        grant.set(Some((
            "projectzomboid",
            Instant::now() + Duration::from_secs(60),
        )));
        assert!(!asked());

        let (link, keys) = link();
        let mut allowed = allowed(grant);
        let (answered, answers) = mpsc::channel();
        let thread = raw::win::spawn(link, move || {
            let answer = allowed();
            let _ = answered.send(answer);
            answer
        })
        .unwrap();
        assert!(!answers.recv_timeout(Duration::from_secs(10)).unwrap());
        drop(keys);
        thread.join().unwrap();
    }
}
