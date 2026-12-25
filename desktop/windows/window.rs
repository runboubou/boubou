//! The one small window that shows how far the setup of the runner is, and later how BouBou is, with
//! standard controls and system colors. The menu and the setup share its words and its state, so it
//! only looks at them now and then. Closing it hides it, and the setup goes on.

use super::{
    icon,
    startup::{self, Keys, Startup, wide},
    tray::{self, CONTROLS, STATE},
};
use boubou_game_link::windows::{Bar, Page};
use std::{
    ffi::c_void,
    mem, ptr,
    sync::{
        Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, AtomicI32, AtomicPtr, Ordering},
    },
};
use windows_sys::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, RECT, SIZE, WPARAM},
        Graphics::Gdi::{
            COLOR_GRAYTEXT, COLOR_WINDOW, COLOR_WINDOWTEXT, CreateFontIndirectW, DeleteObject,
            FW_SEMIBOLD, GetDC, GetSysColor, GetSysColorBrush, GetTextMetricsW, HDC, HFONT,
            ReleaseDC, SelectObject, SetBkColor, SetTextColor, TEXTMETRICW,
        },
        System::{
            LibraryLoader::GetModuleHandleW,
            SystemServices::{SS_EDITCONTROL, SS_ENDELLIPSIS, SS_LEFT, SS_NOPREFIX, SS_RIGHT},
        },
        UI::{
            Controls::{
                BST_CHECKED, BST_UNCHECKED, CheckDlgButton, ICC_PROGRESS_CLASS,
                ICC_STANDARD_CLASSES, INITCOMMONCONTROLSEX, InitCommonControlsEx,
                IsDlgButtonChecked, PBM_SETMARQUEE, PBM_SETPOS, PBS_MARQUEE, PROGRESS_CLASSW,
                WC_BUTTONW, WC_STATICW,
            },
            HiDpi::{
                AdjustWindowRectExForDpi, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
                GetDpiForWindow, SetThreadDpiAwarenessContext, SystemParametersInfoForDpi,
            },
            Input::KeyboardAndMouse::{GetFocus, SetFocus},
            WindowsAndMessaging::{
                BS_CHECKBOX, BS_DEFPUSHBUTTON, BS_PUSHBUTTON, CreateWindowExW, DC_HASDEFID,
                DM_GETDEFID, DefWindowProcW, DestroyWindow, GWL_STYLE, GetDlgCtrlID, GetDlgItem,
                GetSystemMetrics, GetWindowLongPtrW, HMENU, IDC_ARROW, IDCANCEL, IsWindowVisible,
                KillTimer, LoadCursorW, NONCLIENTMETRICSW, RegisterClassExW, SM_CXICON,
                SM_CXSMICON, SPI_GETNONCLIENTMETRICS, SPI_GETWORKAREA, SW_HIDE, SW_SHOWNA,
                SW_SHOWNOACTIVATE, SW_SHOWNORMAL, SWP_NOACTIVATE, SWP_NOZORDER, SendMessageW,
                SetDlgItemTextW, SetForegroundWindow, SetTimer, SetWindowLongPtrW, SetWindowPos,
                ShowWindow, SystemParametersInfoW, WA_INACTIVE, WM_ACTIVATE, WM_APP, WM_CLOSE,
                WM_COMMAND, WM_CTLCOLORBTN, WM_CTLCOLORSTATIC, WM_DPICHANGED, WM_GETDPISCALEDSIZE,
                WM_SETFOCUS, WM_SETFONT, WM_TIMER, WNDCLASSEXW, WS_CAPTION, WS_CHILD, WS_SYSMENU,
                WS_TABSTOP, WS_VISIBLE,
            },
        },
    },
    core::PCWSTR,
};

/// The desktop check finds the window by this class, and its controls by their numbers.
const CLASS: &str = "BouBou.Setup";
const HEADING: i32 = 101;
const DETAIL: i32 = 102;
const AMOUNT: i32 = 103;
const BAR: i32 = 104;
const ACTION: i32 = 105;
const DEVICE: i32 = 106;
const PERCENT: i32 = 107;
const STARTUP: i32 = 108;
/// Escape chooses the control with this number.
const BACKGROUND: i32 = IDCANCEL;

