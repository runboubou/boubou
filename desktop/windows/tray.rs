//! One icon in the notification area and its menu. A hidden top-level window owns both. It is
//! not a message-only window, so it still hears Explorer announce a new taskbar.

use super::{
    icon,
    startup::{self, Keys, Startup},
};
use crate::windows::console::{Trouble, VoiceOff};
use std::{
    io, mem, ptr,
    sync::{
        Mutex, OnceLock, PoisonError,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    thread,
    time::Duration,
};
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    System::LibraryLoader::GetModuleHandleW,
    UI::{
        HiDpi::{DPI_AWARENESS_CONTEXT_SYSTEM_AWARE, SetProcessDpiAwarenessContext},
        Shell::{
            NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_SETFOCUS,
            NIM_SETVERSION, NIN_SELECT, NINF_KEY, NOTIFY_ICON_MESSAGE, NOTIFYICON_VERSION_4,
            NOTIFYICONDATAW, NOTIFYICONIDENTIFIER, Shell_NotifyIconGetRect, Shell_NotifyIconW,
            ShellExecuteW,
        },
        WindowsAndMessaging::{
            AllowSetForegroundWindow, AppendMenuW, CreatePopupMenu, CreateWindowExW,
            DefWindowProcW, DestroyMenu, DestroyWindow, DispatchMessageW, FindWindowW,
            GetCursorPos, GetForegroundWindow, GetMessageW, GetSystemMetrics,
            GetWindowThreadProcessId, HICON, IDI_APPLICATION, LoadIconW, MF_CHECKED, MF_DISABLED,
            MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG, PostMessageW, PostQuitMessage,
            RegisterClassExW, RegisterWindowMessageW, SM_CXSMICON, SW_SHOWNORMAL,
            SetForegroundWindow, TPM_BOTTOMALIGN, TPM_RETURNCMD, TPM_RIGHTALIGN, TPM_RIGHTBUTTON,
            TrackPopupMenuEx, TranslateMessage, WM_APP, WM_CLOSE, WM_CONTEXTMENU, WM_DESTROY,
            WM_ENDSESSION, WM_NULL, WNDCLASSEXW, WS_OVERLAPPED,
        },
    },
};

/// Tests and a second launch find the owner by this class.
const CLASS: &str = "BouBou.Desktop";
/// What assistive technology and the tooltip call the icon.
const NAME: &str = "BouBou menu";
const ICON_ID: u32 = 1;
const ICON_EVENT: u32 = WM_APP + 1;
/// A second launch asks the owner to show itself.
const REVEAL: u32 = WM_APP + 2;
const QUIT: usize = 1;
const START_WITH_WINDOWS: usize = 2;
const TRY_AGAIN: usize = 3;
/// Enter or Space on the focused icon.
const NIN_KEYSELECT: u32 = NIN_SELECT | NINF_KEY;

/// Explorer broadcasts this after it restarts, when every icon must be added again.
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);
/// While the menu is open, its loop still dispatches messages; a second request does nothing.
static MENU_OPEN: AtomicBool = AtomicBool::new(false);
/// Why games get no answer. Any thread may set it, and the menu reads it each time it opens.
/// Clearing it starts the next attempt.
pub(super) static TROUBLE: Mutex<Option<Trouble>> = Mutex::new(None);
/// Why the connected game has no voice. The game link sets and clears it, and goes on meanwhile.
pub(super) static VOICE_OFF: Mutex<Option<VoiceOff>> = Mutex::new(None);

/// What opened the menu decides where focus goes when it is dismissed.
#[derive(Clone, Copy)]
enum From {
    /// The icon, which gets keyboard focus back.
    Icon,
    /// A second launch, which hands focus back to the window the person was using.
    Launch,
}

/// From now on the menu says why games get no answer. Nothing opens by itself.
pub(super) fn explain(trouble: Trouble) {
    *TROUBLE.lock().unwrap_or_else(PoisonError::into_inner) = Some(trouble);
}

/// Shows the icon and runs the message loop until Quit or the end of the session.
pub(super) fn run() -> io::Result<()> {
    let class = wide(CLASS);
    // SAFETY: every pointer passed below refers to a live, NUL-terminated buffer or a zeroed
    // structure of the declared size, and the window procedure matches WNDPROC.
    unsafe {
        // Without this Windows reports 96 DPI sizes and stretches a 16-pixel icon at any scale.
        // Before any window exists; if it fails, the icon is only blurrier.
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_SYSTEM_AWARE);
        let instance = GetModuleHandleW(ptr::null());
        let window_class = WNDCLASSEXW {
            cbSize: mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(procedure),
            hInstance: instance,
            lpszClassName: class.as_ptr(),
            ..mem::zeroed()
        };
        if RegisterClassExW(&window_class) == 0 {
            return Err(io::Error::last_os_error());
        }
        TASKBAR_CREATED.store(
            RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()),
            Ordering::Relaxed,
        );
        let title = wide("BouBou");
        let window = CreateWindowExW(
            0,
            class.as_ptr(),
            title.as_ptr(),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            instance,
            ptr::null(),
        );
        if window.is_null() {
            return Err(io::Error::last_os_error());
        }
        // Without a taskbar yet, the icon appears when Explorer announces one.
        add_icon(window);
        let mut message: MSG = mem::zeroed();
        loop {
            match GetMessageW(&mut message, ptr::null_mut(), 0, 0) {
                0 => return Ok(()),
                -1 => return Err(io::Error::last_os_error()),
                _ => {
                    TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            }
        }
    }
}

