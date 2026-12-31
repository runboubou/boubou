//! One icon in the notification area and its menu. A hidden top-level window owns both. It is
//! not a message-only window, so it still hears Explorer announce a new taskbar.

use super::{
    icon,
    owner::{BUSY, CLASS, LEAVE, LEAVING, REVEAL},
    pause,
    startup::{self, Keys, Startup},
    view::{self, Action as SetupAction},
    voice, window,
};
use crate::activity::Navigation;
use boubou_desktop::{Action as Choice, Activity, App, DOCS, Kind, Menu, Page, Row};
use boubou_game_link::{
    reports_folder,
    windows::{Action, Approvals, Setup, State, Status, Switch, Trouble, VoiceOff},
};
use boubou_runtime::activity::{Activity as Host, Busy, Snapshot};
use std::{
    cell::Cell,
    ffi::OsStr,
    io, mem,
    os::windows::ffi::OsStrExt,
    ptr,
    sync::{
        Arc, Mutex, OnceLock, PoisonError,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    thread,
};
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    System::{
        Com::{COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx},
        LibraryLoader::GetModuleHandleW,
    },
    UI::{
        HiDpi::{DPI_AWARENESS_CONTEXT_SYSTEM_AWARE, SetProcessDpiAwarenessContext},
        Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO},
        Shell::{
            NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIIF_NOSOUND,
            NIIF_RESPECT_QUIET_TIME, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETFOCUS, NIM_SETVERSION,
            NIN_BALLOONUSERCLICK, NIN_SELECT, NINF_KEY, NOTIFY_ICON_MESSAGE, NOTIFYICON_VERSION_4,
            NOTIFYICONDATAW, NOTIFYICONIDENTIFIER, Shell_NotifyIconGetRect, Shell_NotifyIconW,
            ShellExecuteW,
        },
        WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, FindWindowW,
            GetCursorPos, GetForegroundWindow, GetMessageW, GetSystemMetrics, HICON,
            IDI_APPLICATION, IsDialogMessageW, IsWindow, IsWindowVisible, KillTimer, LoadIconW,
            MB_ICONWARNING, MB_OK, MB_SETFOREGROUND, MSG, MessageBoxW, PostMessageW,
            PostQuitMessage, RegisterClassExW, RegisterWindowMessageW, SM_CXSMICON, SW_SHOWNORMAL,
            SetForegroundWindow, SetTimer, TranslateMessage, WM_APP, WM_CLOSE, WM_CONTEXTMENU,
            WM_DESTROY, WM_ENDSESSION, WM_TIMER, WNDCLASSEXW, WS_OVERLAPPED,
        },
    },
};

/// What assistive technology and the tooltip call the icon.
const NAME: &str = "BouBou menu";
const ICON_ID: u32 = 1;
const ICON_EVENT: u32 = WM_APP + 1;
const OPEN_MENU: u32 = WM_APP + 4;
const DISCOVERY: usize = 1;
/// Enter or Space on the focused icon.
const NIN_KEYSELECT: u32 = NIN_SELECT | NINF_KEY;

/// Explorer broadcasts this after it restarts, when every icon must be added again.
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);
/// A closing or trial window cannot take a manual launch.
static CLOSING: AtomicBool = AtomicBool::new(false);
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
static RETRIES: Mutex<Vec<(u64, String)>> = Mutex::new(Vec::new());

/// The work of the one Runtime, which must end before Setup may replace BouBou.
pub(super) static ACTIVITY: OnceLock<Host> = OnceLock::new();

/// Without a Runtime, as in Setup's check, nothing is at work.
pub(super) fn activity() -> &'static Host {
    ACTIVITY.get_or_init(Host::default)
}

pub(super) fn unfinished() -> bool {
    SETUP
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .is_some_and(|step| !matches!(step, Setup::Standby | Setup::Ready))
}
pub(super) static COMMANDS: OnceLock<std::sync::mpsc::Sender<Action>> = OnceLock::new();