const STYLE: u32 = WS_CAPTION | WS_SYSMENU;
/// Opens the window, and brings it to the front unless `wparam` is 0.
const OPEN: u32 = WM_APP + 1;
/// The timers.
const LOOK: usize = 1;
const CLOSE: usize = 2;
/// In milliseconds.
const LOOK_EVERY: u32 = 200;
/// How long the window stays once nothing is left to prepare.
const CLOSE_AFTER: u32 = 5000;

static WINDOW: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());
/// Whether this launch still opens the window by itself if the setup turns out to be unfinished.
static WAITING: AtomicBool = AtomicBool::new(false);
/// Whether the window opened for a setup. It then tells how that ends, not that an app that waited
/// for it connects at once.
static FOR_SETUP: AtomicBool = AtomicBool::new(false);
static SHOWN: Mutex<Option<Page>> = Mutex::new(None);
/// The height of a line of text, which gives all other sizes.
static LINE: AtomicI32 = AtomicI32::new(0);
/// The button that had the focus before the person went to another window.
static FOCUS: AtomicI32 = AtomicI32::new(BACKGROUND);

/// Makes the window. It opens now or, once it is clear that a runner needs repair, soon, but not in
/// the `background`. If Windows cannot make it, the menu still shows everything.
pub(super) fn start(background: bool) {
    let window = create();
    WINDOW.store(window, Ordering::Release);
    if background || window.is_null() {
        return;
    }
    // SAFETY: the window is alive and belongs to this thread.
    unsafe {
        if CONTROLS.unfinished() {
            SendMessageW(window, OPEN, 1, 0);
        } else {
            WAITING.store(true, Ordering::Relaxed);
            SetTimer(window, LOOK, LOOK_EVERY, None);
        }
    }
}

/// Null if there is none.
pub(super) fn handle() -> HWND {
    WINDOW.load(Ordering::Acquire)
}

/// Brings the window to the front, because the person asked for it. `false` if there is none.
pub(super) fn show() -> bool {
    let window = handle();
    // SAFETY: the window is alive until `end`. The message changes to its DPI awareness.
    !window.is_null() && {
        unsafe { SendMessageW(window, OPEN, 1, 0) };
        true
    }
}

pub(super) fn end() {
    let window = WINDOW.swap(ptr::null_mut(), Ordering::AcqRel);
    if !window.is_null() {
        // SAFETY: only this thread uses the window, and nothing finds it any more.
        unsafe { DestroyWindow(window) };
    }
}

fn shown() -> MutexGuard<'static, Option<Page>> {
    SHOWN.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What the window has to say now.
fn page() -> Page {
    let trouble = *(CONTROLS.trouble.lock()).unwrap_or_else(PoisonError::into_inner);
    let setup = *(CONTROLS.menu.lock()).unwrap_or_else(PoisonError::into_inner);
    let state = STATE.lock().unwrap_or_else(PoisonError::into_inner);
    let state = (state.as_ref()).filter(|_| !FOR_SETUP.load(Ordering::Relaxed));
    let card = (CONTROLS.card.lock()).unwrap_or_else(PoisonError::into_inner);
    Page::new(trouble, setup, state, card.clone())
}

