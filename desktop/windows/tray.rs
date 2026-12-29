//! One icon in the notification area and its menu. A hidden top-level window owns both. It is
//! not a message-only window, so it still hears Explorer announce a new taskbar.

use super::{
    icon,
    owner::{BUSY, CLASS, LEAVE, LEAVING},
    pause,
    startup::{self, Keys, Startup},
    view::{self, ATTENTION, Action as SetupAction},
    voice, window,
};
use crate::activity::Row;
use boubou_game_link::{
    reports_folder,
    windows::{Action, Approvals, Setup, State, Status, Switch, Trouble, VoiceOff},
};
use boubou_runtime::activity::{Activity, Busy, Command, Control};
use std::{
    ffi::OsStr,
    io, mem,
    os::windows::ffi::OsStrExt,
    ptr,
    sync::{
        Arc, Mutex, OnceLock, PoisonError,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    thread,
    time::Duration,
};
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    System::{
        Com::{COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx},
        LibraryLoader::GetModuleHandleW,
    },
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
            GetWindowThreadProcessId, HICON, HMENU, IDI_APPLICATION, IDNO, IDYES, IsDialogMessageW,
            LoadIconW, MB_ICONQUESTION, MB_ICONWARNING, MB_OK, MB_SETFOREGROUND, MB_YESNO,
            MESSAGEBOX_STYLE, MF_CHECKED, MF_DISABLED, MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG,
            MessageBoxW, PostMessageW, PostQuitMessage, RegisterClassExW, RegisterWindowMessageW,
            SM_CXSMICON, SW_SHOWNORMAL, SetForegroundWindow, TPM_BOTTOMALIGN, TPM_RETURNCMD,
            TPM_RIGHTALIGN, TPM_RIGHTBUTTON, TrackPopupMenuEx, TranslateMessage, WM_APP, WM_CLOSE,
            WM_CONTEXTMENU, WM_DESTROY, WM_ENDSESSION, WM_NULL, WNDCLASSEXW, WS_OVERLAPPED,
        },
    },
};

/// What assistive technology and the tooltip call the icon.
const NAME: &str = "BouBou menu";
const ICON_ID: u32 = 1;
const ICON_EVENT: u32 = WM_APP + 1;
/// A second launch asks the owner to show itself.
const REVEAL: u32 = WM_APP + 2;
const QUIT: usize = 1;
const START_WITH_WINDOWS: usize = 2;
const TRY_AGAIN: usize = 3;
const MICROPHONE_SETTINGS: usize = 4;
const VOICE: usize = 7;
const PAUSE: usize = 8;
const RESUME: usize = 9;
const SHOW: usize = 10;
const OPEN_REPORTS: usize = 11;
const LICENSES: usize = 12;
/// Each row of the activity has two choices from here on: its own, then **Cancel Download…**.
const CONTROLS: usize = 100;
/// The longest app name beside **Show status**. The window shows all of it.
const LONGEST: usize = 24;
/// Enter or Space on the focused icon.
const NIN_KEYSELECT: u32 = NIN_SELECT | NINF_KEY;

/// Explorer broadcasts this after it restarts, when every icon must be added again.
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);
/// While the menu is open, its loop still dispatches messages; a second request does nothing.
static MENU_OPEN: AtomicBool = AtomicBool::new(false);
// The native menu and window tests exercise the same process-wide state.
#[cfg(test)]
pub(super) static TEST_UI: Mutex<()> = Mutex::new(());

/// Why games get no answer. Any thread may set it, and the menu reads it each time it opens.
/// Clearing it starts the next attempt.
pub(super) static TROUBLE: Mutex<Option<Trouble>> = Mutex::new(None);
/// Why the connected game has no voice. The game link sets and clears it, and goes on meanwhile.
pub(super) static VOICE_OFF: Mutex<Option<VoiceOff>> = Mutex::new(None);
/// The current game connection.
pub(super) static STATE: Mutex<Option<State>> = Mutex::new(None);
/// Preparation progress for the models requested by the game.
pub(super) static SETUP: Mutex<Option<Setup>> = Mutex::new(None);

/// The work of the one Runtime, which must end before Setup may replace BouBou.
pub(super) static ACTIVITY: OnceLock<Activity> = OnceLock::new();

/// Without a Runtime, as in Setup's check, nothing is at work.
pub(super) fn activity() -> &'static Activity {
    ACTIVITY.get_or_init(Activity::default)
}

pub(super) fn unfinished() -> bool {
    is_unfinished(*SETUP.lock().unwrap_or_else(PoisonError::into_inner))
}

fn is_unfinished(setup: Option<Setup>) -> bool {
    setup.is_some_and(|step| !matches!(step, Setup::Standby | Setup::Ready))
}

