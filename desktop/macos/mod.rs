//! AppKit owns the main thread. No UI callback waits for a download or a model.
#[cfg_attr(
    not(all(target_os = "macos", target_arch = "aarch64")),
    allow(dead_code)
)]
pub(crate) mod host;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod menu {
    use super::host::{self, Action, Status};
    use std::{
        ffi::{CString, c_char},
        process::ExitCode,
        sync::{OnceLock, mpsc},
    };

    unsafe extern "C" {
        fn bou_run();
        fn bou_update(state: *const c_char, detail: *const c_char, done: u64, total: u64);
    }

    static EVENTS: OnceLock<mpsc::Sender<Action>> = OnceLock::new();

    #[unsafe(no_mangle)]
    extern "C" fn bou_action(action: u8) {
        let action = match action {
            b's' => Action::Start,
            b'p' => Action::Pause,
            b'a' => Action::Assistance(true),
            b'd' => Action::Assistance(false),
            b'r' => Action::Remove,
            b'q' => Action::Quit,
            _ => return,
        };
        if let Some(sender) = EVENTS.get() {
            let _ = sender.send(action);
        }
    }

    fn show(status: Status) {
        let (state, detail, done, total) = match status {
            Status::Checking => (c"Checking", "", 0, 0),
            Status::Standby => (
                c"Standby",
                "Open an app that uses BouBou. The download starts then.",
                0,
                0,
            ),
            Status::Download(done, total) => (c"Preparing", "", done, total),
            Status::Waiting => (c"Waiting", "BouBou continues by itself.", 0, 0),
            Status::Testing => (c"Testing", "", 0, 0),
            Status::Paused => (c"Paused", "", 0, 0),
            Status::Ready => (c"Ready", "", 0, 0),
            Status::StoppingDownload => (c"Stopping download", "", 0, 0),
            Status::Loading => (c"Connecting", "", 0, 0),
            Status::Connected(ref name) => (c"Connected", name.as_str(), 0, 0),
            Status::PreparingActions(ref name, done, total) => {
                (c"Preparing actions", name.as_str(), done, total)
            }
            Status::ActionsUnavailable(ref name) => (c"Chat only", name.as_str(), 0, 0),
            Status::Attention(ref message) => (c"Needs attention", message.as_str(), 0, 0),
            Status::Removed => (c"Removed", "", 0, 0),
        };
        let detail = CString::new(detail).unwrap_or_default();
        // SAFETY: AppKit copies both strings before dispatching to the main queue.
        unsafe { bou_update(state.as_ptr(), detail.as_ptr(), done, total) };
    }

    #[unsafe(no_mangle)]
    extern "C" fn bou_start(automatic: bool) {
        let (send, receive) = mpsc::channel();
        if EVENTS.set(send).is_err() {
            return;
        }
        std::thread::spawn(move || {
            let mut retry = false;
            let mut automatic = automatic;
            while let Err(error) = host::run(&receive, retry, &mut automatic, show) {
                show(Status::Attention(error.to_string()));
                loop {
                    match receive.recv() {
                        Ok(Action::Start) => break,
                        Ok(Action::Assistance(enabled)) => automatic = enabled,
                        _ => return,
                    }
                }
                retry = true;
            }
        });
    }

    pub fn main() -> ExitCode {
        // SAFETY: called once, on the process's main thread.
        unsafe { bou_run() };
        ExitCode::SUCCESS
    }
}
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub use menu::main;