/// The hidden window with its controls, or null.
fn create() -> HWND {
    let (class, title) = (wide(CLASS), wide("BouBou"));
    // SAFETY: every pointer refers to a live, NUL-terminated buffer or a structure of the declared
    // size, and the window procedure matches WNDPROC. The icons stay alive with the process.
    unsafe {
        let controls = INITCOMMONCONTROLSEX {
            dwSize: mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_PROGRESS_CLASS | ICC_STANDARD_CLASSES,
        };
        InitCommonControlsEx(&controls);
        let instance = GetModuleHandleW(ptr::null());
        // Only tests register it twice, which fails.
        RegisterClassExW(&WNDCLASSEXW {
            cbSize: mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(procedure),
            hInstance: instance,
            hIcon: icon::load(GetSystemMetrics(SM_CXICON)),
            hIconSm: icon::load(GetSystemMetrics(SM_CXSMICON)),
            hCursor: LoadCursorW(ptr::null_mut(), IDC_ARROW),
            // Windows expects one more than the color.
            hbrBackground: (COLOR_WINDOW + 1) as usize as _,
            lpszClassName: class.as_ptr(),
            ..mem::zeroed()
        });
        // This window alone follows the scale of its monitor. The menu and the icon do not.
        let before = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let window = CreateWindowExW(
            0,
            class.as_ptr(),
            title.as_ptr(),
            STYLE,
            0,
            0,
            0,
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            instance,
            ptr::null(),
        );
        if !window.is_null() {
            let button = WS_CHILD | WS_TABSTOP;
            let text = WS_CHILD | WS_VISIBLE | SS_NOPREFIX;
            // In reading order. Assistive technology calls the bar what the text before it says.
            for (class, id, style) in [
                (WC_STATICW, DEVICE, text | SS_ENDELLIPSIS),
                (WC_STATICW, HEADING, text | SS_LEFT),
                // It also breaks a long name that has no spaces.
                (WC_STATICW, DETAIL, text | SS_EDITCONTROL),
                (WC_STATICW, AMOUNT, text | SS_LEFT),
                (PROGRESS_CLASSW, BAR, WS_CHILD),
                (WC_STATICW, PERCENT, text | SS_RIGHT),
                (WC_BUTTONW, STARTUP, button | BS_CHECKBOX as u32),
                (WC_BUTTONW, ACTION, button | BS_PUSHBUTTON as u32),
                (
                    WC_BUTTONW,
                    BACKGROUND,
                    button | WS_VISIBLE | BS_DEFPUSHBUTTON as u32,
                ),
            ] {
                add(window, class, id, style);
            }
            SetDlgItemTextW(window, STARTUP, wide("Start with Windows").as_ptr());
            SetDlgItemTextW(window, BACKGROUND, wide(leave(false)).as_ptr());
            let dpi = GetDpiForWindow(window);
            use_fonts(window, dpi);
            center(window, dpi);
            place(window, false);
        }
        SetThreadDpiAwarenessContext(before);
        window
    }
}

unsafe fn add(window: HWND, class: PCWSTR, id: i32, style: u32) {
    // SAFETY: the class name is NUL-terminated and static, and the window is alive.
    unsafe {
        CreateWindowExW(
            0,
            class,
            ptr::null(),
            style,
            0,
            0,
            0,
            0,
            window,
            // For a child, its number.
            id as usize as HMENU,
            GetModuleHandleW(ptr::null()),
            ptr::null(),
        );
    }
}

/// The font of message boxes at this scale, and a larger one for the heading. The caller deletes
/// both.
fn fonts(dpi: u32) -> [HFONT; 2] {
    // SAFETY: the structures are plain data of their declared sizes and outlive the calls.
    unsafe {
        let mut metrics: NONCLIENTMETRICSW = mem::zeroed();
        metrics.cbSize = mem::size_of::<NONCLIENTMETRICSW>() as u32;
        SystemParametersInfoForDpi(
            SPI_GETNONCLIENTMETRICS,
            metrics.cbSize,
            (&raw mut metrics).cast(),
            0,
            dpi,
        );
        let mut font = metrics.lfMessageFont;
        let plain = CreateFontIndirectW(&font);
        font.lfHeight = font.lfHeight * 3 / 2;
        font.lfWeight = FW_SEMIBOLD as i32;
        [plain, CreateFontIndirectW(&font)]
    }
}

unsafe fn use_fonts(window: HWND, dpi: u32) {
    static FONTS: [AtomicPtr<c_void>; 2] = [const { AtomicPtr::new(ptr::null_mut()) }; 2];
    let [plain, large] = fonts(dpi);
    // SAFETY: the window is alive. A font is deleted only after every control has another one.
    unsafe {
        for id in [
            DEVICE, HEADING, DETAIL, AMOUNT, PERCENT, STARTUP, ACTION, BACKGROUND,
        ] {
            let font = if id == HEADING { large } else { plain };
            SendMessageW(GetDlgItem(window, id), WM_SETFONT, font as usize, 1);
        }
        LINE.store(line(window, plain), Ordering::Relaxed);
        for (old, new) in FONTS.iter().zip([plain, large]) {
            let old = old.swap(new, Ordering::Relaxed);
            if !old.is_null() {
                DeleteObject(old);
            }
        }
    }
}

