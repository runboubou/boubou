//! The programs that the person approved for voice, kept for this user, and the dialog that asks
//! for one. BouBou adds to them only after a choice in that dialog.

use super::startup::{Keys, delete, texts, wide, write_text};
use super::view::program_rule;
use boubou_game_link::windows::{self as console, Approvals};
use std::{
    ffi::OsString,
    io, mem,
    os::windows::ffi::OsStringExt,
    path::{Path, PathBuf},
    ptr,
    sync::{Arc, Mutex, PoisonError},
    thread::{self, JoinHandle},
};
use windows_sys::Win32::{
    Foundation::HWND,
    System::Com::{COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx},
    UI::{
        Controls::Dialogs::{
            GetOpenFileNameW, OFN_DONTADDTORECENT, OFN_EXPLORER, OFN_FILEMUSTEXIST,
            OFN_HIDEREADONLY, OFN_NOCHANGEDIR, OPENFILENAMEW,
        },
        WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, GetForegroundWindow, GetSystemMetrics, MB_ICONWARNING,
            MB_OK, MessageBoxW, SM_CXSCREEN, SM_CYSCREEN, SetForegroundWindow, WS_POPUP,
            WS_VISIBLE,
        },
    },
};

/// The thread of the last dialog.
static DIALOG: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);

/// The key with the real path of each approved program, by app ID.
pub(super) fn key(keys: &Keys) -> String {
    format!(r"{}\VoicePrograms", keys.own)
}

/// What is stored, before any check.
pub(super) fn stored(keys: &Keys) -> Vec<(String, PathBuf)> {
    let texts = texts(&key(keys)).unwrap_or_default();
    (texts.into_iter())
        .map(|(app_id, program)| (app_id, program.into()))
        .collect()
}

/// Stores the program of this app, or removes it.
pub(super) fn store(keys: &Keys, app_id: &str, program: Option<&Path>) -> io::Result<()> {
    match program {
        Some(program) => write_text(&key(keys), app_id, program),
        None => delete(&key(keys), app_id),
    }
}

/// Whether the dialog is open.
pub(super) fn choosing() -> bool {
    let dialog = DIALOG.lock().unwrap_or_else(PoisonError::into_inner);
    dialog.as_ref().is_some_and(|thread| !thread.is_finished())
}

/// Asks for the program that this app runs in, and approves and stores it. The dialog has a thread
/// of its own, so the menu and Quit still work. `done` gives the focus back. It does not run if the
/// person has gone on to another window. `false` if there is no dialog.
pub(super) fn ask(
    app_id: String,
    approvals: &Arc<Approvals>,
    done: impl FnOnce() + Send + 'static,
) -> bool {
    let approvals = Arc::clone(approvals);
    let dialog = thread::Builder::new()
        .name("voice program".into())
        .spawn(move || {
            // SAFETY: the owner is made, used and destroyed on this thread. The rest takes no
            // pointers that outlive the calls.
            unsafe {
                // The file dialog needs it on its thread.
                let apartment = COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE;
                CoInitializeEx(ptr::null(), apartment as u32);
                let owner = owner();
                SetForegroundWindow(owner);
                if let Some(program) = pick(owner, &app_id)
                    && let Err(rule) = approve(&Keys::user(), &approvals, &app_id, &program)
                {
                    let text = wide(&format!("{rule}\n\nNothing has changed."));
                    let title = wide("BouBou");
                    MessageBoxW(owner, text.as_ptr(), title.as_ptr(), MB_OK | MB_ICONWARNING);
                }
                // A dialog that closes hands the foreground to its owner.
                if GetForegroundWindow() == owner {
                    done();
                }
                DestroyWindow(owner);
            }
        });
    let opens = dialog.is_ok();
    *DIALOG.lock().unwrap_or_else(PoisonError::into_inner) = dialog.ok();
    opens
}

/// Approves this choice and stores its real path, or returns the rule that it breaks.
fn approve(
    keys: &Keys,
    approvals: &Approvals,
    app_id: &str,
    program: &Path,
) -> Result<(), &'static str> {
    let real = console::choose(approvals, app_id, program).map_err(program_rule)?;
    // If Windows does not keep the choice, it still holds until BouBou ends.
    let _ = store(keys, app_id, Some(&real));
    Ok(())
}

/// An empty window in the middle of the screen. It puts the dialog there and in the taskbar. It
/// counts as visible, or Windows would not hand it the foreground.
fn owner() -> HWND {
    let (class, title) = (wide("STATIC"), wide("BouBou"));
    // SAFETY: both names are NUL-terminated and outlive the call.
    unsafe {
        CreateWindowExW(
            0,
            class.as_ptr(),
            title.as_ptr(),
            WS_POPUP | WS_VISIBLE,
            GetSystemMetrics(SM_CXSCREEN) / 2,
            GetSystemMetrics(SM_CYSCREEN) / 2,
            0,
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null(),
        )
    }
}