pub(super) static COMMANDS: OnceLock<std::sync::mpsc::Sender<Action>> = OnceLock::new();

pub(super) fn send(action: Action) {
    if let Some(commands) = COMMANDS.get() {
        let _ = commands.send(action);
    }
}

pub(super) fn show(status: Status) {
    let setup = match status {
        Status::DiskSpace(_) => return explain(Trouble::DiskSpace),
        Status::Interrupted => return explain(Trouble::Interrupted),
        Status::ModelFailed => return explain(Trouble::Model),
        Status::Standby => Setup::Standby,
        Status::Checking => Setup::Checking,
        Status::Download(done, total) => Setup::Downloading { done, total },
        Status::WaitingForMemory => Setup::WaitingForMemory,
        Status::Paused => Setup::Paused,
        Status::MissingFiles => Setup::MissingFiles,
        Status::Ready | Status::Loading | Status::Connected(_) | Status::Removed => Setup::Ready,
    };
    // A new epoch may prepare different models after an earlier request failed.
    TROUBLE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take_if(|t| {
            matches!(
                t,
                Trouble::Model | Trouble::DiskSpace | Trouble::Interrupted
            )
        });
    *SETUP.lock().unwrap_or_else(PoisonError::into_inner) = Some(setup);
}

/// The programs that may give an app voice. The game link reads the stored ones when it starts.
pub(super) static APPROVALS: OnceLock<Arc<Approvals>> = OnceLock::new();
/// What opened the menu decides where focus goes when it is dismissed.
#[derive(Clone, Copy)]
pub(super) enum From {
    /// The icon, which gets keyboard focus back.
    Icon,
    /// A second launch, which hands focus back to the window the person was using.
    Launch,
}

/// From now on the menu says why games get no answer. Nothing opens by itself.
pub(super) fn explain(trouble: Trouble) {
    *TROUBLE.lock().unwrap_or_else(PoisonError::into_inner) = Some(trouble);
}

/// Shows the icon and runs the message loop until Quit or the end of the session. A `check` quits
/// at once. A background launch keeps the setup window hidden.
pub(super) fn run(check: bool, background: bool) -> io::Result<()> {
    let class = wide(CLASS);
    // SAFETY: every pointer passed below refers to a live, NUL-terminated buffer or a zeroed
    // structure of the declared size, and the window procedure matches WNDPROC.
    unsafe {
        // Without this Windows reports 96 DPI sizes and stretches a 16-pixel icon at any scale.
        // Before any window exists; if it fails, the icon is only blurrier.
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_SYSTEM_AWARE);
        // Windows asks for this on the thread that calls ShellExecuteW.
        let apartment = COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE;
        CoInitializeEx(ptr::null(), apartment as u32);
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
        if check {
            PostMessageW(window, WM_CLOSE, 0, 0);
        }
        window::start(background);
        let mut message: MSG = mem::zeroed();
        loop {
            match GetMessageW(&mut message, ptr::null_mut(), 0, 0) {
                0 => return Ok(()),
                -1 => return Err(io::Error::last_os_error()),
                // It moves the focus in the setup window, and dispatches the message itself.
                _ if IsDialogMessageW(window::handle(), &message) != 0 => {}
                _ => {
                    TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            }
        }
    }
}

