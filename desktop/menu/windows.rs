use std::{
    cell::{Cell, RefCell},
    io,
    ptr::{null, null_mut},
};

use windows_sys::{
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        System::LibraryLoader::GetModuleHandleW,
        UI::{Controls::*, HiDpi::*, Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
    },
    core::PCWSTR,
};

use super::{Action, App, Kind, Row};

#[path = "../windows/icon.rs"]
mod icon;
use windows_sys::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW,
};

const TRAY: u32 = WM_APP + 2;

const WIDTH: i32 = 306;
const INSET: i32 = 16;
const REFRESH: u32 = WM_APP + 1;
// Rows that change while the menu is open appear within this many milliseconds.
const TICK: u32 = 200;
const TITLE_ID: usize = 10;
const DETAIL_ID: usize = 11;
const READY_ID: usize = 12;
const FIRST_ID: usize = 100;
const GREEN: COLORREF = 0x003C_8A16;
const HALO: COLORREF = 0x00CD_EBC8;
const RED: COLORREF = 0x001C_2BC4;
const BLUE: COLORREF = 0x00D4_7800;
const STYLE: u32 = WS_POPUP | WS_BORDER | WS_SYSMENU | WS_CLIPCHILDREN;
const WRAP: u32 = DT_WORDBREAK | DT_EDITCONTROL | DT_NOPREFIX;
// Static control styles live in a windows-sys feature this crate does not enable.
const SS_RIGHT: u32 = 0x2;
const SS_ETCHEDHORZ: u32 = 0x10;
const SS_NOPREFIX: u32 = 0x80;
const SS_EDITCONTROL: u32 = 0x2000;

#[derive(Clone, Copy)]
enum Dot {
    Green,
    Active,
    Offline,
}

impl Row {
    fn dot(&self) -> Option<Dot> {
        match self.kind {
            Kind::Header if self.detail == "Ready" => Some(Dot::Green),
            Kind::Header if self.detail == "Offline" => Some(Dot::Offline),
            Kind::Connected => Some(Dot::Green),
            Kind::Active => Some(Dot::Active),
            _ => None,
        }
    }

    fn caption(&self) -> std::borrow::Cow<'_, str> {
        if let Kind::Check(checked) = self.kind
            && !self.detail.is_empty()
        {
            let mark = if checked { "☑" } else { "☐" };
            format!("{mark}  {}", self.title).into()
        } else {
            self.title.as_str().into()
        }
    }

    fn right(&self) -> String {
        let mark = match self.kind {
            Kind::Connected | Kind::Active | Kind::Separator => return String::new(),
            Kind::More => "\u{203A}",
            Kind::Check(true) if self.detail.is_empty() => "✓",
            _ => "",
        };
        format!("{} {mark}", self.detail).trim().to_owned()
    }

    fn accessible_name(&self) -> String {
        let (before, after) = match self.kind {
            Kind::Transfer { paused: true, .. } => ("Resume ", ""),
            Kind::Transfer { .. } => ("Pause ", ""),
            Kind::Check(true) => ("", ", checked"),
            Kind::Check(false) => ("", ", not checked"),
            _ => ("", ""),
        };
        format!("{before}{} {}", self.title, self.detail)
            .trim()
            .replace('&', "&&")
            + after
    }
}

struct State<'a> {
    app: RefCell<&'a mut dyn App>,
    monitor: HMONITOR,
    live: bool,
    lines: RefCell<Vec<Row>>,
    dots: RefCell<Vec<(i32, i32, Dot)>>,
    pending: Cell<Option<Action>>,
    fonts: Cell<[HFONT; 2]>,
    focus: Cell<HWND>,
    scroll: Cell<i32>,
    height: Cell<i32>,
    error: Cell<Option<io::Error>>,
    tray: Cell<bool>,
    taskbar: Cell<u32>,
}

struct Columns {
    right: i32,
    title: i32,
    height: i32,
    right_height: i32,
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16()
        .filter(|unit| *unit != 0)
        .chain([0])
        .collect()
}

fn px(dpi: u32, value: i32) -> i32 {
    value * dpi as i32 / 96
}

fn rect(left: i32, top: i32, width: i32, height: i32) -> RECT {
    RECT {
        left,
        top,
        right: left + width,
        bottom: top + height,
    }
}

