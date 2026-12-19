//! Reads which program is in front (#181 §3.6). One that cannot be read does not
//! count, which leaves typing only.

use super::Grant;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::Arc;
use std::time::Instant;
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

/// The longest path Windows allows, in UTF-16 units with the terminating NUL.
const LONGEST: usize = 32_768;

/// What `raw::win::spawn` asks: whether `grant` lasts and its game is in front.
pub(in crate::windows) fn allowed(grant: Arc<Grant>) -> impl FnMut() -> bool + Send + 'static {
    let mut last = None;
    move || grant.allows(Instant::now(), || path(&mut last, in_front()))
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
    _handle: OwnedHandle,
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
            _handle: handle,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::{link, raw};
    use super::super::runs;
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
                assert!(runs(&[name], first), "{first}");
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