/// The program that the person chooses, or `None` if they cancel.
fn pick(owner: HWND, app_id: &str) -> Option<PathBuf> {
    #[cfg(debug_assertions)]
    if let Some(answer) = std::env::var_os("BOUBOU_TEST_PROGRAM") {
        return stand_in(Path::new(&answer));
    }
    let title = wide(&format!("Choose the program that {app_id} runs in"));
    let filter = wide("Programs (*.exe)\0*.exe\0");
    // The longest path that Windows allows, with its NUL. It starts empty, so nothing is suggested.
    let mut file = vec![0; 32_768];
    // SAFETY: the structure has its size, and its pointers outlive the call. The filter ends in two
    // NULs, and `file` holds `nMaxFile` units.
    let chosen = unsafe {
        let mut dialog: OPENFILENAMEW = mem::zeroed();
        dialog.lStructSize = mem::size_of::<OPENFILENAMEW>() as u32;
        dialog.hwndOwner = owner;
        dialog.lpstrFilter = filter.as_ptr();
        dialog.lpstrFile = file.as_mut_ptr();
        dialog.nMaxFile = file.len() as u32;
        dialog.lpstrTitle = title.as_ptr();
        dialog.Flags = OFN_EXPLORER
            | OFN_FILEMUSTEXIST
            | OFN_HIDEREADONLY
            | OFN_NOCHANGEDIR
            | OFN_DONTADDTORECENT;
        GetOpenFileNameW(&mut dialog) != 0
    };
    let path = file.split(|&unit| unit == 0).next()?;
    chosen.then(|| OsString::from_wide(path).into())
}

/// Takes the place of the dialog in the desktop check: waits for a file with the path to choose,
/// and removes it. An empty one cancels.
#[cfg(debug_assertions)]
fn stand_in(answer: &Path) -> Option<PathBuf> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{DispatchMessageW, PM_REMOVE, PeekMessageW};

    loop {
        // Until it is gone, it would also answer the next dialog.
        if let Ok(path) = std::fs::read_to_string(answer)
            && std::fs::remove_file(answer).is_ok()
        {
            return (!path.is_empty()).then(|| path.into());
        }
        // SAFETY: each message is taken from this thread's own queue into a live structure.
        unsafe {
            let mut message = mem::zeroed();
            while PeekMessageW(&mut message, ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                DispatchMessageW(&message);
            }
        }
        thread::sleep(std::time::Duration::from_millis(50));
    }
}

#[cfg(test)]
mod tests {
    use super::super::startup::{tests::Scratch, write};
    use super::*;
    use boubou_game_link::windows::Approved;
    use windows_sys::Win32::System::Registry::{REG_DWORD, REG_EXPAND_SZ};

    const READER: &str = "com.example.reader";

    /// What the next launch reads.
    fn restored(keys: &Keys) -> Approved {
        console::restore(stored(keys))
    }

    #[test]
    fn an_approval_survives_until_it_is_removed_and_a_refusal_keeps_it() {
        let scratch = Scratch::new("voice");
        let (keys, approvals) = (&scratch.keys, Approvals::default());
        assert!(stored(keys).is_empty());
        let program = std::env::current_exe().unwrap();
        let real = program.canonicalize().unwrap();
        approve(keys, &approvals, READER, &program).unwrap();
        let only = Approved::from([(READER.into(), real.clone())]);
        assert_eq!(restored(keys), only);

        let explorer = Path::new(&std::env::var_os("SystemRoot").unwrap()).join("explorer.exe");
        for wrong in [&*explorer, Path::new("Reader.exe")] {
            assert!(approve(keys, &approvals, READER, wrong).is_err());
            assert_eq!(restored(keys), only, "{wrong:?}");
        }

        store(keys, "com.example.writer", Some(&real)).unwrap();
        assert_eq!(restored(keys).len(), 2);
        for _ in 0..2 {
            store(keys, "com.example.writer", None).unwrap();
            assert_eq!(restored(keys), only);
        }
    }

    #[test]
    fn a_broken_value_approves_nothing_and_hides_no_other() {
        let scratch = Scratch::new("broken-voice");
        let keys = &scratch.keys;
        let real = std::env::current_exe().unwrap().canonicalize().unwrap();
        let key = key(keys);
        write(&key, "a.number", REG_DWORD, &[1, 0, 0, 0]).unwrap();
        let text: Vec<u8> = wide(real.to_str().unwrap())
            .into_iter()
            .flat_map(u16::to_ne_bytes)
            .collect();
        write(&key, "b.expands", REG_EXPAND_SZ, &text).unwrap();
        store(keys, "", Some(&real)).unwrap();
        store(keys, "Not an ID", Some(&real)).unwrap();
        store(keys, "c.empty", Some(Path::new(""))).unwrap();
        store(keys, "d.moved", Some(&real.with_file_name("gone.exe"))).unwrap();
        let system = Path::new(&std::env::var_os("SystemRoot").unwrap()).join("explorer.exe");
        store(keys, "e.system", Some(&system.canonicalize().unwrap())).unwrap();
        store(keys, READER, Some(&real)).unwrap();
        let only = Approved::from([(READER.into(), real)]);
        assert_eq!(restored(keys), only);
    }
}