fn check(ok: bool) -> io::Result<()> {
    if ok {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn measure(dc: HDC, font: HFONT, text: &str, width: i32) -> (i32, i32) {
    if text.is_empty() {
        return (0, 0);
    }
    let (text, mut area) = (wide(text), rect(0, 0, width, 0));
    // SAFETY: dc and font are live, text is null-terminated and area is writable.
    unsafe {
        let old = SelectObject(dc, font);
        DrawTextW(dc, text.as_ptr(), -1, &mut area, WRAP | DT_CALCRECT);
        SelectObject(dc, old);
    }
    (area.right, area.bottom)
}

fn columns(dc: HDC, fonts: [HFONT; 2], line: &Row, dpi: u32) -> Columns {
    let inner = px(dpi, WIDTH - 2 * INSET);
    let detail = line.right();
    let right = match measure(dc, fonts[0], &detail, inner).0 {
        0 => 0,
        width => (width + px(dpi, 2)).min(inner / 2),
    };
    let gap = if right > 0 { px(dpi, 8) } else { 0 };
    let title = inner - right - gap - if line.dot().is_some() { px(dpi, 16) } else { 0 };
    let font = fonts[usize::from(matches!(line.kind, Kind::Header))];
    Columns {
        right,
        title,
        height: measure(dc, font, &line.caption(), title).1,
        // Cancellation labels can differ only at the end of a long name.
        right_height: measure(dc, fonts[0], &detail, right).1,
    }
}

fn child(
    parent: HWND,
    class: PCWSTR,
    text: &str,
    style: u32,
    id: usize,
    area: RECT,
    font: HFONT,
) -> io::Result<HWND> {
    let (text, width, height) = (wide(text), area.right - area.left, area.bottom - area.top);
    // SAFETY: class and text are null-terminated, and parent and font are live.
    unsafe {
        let window = CreateWindowExW(
            0,
            class,
            text.as_ptr(),
            WS_CHILD | WS_VISIBLE | style,
            area.left,
            area.top,
            width,
            height,
            parent,
            id as HMENU,
            null_mut(),
            null(),
        );
        check(!window.is_null())?;
        SendMessageW(window, WM_SETFONT, font as usize, 1);
        Ok(window)
    }
}

/// Creates the controls at scroll position zero and returns the enabled buttons.
fn layout(hwnd: HWND, state: &State, dc: HDC, dpi: u32) -> io::Result<Vec<(Action, HWND)>> {
    let (lines, fonts) = (state.lines.borrow(), state.fonts.get());
    let (inset, inner) = (px(dpi, INSET), px(dpi, WIDTH - 2 * INSET));
    let end = inset + inner;
    let (mut y, mut dots, mut buttons) = (px(dpi, 6), Vec::new(), Vec::new());
    for (index, line) in lines.iter().enumerate() {
        if matches!(line.kind, Kind::Separator) {
            let area = rect(inset, y + px(dpi, 4), inner, 2);
            child(
                hwnd,
                WC_STATICW,
                "",
                SS_ETCHEDHORZ,
                TITLE_ID,
                area,
                fonts[0],
            )?;
            y += px(dpi, 9);
            continue;
        }
        let cols = columns(dc, fonts, line, dpi);
        let height = px(dpi, 32).max(cols.height.max(cols.right_height) + px(dpi, 12));
        let mut button = |area: RECT| -> io::Result<()> {
            let state = if line.action.is_some() {
                WS_TABSTOP
            } else {
                WS_DISABLED
            };
            let (style, name) = (BS_OWNERDRAW as u32 | state, line.accessible_name());
            let window = child(
                hwnd,
                WC_BUTTONW,
                &name,
                style,
                FIRST_ID + index,
                area,
                fonts[0],
            )?;
            if let Some(action) = line.action {
                buttons.push((action, window));
            }
            Ok(())
        };
        if matches!(
            line.kind,
            Kind::Item | Kind::More | Kind::Check(_) | Kind::Destructive | Kind::Disabled
        ) {
            button(rect(0, y, px(dpi, WIDTH), height))?;
            y += height;
            continue;
        }
        let area = rect(
            inset,
            y + (height - cols.height) / 2,
            cols.title,
            cols.height,
        );
        let font = fonts[usize::from(matches!(line.kind, Kind::Header))];
        child(
            hwnd,
            WC_STATICW,
            &line.title,
            SS_NOPREFIX | SS_EDITCONTROL,
            TITLE_ID,
            area,
            font,
        )?;
        if cols.right > 0 {
            let top = y + (height - cols.right_height) / 2;
            let area = rect(end - cols.right, top, cols.right, cols.right_height);
            let id = if matches!(line.dot(), Some(Dot::Green)) {
                READY_ID
            } else {
                DETAIL_ID
            };
            let style = SS_NOPREFIX | SS_RIGHT | SS_EDITCONTROL;
            child(hwnd, WC_STATICW, &line.detail, style, id, area, fonts[0])?;
        }
        if let Some(dot) = line.dot() {
            let x = end - cols.right - px(dpi, if cols.right > 0 { 10 } else { 6 });
            dots.push((x, y + height / 2, dot));
        }
        y += height;
        if let Kind::Transfer { percent, .. } = line.kind {
            let control = if line.action.is_some() {
                px(dpi, 34)
            } else {
                0
            };
            let area = rect(inset, y + px(dpi, 7), inner - control, px(dpi, 8));
            let bar = child(
                hwnd,
                PROGRESS_CLASSW,
                &line.title,
                PBS_SMOOTH,
                TITLE_ID,
                area,
                fonts[0],
            )?;
            let empty = [0u16];
            // SAFETY: bar is a live progress control and empty is null-terminated.
            unsafe {
                SetWindowTheme(bar, empty.as_ptr(), empty.as_ptr());
                SendMessageW(bar, PBM_SETBARCOLOR, 0, BLUE as isize);
                SendMessageW(bar, PBM_SETPOS, usize::from(percent.min(100)), 0);
            }
            if line.action.is_some() {
                button(rect(
                    end - px(dpi, 24),
                    y - px(dpi, 1),
                    px(dpi, 24),
                    px(dpi, 24),
                ))?;
            }
            y += px(dpi, 28);
        }
    }
    state.height.set(y + px(dpi, 6));
    state.dots.replace(dots);
    Ok(buttons)
}

fn load_fonts(state: &State, dpi: u32) -> io::Result<()> {
    // SAFETY: metrics is plain data of the declared size; replaced fonts have no users left.
    unsafe {
        let mut metrics: NONCLIENTMETRICSW = std::mem::zeroed();
        let size = size_of::<NONCLIENTMETRICSW>() as u32;
        metrics.cbSize = size;
        let data = (&raw mut metrics).cast();
        check(SystemParametersInfoForDpi(SPI_GETNONCLIENTMETRICS, size, data, 0, dpi) != 0)?;
        let regular = CreateFontIndirectW(&metrics.lfMessageFont);
        metrics.lfMessageFont.lfWeight = 700;
        let bold = CreateFontIndirectW(&metrics.lfMessageFont);
        for font in state.fonts.replace([regular, bold]) {
            DeleteObject(font);
        }
        check(!regular.is_null() && !bold.is_null())
    }
}

fn focused(hwnd: HWND, state: &State) -> HWND {
    // SAFETY: these calls accept any window handle, including null.
    unsafe {
        let focus = GetFocus();
        if IsChild(hwnd, focus) != 0 {
            focus
        } else {
            state.focus.get()
        }
    }
}

/// The kind and action of the row a button shows.
fn line(state: &State, button: HWND) -> Option<(Kind, Action)> {
    // SAFETY: GetDlgCtrlID returns zero for an invalid handle.
    let id = unsafe { GetDlgCtrlID(button) };
    let lines = state.lines.borrow();
    let line = lines.get(usize::try_from(id).ok()?.checked_sub(FIRST_ID)?)?;
    Some((line.kind, line.action?))
}

/// Shows `lines`, keeping the focused row and its scroll position if it is still there. `keep`
/// also keeps the scroll position for the same list.
fn rebuild(hwnd: HWND, state: &State, lines: Vec<Row>, keep: bool) -> io::Result<()> {
    let focus = line(state, focused(hwnd, state)).map(|(_, action)| action);
    // SAFETY: hwnd is live on this thread, and all out-pointers refer to local values.
    unsafe {
        loop {
            let old = GetWindow(hwnd, GW_CHILD);
            if old.is_null() || DestroyWindow(old) == 0 {
                break;
            }
        }
        state.lines.replace(lines);
        let scroll = state.scroll.replace(0);
        let dpi = GetDpiForWindow(hwnd);
        load_fonts(state, dpi)?;
        let dc = GetDC(hwnd);
        check(!dc.is_null())?;
        let buttons = layout(hwnd, state, dc, dpi);
        ReleaseDC(hwnd, dc);
        let buttons = buttons?;

        let mut monitor: MONITORINFO = std::mem::zeroed();
        monitor.cbSize = size_of::<MONITORINFO>() as u32;
        check(GetMonitorInfoW(state.monitor, &mut monitor) != 0)?;
        let (work, margin) = (monitor.rcWork, px(dpi, 8));
        let mut frame = rect(0, 0, px(dpi, WIDTH), state.height.get());
        check(AdjustWindowRectExForDpi(&mut frame, STYLE, 0, WS_EX_TOPMOST, dpi) != 0)?;
        let (mut width, full) = (frame.right - frame.left, frame.bottom - frame.top);
        let height = full.min(work.bottom - work.top - 2 * margin);
        if height < full {
            width += GetSystemMetricsForDpi(SM_CXVSCROLL, dpi);
        }
        // A taskbar on the left or top moves the notification area to that side.
        let left = work.left > monitor.rcMonitor.left;
        let top = work.top > monitor.rcMonitor.top;
        let x = if left {
            work.left + margin
        } else {
            work.right - width - margin
        };
        let y = if top {
            work.top + margin
        } else {
            work.bottom - height - margin
        };
        let flags = SWP_NOZORDER | SWP_NOACTIVATE;
        check(SetWindowPos(hwnd, null_mut(), x, y, width, height, flags) != 0)?;
        let mut info: SCROLLINFO = std::mem::zeroed();
        info.cbSize = size_of::<SCROLLINFO>() as u32;
        info.fMask = SIF_RANGE | SIF_PAGE | SIF_POS;
        info.nMax = state.height.get() - 1;
        info.nPage = (state.height.get() - (full - height)).max(0) as u32;
        SetScrollInfo(hwnd, SB_VERT, &info, 1);
        // Toggling a row keeps its place; opening another list starts at the top.
        let kept = buttons
            .iter()
            .find(|(action, _)| focus.is_some_and(|old| old.same_control(*action)));
        scroll_to(hwnd, state, if keep || kept.is_some() { scroll } else { 0 });
        InvalidateRect(hwnd, null(), 1);

        // Only navigation chooses a new default. A vanished operation must
        // not hand the next Enter to another app.
        let default = buttons
            .first()
            .filter(|(action, _)| !matches!(action, Action::Download(_)));
        let target = if keep { kept } else { kept.or(default) };
        let target = target.map_or(null_mut(), |(_, window)| *window);
        state.focus.set(target);
        if GetActiveWindow() == hwnd {
            SetFocus(if target.is_null() { hwnd } else { target });
        }
    }
    Ok(())
}

fn scroll_to(hwnd: HWND, state: &State, position: i32) {
    let mut client = rect(0, 0, 0, 0);
    // SAFETY: hwnd is live and the structures outlive each call.
    unsafe {
        GetClientRect(hwnd, &mut client);
        let position = position.min(state.height.get() - client.bottom).max(0);
        let delta = state.scroll.replace(position) - position;
        if delta != 0 {
            let mut info: SCROLLINFO = std::mem::zeroed();
            info.cbSize = size_of::<SCROLLINFO>() as u32;
            info.fMask = SIF_POS;
            info.nPos = position;
            SetScrollInfo(hwnd, SB_VERT, &info, 1);
            let flags = SW_SCROLLCHILDREN | SW_INVALIDATE | SW_ERASE;
            ScrollWindowEx(
                hwnd,
                0,
                delta,
                null(),
                null(),
                null_mut(),
                null_mut(),
                flags,
            );
        }
    }
}

fn reveal_focus(hwnd: HWND, state: &State) {
    let (mut area, mut client) = (rect(0, 0, 0, 0), rect(0, 0, 0, 0));
    // SAFETY: the focused child is checked, and a RECT is two consecutive POINTs.
    unsafe {
        let focus = GetFocus();
        if IsChild(hwnd, focus) == 0 {
            return;
        }
        GetWindowRect(focus, &mut area);
        MapWindowPoints(null_mut(), hwnd, (&raw mut area).cast(), 2);
        GetClientRect(hwnd, &mut client);
    }
    if area.top < 0 {
        scroll_to(hwnd, state, state.scroll.get() + area.top);
    } else if area.bottom > client.bottom {
        scroll_to(
            hwnd,
            state,
            state.scroll.get() + area.bottom - client.bottom,
        );
    }
}

fn draw_button(state: &State, item: &DRAWITEMSTRUCT) {
    let lines = state.lines.borrow();
    let Some(line) = (item.CtlID as usize)
        .checked_sub(FIRST_ID)
        .and_then(|i| lines.get(i))
    else {
        return;
    };
    let (dc, area, fonts) = (item.hDC, item.rcItem, state.fonts.get());
    let active = item.itemState & (ODS_FOCUS | ODS_SELECTED) != 0;
    // SAFETY: Windows supplies a live DC and control for this draw; RestoreDC undoes selections.
    unsafe {
        let dpi = GetDpiForWindow(item.hwndItem);
        let saved = SaveDC(dc);
        FillRect(
            dc,
            &area,
            GetSysColorBrush(if active { COLOR_BTNFACE } else { COLOR_WINDOW }),
        );
        let color = match line.kind {
            _ if line.action.is_none() => GetSysColor(COLOR_GRAYTEXT),
            Kind::Destructive => RED,
            _ => GetSysColor(COLOR_WINDOWTEXT),
        };
        if let Kind::Transfer { paused, .. } = line.kind {
            SelectObject(dc, GetStockObject(NULL_PEN));
            SelectObject(dc, GetStockObject(DC_BRUSH));
            SetDCBrushColor(dc, color);
            let (x, y, r) = (area.right / 2, area.bottom / 2, px(dpi, 5));
            if paused {
                let points = [(x - r / 2, y - r), (x + r, y), (x - r / 2, y + r)]
                    .map(|(x, y)| POINT { x, y });
                Polygon(dc, points.as_ptr(), 3);
            } else {
                for left in [x - px(dpi, 4), x + px(dpi, 1)] {
                    let bar = rect(left, y - r, px(dpi, 3), 2 * r);
                    FillRect(dc, &bar, GetStockObject(DC_BRUSH));
                }
            }
        } else {
            let cols = columns(dc, fonts, line, dpi);
            let (title, right, inset) =
                (wide(&line.caption()), wide(&line.right()), px(dpi, INSET));
            SelectObject(dc, fonts[0]);
            SetBkMode(dc, TRANSPARENT as _);
            SetTextColor(dc, color);
            let mut text = rect(
                inset,
                (area.bottom - cols.height) / 2,
                cols.title,
                cols.height,
            );
            DrawTextW(dc, title.as_ptr(), -1, &mut text, WRAP);
            let mut text = rect(
                area.right - inset - cols.right,
                (area.bottom - cols.right_height) / 2,
                cols.right,
                cols.right_height,
            );
            DrawTextW(dc, right.as_ptr(), -1, &mut text, WRAP | DT_RIGHT);
        }
        if item.itemState & ODS_FOCUS != 0 && item.itemState & ODS_NOFOCUSRECT == 0 {
            SetTextColor(dc, GetSysColor(COLOR_WINDOWTEXT));
            DrawFocusRect(dc, &area);
        }
        RestoreDC(dc, saved);
    }
}

fn paint_dots(hwnd: HWND, state: &State) {
    // SAFETY: called for WM_PAINT; BeginPaint and EndPaint are paired on a live window.
    unsafe {
        let mut paint: PAINTSTRUCT = std::mem::zeroed();
        let dc = BeginPaint(hwnd, &mut paint);
        let (dpi, saved) = (GetDpiForWindow(hwnd), SaveDC(dc));
        SelectObject(dc, GetStockObject(NULL_PEN));
        SelectObject(dc, GetStockObject(DC_BRUSH));
        for &(x, y, dot) in state.dots.borrow().iter() {
            let y = y - state.scroll.get();
            let color = if matches!(dot, Dot::Offline) {
                GetSysColor(COLOR_GRAYTEXT)
            } else {
                GREEN
            };
            for (color, radius) in [(HALO, 7), (color, 4)] {
                if radius == 4 || matches!(dot, Dot::Active) {
                    let r = px(dpi, radius);
                    SetDCBrushColor(dc, color);
                    Ellipse(dc, x - r, y - r, x + r + 1, y + r + 1);
                }
            }
        }
        RestoreDC(dc, saved);
        EndPaint(hwnd, &paint);
    }
}

/// Runs the action the person chose, as shown, once the clicked button has finished.
fn request(hwnd: HWND, state: &State, action: Option<Action>) {
    if action.is_some() && state.pending.get().is_none() {
        state.pending.set(action);
        // SAFETY: posting defers the rebuild until the clicked button has finished.
        unsafe { PostMessageW(hwnd, REFRESH, 0, 0) };
    }
}

fn show_rows(hwnd: HWND, state: &State, lines: Option<Vec<Row>>, keep: bool) {
    if let Some(lines) = lines {
        let Err(error) = rebuild(hwnd, state, lines, keep) else {
            return;
        };
        state.error.set(Some(error));
    }
    // SAFETY: hwnd belongs to this thread and no state borrow is held.
    unsafe { DestroyWindow(hwnd) };
}

fn refresh(hwnd: HWND, state: &State) {
    let action = state.pending.take();
    let lines = {
        let mut app = state.app.borrow_mut();
        if let Some(action) = action {
            app.activate(action);
        }
        (!app.closed()).then(|| app.rows())
    };
    show_rows(hwnd, state, lines, action.is_none());
}

/// Shows rows that changed on their own, unless a click is under way.
fn tick(hwnd: HWND, state: &State) {
    // SAFETY: GetCapture has no preconditions; a pressed button holds the capture.
    if state.pending.get().is_some() || unsafe { !GetCapture().is_null() } {
        return;
    }
    let lines = state.app.borrow_mut().rows();
    if lines != *state.lines.borrow() {
        show_rows(hwnd, state, Some(lines), true);
    }
}

/// Returns false at the first list.
fn back(hwnd: HWND, state: &State) -> bool {
    let moved = state.app.borrow_mut().back();
    if moved {
        let lines = state.app.borrow_mut().rows();
        show_rows(hwnd, state, Some(lines), false);
    }
    moved
}

fn dismiss(hwnd: HWND, state: &State) {
    // SAFETY: hwnd belongs to this thread. Without a preview icon, closing is the only way out.
    unsafe {
        if state.tray.get() {
            ShowWindow(hwnd, SW_HIDE);
        } else {
            DestroyWindow(hwnd);
        }
    }
}

fn scroll_command(hwnd: HWND, state: &State, command: i32) {
    let (mut client, position) = (rect(0, 0, 0, 0), state.scroll.get());
    // SAFETY: hwnd is live and both structures are writable.
    let (step, track) = unsafe {
        let mut info: SCROLLINFO = std::mem::zeroed();
        info.cbSize = size_of::<SCROLLINFO>() as u32;
        info.fMask = SIF_TRACKPOS;
        GetScrollInfo(hwnd, SB_VERT, &mut info);
        GetClientRect(hwnd, &mut client);
        (px(GetDpiForWindow(hwnd), 32), info.nTrackPos)
    };
    let target = match command {
        SB_LINEUP => position - step,
        SB_LINEDOWN => position + step,
        SB_PAGEUP => position - client.bottom,
        SB_PAGEDOWN => position + client.bottom,
        SB_THUMBTRACK | SB_THUMBPOSITION => track,
        SB_TOP => 0,
        SB_BOTTOM => state.height.get(),
        _ => return,
    };
    scroll_to(hwnd, state, target);
}

/// # Safety
/// The arguments must come from Windows for this window's message.
unsafe fn handle(
    hwnd: HWND,
    state: &State,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> Option<LRESULT> {
    match message {
        message if message != 0 && message == state.taskbar.get() => {
            state.tray.set(tray_icon(hwnd, true));
            if !state.tray.get() {
                // SAFETY: keep the popup reachable if Explorer cannot restore the icon.
                unsafe { ShowWindow(hwnd, SW_SHOWNOACTIVATE) };
            }
        }
        TRAY if matches!(lparam as u32, WM_LBUTTONUP | WM_RBUTTONUP) => {
            // SAFETY: the icon belongs to this popup.
            unsafe {
                ShowWindow(hwnd, SW_SHOWNORMAL);
                SetForegroundWindow(hwnd);
            }
        }
        WM_COMMAND if lparam != 0 && wparam >> 16 == BN_CLICKED as usize => {
            let action = line(state, lparam as HWND).map(|(_, action)| action);
            request(hwnd, state, action);
        }
        REFRESH => refresh(hwnd, state),
        WM_TIMER => tick(hwnd, state),
        WM_DPICHANGED | WM_DISPLAYCHANGE | WM_SETTINGCHANGE => {
            // SAFETY: hwnd is live; deferring avoids rebuilding inside a system callback.
            unsafe { PostMessageW(hwnd, REFRESH, 0, 0) };
        }
        WM_DRAWITEM => {
            // SAFETY: lparam points to a DRAWITEMSTRUCT for the duration of this message.
            draw_button(state, unsafe { &*(lparam as *const DRAWITEMSTRUCT) });
            return Some(1);
        }
        WM_CTLCOLORSTATIC => {
            let dc = wparam as HDC;
            // SAFETY: wparam is the control's DC and lparam its handle; system brushes are shared.
            return Some(unsafe {
                SetTextColor(
                    dc,
                    match GetDlgCtrlID(lparam as HWND) as usize {
                        READY_ID => GREEN,
                        DETAIL_ID => GetSysColor(COLOR_GRAYTEXT),
                        _ => GetSysColor(COLOR_WINDOWTEXT),
                    },
                );
                SetBkColor(dc, GetSysColor(COLOR_WINDOW));
                GetSysColorBrush(COLOR_WINDOW) as LRESULT
            });
        }
        WM_PAINT => paint_dots(hwnd, state),
        WM_VSCROLL => scroll_command(hwnd, state, (wparam & 0xffff) as i32),
        WM_MOUSEWHEEL => {
            // SAFETY: hwnd is live.
            let step = px(unsafe { GetDpiForWindow(hwnd) }, 96);
            let delta = i32::from((wparam >> 16) as u16 as i16);
            scroll_to(hwnd, state, state.scroll.get() - delta * step / 120);
        }
        WM_ACTIVATE => {
            state.focus.set(focused(hwnd, state));
            if (wparam & 0xffff) == WA_INACTIVE as usize {
                // SAFETY: this thread owns the popup. The preview icon restores a hidden one,
                // and closing waits until the activation change has finished.
                unsafe {
                    if state.tray.get() {
                        ShowWindow(hwnd, SW_HIDE);
                    } else if state.live {
                        PostMessageW(hwnd, WM_CLOSE, 0, 0);
                    }
                }
            }
            return None;
        }
        WM_SETFOCUS => {
            let target = state.focus.get();
            // SAFETY: the saved handle is validated before use.
            unsafe {
                if IsChild(hwnd, target) != 0 {
                    SetFocus(target);
                }
            }
        }
        WM_DESTROY => {
            if state.tray.replace(false) {
                tray_icon(hwnd, false);
            }
        }
        _ => return None,
    }
    Some(0)
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: user data is null or the State that run keeps alive until the window is destroyed.
    // The arguments are forwarded unchanged from Windows.
    unsafe {
        let state = (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const State).as_ref();
        state
            .and_then(|state| handle(hwnd, state, message, wparam, lparam))
            .unwrap_or_else(|| DefWindowProcW(hwnd, message, wparam, lparam))
    }
}

/// Handles menu-style keys that IsDialogMessageW does not cover.
fn navigate(hwnd: HWND, state: &State, key: &MSG) -> bool {
    let repeat = key.lParam & (1 << 30) != 0;
    let focus = line(state, focused(hwnd, state));
    let previous = match key.wParam as u16 {
        VK_UP => 1,
        VK_DOWN => 0,
        VK_PRIOR => {
            scroll_command(hwnd, state, SB_PAGEUP);
            return true;
        }
        VK_NEXT => {
            scroll_command(hwnd, state, SB_PAGEDOWN);
            return true;
        }
        // A held key must not repeat an action or leave several lists.
        VK_RETURN | VK_SPACE | VK_RIGHT | VK_LEFT | VK_ESCAPE if repeat => return true,
        VK_RETURN | VK_SPACE => {
            request(hwnd, state, focus.map(|(_, action)| action));
            return true;
        }
        VK_RIGHT => {
            if let Some((Kind::More, action)) = focus {
                request(hwnd, state, Some(action));
            }
            return true;
        }
        VK_LEFT => {
            back(hwnd, state);
            return true;
        }
        VK_ESCAPE => {
            if !back(hwnd, state) {
                dismiss(hwnd, state);
            }
            return true;
        }
        _ => return false,
    };
    // SAFETY: hwnd is live and the returned control is checked.
    unsafe {
        let next = GetNextDlgTabItem(hwnd, focused(hwnd, state), previous);
        if !next.is_null() {
            SetFocus(next);
        }
    }
    reveal_focus(hwnd, state);
    true
}

// A rebuilt button has a different HWND. Windows can deliver the second
// half of a double-click as a fresh press on the next page (e.g. Download).
fn repeated_click(last: &mut Option<MSG>, msg: &MSG) -> bool {
    if !matches!(msg.message, WM_LBUTTONDOWN | WM_LBUTTONDBLCLK) {
        return false;
    }
    // SAFETY: the double-click settings have no preconditions.
    last.replace(*msg).is_some_and(|old| unsafe {
        msg.time.wrapping_sub(old.time) <= GetDoubleClickTime()
            && old.pt.x.abs_diff(msg.pt.x) <= GetSystemMetrics(SM_CXDOUBLECLK) as u32 / 2
            && old.pt.y.abs_diff(msg.pt.y) <= GetSystemMetrics(SM_CYDOUBLECLK) as u32 / 2
    })
}

/// Also serves the thread's other windows until the popup is destroyed. WM_QUIT ends it and is
/// posted again for the caller's loop.
fn message_loop(hwnd: HWND, state: &State) -> io::Result<()> {
    // SAFETY: msg and pointer are writable plain data, and all windows belong to this thread.
    unsafe {
        let mut msg: MSG = std::mem::zeroed();
        let mut pointer = POINT { x: 0, y: 0 };
        let mut last_click = None;
        GetCursorPos(&mut pointer);
        while IsWindow(hwnd) != 0 {
            match GetMessageW(&mut msg, null_mut(), 0, 0) {
                0 => {
                    PostQuitMessage(msg.wParam as i32);
                    break;
                }
                -1 => return Err(io::Error::last_os_error()),
                _ => {}
            }
            let ours = IsChild(hwnd, msg.hwnd) != 0;
            if ours && repeated_click(&mut last_click, &msg) {
                continue;
            }
            let key = (ours || msg.hwnd == hwnd) && msg.message == WM_KEYDOWN;
            if key && navigate(hwnd, state, &msg) {
                continue;
            }
            // Like a menu, highlight the row under a pointer that really moved.
            if ours && msg.message == WM_MOUSEMOVE && (msg.pt.x, msg.pt.y) != (pointer.x, pointer.y)
            {
                pointer = msg.pt;
                let button = GetWindowLongW(msg.hwnd, GWL_STYLE) as u32 & WS_TABSTOP != 0;
                let free = GetActiveWindow() == hwnd && GetCapture().is_null();
                if button && free && GetFocus() != msg.hwnd {
                    SetFocus(msg.hwnd);
                }
            }
            if IsDialogMessageW(hwnd, &msg) == 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            if key {
                reveal_focus(hwnd, state);
            }
        }
        Ok(())
    }
}

fn tray_icon(hwnd: HWND, add: bool) -> bool {
    // SAFETY: Explorer copies the icon and the NUL-terminated tooltip during the call.
    unsafe {
        let mut data: NOTIFYICONDATAW = std::mem::zeroed();
        data.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = hwnd;
        data.uID = 1;
        if !add {
            return Shell_NotifyIconW(NIM_DELETE, &data) != 0;
        }
        let bird = icon::load(GetSystemMetrics(SM_CXSMICON));
        if bird.is_null() {
            return false;
        }
        data.hIcon = bird;
        data.uCallbackMessage = TRAY;
        data.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
        let tip = wide("BouBou Menu Preview");
        data.szTip[..tip.len()].copy_from_slice(&tip);
        let added = Shell_NotifyIconW(NIM_ADD, &data) != 0;
        DestroyIcon(bird);
        added
    }
}

fn primary() -> HMONITOR {
    // SAFETY: MonitorFromPoint takes plain values.
    unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) }
}

/// Shows the preview with its own notification-area icon until it is closed.
pub fn run(app: &mut dyn App) -> io::Result<()> {
    with_popup(app, primary(), false, |hwnd, state| {
        // SAFETY: the popup belongs to this thread. Without Explorer it remains dismissible.
        unsafe {
            state
                .taskbar
                .set(RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()));
            state.tray.set(tray_icon(hwnd, true));
            ShowWindow(hwnd, SW_SHOWNORMAL);
            SetForegroundWindow(hwnd);
        }
        message_loop(hwnd, state)
    })
}