unsafe fn line(window: HWND, font: HFONT) -> i32 {
    // SAFETY: the font is valid, and the device context is released with its own font.
    unsafe {
        let context = GetDC(window);
        let before = SelectObject(context, font);
        let mut metrics: TEXTMETRICW = mem::zeroed();
        GetTextMetricsW(context, &mut metrics);
        SelectObject(context, before);
        ReleaseDC(window, context);
        (metrics.tmHeight + metrics.tmExternalLeading).max(1)
    }
}

/// The size of the content at this height of a line, about 440 pixels wide at the usual one.
fn size(line: i32) -> (i32, i32) {
    (29 * line, 15 * line)
}

/// Where each control is: left, top, width and height. Without the bar, the explanation can take
/// its place. Nothing else ever moves.
fn places(line: i32, bar: bool) -> [(i32, [i32; 4]); 9] {
    let (width, height) = size(line);
    let edge = line * 7 / 4;
    let (inner, button) = (width - 2 * edge, line * 7 / 4);
    let below = height - edge - button;
    let (background, action) = (8 * line, 6 * line);
    let left = width - edge - background;
    [
        (DEVICE, [edge, line * 5 / 4, inner, line]),
        (HEADING, [edge, line * 5 / 2, inner, 2 * line]),
        (
            DETAIL,
            [edge, 5 * line, inner, if bar { line } else { 4 * line }],
        ),
        (BAR, [edge, line * 13 / 2, inner, line / 2]),
        (AMOUNT, [edge, line * 15 / 2, inner / 2, line * 5 / 4]),
        (
            PERCENT,
            [edge + inner / 2, line * 15 / 2, inner / 2, line * 5 / 4],
        ),
        (STARTUP, [edge, line * 19 / 2, inner / 2, line * 5 / 4]),
        (ACTION, [left - line / 2 - action, below, action, button]),
        (BACKGROUND, [left, below, background, button]),
    ]
}

unsafe fn place(window: HWND, bar: bool) {
    for (id, [x, y, width, height]) in places(LINE.load(Ordering::Relaxed), bar) {
        // SAFETY: the window is alive. A missing control only makes the calls fail.
        unsafe { set_place(GetDlgItem(window, id), x, y, width, height) };
    }
}

unsafe fn set_place(window: HWND, x: i32, y: i32, width: i32, height: i32) {
    let flags = SWP_NOZORDER | SWP_NOACTIVATE;
    // SAFETY: a window that is gone only makes the call fail.
    unsafe { SetWindowPos(window, ptr::null_mut(), x, y, width, height, flags) };
}

/// The size of the window around its content.
fn outer(line: i32, dpi: u32) -> (i32, i32) {
    let (right, bottom) = size(line);
    let mut frame = RECT {
        left: 0,
        top: 0,
        right,
        bottom,
    };
    // SAFETY: the rectangle is writable and outlives the call.
    unsafe { AdjustWindowRectExForDpi(&mut frame, STYLE, 0, 0, dpi) };
    (frame.right - frame.left, frame.bottom - frame.top)
}

/// Gives the window the size for its content, in the middle of the main screen.
unsafe fn center(window: HWND, dpi: u32) {
    // SAFETY: the rectangle is writable and outlives the call.
    unsafe {
        let mut screen: RECT = mem::zeroed();
        SystemParametersInfoW(SPI_GETWORKAREA, 0, (&raw mut screen).cast(), 0);
        let (width, height) = outer(LINE.load(Ordering::Relaxed), dpi);
        let x = screen.left + (screen.right - screen.left - width) / 2;
        let y = screen.top + (screen.bottom - screen.top - height) / 2;
        set_place(window, x.max(screen.left), y.max(screen.top), width, height);
    }
}

