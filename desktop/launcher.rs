//! `boubou` in a Windows terminal. Setup copies this program to a folder of its own on the user's
//! PATH, where it runs the CLI of the installed version. No other program or DLL gets on PATH.

#[cfg(windows)]
use std::{
    env, io,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    process::{Child, Command, ExitCode},
    ptr, thread,
};
#[cfg(windows)]
use windows_sys::{
    Win32::System::{
        Console::{CTRL_BREAK_EVENT, CTRL_C_EVENT, SetConsoleCtrlHandler},
        JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JobObjectExtendedLimitInformation, SetInformationJobObject,
        },
    },
    core::BOOL,
};

/// `windows/command.rs` finds this text in the file to know that a `boubou.exe` is this program.
#[cfg(windows)]
const MARK: &str = "BouBou command launcher";

#[cfg(windows)]
fn main() -> ExitCode {
    match run() {
        // The whole number, which an `ExitCode` cannot hold. Ctrl+C ends a program with 0xC000013A.
        Ok(code) => std::process::exit(code),
        Err(error) => {
            eprintln!("{MARK}: BouBou could not start. Open BouBou Setup to repair it. {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(windows)]
fn run() -> io::Result<i32> {
    let cli = dirs::data_local_dir()
        .ok_or(io::ErrorKind::NotFound)?
        .join(r"BouBouApp\current\boubou-cli.exe");
    // Not a null handler: the CLI would inherit that and ignore Ctrl+C.
    // SAFETY: the handler is a function of this program.
    if unsafe { SetConsoleCtrlHandler(Some(leave_to_cli), 1) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut child = Command::new(cli).args(env::args_os().skip(1)).spawn()?;
    let _job = end_together(&child);
    let status = child.wait()?;
    Ok(status.code().expect("Windows gives every status a code"))
}

/// The console tells the CLI too, and before this program. The CLI decides how to end.
#[cfg(windows)]
unsafe extern "system" fn leave_to_cli(event: u32) -> BOOL {
    if !matches!(event, CTRL_C_EVENT | CTRL_BREAK_EVENT) {
        // Windows ends this program once this returns, for a closed window or a sign-out.
        loop {
            thread::park();
        }
    }
    1
}

/// Ends the CLI if another program ends this one. What the CLI starts stays the CLI's own matter.
/// It fails if the CLI has ended already, so a failure never stops the command.
#[cfg(windows)]
fn end_together(child: &Child) -> Option<OwnedHandle> {
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags =
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK;
    // SAFETY: the new handle has one owner, `limits` has the size given, and the child's handle is
    // open.
    unsafe {
        let job = CreateJobObjectW(ptr::null(), ptr::null());
        if job.is_null() {
            return None;
        }
        let job = OwnedHandle::from_raw_handle(job);
        (SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of_val(&limits) as u32,
        ) != 0
            && AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle()) != 0)
            .then_some(job)
    }
}

#[cfg(not(windows))]
fn main() -> std::process::ExitCode {
    eprintln!("boubou-launcher.exe runs on Windows.");
    std::process::ExitCode::from(2)
}
