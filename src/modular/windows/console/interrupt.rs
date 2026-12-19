//! Ctrl+C and closing the window in `boubou run`. Windows would end the process
//! at once and leave the runner's work directory behind. It still does so when the
//! user signs out or shuts down: a process that loads user32 is not told here.

use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(windows)]
use {
    anyhow::{Result, ensure},
    std::sync::{Arc, OnceLock},
    windows_sys::Win32::System::Console::SetConsoleCtrlHandler,
    windows_sys::core::BOOL,
};

const CTRL_C: u32 = 0;
const CTRL_BREAK: u32 = 1;

#[derive(Debug, Eq, PartialEq)]
enum Response {
    /// Keep running, and let the owner stop the runner.
    Stop,
    /// End the process now. The player asked twice.
    End,
    /// The window closes. Windows ends the process once the handler returns, or
    /// after a few seconds.
    Wait,
}

fn respond(kind: u32, stop: &AtomicBool) -> Response {
    let again = stop.swap(true, Ordering::AcqRel);
    match kind {
        CTRL_C | CTRL_BREAK if again => Response::End,
        CTRL_C | CTRL_BREAK => Response::Stop,
        _ => Response::Wait,
    }
}

#[cfg(windows)]
static STOP: OnceLock<Arc<AtomicBool>> = OnceLock::new();

/// A flag that is set once the console asks this process to end.
#[cfg(windows)]
pub(in crate::windows) fn watch() -> Result<Arc<AtomicBool>> {
    let stop = STOP.get_or_init(Default::default).clone();
    // SAFETY: `handler` is a function of this program, valid until it ends.
    ensure!(
        unsafe { SetConsoleCtrlHandler(Some(handler), 1) } != 0,
        "Cannot watch for Ctrl+C."
    );
    Ok(stop)
}

/// Windows calls this on a thread of its own.
#[cfg(windows)]
unsafe extern "system" fn handler(kind: u32) -> BOOL {
    let Some(stop) = STOP.get() else {
        return 0;
    };
    match respond(kind, stop) {
        Response::Stop => 1,
        Response::End => 0,
        // `run` ends the process as soon as the runner has stopped.
        Response::Wait => loop {
            std::thread::park();
        },
    }
}

#[cfg(test)]
mod tests;