/// What the button that hides the window says.
fn leave(done: bool) -> &'static str {
    if done { "Close" } else { "Run in background" }
}

/// Changes only what is different, so a screen reader hears no more than that.
unsafe fn update(window: HWND, page: Page) {
    let old = shown().replace(page.clone()).unwrap_or_default();
    if old == page {
        return;
    }
    let label = |page: &Page| page.action.map_or("", |(_, label)| label);
    let percent = |page: &Page| match page.bar {
        Bar::Percent(percent) => format!("{percent}%"),
        _ => String::new(),
    };
    // SAFETY: the window belongs to this thread, and Windows copies each text.
    unsafe {
        for (id, old, new) in [
            (DEVICE, &*old.card, &*page.card),
            (HEADING, old.heading, page.heading),
            (DETAIL, &old.detail, &page.detail),
            (AMOUNT, &old.amount, &page.amount),
            (PERCENT, &percent(&old), &percent(&page)),
            (ACTION, label(&old), label(&page)),
            (BACKGROUND, leave(old.done), leave(page.done)),
        ] {
            if old != new {
                SetDlgItemTextW(window, id, wide(new).as_ptr());
            }
        }
        if old.bar != page.bar {
            show_bar(window, page.bar);
        }
        let bar = |page: &Page| page.bar != Bar::Hidden;
        if bar(&old) != bar(&page) {
            place(window, bar(&page));
        }
        for (id, old, new) in [
            (BAR, bar(&old), bar(&page)),
            (STARTUP, old.startup, page.startup),
            (ACTION, old.action.is_some(), page.action.is_some()),
        ] {
            if old == new {
                continue;
            }
            let control = GetDlgItem(window, id);
            if GetFocus() == control {
                SetFocus(GetDlgItem(window, BACKGROUND));
            }
            ShowWindow(control, if new { SW_SHOWNA } else { SW_HIDE });
        }
        if !page.done {
            KillTimer(window, CLOSE);
        } else if !old.done {
            SetTimer(window, CLOSE, CLOSE_AFTER, None);
        }
    }
}

unsafe fn show_bar(window: HWND, bar: Bar) {
    // SAFETY: the window belongs to this thread, and the messages carry only numbers.
    unsafe {
        let control = GetDlgItem(window, BAR);
        let style = GetWindowLongPtrW(control, GWL_STYLE);
        let (marquee, busy) = (PBS_MARQUEE as isize, bar == Bar::Busy);
        if busy != (style & marquee != 0) {
            // The animation needs the style when it starts and when it stops.
            if !busy {
                SendMessageW(control, PBM_SETMARQUEE, 0, 0);
            }
            SetWindowLongPtrW(control, GWL_STYLE, style ^ marquee);
            if busy {
                SendMessageW(control, PBM_SETMARQUEE, 1, 0);
            }
        }
        if let Bar::Percent(percent) = bar {
            SendMessageW(control, PBM_SETPOS, percent.into(), 0);
        }
    }
}

/// The menu and Windows settings can change this too.
unsafe fn show_startup(window: HWND) {
    let on = startup::state(&Keys::user()).is_ok_and(|startup| startup == Startup::On);
    let state = if on { BST_CHECKED } else { BST_UNCHECKED };
    // SAFETY: the window belongs to this thread.
    unsafe {
        if IsDlgButtonChecked(window, STARTUP) != state {
            CheckDlgButton(window, STARTUP, state);
        }
    }
}

unsafe fn open(window: HWND, front: bool) {
    WAITING.store(false, Ordering::Relaxed);
    FOR_SETUP.store(CONTROLS.unfinished(), Ordering::Relaxed);
    // SAFETY: the window belongs to this thread.
    unsafe {
        update(window, page());
        show_startup(window);
        // Who opens it when nothing is left to prepare also closes it.
        KillTimer(window, CLOSE);
        SetTimer(window, LOOK, LOOK_EVERY, None);
        ShowWindow(
            window,
            if front {
                SW_SHOWNORMAL
            } else {
                SW_SHOWNOACTIVATE
            },
        );
        if front {
            SetForegroundWindow(window);
        }
    }
}