pub(super) fn send(action: Action) {
    if let Some(commands) = COMMANDS.get() {
        let _ = commands.send(action);
    }
}

pub(super) fn show(status: Status) {
    let setup = match status {
        Status::Retries(retries) => {
            *RETRIES.lock().unwrap_or_else(PoisonError::into_inner) = retries;
            return;
        }
        Status::DiskSpace(_) => return explain(Trouble::DiskSpace),
        Status::Interrupted => return explain(Trouble::Interrupted),
        Status::ModelFailed => return explain(Trouble::Model),
        Status::Standby => Setup::Standby,
        Status::Checking | Status::Loading => Setup::Checking,
        Status::Download(done, total) => Setup::Downloading { done, total },
        Status::WaitingForMemory => Setup::WaitingForMemory,
        Status::Paused => Setup::Paused,
        Status::MissingFiles => Setup::MissingFiles,
        Status::Ready | Status::Connected(_) => Setup::Ready,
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
    /// A deliberate launch hands focus back to the window the person was using.
    Launch,
    /// Explicit navigation from setup must show the named retry rows.
    Setup,
}

/// From now on the menu says why games get no answer. Nothing opens by itself.
pub(super) fn explain(trouble: Trouble) {
    *TROUBLE.lock().unwrap_or_else(PoisonError::into_inner) = Some(trouble);
}

fn last_input() -> Option<u32> {
    let mut input = LASTINPUTINFO {
        cbSize: size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    // SAFETY: the structure is initialized with its size and writable.
    (unsafe { GetLastInputInfo(&mut input) } != 0).then_some(input.dwTime)
}

/// Shows the icon and runs the message loop until Quit or the end of the session. A `check` quits
/// at once. A background launch keeps the setup window hidden.
pub(super) fn run(check: bool, background: bool, first: bool) -> io::Result<()> {
    let class = wide(CLASS);
    // SAFETY: every pointer passed below refers to a live, NUL-terminated buffer or a zeroed
    // structure of the declared size, and the window procedure matches WNDPROC.
    unsafe {
        // Without this Windows reports 96 DPI sizes and stretches a 16-pixel icon at any scale.
        // Before any window exists; if it fails, the icon is only blurrier.
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_SYSTEM_AWARE);
        let foreground = GetForegroundWindow();
        let input = last_input();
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
        CLOSING.store(check, Ordering::Relaxed);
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
        // Game Link and the listener are already discovering callers. Keep
        // serving clicks during this one cold-launch grace period.
        if !background && !check && SetTimer(window, DISCOVERY, 200, None) == 0 {
            PostMessageW(window, OPEN_MENU, 0, 0);
        }
        // Without a taskbar yet, the icon appears when Explorer announces one.
        add_icon(window);
        if check {
            PostMessageW(window, WM_CLOSE, 0, 0);
        }
        window::start();
        let mut message: MSG = mem::zeroed();
        loop {
            match GetMessageW(&mut message, ptr::null_mut(), 0, 0) {
                0 => return Ok(()),
                -1 => return Err(io::Error::last_os_error()),
                _ if message.hwnd == window
                    && message.message == WM_TIMER
                    && message.wParam == DISCOVERY =>
                {
                    if KillTimer(window, DISCOVERY) == 0 {
                        continue;
                    }
                    // Start can disappear after launching the process. A newer
                    // interaction with another window takes precedence.
                    if GetForegroundWindow() == foreground
                        || (IsWindowVisible(foreground) == 0
                            && input.is_some()
                            && input == last_input())
                    {
                        show_menu(window, anchor(window), From::Launch);
                    } else if first {
                        notify(window, NIM_MODIFY, |data| {
                            data.uFlags = NIF_INFO;
                            data.dwInfoFlags = NIIF_NOSOUND | NIIF_RESPECT_QUIET_TIME;
                            let message = wide("BouBou is running.");
                            data.szInfo[..message.len()].copy_from_slice(&message);
                        });
                    }
                }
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
                if event == NIN_BALLOONUSERCLICK {
                    show_menu(window, anchor(window), From::Icon);
                } else if matches!(event, WM_CONTEXTMENU | NIN_SELECT | NIN_KEYSELECT) {
                    let at = POINT {
                        x: (wparam & 0xffff) as i16 as i32,
                        y: ((wparam >> 16) & 0xffff) as i16 as i32,
                    };
                    show_menu(window, at, From::Icon);
                }
                0
            }
            REVEAL if !CLOSING.load(Ordering::Relaxed) => {
                // A sent message can overtake a posted close of the previous menu.
                PostMessageW(window, OPEN_MENU, 0, 0) as LRESULT
            }
            OPEN_MENU if !CLOSING.load(Ordering::Relaxed) => {
                let from = if wparam == 0 {
                    From::Launch
                } else {
                    From::Setup
                };
                show_menu(window, anchor(window), from);
                0
            }
            LEAVE => leave(activity(), &CLOSING, || {
                PostMessageW(window, WM_CLOSE, 0, 0) != 0
            }),
            WM_CLOSE => {
                CLOSING.store(true, Ordering::Relaxed);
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
fn leave(activity: &Host, closing: &AtomicBool, close: impl FnOnce() -> bool) -> LRESULT {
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
    unsafe {
        KillTimer(window, DISCOVERY);
        track_menu(window, at, from);
    }
    MENU_OPEN.store(false, Ordering::Relaxed);
}

/// The popup samples the same facts as the setup window. Keep the identity of
/// the switch that was offered when the menu opened, even if a game is replaced.
struct Desktop {
    navigation: Navigation,
    chosen: Option<Choice>,
    voice: Option<Switch>,
}

fn game() -> Option<State> {
    STATE.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

fn switch(state: &Option<State>) -> Option<&Switch> {
    match state {
        Some(State::Connected(_, voice, _)) => voice.as_ref(),
        _ => None,
    }
}

fn snapshot(
    host: Snapshot,
    page: Page,
    trouble: Option<Trouble>,
    setup: Option<Setup>,
    state: Option<&State>,
    voice_off: Option<VoiceOff>,
    startup: Startup,
) -> Menu {
    let preparation = match (trouble, state, setup) {
        (None, None, Some(Setup::Downloading { .. } | Setup::Checking)) => Some(Activity::Checking),
        (None, None, Some(Setup::Paused)) => Some(Activity::Paused),
        (None, None, Some(Setup::WaitingForMemory)) => Some(Activity::WaitingForMemory),
        _ => None,
    };
    let mut menu = crate::activity::menu(host, page, startup == Startup::On, preparation);
    if trouble.is_some() || setup.is_some_and(|step| !matches!(step, Setup::Standby | Setup::Ready))
    {
        menu.settings
            .insert(0, Row::item("Game Setup…", Choice::Setup));
    }
    if let Some(trouble) = trouble {
        let cause = match trouble {
            Trouble::Model => "Setup failed",
            Trouble::DiskSpace => "Not enough disk space",
            Trouble::Interrupted => "Conversation stopped",
            Trouble::Failed => {
                menu.details.push(Row::retry("Game Link stopped", 0));
                return menu;
            }
            Trouble::Options | Trouble::VoiceProgram => {
                let (cause, advice) = view::guidance(trouble);
                for text in [cause, advice] {
                    menu.details.push(Row::new(Kind::Text, text, ""));
                }
                return menu;
            }
        };
        menu.details.push(Row::new(Kind::Text, cause, ""));
        return menu;
    }
    if state.is_none() && setup == Some(Setup::MissingFiles) {
        menu.details
            .push(Row::new(Kind::Text, "Game files needed", ""));
    }
    if let Some(State::Connected(_, voice, sound)) = state {
        if !sound {
            for message in view::SILENT {
                menu.details.push(Row::new(Kind::Text, message, ""));
            }
        }
        if let Some(voice) = voice
            && !voice.fixed
            && (voice.on || !voice::choosing())
        {
            menu.settings.insert(
                0,
                Row::new(Kind::Check(voice.on), &view::switch_label(voice), "").on(Choice::Voice),
            );
        }
    }
    if let Some(why) = voice_off {
        if view::opens_settings(why) {
            menu.details.push(Row::microphone());
        } else {
            for message in view::voice_guidance(why) {
                menu.details.push(Row::new(Kind::Text, message, ""));
            }
        }
    }
    menu
}

impl App for Desktop {
    fn rows(&mut self) -> Vec<Row> {
        let trouble = *TROUBLE.lock().unwrap_or_else(PoisonError::into_inner);
        let setup = *SETUP.lock().unwrap_or_else(PoisonError::into_inner);
        let voice_off = *VOICE_OFF.lock().unwrap_or_else(PoisonError::into_inner);
        let startup = if self.navigation.page == Page::More {
            startup::state(&Keys::user()).unwrap_or(Startup::Off)
        } else {
            Startup::Off
        };
        let state = game();
        let mut menu = snapshot(
            activity().snapshot(),
            self.navigation.page,
            trouble,
            setup,
            state.as_ref(),
            voice_off,
            startup,
        );
        if switch(&state) != self.voice.as_ref() {
            menu.settings
                .retain(|row| row.action != Some(Choice::Voice));
        }
        let retries = RETRIES.lock().unwrap_or_else(PoisonError::into_inner);
        self.navigation.rows(
            menu,
            if trouble == Some(Trouble::Failed) {
                &[]
            } else {
                &retries
            },
        )
    }

    fn activate(&mut self, action: Choice) {
        let Some(action) = crate::activity::current(&self.rows(), action) else {
            return;
        };
        if self.navigation.activate(activity(), action) {
            return;
        }
        match action {
            Choice::PauseGame => act(SetupAction::Pause),
            Choice::ResumeGame => act(SetupAction::Resume),
            Choice::Retry(0) => act(SetupAction::TryAgain),
            Choice::Retry(id) => send(Action::Retry(id)),
            Choice::Login => {
                let keys = Keys::user();
                match startup::state(&keys) {
                    Ok(Startup::Disabled) => self.chosen = Some(action),
                    Ok(current) => {
                        toggle_startup(ptr::null_mut(), &keys, current);
                    }
                    Err(_) => warn("BouBou could not read Windows startup settings.".into()),
                }
            }
            _ => self.chosen = Some(action),
        }
    }

    fn back(&mut self) -> bool {
        self.navigation.back()
    }

    fn closed(&self) -> bool {
        self.chosen.is_some()
    }
}

unsafe fn track_menu(window: HWND, at: POINT, from: From) {
    thread_local! {
        static NAVIGATION: Cell<Navigation> = Cell::default();
    }
    let mut navigation = NAVIGATION.take();
    if matches!(from, From::Setup) {
        navigation.page = Page::Home;
    } else {
        navigation.open(&activity().snapshot());
    }
    let mut menu = Desktop {
        navigation,
        chosen: None,
        voice: switch(&game()).cloned(),
    };
    // SAFETY: the hidden owner continues to receive shell events while the popup is visible.
    unsafe {
        let previous = GetForegroundWindow();
        SetForegroundWindow(window);
        if boubou_desktop::windows::show(&mut menu, at).is_err() {
            warn("BouBou could not show its menu.".into());
        }
        NAVIGATION.set(menu.navigation);
        if IsWindow(window) == 0 {
            return;
        }
        match menu.chosen {
            Some(Choice::Quit) => {
                if PostMessageW(window, WM_CLOSE, 0, 0) != 0 {
                    CLOSING.store(true, Ordering::Relaxed);
                }
            }
            Some(Choice::Setup) => {
                if !window::show() {
                    warn("BouBou could not open Game Setup.".into());
                }
            }
            Some(Choice::Login) => {
                open_settings(window, "ms-settings:startupapps");
            }
            Some(Choice::Microphone) => {
                open_settings(window, "ms-settings:privacy-microphone");
            }
            Some(Choice::Docs) => {
                if !open(window, DOCS.as_ref()) {
                    warn(format!("BouBou could not open {DOCS}"));
                }
            }
            Some(Choice::Reports) => open_reports(window),
            Some(Choice::Licenses) => open_licenses(window),
            Some(Choice::Voice) => {
                let current = game();
                if switch(&current) == menu.voice.as_ref()
                    && change_voice(window, current, from, previous)
                {
                    return;
                }
                give_focus_back(window, from, previous);
            }
            _ if GetForegroundWindow() == window || GetForegroundWindow().is_null() => {
                give_focus_back(window, from, previous)
            }
            _ => {}
        }
    }
}

/// What the person chose in the menu or in the setup window.
pub(super) fn act(action: SetupAction) {
    if action == SetupAction::TryAgain {
        let mut trouble = TROUBLE.lock().unwrap_or_else(PoisonError::into_inner);
        if *trouble == Some(Trouble::Failed) {
            RETRIES
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clear();
            *trouble = None;
        }
        return;
    }
    if action == SetupAction::OpenMenu {
        // SAFETY: the owner handles this message after the button returns.
        unsafe {
            let window = FindWindowW(wide(CLASS).as_ptr(), ptr::null());
            if !window.is_null() {
                PostMessageW(window, OPEN_MENU, 1, 0);
            }
        }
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
            From::Launch | From::Setup if !previous.is_null() && previous != window => {
                SetForegroundWindow(previous);
            }
            From::Icon | From::Launch | From::Setup => notify(window, NIM_SETFOCUS, |_| {}),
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
    let result = match current {
        Startup::On => startup::turn_off(keys),
        Startup::Off => startup::command().and_then(|command| startup::turn_on(keys, &command)),
        Startup::Disabled => return open_settings(window, "ms-settings:startupapps"),
    };
    if result.is_err() {
        warn("BouBou could not change Windows startup settings.".into());
    }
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
        .spawn(move || {
            let text = wide(&text);
            let title = wide("BouBou");
            let style = MB_OK | MB_ICONWARNING | MB_SETFOREGROUND;
            // SAFETY: both texts are NUL-terminated and outlive the call.
            unsafe { MessageBoxW(ptr::null_mut(), text.as_ptr(), title.as_ptr(), style) };
        });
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
    use boubou_runtime::activity::{Listener, Phase, Source};
    #[test]
    fn session_recovery_is_shared_by_the_menu_and_setup_window() {
        let _ui = TEST_UI.lock().unwrap();
        let problem = || *TROUBLE.lock().unwrap();
        let setup = || *SETUP.lock().unwrap();
        let space = boubou_runtime::models::cache::NoSpace::fixture(1_000_001);
        for (status, expected) in [
            (Status::DiskSpace(Some(space)), Trouble::DiskSpace),
            (Status::DiskSpace(None), Trouble::DiskSpace),
            (Status::ModelFailed, Trouble::Model),
            (Status::Interrupted, Trouble::Interrupted),
        ] {
            show(status);
            assert_eq!(problem(), Some(expected));
            let (cause, advice) = view::guidance(expected);
            let rows = snapshot(
                Host::default().snapshot(),
                Page::Home,
                problem(),
                setup(),
                None,
                None,
                Startup::Off,
            )
            .rows();
            assert_eq!(
                rows[2].title,
                match expected {
                    Trouble::DiskSpace => "Not enough disk space",
                    Trouble::Model => "Setup failed",
                    Trouble::Interrupted => "Conversation stopped",
                    _ => unreachable!(),
                }
            );
            assert_eq!(rows[2].action, None);
            let page = view::Page::new(problem(), setup(), None);
            assert_eq!(page.detail, format!("{cause}\n{advice}"));
            assert_eq!(page.action, Some((SetupAction::OpenMenu, "Open menu")));

            // A newly selected session can recover even without a click.
            show(Status::Checking);
            assert_eq!(problem(), None);
            assert_eq!(setup(), Some(Setup::Checking));
            show(Status::WaitingForMemory);
            assert_eq!(problem(), None);
            assert_eq!(setup(), Some(Setup::WaitingForMemory));
            show(Status::Loading);
            assert_eq!(setup(), Some(Setup::Checking));
            show(Status::Ready);
            assert_eq!(setup(), Some(Setup::Ready));
        }
        let mut desktop = Desktop {
            navigation: Navigation::default(),
            chosen: None,
            voice: None,
        };
        show(Status::DiskSpace(None));
        show(Status::Retries(vec![(9, "Radio".into())]));
        assert!(desktop.rows().contains(&Row::retry("Radio", 9)));
        act(SetupAction::TryAgain);
        assert_eq!(problem(), Some(Trouble::DiskSpace));
        show(Status::Connected("Another Game".into()));
        let retry = Choice::Retry(9);
        assert_eq!(
            crate::activity::current(&desktop.rows(), retry),
            Some(retry)
        );
        explain(Trouble::Failed);
        assert_eq!(crate::activity::current(&desktop.rows(), retry), None);
        act(SetupAction::TryAgain);
        assert_eq!(problem(), None);
        assert_eq!(crate::activity::current(&desktop.rows(), retry), None);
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
    fn a_manual_reveal_queues_behind_the_previous_menu_close() {
        use windows_sys::Win32::UI::WindowsAndMessaging::{PM_REMOVE, PeekMessageW};

        let _ui = TEST_UI.lock().unwrap();
        // SAFETY: a null destination posts to this thread. PeekMessage creates its
        // queue before the first post. No window or live tray is involved.
        unsafe {
            let thread = ptr::null_mut();
            let mut message: MSG = mem::zeroed();
            PeekMessageW(&mut message, thread, OPEN_MENU, OPEN_MENU, PM_REMOVE);
            assert_ne!(PostMessageW(thread, WM_CLOSE, 0, 0), 0);
            MENU_OPEN.store(true, Ordering::Relaxed);
            let reply = procedure(thread, REVEAL, 0, 0);
            MENU_OPEN.store(false, Ordering::Relaxed);
            assert_eq!(reply, 1);
            for expected in [WM_CLOSE, OPEN_MENU] {
                assert_ne!(
                    PeekMessageW(&mut message, thread, WM_CLOSE, OPEN_MENU, PM_REMOVE),
                    0
                );
                assert_eq!(message.message, expected);
            }
        }
    }

    #[test]
    fn setup_waits_for_work_and_new_work_is_refused_once_the_desktop_leaves() {
        let (activity, closing) = (Host::default(), AtomicBool::new(false));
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
        let host = Host::default();
        let _reader = host
            .admit(Source::Http, Some("Read & Write".into()))
            .unwrap();
        for trouble in [None, Some(Trouble::Failed)] {
            let menu = snapshot(
                host.snapshot(),
                Page::Home,
                trouble,
                None,
                None,
                None,
                Startup::Off,
            );
            assert_eq!(menu.rows()[2].title, "Read & Write");
        }
    }

    #[test]
    fn recovery_and_sound_guidance_follow_the_connected_app() {
        let _ui = TEST_UI.lock().unwrap();
        let game = State::Connected(Some("Game".into()), None, false);
        let host = Host::default();
        let operation = host.admit(Source::Game, Some("Game".into())).unwrap();
        operation.set_connected(true);
        for why in [
            VoiceOff::Denied,
            VoiceOff::Missing,
            VoiceOff::Format,
            VoiceOff::Unopened,
            VoiceOff::Stopped,
            VoiceOff::Failed,
        ] {
            let menu = |trouble| {
                snapshot(
                    host.snapshot(),
                    Page::Home,
                    trouble,
                    Some(Setup::Checking),
                    Some(&game),
                    Some(why),
                    Startup::Off,
                )
                .rows()
            };
            let rows = menu(None);
            assert_eq!(rows[2].kind, Kind::Connected);
            assert_eq!(rows[2].title, "Game");
            assert_eq!(rows[3].title, view::SILENT[0]);
            assert_eq!(rows[4].title, view::SILENT[1]);
            if why == VoiceOff::Denied {
                assert_eq!(rows[5].title, "Microphone");
                assert_eq!(rows[5].detail, "Settings…");
                assert_eq!(rows[5].action, Some(Choice::Microphone));
            } else {
                assert_eq!(rows[5].title, view::voice_guidance(why)[0]);
                assert_eq!(rows[6].title, view::voice_guidance(why)[1]);
                assert!(!rows.iter().any(|r| r.action == Some(Choice::Microphone)));
            }
            let failed = menu(Some(Trouble::Model));
            assert!(failed.iter().all(
                |row| row.title != view::voice_guidance(why)[0] && row.title != view::SILENT[0]
            ));
        }
    }

    #[test]
    fn the_tray_tracks_setup_and_does_not_offer_unavailable_actions() {
        let host = Host::default();
        host.set_listener(Listener::Listening);
        let show = |setup| {
            snapshot(
                host.snapshot(),
                Page::Home,
                None,
                Some(setup),
                None,
                None,
                Startup::Off,
            )
            .rows()
        };
        let game = host.admit(Source::Game, None).unwrap();
        game.set_phase(Phase::Downloading(3, 10));
        let rows = show(Setup::Downloading { done: 3, total: 10 });
        assert_eq!(
            rows[2].kind,
            Kind::Transfer {
                percent: 30,
                paused: false
            }
        );
        assert!(rows[2].action.is_none());
        game.set_phase(Phase::Waiting);
        assert_eq!(show(Setup::WaitingForMemory)[2].detail, "Waiting");
        game.retire();
        assert_eq!(show(Setup::MissingFiles)[2].action, None);
        assert_eq!(show(Setup::Paused)[2].action, Some(Choice::ResumeGame));
        assert_eq!(show(Setup::Standby)[2].kind, Kind::More);
        assert_eq!(show(Setup::Ready)[2].kind, Kind::More);
        for startup in [Startup::Off, Startup::On, Startup::Disabled] {
            let rows =
                snapshot(host.snapshot(), Page::More, None, None, None, None, startup).rows();
            assert_eq!(rows[1].kind, Kind::Check(startup == Startup::On));
            assert!(rows.iter().all(|row| !matches!(
                row.action,
                Some(Choice::Updates | Choice::Show(Page::Storage | Page::Cancel(_)))
            )));
        }
    }

    #[test]
    fn a_voice_switch_never_moves_to_another_app_in_an_open_menu() {
        let _ui = TEST_UI.lock().unwrap();
        let mut menu = Desktop {
            navigation: Navigation::default(),
            chosen: None,
            voice: None,
        };
        menu.navigation.page = Page::More;
        let connect = |id: &str, on, fixed| {
            let switch = Switch {
                app_id: id.into(),
                on,
                fixed,
            };
            *STATE.lock().unwrap() = Some(State::Connected(None, Some(switch.clone()), true));
            Some(switch)
        };
        for on in [false, true] {
            menu.voice = connect("com.example.reader", on, false);
            assert!(
                menu.rows()
                    .iter()
                    .any(|row| row.kind == Kind::Check(on) && row.action == Some(Choice::Voice))
            );
            connect("com.example.another", on, false);
            menu.activate(Choice::Voice);
            assert_eq!(menu.navigation.page, Page::More);
            assert!(!menu.closed());
            menu.voice = connect("com.example.reader", on, true);
            assert!(
                menu.rows()
                    .iter()
                    .all(|row| row.action != Some(Choice::Voice))
            );
        }
        *STATE.lock().unwrap() = None;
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