/// Asks the running owner to open its menu, for a second launch. Waits briefly while the owner
/// is still creating its window; `false` if it never appears.
pub(super) fn reveal() -> bool {
    let class = wide(CLASS);
    for _ in 0..50 {
        // SAFETY: the class name is NUL-terminated and outlives the calls.
        unsafe {
            let window = FindWindowW(class.as_ptr(), ptr::null());
            if !window.is_null() {
                // A launch the person started may hand the foreground to the owner, so the menu
                // closes when they click elsewhere.
                let mut owner = 0;
                GetWindowThreadProcessId(window, &mut owner);
                AllowSetForegroundWindow(owner);
                return PostMessageW(window, REVEAL, 0, 0) != 0;
            }
        }
        thread::sleep(Duration::from_millis(100));
    }
    false
}

unsafe extern "system" fn procedure(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: Windows calls this on the window's own thread with a valid handle.
    unsafe {
        match message {
            ICON_EVENT => {
                // Version 4 puts the event in the low word and the anchor point in `wparam`.
                let event = (lparam as u32) & 0xffff;
                if matches!(event, WM_CONTEXTMENU | NIN_SELECT | NIN_KEYSELECT) {
                    let at = POINT {
                        x: (wparam & 0xffff) as i16 as i32,
                        y: ((wparam >> 16) & 0xffff) as i16 as i32,
                    };
                    show_menu(window, at, From::Icon);
                }
                0
            }
            REVEAL => {
                show_menu(window, anchor(window), From::Launch);
                0
            }
            WM_CLOSE => {
                DestroyWindow(window);
                0
            }
            WM_ENDSESSION if wparam != 0 => {
                remove_icon(window);
                0
            }
            WM_DESTROY => {
                remove_icon(window);
                PostQuitMessage(0);
                0
            }
            _ if message != 0 && message == TASKBAR_CREATED.load(Ordering::Relaxed) => {
                add_icon(window);
                0
            }
            _ => DefWindowProcW(window, message, wparam, lparam),
        }
    }
}

/// The compact menu: the name, why games get no answer if they don't, Start with Windows, then
/// Quit. Escape or a click elsewhere dismisses it.
unsafe fn show_menu(window: HWND, at: POINT, from: From) {
    if MENU_OPEN.swap(true, Ordering::Relaxed) {
        return;
    }
    // SAFETY: called on the window's thread, as `show_menu` is.
    unsafe { track_menu(window, at, from) };
    MENU_OPEN.store(false, Ordering::Relaxed);
}

unsafe fn track_menu(window: HWND, at: POINT, from: From) {
    // SAFETY: the menu is created, shown and destroyed here, on the window's thread.
    unsafe {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return;
        }
        let trouble = *TROUBLE.lock().unwrap_or_else(PoisonError::into_inner);
        // The state goes in the column right of the tab, where other menus show shortcut keys.
        let name = wide(match trouble {
            Some(_) => "BouBou\tNeeds attention",
            None => "BouBou",
        });
        let quit = wide("Quit BouBou");
        let start = wide("Start with Windows");
        // Read each time, so a change in Windows Startup apps shows at once.
        let keys = Keys::user();
        let startup = startup::state(&keys).unwrap_or(Startup::Off);
        let checked = if startup == Startup::On {
            MF_CHECKED
        } else {
            0
        };
        AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, name.as_ptr());
        if let Some(trouble) = trouble {
            for line in [trouble.cause(), trouble.advice()] {
                // Nothing to choose, but not grayed, so it stays easy to read.
                AppendMenuW(menu, MF_STRING | MF_DISABLED, 0, wide(line).as_ptr());
            }
            if trouble.can_retry() {
                AppendMenuW(menu, MF_STRING, TRY_AGAIN, wide("Try again").as_ptr());
            }
        }
        AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
        AppendMenuW(
            menu,
            MF_STRING | checked,
            START_WITH_WINDOWS,
            start.as_ptr(),
        );
        AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
        AppendMenuW(menu, MF_STRING, QUIT, quit.as_ptr());
        // A notification-area menu must belong to the foreground window to close when the
        // person clicks elsewhere.
        let previous = GetForegroundWindow();
        SetForegroundWindow(window);
        let chosen = TrackPopupMenuEx(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_RIGHTALIGN | TPM_BOTTOMALIGN,
            at.x,
            at.y,
            window,
            ptr::null(),
        );
        PostMessageW(window, WM_NULL, 0, 0);
        DestroyMenu(menu);
        let chosen = chosen as usize;
        if chosen == TRY_AGAIN {
            *TROUBLE.lock().unwrap_or_else(PoisonError::into_inner) = None;
        }
        match chosen {
            QUIT => {
                PostMessageW(window, WM_CLOSE, 0, 0);
            }
            START_WITH_WINDOWS => toggle_startup(window, &keys, startup),
            // A click elsewhere already moved the foreground where the person wanted it. After
            // Escape or Try again, BouBou still has it: give it back to the window a second
            // launch came from, or to the icon.
            _ if GetForegroundWindow() != window => {}
            _ => match from {
                From::Launch if !previous.is_null() && previous != window => {
                    SetForegroundWindow(previous);
                }
                From::Icon | From::Launch => notify(window, NIM_SETFOCUS, |_| {}),
            },
        }
    }
}