unsafe fn hide(window: HWND) {
    // SAFETY: the window belongs to this thread.
    unsafe {
        KillTimer(window, LOOK);
        KillTimer(window, CLOSE);
        ShowWindow(window, SW_HIDE);
    }
}

unsafe fn look(window: HWND) {
    // SAFETY: the window belongs to this thread.
    unsafe {
        if !WAITING.load(Ordering::Relaxed) {
            update(window, page());
            show_startup(window);
        } else if CONTROLS.unfinished() {
            // The person may be in another window by now.
            open(window, false);
        } else if page().bar == Bar::Hidden {
            // The runner is ready, or the menu says what is wrong.
            WAITING.store(false, Ordering::Relaxed);
            KillTimer(window, LOOK);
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
            OPEN => open(window, wparam != 0),
            WM_TIMER if wparam == LOOK => look(window),
            WM_TIMER if wparam == CLOSE => hide(window),
            // Escape, Run in background and Close do the same as the X.
            WM_CLOSE => hide(window),
            WM_COMMAND if (wparam & 0xffff) as i32 == BACKGROUND => hide(window),
            WM_COMMAND if (wparam & 0xffff) as i32 == ACTION => {
                // What the button said, even if that has just changed.
                let action = shown().as_ref().and_then(|page| page.action);
                if let Some((action, _)) = action {
                    tray::act(action);
                }
            }
            WM_COMMAND if (wparam & 0xffff) as i32 == STARTUP => {
                let keys = Keys::user();
                let startup = startup::state(&keys).unwrap_or(Startup::Off);
                tray::toggle_startup(window, &keys, startup);
                show_startup(window);
            }
            WM_SETFOCUS => {
                let mut button = GetDlgItem(window, FOCUS.load(Ordering::Relaxed));
                if IsWindowVisible(button) == 0 {
                    button = GetDlgItem(window, BACKGROUND);
                }
                SetFocus(button);
            }
            // Enter presses the button with the focus.
            DM_GETDEFID => {
                let focus = GetDlgCtrlID(GetFocus());
                let button = if focus == ACTION { ACTION } else { BACKGROUND };
                return ((DC_HASDEFID << 16) | button as u32) as LRESULT;
            }
            WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
                let context = wparam as HDC;
                let device = GetDlgCtrlID(lparam as HWND) == DEVICE;
                let color = if device {
                    COLOR_GRAYTEXT
                } else {
                    COLOR_WINDOWTEXT
                };
                SetTextColor(context, GetSysColor(color));
                SetBkColor(context, GetSysColor(COLOR_WINDOW));
                return GetSysColorBrush(COLOR_WINDOW) as LRESULT;
            }
            // By itself, Windows would size the window as if fonts grew evenly with the scale.
            WM_GETDPISCALEDSIZE => {
                let dpi = wparam as u32;
                let fonts = fonts(dpi);
                let (cx, cy) = outer(line(window, fonts[0]), dpi);
                for font in fonts {
                    DeleteObject(font);
                }
                *(lparam as *mut SIZE) = SIZE { cx, cy };
                return 1;
            }
            WM_DPICHANGED => {
                let to = *(lparam as *const RECT);
                let (width, height) = (to.right - to.left, to.bottom - to.top);
                set_place(window, to.left, to.top, width, height);
                use_fonts(window, (wparam & 0xffff) as u32);
                let bar = shown().as_ref().is_some_and(|page| page.bar != Bar::Hidden);
                place(window, bar);
            }
            _ => {
                if message == WM_ACTIVATE && (wparam & 0xffff) as u32 == WA_INACTIVE {
                    FOCUS.store(GetDlgCtrlID(GetFocus()), Ordering::Relaxed);
                }
                return DefWindowProcW(window, message, wparam, lparam);
            }
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use boubou_game_link::windows::{Setup, State, Trouble};
    use windows_sys::Win32::{
        Graphics::Gdi::{DT_CALCRECT, DT_EDITCONTROL, DT_NOPREFIX, DT_WORDBREAK, DrawTextW},
        UI::{
            Controls::PBM_GETPOS,
            WindowsAndMessaging::{GetClientRect, GetWindowRect, GetWindowTextW, WM_GETFONT},
        },
    };

    #[test]
    fn the_controls_fit_and_only_the_explanation_changes_its_size() {
        for line in [15, 16, 19, 25, 32, 60] {
            let (width, height) = size(line);
            for bar in [false, true] {
                let mut places = places(line, bar).to_vec();
                if !bar {
                    places.retain(|(id, _)| ![BAR, AMOUNT, PERCENT].contains(id));
                }
                for (id, [x, y, w, h]) in &places {
                    assert!(*x > 0 && *y > 0 && x + w < width && y + h < height, "{id}");
                }
                for pair in places.windows(2) {
                    let ([x, y, w, h], next) = (pair[0].1, pair[1].1);
                    assert!(y + h <= next[1] || x + w <= next[0], "{pair:?}");
                }
            }
            for (with, without) in places(line, true).iter().zip(&places(line, false)) {
                assert!(with == without || with.0 == DETAIL);
            }
        }
    }

    /// The text of a control, or `None` while it is hidden. The window itself stays hidden.
    unsafe fn read(window: HWND, id: i32) -> Option<String> {
        // SAFETY: the window belongs to this thread, and the buffer has that length.
        unsafe {
            let control = GetDlgItem(window, id);
            assert!(!control.is_null(), "{id}");
            let mut text = [0; 512];
            let length = GetWindowTextW(control, text.as_mut_ptr(), 512);
            let visible = GetWindowLongPtrW(control, GWL_STYLE) as u32 & WS_VISIBLE != 0;
            visible.then(|| String::from_utf16_lossy(&text[..length as usize]))
        }
    }

    /// Whether the text fits its control at the font that it really has.
    unsafe fn fits(window: HWND, id: i32, text: &str) -> bool {
        // SAFETY: as above, and the device context gets its own font back.
        unsafe {
            let control = GetDlgItem(window, id);
            let mut place: RECT = mem::zeroed();
            GetWindowRect(control, &mut place);
            let (width, height) = (place.right - place.left, place.bottom - place.top);
            let context = GetDC(control);
            let font = SendMessageW(control, WM_GETFONT, 0, 0) as HFONT;
            let before = SelectObject(context, font);
            let mut needed = RECT {
                left: 0,
                top: 0,
                right: width,
                bottom: 0,
            };
            let flags = DT_CALCRECT | DT_WORDBREAK | DT_NOPREFIX | DT_EDITCONTROL;
            DrawTextW(context, wide(text).as_ptr(), -1, &mut needed, flags);
            SelectObject(context, before);
            ReleaseDC(control, context);
            needed.right <= width && needed.bottom <= height
        }
    }

    unsafe fn shows(window: HWND, page: &Page) {
        // SAFETY: the window belongs to this thread.
        unsafe {
            update(window, page.clone());
            let percent = match page.bar {
                Bar::Percent(percent) => format!("{percent}%"),
                _ => String::new(),
            };
            for (id, text) in [
                (DEVICE, Some(&*page.card)),
                (HEADING, Some(page.heading)),
                (DETAIL, Some(&page.detail)),
                (AMOUNT, Some(&page.amount)),
                (PERCENT, Some(&percent)),
                (STARTUP, page.startup.then_some("Start with Windows")),
                (ACTION, page.action.map(|(_, label)| label)),
                (BACKGROUND, Some(leave(page.done))),
            ] {
                assert_eq!(read(window, id).as_deref(), text, "{page:?}");
                assert!(fits(window, id, text.unwrap_or_default()), "{id} {page:?}");
            }
            assert_eq!(read(window, BAR).is_some(), page.bar != Bar::Hidden);
            if let Bar::Percent(percent) = page.bar {
                let at = SendMessageW(GetDlgItem(window, BAR), PBM_GETPOS, 0, 0);
                assert_eq!(at, isize::from(percent));
            }
        }
    }

    /// One test, because all windows of a process share what they show.
    #[test]
    fn a_real_window_shows_each_page() {
        // On a scaled monitor, Windows would give this thread other sizes than the window has.
        // SAFETY: the call changes only this thread, which ends with the test.
        unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        let window = create();
        assert!(!window.is_null());
        let (done, total) = (999_000_000_000, 1_000_000_000_000);
        let card = "NVIDIA GeForce RTX 5090 Laptop GPU · 24 GB";
        let show = |trouble, setup, state: Option<State>| {
            Page::new(trouble, setup, state.as_ref(), Some(card.into()))
        };
        let mut pages: Vec<_> = [
            Setup::Checking,
            Setup::Standby,
            Setup::Downloading { done, total },
            Setup::Testing,
            Setup::Paused,
            Setup::Ready,
            // A bar that moves by itself also goes back to one with a size.
            Setup::Checking,
            Setup::Downloading { done: 0, total },
        ]
        .map(|setup| show(None, Some(setup), None))
        .into();
        for app in ["Example App", &"m".repeat(64)] {
            let state = State::Connected(Some(app.into()), None, true);
            pages.push(show(None, None, Some(state)));
        }
        for trouble in [
            Trouble::Damaged,
            Trouble::Occupied,
            Trouble::Card,
            Trouble::Memory,
            Trouble::Reply,
            Trouble::Prepare,
        ] {
            pages.push(show(Some(trouble), None, None));
        }
        // SAFETY: the window belongs to this thread and is destroyed below, and the structures
        // outlive the messages.
        unsafe {
            for dpi in [120, 144, 192, 96] {
                // As Windows sends them when the window moves to a monitor with another scale.
                let mut to: RECT = mem::zeroed();
                GetWindowRect(window, &mut to);
                let mut size_there = SIZE { cx: 0, cy: 0 };
                let wanted = (&raw mut size_there) as LPARAM;
                assert_eq!(SendMessageW(window, WM_GETDPISCALEDSIZE, dpi, wanted), 1);
                to.right = to.left + size_there.cx;
                to.bottom = to.top + size_there.cy;
                let both = dpi << 16 | dpi;
                SendMessageW(window, WM_DPICHANGED, both, (&raw const to) as LPARAM);
                let line = LINE.load(Ordering::Relaxed);
                let mut place: RECT = mem::zeroed();
                GetWindowRect(window, &mut place);
                let there = (place.right - place.left, place.bottom - place.top);
                let (width, height) = outer(line, dpi as u32);
                assert!(there.0 >= width && there.1 >= height, "{dpi}: {there:?}");
                // The message alone does not change the frame, which keeps the scale of the real monitor.
                if dpi as u32 == GetDpiForWindow(window) {
                    let mut content: RECT = mem::zeroed();
                    GetClientRect(window, &mut content);
                    let (width, height) = size(line);
                    assert!(content.right >= width && content.bottom >= height, "{dpi}");
                }
                for page in &pages {
                    shows(window, page);
                }
            }
            // It closes by itself after a setup, but not if it was opened later.
            let setup = |setup| *CONTROLS.menu.lock().unwrap() = setup;
            setup(Some(Setup::Testing));
            open(window, false);
            setup(Some(Setup::Ready));
            look(window);
            assert_ne!(KillTimer(window, CLOSE), 0);
            for last in [Setup::Ready, Setup::Testing] {
                setup(Some(last));
                open(window, false);
                hide(window);
                setup(Some(Setup::Ready));
                open(window, false);
                assert_eq!(KillTimer(window, CLOSE), 0);
            }
            setup(None);
            for (message, wparam) in [
                (WM_CLOSE, 0),
                (WM_COMMAND, BACKGROUND as usize),
                (WM_TIMER, CLOSE),
            ] {
                ShowWindow(window, SW_SHOWNOACTIVATE);
                assert_ne!(IsWindowVisible(window), 0);
                SendMessageW(window, message, wparam, 0);
                // It is hidden, but still there.
                assert_eq!(IsWindowVisible(window), 0);
                assert!(!GetDlgItem(window, HEADING).is_null());
            }
            DestroyWindow(window);
        }
    }
}