/// Asks the running owner to show itself, for a second launch. Waits briefly while the owner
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
            // An unfinished setup shows its window, and everything else its menu.
            REVEAL => {
                if !unfinished() || !window::show() {
                    show_menu(window, anchor(window), From::Launch);
                }
                0
            }
            LEAVE => {
                static CLOSING: AtomicBool = AtomicBool::new(false);
                leave(activity(), &CLOSING, || {
                    PostMessageW(window, WM_CLOSE, 0, 0) != 0
                })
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
                // Hide the icon before waiting for workers to exit.
                window::end();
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

/// Answers `LEAVE`. The claim refuses new work, and ends if `close` fails. Setup asks until the
/// window is gone, so `closing` keeps the answer.
fn leave(activity: &Activity, closing: &AtomicBool, close: impl FnOnce() -> bool) -> LRESULT {
    if closing.load(Ordering::Relaxed) {
        return LEAVING;
    }
    let maintenance = match activity.maintenance() {
        Ok(maintenance) => maintenance,
        Err(Busy::Game) => return 0,
        Err(Busy::Other) => return BUSY,
    };
    if !close() {
        return BUSY;
    }
    maintenance.commit();
    closing.store(true, Ordering::Relaxed);
    LEAVING
}

/// Opens the compact menu. Escape or a click elsewhere dismisses it.
unsafe fn show_menu(window: HWND, at: POINT, from: From) {
    if MENU_OPEN.swap(true, Ordering::Relaxed) {
        return;
    }
    // SAFETY: called on the window's thread, as `show_menu` is.
    unsafe { track_menu(window, at, from) };
    MENU_OPEN.store(false, Ordering::Relaxed);
}

/// The rows: the name and state, what is wrong and what to do about it, the `activity` of all apps,
/// the window with the connected app beside it, the switches, the reports folder, the license
/// texts, then Quit. A connected app in the shared folder that asks for voice has a switch too.
/// While the setup is unfinished, the window is called after it.
/// While games get no answer, `trouble` hides `state` and `voice_off`, but never `activity`.
/// `setup` shows without `trouble` and `state`. A download in `activity` can be controlled there.
unsafe fn fill(
    menu: HMENU,
    trouble: Option<Trouble>,
    setup: Option<Setup>,
    state: Option<&State>,
    voice_off: Option<VoiceOff>,
    startup: Startup,
    activity: &[Row],
) {
    // SAFETY: each text is NUL-terminated, and Windows copies it.
    unsafe {
        // The state goes in the column right of the tab, where other menus show shortcut keys.
        let name = match (trouble, state, setup) {
            (Some(_), ..) => format!("BouBou\t{ATTENTION}"),
            (None, Some(State::Preparing), _) => "BouBou\tPreparing".into(),
            (None, Some(State::Connected(..)), _) => "BouBou\tReady".into(),
            (None, None, Some(setup)) => format!("BouBou\t{}", view::name(setup)),
            (None, None, None) => "BouBou".into(),
        };
        let say = |lines: &[&str]| {
            for line in lines {
                // Nothing to choose. Windows 11 draws it gray, as any row that is off.
                AppendMenuW(menu, MF_STRING | MF_DISABLED, 0, wide(line).as_ptr());
            }
        };
        say(&[&name]);
        if let Some(trouble) = trouble {
            let (cause, advice) = view::guidance(trouble);
            say(&[cause, advice]);
            if let Some(retry) = view::retry(trouble) {
                AppendMenuW(menu, MF_STRING, TRY_AGAIN, wide(retry).as_ptr());
            }
        } else {
            if let (None, Some(setup)) = (state, setup) {
                if let Some(line) = view::line(setup) {
                    say(&[&line]);
                }
                if let Some((action, label)) = view::action(setup) {
                    let id = match action {
                        SetupAction::Pause => PAUSE,
                        SetupAction::Resume => RESUME,
                        SetupAction::TryAgain => TRY_AGAIN,
                    };
                    AppendMenuW(menu, MF_STRING, id, wide(label).as_ptr());
                }
            }
            if let Some(State::Connected(_, _, false)) = state {
                say(&view::SILENT);
            }
            if let Some(voice_off) = voice_off {
                say(&view::voice_guidance(voice_off));
                if view::opens_settings(voice_off) {
                    let open = wide("Open Microphone settings");
                    AppendMenuW(menu, MF_STRING, MICROPHONE_SETTINGS, open.as_ptr());
                }
            }
        }
        for (index, row) in activity.iter().enumerate() {
            // A single & would underline the next character of an app's name.
            let text = row.text.replace('&', "&&");
            let Some(control) = row.control else {
                say(&[&text]);
                continue;
            };
            let verb = match control.action {
                Command::Approve => "Approve…",
                Command::Pause => "Pause",
                Command::Resume => "Resume",
                Command::Cancel => "Cancel…",
            };
            let id = CONTROLS + 2 * index;
            let label = wide(&format!("{text}\t{verb}"));
            AppendMenuW(menu, MF_STRING, id, label.as_ptr());
            AppendMenuW(menu, MF_STRING, id + 1, wide("Cancel Download…").as_ptr());
        }
        AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
        let show = match (trouble, state) {
            _ if is_unfinished(setup) => "Show setup".into(),
            (None, Some(State::Connected(Some(app), ..))) if activity.is_empty() => {
                format!("Show status\t{}", view::shorten(app, LONGEST))
            }
            _ => "Show status".into(),
        };
        AppendMenuW(menu, MF_STRING, SHOW, wide(&show).as_ptr());
        let checked = if startup == Startup::On {
            MF_CHECKED
        } else {
            0
        };
        AppendMenuW(
            menu,
            MF_STRING | checked,
            START_WITH_WINDOWS,
            wide("Start with Windows").as_ptr(),
        );
        if let (None, Some(State::Connected(_, Some(voice), _))) = (trouble, state) {
            let checked = if voice.on { MF_CHECKED } else { 0 };
            let grayed = if voice.fixed { MF_GRAYED } else { 0 };
            let label = wide(&view::switch_label(voice));
            AppendMenuW(menu, MF_STRING | checked | grayed, VOICE, label.as_ptr());
        }
        AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
        let reports = wide("Open reports folder");
        AppendMenuW(menu, MF_STRING, OPEN_REPORTS, reports.as_ptr());
        AppendMenuW(menu, MF_STRING, LICENSES, wide("Licenses").as_ptr());
        AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
        AppendMenuW(menu, MF_STRING, QUIT, wide("Quit BouBou").as_ptr());
    }
}

unsafe fn track_menu(window: HWND, at: POINT, from: From) {
    // SAFETY: the menu is created, shown and destroyed here, on the window's thread.
    unsafe {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return;
        }
        let trouble = *TROUBLE.lock().unwrap_or_else(PoisonError::into_inner);
        let snapshot = activity().snapshot();
        // A choice acts on the row shown here, whatever changed while the menu was open.
        let downloads = crate::activity::rows(&snapshot);
        let mut setup = *SETUP.lock().unwrap_or_else(PoisonError::into_inner);
        if matches!(
            setup,
            Some(Setup::Standby | Setup::Checking | Setup::Downloading { .. })
        ) && snapshot.listener == boubou_runtime::activity::Listener::Listening
        {
            setup = Some(Setup::Ready);
        }
        let mut state = STATE.lock().unwrap_or_else(PoisonError::into_inner).clone();
        // One dialog at a time.
        if let Some(State::Connected(_, Some(voice), _)) = &mut state {
            voice.fixed |= !voice.on && voice::choosing();
        }
        let voice_off = *VOICE_OFF.lock().unwrap_or_else(PoisonError::into_inner);
        // Read each time, so a change in Windows Startup apps shows at once.
        let keys = Keys::user();
        let startup = startup::state(&keys).unwrap_or(Startup::Off);
        fill(
            menu,
            trouble,
            setup,
            state.as_ref(),
            voice_off,
            startup,
            &downloads,
        );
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
        match chosen {
            TRY_AGAIN => act(SetupAction::TryAgain),
            PAUSE => act(SetupAction::Pause),
            RESUME => act(SetupAction::Resume),
            _ => {}
        }
        match chosen {
            QUIT => {
                PostMessageW(window, WM_CLOSE, 0, 0);
            }
            // The window comes to the front.
            SHOW if window::show() => {}
            // Settings comes to the front. If it can't open, this ends like Escape.
            START_WITH_WINDOWS if toggle_startup(window, &keys, startup) => {}
            MICROPHONE_SETTINGS if open_settings(window, "ms-settings:privacy-microphone") => {}
            // The folder comes to the front, or a message that says why not.
            OPEN_REPORTS => open_reports(window),
            LICENSES => open_licenses(window),
            // The dialog comes to the front, and gives the focus back when it closes.
            VOICE if change_voice(window, state, from, previous) => {}
            // As with a message, the question comes to the front.
            _ if control(&downloads, chosen) => {}
            // A click elsewhere already moved the foreground where the person wanted it. After
            // Escape, Try again or a switch, BouBou still has it.
            _ if GetForegroundWindow() != window => {}
            _ => give_focus_back(window, from, previous),
        }
    }
}