/// The menu shows the result the next time it opens. Windows settings keep a choice made there.
fn toggle_startup(window: HWND, keys: &Keys, current: Startup) {
    let _ = match current {
        Startup::On => startup::turn_off(keys),
        Startup::Off => startup::command().and_then(|command| startup::turn_on(keys, &command)),
        Startup::Disabled => {
            let page = wide("ms-settings:startupapps");
            // SAFETY: the page name is NUL-terminated and outlives the call.
            unsafe {
                ShellExecuteW(
                    window,
                    ptr::null(),
                    page.as_ptr(),
                    ptr::null(),
                    ptr::null(),
                    SW_SHOWNORMAL,
                )
            };
            Ok(())
        }
    };
}

/// The middle of the icon, or the pointer when the shell cannot place the icon.
unsafe fn anchor(window: HWND) -> POINT {
    // SAFETY: both structures are plain data of their declared sizes.
    unsafe {
        let icon = NOTIFYICONIDENTIFIER {
            cbSize: mem::size_of::<NOTIFYICONIDENTIFIER>() as u32,
            hWnd: window,
            uID: ICON_ID,
            ..mem::zeroed()
        };
        let mut rect: RECT = mem::zeroed();
        if Shell_NotifyIconGetRect(&icon, &mut rect) >= 0
            && rect.right > rect.left
            && rect.bottom > rect.top
        {
            return POINT {
                x: rect.left + (rect.right - rect.left) / 2,
                y: rect.top + (rect.bottom - rect.top) / 2,
            };
        }
        let mut at: POINT = mem::zeroed();
        GetCursorPos(&mut at);
        at
    }
}

unsafe fn add_icon(window: HWND) {
    // Made once at the small-icon size and kept for the life of the owner, which re-adds it
    // after Explorer restarts.
    static TOUCAN: OnceLock<usize> = OnceLock::new();
    // SAFETY: the toucan stays alive with the process; the stock application icon, used only
    // if Windows cannot make the toucan, needs no instance and is never destroyed.
    unsafe {
        let toucan = *TOUCAN.get_or_init(|| icon::load(GetSystemMetrics(SM_CXSMICON)) as usize);
        let icon = match toucan {
            0 => LoadIconW(ptr::null_mut(), IDI_APPLICATION),
            toucan => toucan as HICON,
        };
        notify(window, NIM_ADD, |data| {
            data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
            data.uCallbackMessage = ICON_EVENT;
            data.hIcon = icon;
            let tip = wide(NAME);
            data.szTip[..tip.len()].copy_from_slice(&tip);
        });
        notify(window, NIM_SETVERSION, |data| {
            data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
        });
    }
}

unsafe fn remove_icon(window: HWND) {
    // SAFETY: deleting an icon that is already gone only fails.
    unsafe { notify(window, NIM_DELETE, |_| {}) };
}

unsafe fn notify(
    window: HWND,
    action: NOTIFY_ICON_MESSAGE,
    fill: impl FnOnce(&mut NOTIFYICONDATAW),
) {
    // SAFETY: a zeroed NOTIFYICONDATAW with its size and owner set is a valid request.
    unsafe {
        let mut data: NOTIFYICONDATAW = mem::zeroed();
        data.cbSize = mem::size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = window;
        data.uID = ICON_ID;
        fill(&mut data);
        Shell_NotifyIconW(action, &data);
    }
}

/// UTF-16 with the terminating NUL that Windows expects.
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_icon_name_fits_its_tooltip_with_room_for_the_terminator() {
        let tip = wide(NAME);
        assert!(tip.len() <= 128);
        assert_eq!(tip.last(), Some(&0));
        assert_eq!(
            String::from_utf16_lossy(&tip[..tip.len() - 1]),
            "BouBou menu"
        );
    }
}