/// Shows the menu once on the monitor of the notification-area point `at`, in the caller's DPI
/// coordinates. Returns when the menu is dismissed, the app closes it, or WM_QUIT arrives.
pub fn show(app: &mut dyn App, at: POINT) -> io::Result<()> {
    // SAFETY: MonitorFromPoint takes plain values, read in the caller's DPI context.
    let monitor = unsafe { MonitorFromPoint(at, MONITOR_DEFAULTTONEAREST) };
    with_popup(app, monitor, true, |hwnd, state| {
        // SAFETY: the popup belongs to this thread.
        unsafe {
            ShowWindow(hwnd, SW_SHOWNORMAL);
            SetForegroundWindow(hwnd);
        }
        message_loop(hwnd, state)
    })
}

struct Popup<'a, 'b> {
    hwnd: HWND,
    class: &'a WNDCLASSW,
    state: &'a State<'b>,
    dpi: DPI_AWARENESS_CONTEXT,
}

impl Drop for Popup<'_, '_> {
    fn drop(&mut self) {
        // SAFETY: the class, window and callback state belong to this thread.
        // No window may keep a pointer to the stack if layout or a test fails.
        unsafe {
            if IsWindow(self.hwnd) != 0 {
                SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
                if self.state.tray.replace(false) {
                    tray_icon(self.hwnd, false);
                }
                DestroyWindow(self.hwnd);
            }
            for font in self.state.fonts.get() {
                DeleteObject(font);
            }
            UnregisterClassW(self.class.lpszClassName, self.class.hInstance);
            SetThreadDpiAwarenessContext(self.dpi);
        }
    }
}