/// Applies the choice of a download, or asks first. `false` if no question opens. Runtime ignores a
/// choice that came too late.
fn control(rows: &[Row], chosen: usize) -> bool {
    let Some((row, Control { token, action })) = target(rows, chosen) else {
        return false;
    };
    let question = match action {
        Command::Approve => "Download the missing files?",
        Command::Cancel => "Cancel this download?",
        Command::Pause | Command::Resume => {
            activity().control(token, action);
            return false;
        }
    };
    let text = format!("{}\n\n{question}", row.text);
    // On a thread of its own, so the menu and Quit still work.
    thread::Builder::new()
        .name("download".into())
        .spawn(move || {
            if let Some(action) = answered(action, message(&text, MB_YESNO | MB_ICONQUESTION)) {
                activity().control(token, action);
            }
        })
        .is_ok()
}

/// The row that a choice in the menu belongs to, and what it asks for.
fn target(rows: &[Row], chosen: usize) -> Option<(&Row, Control)> {
    let choice = chosen.checked_sub(CONTROLS)?;
    let row = rows.get(choice / 2)?;
    let mut control = row.control?;
    if choice % 2 == 1 {
        control.action = Command::Cancel;
    }
    Some((row, control))
}

/// What the answer to a question about `action` does. Declining a download ends its request.
fn answered(action: Command, answer: i32) -> Option<Command> {
    match (action, answer) {
        (_, IDYES) => Some(action),
        (Command::Approve, IDNO) => Some(Command::Cancel),
        _ => None,
    }
}

/// What the person chose in the menu or in the setup window.
pub(super) fn act(action: SetupAction) {
    if action == SetupAction::TryAgain {
        *TROUBLE.lock().unwrap_or_else(PoisonError::into_inner) = None;
        send(Action::Start);
        return;
    }
    let pause = action.pauses(*SETUP.lock().unwrap_or_else(PoisonError::into_inner));
    send(if pause { Action::Pause } else { Action::Start });
    // If Windows does not keep the choice, it still holds until BouBou ends.
    let _ = pause::store(&Keys::user(), pause);
}

