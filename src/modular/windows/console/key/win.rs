//! Reads Right Ctrl for `boubou run`. The developer console polls the key
//! state while its window has focus. The desktop app takes raw keyboard input
//! instead, in `raw` (§3.6).

use super::{Link, Sample, watch};
use std::io;
use std::thread::{self, JoinHandle};
use std::time::Instant;
use windows_sys::Win32::System::Console::GetConsoleWindow;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_RCONTROL};
use windows_sys::Win32::UI::WindowsAndMessaging::{GA_ROOTOWNER, GetAncestor, GetForegroundWindow};

/// Starts the key thread. It ends once the console drops its `Keys`.
pub(in crate::windows) fn spawn(link: Link) -> io::Result<JoinHandle<()>> {
    thread::Builder::new()
        .name("talk key".into())
        .spawn(move || watch(|| Some(read()), thread::sleep, &link))
}

/// One read of the key. Focus is checked on both sides, so a key read while
/// another window had focus never counts.
pub(in crate::windows) fn read() -> Sample {
    let before = Instant::now();
    let focused = foreground();
    // SAFETY: GetAsyncKeyState takes a virtual-key code and reads key state.
    // The most significant bit is set while the key is down.
    let down = unsafe { GetAsyncKeyState(i32::from(VK_RCONTROL)) } < 0;
    let eligible = focused && foreground();
    let after = Instant::now();
    Sample {
        eligible,
        away: !eligible,
        down,
        checking_release: false,
        skipped: 0,
        pending: None,
        up: if eligible && !down {
            super::Up::Clean(before)
        } else {
            super::Up::Unknown
        },
        before,
        after,
    }
}

/// The window that owns this console has focus. In a terminal such as
/// Windows Terminal that is the terminal's window, the console's root owner,
/// so every tab and pane of that window counts. A pseudo-console the terminal
/// does not own, or a process with no console window, never has focus, and
/// the key then never counts.
fn foreground() -> bool {
    // SAFETY: these calls take no pointers. They read window handles, and
    // GetAncestor accepts any handle, including a stale one.
    unsafe {
        let console = GetConsoleWindow();
        if console.is_null() {
            return false;
        }
        let focus = GetForegroundWindow();
        !focus.is_null() && GetAncestor(console, GA_ROOTOWNER) == focus
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_read_without_focus_never_counts_and_never_panics() {
        let sample = read();
        assert!(sample.before <= sample.after);
        if !foreground() {
            assert!(!sample.eligible);
        }
    }

    #[test]
    fn the_key_thread_ends_once_the_console_lets_go() {
        let (link, keys) = super::super::link();
        let thread = spawn(link).unwrap();
        assert_eq!(thread.thread().name(), Some("talk key"));
        drop(keys);
        thread.join().unwrap();
    }
}