fn with_popup(
    app: &mut dyn App,
    monitor: HMONITOR,
    live: bool,
    show: impl FnOnce(HWND, &State) -> io::Result<()>,
) -> io::Result<()> {
    let state = State {
        app: RefCell::new(app),
        monitor,
        live,
        lines: RefCell::default(),
        dots: RefCell::default(),
        pending: Cell::new(None),
        fonts: Cell::new([null_mut(); 2]),
        focus: Cell::new(null_mut()),
        scroll: Cell::new(0),
        height: Cell::new(0),
        error: Cell::new(None),
        tray: Cell::new(false),
        taskbar: Cell::new(0),
    };
    let (class_name, title) = (wide("BouBou.Menu"), wide("BouBou"));
    // A live menu has no taskbar button, like other notification-area menus.
    let style = WS_EX_TOPMOST | if live { WS_EX_TOOLWINDOW } else { 0 };
    // SAFETY: strings and structures outlive their calls. state outlives the window, which is
    // destroyed before this block ends, and its fonts are released only after that.
    unsafe {
        InitCommonControlsEx(&INITCOMMONCONTROLSEX {
            dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_PROGRESS_CLASS,
        });
        let instance = GetModuleHandleW(null());
        let mut class: WNDCLASSW = std::mem::zeroed();
        class.lpfnWndProc = Some(window_proc);
        class.hInstance = instance;
        class.hCursor = LoadCursorW(null_mut(), IDC_ARROW);
        class.hbrBackground = (COLOR_WINDOW + 1) as usize as HBRUSH;
        class.lpszClassName = class_name.as_ptr();
        check(RegisterClassW(&class) != 0)?;
        // The popup alone follows the scale of its monitor; the caller's context is restored.
        let dpi = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let hwnd = CreateWindowExW(
            style,
            class_name.as_ptr(),
            title.as_ptr(),
            STYLE,
            0,
            0,
            WIDTH,
            100,
            null_mut(),
            null_mut(),
            instance,
            null(),
        );
        let _popup = Popup {
            hwnd,
            class: &class,
            state: &state,
            dpi,
        };
        check(!hwnd.is_null())?;
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, (&raw const state) as isize);
        let lines = state.app.borrow_mut().rows();
        let result = rebuild(hwnd, &state, lines, false)
            .and_then(|()| check(SetTimer(hwnd, 1, TICK, None) != 0))
            .and_then(|()| show(hwnd, &state));
        result.and(state.error.take().map_or(Ok(()), Err))
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Activity, Client, Menu, Page};
    use super::*;

    struct Test(Menu);

    impl App for Test {
        fn rows(&mut self) -> Vec<Row> {
            self.0.rows()
        }

        fn activate(&mut self, action: Action) {
            match action {
                Action::Show(page) => self.0.navigate(page),
                Action::Login => self.0.login ^= true,
                _ => {}
            }
        }

        fn closed(&self) -> bool {
            false
        }

        fn back(&mut self) -> bool {
            self.0.back()
        }
    }

    fn button(window: HWND, state: &State, action: Action) -> HWND {
        let index = state
            .lines
            .borrow()
            .iter()
            .position(|r| r.action == Some(action));
        // SAFETY: the popup is live on this thread.
        unsafe { GetDlgItem(window, (FIRST_ID + index.unwrap()) as i32) }
    }

    #[test]
    fn popup_follows_rows_and_keeps_the_focused_toggle() {
        let mut app = Test(Menu {
            clients: vec![
                Client::new(1, "Game", Activity::Connected),
                Client::new(2, "Voice", Activity::Active),
                Client::new(3, "Reader", Activity::Permission(40)),
            ],
            page: Page::Consent {
                token: 3,
                operation: 3,
            },
            ..Menu::default()
        });
        with_popup(&mut app, primary(), true, |window, state| {
            // Neither a plain Enter on opening nor a held key may approve.
            let enter = |l_param| MSG {
                wParam: VK_RETURN.into(),
                lParam: l_param,
                ..MSG::default()
            };
            assert!(state.focus.get().is_null());
            assert!(navigate(window, state, &enter(0)));
            assert_eq!(state.pending.get(), None);
            let download = Action::Download(3);
            state.focus.set(button(window, state, download));
            assert!(navigate(window, state, &enter(1 << 30)));
            assert_eq!(state.pending.get(), None);
            assert!(navigate(window, state, &enter(0)));
            assert_eq!(state.pending.take(), Some(download));
            assert!(back(window, state));
            assert_eq!(state.dots.borrow().len(), 3);

            // Double-clicking a request must not approve the newly shown Download.
            let show = Action::Show(Page::Consent {
                token: 3,
                operation: 3,
            });
            let mut last = None;
            let mut click = MSG {
                hwnd: button(window, state, show),
                message: WM_LBUTTONDOWN,
                ..MSG::default()
            };
            assert!(!repeated_click(&mut last, &click));
            state.pending.set(Some(show));
            refresh(window, state);
            click.hwnd = button(window, state, download);
            click.time += 1;
            assert!(repeated_click(&mut last, &click));
            click.pt.y += 40;
            assert!(!repeated_click(&mut last, &click));
            // SAFETY: GetDoubleClickTime has no preconditions.
            click.time += unsafe { GetDoubleClickTime() } + 1;
            assert!(!repeated_click(&mut last, &click));
            assert!(back(window, state));
            assert!(!button(window, state, Action::Show(Page::More)).is_null());
            state.pending.set(Some(Action::Show(Page::More)));
            refresh(window, state);
            assert!(state.dots.borrow().is_empty());

            // A toggle keeps the focus whether the person or the host changes it.
            state.focus.set(button(window, state, Action::Login));
            state.pending.set(Some(Action::Login));
            refresh(window, state);
            assert_eq!(
                line(state, state.focus.get()),
                Some((Kind::Check(true), Action::Login))
            );
            let control = state.focus.get();
            tick(window, state);
            assert_eq!(state.focus.get(), control, "unchanged rows are kept");
            state.app.borrow_mut().activate(Action::Login);
            tick(window, state);
            assert_eq!(
                line(state, state.focus.get()),
                Some((Kind::Check(false), Action::Login))
            );

            assert!(back(window, state));
            assert!(state.lines.borrow().iter().any(|r| r.kind == Kind::More));
            assert!(!back(window, state));

            // A refresh must not point Enter at a different download.
            let pause = Action::Pause {
                token: 4,
                operation: 2,
            };
            let resume = Action::Resume {
                token: 5,
                operation: 2,
            };
            let other = Row::item(
                "Pause",
                Action::Pause {
                    token: 6,
                    operation: 3,
                },
            );
            rebuild(
                window,
                state,
                vec![other.clone(), Row::item("Pause", pause)],
                false,
            )?;
            state.focus.set(button(window, state, pause));
            rebuild(
                window,
                state,
                vec![other.clone(), Row::item("Resume", resume)],
                false,
            )?;
            assert_eq!(state.focus.get(), button(window, state, resume));
            rebuild(window, state, vec![other], true)?;
            assert!(state.focus.get().is_null());
            Ok(())
        })
        .unwrap();
    }
}