/// To the window a second launch came from, or to the icon.
pub(super) unsafe fn give_focus_back(window: HWND, from: From, previous: HWND) {
    // SAFETY: a window that is gone only makes the calls fail.
    unsafe {
        match from {
            From::Launch if !previous.is_null() && previous != window => {
                SetForegroundWindow(previous);
            }
            From::Icon | From::Launch => notify(window, NIM_SETFOCUS, |_| {}),
        }
    }
}

/// Withdraws the approval of the app whose row was chosen, or asks for its program. `false` if no
/// dialog opens. The game link then closes the microphone and tells the app and the menu.
fn change_voice(window: HWND, state: Option<State>, from: From, previous: HWND) -> bool {
    let (Some(State::Connected(_, Some(Switch { app_id, on, .. }), _)), Some(approvals)) =
        (state, APPROVALS.get())
    else {
        return false;
    };
    if on {
        approvals.withdraw(&app_id);
        // If Windows does not remove the stored one, this still holds until BouBou ends.
        let _ = voice::store(&Keys::user(), &app_id, None);
        return false;
    }
    let (window, previous) = (window as usize, previous as usize);
    voice::ask(app_id, approvals, move || {
        // SAFETY: the handles were valid, and a window that is gone only makes the calls fail.
        unsafe { give_focus_back(window as HWND, from, previous as HWND) }
    })
}

/// The menu shows the result the next time it opens. Windows settings keep a choice made there,
/// so BouBou opens them instead. `true` if they come to the front.
pub(super) fn toggle_startup(window: HWND, keys: &Keys, current: Startup) -> bool {
    let _ = match current {
        Startup::On => startup::turn_off(keys),
        Startup::Off => startup::command().and_then(|command| startup::turn_on(keys, &command)),
        Startup::Disabled => return open_settings(window, "ms-settings:startupapps"),
    };
    false
}

/// Opens the folder that reports are saved in, or says why it can't.
fn open_reports(window: HWND) {
    let why = match reports_folder() {
        Ok(folder) if open(window, folder.as_os_str()) => return,
        Ok(_) => NOT_SHOWN.into(),
        Err(error) => error.to_string(),
    };
    warn(format!(
        "BouBou could not open %LOCALAPPDATA%\\BouBou\\reports.\n\n{why}"
    ));
}

/// Opens the license texts beside the app.
fn open_licenses(window: HWND) {
    let why = match std::env::current_exe().map(|exe| exe.with_file_name("licenses")) {
        Ok(folder) if !folder.is_dir() => format!("{} is missing.", folder.display()),
        Ok(folder) if open(window, folder.as_os_str()) => return,
        Ok(_) => NOT_SHOWN.into(),
        Err(error) => error.to_string(),
    };
    warn(format!("BouBou could not open its licenses.\n\n{why}"));
}

const NOT_SHOWN: &str = "Windows could not show the folder.";

/// Shows a message on a thread of its own, so the menu and Quit still work.
fn warn(text: String) {
    let _ = thread::Builder::new()
        .name("message".into())
        .spawn(move || message(&text, MB_OK | MB_ICONWARNING));
}

/// Shows a message in front and waits for the answer.
fn message(text: &str, style: MESSAGEBOX_STYLE) -> i32 {
    let (text, title) = (wide(text), wide("BouBou"));
    let style = style | MB_SETFOREGROUND;
    // SAFETY: both texts are NUL-terminated and outlive the call.
    unsafe { MessageBoxW(ptr::null_mut(), text.as_ptr(), title.as_ptr(), style) }
}

/// Opens this page of Windows Settings. `false` if Windows could not.
fn open_settings(window: HWND, page: &str) -> bool {
    open(window, page.as_ref())
}

/// Opens a folder or a page of Windows Settings. `false` if Windows could not.
fn open(window: HWND, target: &OsStr) -> bool {
    let target: Vec<_> = target.encode_wide().chain([0]).collect();
    // SAFETY: the target is NUL-terminated and outlives the call.
    let result = unsafe {
        ShellExecuteW(
            window,
            ptr::null(),
            target.as_ptr(),
            ptr::null(),
            ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    // Not a handle: a number above 32 means that it worked.
    result as isize > 32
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
    use boubou_runtime::activity::Source;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetMenuItemCount, GetMenuItemID, GetMenuState, GetMenuStringW, MF_BYCOMMAND, MF_BYPOSITION,
    };

    /// The rows of a real menu, each with its text and what choosing it returns. That is 0 for a
    /// row that nobody can choose.
    fn rows(
        trouble: Option<Trouble>,
        state: Option<&State>,
        voice_off: Option<VoiceOff>,
    ) -> Vec<(String, usize)> {
        rows_of(trouble, None, state, voice_off, &[])
    }

    fn rows_of(
        trouble: Option<Trouble>,
        setup: Option<Setup>,
        state: Option<&State>,
        voice_off: Option<VoiceOff>,
        activity: &[Row],
    ) -> Vec<(String, usize)> {
        // SAFETY: the menu is created, read and destroyed here, and the buffer has that length.
        unsafe {
            let menu = CreatePopupMenu();
            assert!(!menu.is_null());
            fill(
                menu,
                trouble,
                setup,
                state,
                voice_off,
                Startup::Off,
                activity,
            );
            let row = |at: i32| {
                let mut text = [0; 128];
                let length = GetMenuStringW(menu, at as u32, text.as_mut_ptr(), 128, MF_BYPOSITION);
                let text = String::from_utf16_lossy(&text[..length as usize]);
                let state = GetMenuState(menu, at as u32, MF_BYPOSITION);
                let fixed = state & (MF_DISABLED | MF_GRAYED | MF_SEPARATOR) != 0;
                let id = if fixed { 0 } else { GetMenuItemID(menu, at) };
                (text, id as usize)
            };
            let rows = (0..GetMenuItemCount(menu)).map(row).collect();
            DestroyMenu(menu);
            rows
        }
    }

    fn row(text: &str, id: usize) -> (String, usize) {
        (text.to_owned(), id)
    }

    #[test]
    fn session_recovery_is_shared_by_the_menu_and_setup_window() {
        let _ui = TEST_UI.lock().unwrap();
        let problem = || *TROUBLE.lock().unwrap();
        let setup = || *SETUP.lock().unwrap();
        let space = boubou_runtime::assets::NoSpace::fixture(1_000_001);
        for (status, expected) in [
            (Status::DiskSpace(Some(space)), Trouble::DiskSpace),
            (Status::DiskSpace(None), Trouble::DiskSpace),
            (Status::ModelFailed, Trouble::Model),
            (Status::Interrupted, Trouble::Interrupted),
        ] {
            show(status);
            assert_eq!(problem(), Some(expected));
            let (cause, advice) = view::guidance(expected);
            let rows = rows_of(problem(), setup(), None, None, &[]);
            assert_eq!(
                &rows[1..4],
                &[row(cause, 0), row(advice, 0), row("Try again", TRY_AGAIN)]
            );
            let page = view::Page::new(problem(), setup(), None);
            assert_eq!(page.detail, format!("{cause}\n{advice}"));
            assert_eq!(page.action, Some((SetupAction::TryAgain, "Try again")));

            // A newly selected session can recover even without a click.
            show(Status::Checking);
            assert_eq!(problem(), None);
            assert_eq!(setup(), Some(Setup::Checking));
            show(Status::WaitingForMemory);
            assert_eq!(problem(), None);
            assert_eq!(setup(), Some(Setup::WaitingForMemory));
            show(Status::Ready);
            assert_eq!(setup(), Some(Setup::Ready));
        }
        show(Status::DiskSpace(None));
        act(SetupAction::TryAgain);
        assert_eq!(problem(), None);
        show(Status::Interrupted);
        show(Status::Connected("Game".into()));
        assert_eq!(problem(), None);

        for cause in [Trouble::Options, Trouble::VoiceProgram, Trouble::Failed] {
            explain(cause);
            show(Status::Checking);
            assert_eq!(problem(), Some(cause));
        }
        *TROUBLE.lock().unwrap() = None;
        *SETUP.lock().unwrap() = None;
    }

    #[test]
    fn setup_waits_for_work_and_new_work_is_refused_once_the_desktop_leaves() {
        let (activity, closing) = (Activity::default(), AtomicBool::new(false));
        let stays = || -> bool { panic!("the window must not be asked to close") };
        for (source, answer) in [
            (Source::Game, 0),
            (Source::Http, BUSY),
            (Source::Realtime, BUSY),
        ] {
            let _work = activity.admit(source, None).unwrap();
            assert_eq!(leave(&activity, &closing, stays), answer);
        }
        // The window could not be asked to close, so BouBou goes on.
        assert_eq!(leave(&activity, &closing, || false), BUSY);
        assert!(activity.admit(Source::Http, None).is_some());

        let close = || {
            assert!(activity.admit(Source::Http, None).is_none());
            true
        };
        assert_eq!(leave(&activity, &closing, close), LEAVING);
        assert!(activity.admit(Source::Game, None).is_none());
        // Setup asks again while the window closes.
        assert_eq!(leave(&activity, &closing, stays), LEAVING);
    }

    #[test]
    fn a_game_trouble_never_hides_the_activity_of_other_apps() {
        let activity = [Row {
            text: "Read & Write\tActive".into(),
            control: None,
        }];
        // Below the name, and with a trouble also below its cause, advice and Try again.
        for (trouble, at) in [(None, 1), (Some(Trouble::Failed), 4)] {
            let mut expected = rows(trouble, None, None);
            expected.insert(at, row("Read && Write\tActive", 0));
            assert_eq!(rows_of(trouble, None, None, None, &activity), expected);
        }
    }

    #[test]
    fn a_choice_controls_only_the_download_of_its_row() {
        let download = |token, action| Row {
            text: "Read & Write".into(),
            control: Some(Control { token, action }),
        };
        let idle = Row {
            text: "Read & Write".into(),
            control: None,
        };
        // The same name everywhere: only the token tells the requests apart.
        let activity = [
            download(31, Command::Approve),
            idle,
            download(12, Command::Pause),
            download(23, Command::Resume),
        ];
        let shown = rows_of(None, None, None, None, &activity);
        let mut chosen = Vec::new();
        for (text, id) in &shown[1..8] {
            let control = target(&activity, *id).map(|(_, control)| control);
            chosen.push((text.as_str(), control));
        }
        let to = |token, action| Some(Control { token, action });
        assert_eq!(
            chosen,
            [
                ("Read && Write\tApprove…", to(31, Command::Approve)),
                ("Cancel Download…", to(31, Command::Cancel)),
                ("Read && Write", None),
                ("Read && Write\tPause", to(12, Command::Pause)),
                ("Cancel Download…", to(12, Command::Cancel)),
                ("Read && Write\tResume", to(23, Command::Resume)),
                ("Cancel Download…", to(23, Command::Cancel)),
            ]
        );
        for id in [0, QUIT, LICENSES, CONTROLS + 2, CONTROLS + 8] {
            assert!(target(&activity, id).is_none(), "{id}");
        }

        let (approve, cancel) = (Command::Approve, Command::Cancel);
        assert_eq!(answered(approve, IDYES), Some(approve));
        assert_eq!(answered(approve, IDNO), Some(cancel));
        assert_eq!(answered(cancel, IDYES), Some(cancel));
        assert_eq!(answered(cancel, IDNO), None);
        // Windows could not ask.
        assert_eq!(answered(approve, 0), None);
    }

    #[test]
    fn the_menu_says_why_voice_is_off_unless_games_get_no_answer_at_all() {
        let quiet = rows(None, None, None);
        assert_eq!(
            quiet,
            [
                row("BouBou", 0),
                row("", 0),
                row("Show status", SHOW),
                row("Start with Windows", START_WITH_WINDOWS),
                row("", 0),
                row("Open reports folder", OPEN_REPORTS),
                row("Licenses", LICENSES),
                row("", 0),
                row("Quit BouBou", QUIT),
            ]
        );
        for voice_off in [
            VoiceOff::Denied,
            VoiceOff::Missing,
            VoiceOff::Format,
            VoiceOff::Unopened,
            VoiceOff::Stopped,
            VoiceOff::Failed,
        ] {
            let mut said = view::voice_guidance(voice_off)
                .map(|line| row(line, 0))
                .to_vec();
            if voice_off == VoiceOff::Denied {
                said.push(row("Open Microphone settings", MICROPHONE_SETTINGS));
            }
            let mut expected = quiet.clone();
            expected.splice(1..1, said);
            assert_eq!(rows(None, None, Some(voice_off)), expected);

            let trouble = Some(Trouble::Model);
            assert_eq!(
                rows(trouble, None, Some(voice_off)),
                rows(trouble, None, None)
            );
        }
        // Or it would also clear a trouble that came while the menu was open.
        assert_ne!(MICROPHONE_SETTINGS, TRY_AGAIN);
    }

    #[test]
    fn the_menu_says_how_far_a_game_is_unless_games_get_no_answer_at_all() {
        let trouble = Some(Trouble::Model);
        let voice_off = Some(VoiceOff::Missing);
        let voice = view::voice_guidance(VoiceOff::Missing).map(|line| row(line, 0));
        let connected = |app: Option<&str>| State::Connected(app.map(Into::into), None, true);
        let (full, long) = ("x".repeat(24), "x".repeat(64));
        let short = format!("Show status\t{}…", "x".repeat(23));
        for (state, name, below, show) in [
            (State::Preparing, "Preparing", vec![], "Show status"),
            (connected(None), "Ready", vec![], "Show status"),
            (
                connected(Some("Project Zomboid")),
                "Ready",
                vec![],
                "Show status\tProject Zomboid",
            ),
            (
                connected(Some(&full)),
                "Ready",
                vec![],
                &*format!("Show status\t{full}"),
            ),
            (connected(Some(&long)), "Ready", vec![], &*short),
            (
                State::Connected(None, None, false),
                "Ready",
                view::SILENT.map(|line| row(line, 0)).to_vec(),
                "Show status",
            ),
        ] {
            let mut expected = rows(None, None, None);
            expected[0] = row(&format!("BouBou\t{name}"), 0);
            // Nothing else moves when an app connects.
            expected[2] = row(show, SHOW);
            let after = 1 + below.len();
            expected.splice(1..1, below);
            assert_eq!(rows(None, Some(&state), None), expected);
            expected.splice(after..after, voice.clone());
            assert_eq!(rows(None, Some(&state), voice_off), expected);

            assert_eq!(
                rows(trouble, Some(&state), voice_off),
                rows(trouble, None, None)
            );
        }
    }

    #[test]
    fn the_menu_says_how_far_the_setup_is_until_a_game_or_a_trouble_comes() {
        let total = 4_300_000_000;
        let done = 1_200_000_000;
        for (setup, said) in [
            (Setup::Checking, vec![row("BouBou\tChecking", 0)]),
            (Setup::Standby, vec![row("BouBou\tStandby", 0)]),
            (
                Setup::MissingFiles,
                vec![
                    row("BouBou\tReady", 0),
                    row("Retry game download", TRY_AGAIN),
                ],
            ),
            (
                Setup::Downloading { done, total },
                vec![
                    row("BouBou\tPreparing", 0),
                    row("Downloading: 1.2 of 4.3 GB", 0),
                ],
            ),
            (
                Setup::WaitingForMemory,
                vec![row("BouBou\tWaiting for memory", 0), row("Pause", PAUSE)],
            ),
            (
                Setup::Paused,
                vec![
                    row("BouBou\tPaused", 0),
                    row("Your progress is saved.", 0),
                    row("Resume", RESUME),
                ],
            ),
            (Setup::Ready, vec![row("BouBou\tReady", 0)]),
        ] {
            let show = if matches!(setup, Setup::Standby | Setup::Ready) {
                "Show status"
            } else {
                "Show setup"
            };
            let mut expected = rows(None, None, None);
            expected[2] = row(show, SHOW);
            expected.splice(..1, said);
            assert_eq!(rows_of(None, Some(setup), None, None, &[]), expected);
            // The window stays in reach when the setup fails.
            let trouble = Some(Trouble::Model);
            let mut expected = rows(trouble, None, None);
            expected[5] = row(show, SHOW);
            assert_eq!(rows_of(trouble, Some(setup), None, None, &[]), expected);
            // A game comes only after the setup.
            let state = Some(&State::Preparing);
            assert_eq!(
                rows_of(None, Some(Setup::Ready), state, None, &[]),
                rows(None, state, None)
            );
        }
    }

    #[test]
    fn a_connected_app_can_have_a_switch_for_its_voice() {
        for (on, fixed) in [(false, false), (true, false), (true, true), (false, true)] {
            let switch = Switch {
                app_id: "com.example.reader".into(),
                on,
                fixed,
            };
            let name = Some("com.example.reader".to_owned());
            let state = State::Connected(name.clone(), Some(switch.clone()), true);
            let said = rows(None, Some(&state), None);
            let mut expected = rows(None, Some(&State::Connected(name, None, true)), None);
            let at = expected.len() - 5;
            assert_eq!(expected[at - 1].1, START_WITH_WINDOWS);
            expected.insert(
                at,
                row(&view::switch_label(&switch), if fixed { 0 } else { VOICE }),
            );
            assert_eq!(said, expected);
            // SAFETY: the menu is created, read and destroyed here.
            unsafe {
                let menu = CreatePopupMenu();
                assert!(!menu.is_null());
                fill(menu, None, None, Some(&state), None, Startup::Off, &[]);
                let state = GetMenuState(menu, at as u32, MF_BYPOSITION);
                assert_eq!(state & MF_CHECKED != 0, on);
                DestroyMenu(menu);
            }
            let trouble = Some(Trouble::Model);
            assert_eq!(rows(trouble, Some(&state), None), rows(trouble, None, None));
        }
    }

    #[test]
    fn startup_check_matches_windows() {
        for startup in [Startup::Off, Startup::On, Startup::Disabled] {
            // SAFETY: the menu is created, read and destroyed here.
            unsafe {
                let menu = CreatePopupMenu();
                assert!(!menu.is_null());
                fill(menu, None, None, None, None, startup, &[]);
                let state = GetMenuState(menu, START_WITH_WINDOWS as u32, MF_BYCOMMAND);
                assert_eq!(state & MF_CHECKED != 0, startup == Startup::On);
                DestroyMenu(menu);
            }
        }
    }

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
