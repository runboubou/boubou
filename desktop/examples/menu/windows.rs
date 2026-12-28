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

use super::{Kind, Preview, Row};

#[path = "../../windows/icon.rs"]
mod icon;
use windows_sys::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW,
};

const TRAY: u32 = WM_APP + 2;

const WIDTH: i32 = 306;
const INSET: i32 = 16;
const REFRESH: u32 = WM_APP + 1;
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
const SS_ENDELLIPSIS: u32 = 0x4000;

impl Row {
    fn ready(&self) -> bool {
        matches!(self.kind, Kind::Header) && self.detail == "Ready"
    }

    fn dot(&self) -> bool {
        self.ready() || matches!(self.kind, Kind::Connected | Kind::Active)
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
            Kind::Reconnect => "○",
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

struct State {
    app: RefCell<Preview>,
    lines: RefCell<Vec<Row>>,
    dots: RefCell<Vec<(i32, i32, bool)>>,
    pending: Cell<Option<usize>>,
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
    let right = match measure(dc, fonts[0], &line.right(), inner).0 {
        0 => 0,
        width => (width + px(dpi, 2)).min(inner / 2),
    };
    let gap = if right > 0 { px(dpi, 8) } else { 0 };
    let title = inner - right - gap - if line.dot() { px(dpi, 16) } else { 0 };
    let font = fonts[usize::from(matches!(line.kind, Kind::Header))];
    Columns {
        right,
        title,
        height: measure(dc, font, &line.caption(), title).1,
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
fn layout(hwnd: HWND, state: &State, dc: HDC, dpi: u32) -> io::Result<Vec<(usize, HWND)>> {
    let (lines, fonts) = (state.lines.borrow(), state.fonts.get());
    let (inset, inner) = (px(dpi, INSET), px(dpi, WIDTH - 2 * INSET));
    let end = inset + inner;
    let text_height = measure(dc, fonts[0], "X", inner).1;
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
        let height = px(dpi, 32).max(cols.height + px(dpi, 12));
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
            if line.action.is_some() {
                buttons.push((index, window));
            }
            Ok(())
        };
        if matches!(
            line.kind,
            Kind::Item
                | Kind::Reconnect
                | Kind::More
                | Kind::Check(_)
                | Kind::Destructive
                | Kind::Disabled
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
            let top = y + (height - text_height) / 2;
            let area = rect(end - cols.right, top, cols.right, text_height);
            let id = if line.ready() { READY_ID } else { DETAIL_ID };
            let style = SS_NOPREFIX | SS_RIGHT | SS_ENDELLIPSIS;
            child(hwnd, WC_STATICW, &line.detail, style, id, area, fonts[0])?;
        }
        if line.dot() {
            let x = end - cols.right - px(dpi, if cols.right > 0 { 10 } else { 6 });
            dots.push((x, y + height / 2, matches!(line.kind, Kind::Active)));
        }
        y += height;
        if let Kind::Transfer { percent, .. } = line.kind {
            let area = rect(inset, y + px(dpi, 7), inner - px(dpi, 34), px(dpi, 8));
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
            button(rect(
                end - px(dpi, 24),
                y - px(dpi, 1),
                px(dpi, 24),
                px(dpi, 24),
            ))?;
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

fn focused_row(hwnd: HWND, state: &State) -> Option<usize> {
    // SAFETY: GetDlgCtrlID returns zero for an invalid handle.
    let id = unsafe { GetDlgCtrlID(focused(hwnd, state)) };
    usize::try_from(id).ok()?.checked_sub(FIRST_ID)
}

fn rebuild(hwnd: HWND, state: &State) -> io::Result<()> {
    let row = focused_row(hwnd, state);
    let lines = state.app.borrow().rows();
    // SAFETY: hwnd is live on this thread, and all out-pointers refer to local values.
    unsafe {
        loop {
            let old = GetWindow(hwnd, GW_CHILD);
            if old.is_null() || DestroyWindow(old) == 0 {
                break;
            }
        }
        let count = lines.len();
        let old = state.lines.replace(lines);
        // Toggling a row keeps its place; opening another list starts at the top.
        let same = old.len() == count
            && row.is_some_and(|i| {
                old.get(i).map(|line| &line.title)
                    == state.lines.borrow().get(i).map(|line| &line.title)
            });
        let scroll = if same { state.scroll.get() } else { 0 };
        state.scroll.set(0);
        let dpi = GetDpiForWindow(hwnd);
        load_fonts(state, dpi)?;
        let dc = GetDC(hwnd);
        check(!dc.is_null())?;
        let buttons = layout(hwnd, state, dc, dpi);
        ReleaseDC(hwnd, dc);
        let buttons = buttons?;

        let mut monitor: MONITORINFO = std::mem::zeroed();
        monitor.cbSize = size_of::<MONITORINFO>() as u32;
        let handle = MonitorFromWindow(hwnd, MONITOR_DEFAULTTOPRIMARY);
        check(GetMonitorInfoW(handle, &mut monitor) != 0)?;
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
        scroll_to(hwnd, state, scroll);
        InvalidateRect(hwnd, null(), 1);

        let kept = buttons
            .iter()
            .find(|(index, _)| same && Some(*index) == row);
        let target = kept
            .or(buttons.first())
            .map_or(null_mut(), |(_, window)| *window);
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
            Kind::Destructive | Kind::Reconnect => RED,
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
            let mut text = rect(area.right - inset - cols.right, 0, cols.right, area.bottom);
            let format = DT_SINGLELINE | DT_VCENTER | DT_RIGHT | DT_END_ELLIPSIS | DT_NOPREFIX;
            DrawTextW(dc, right.as_ptr(), -1, &mut text, format);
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
        for &(x, y, halo) in state.dots.borrow().iter() {
            let y = y - state.scroll.get();
            for (color, radius) in [(HALO, 7), (GREEN, 4)] {
                if color == GREEN || halo {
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

fn request(hwnd: HWND, state: &State, row: Option<usize>) {
    if row.is_some() && state.pending.get().is_none() {
        state.pending.set(row);
        // SAFETY: posting defers the rebuild until the clicked button has finished.
        unsafe { PostMessageW(hwnd, REFRESH, 0, 0) };
    }
}

fn refresh(hwnd: HWND, state: &State) {
    let mut closed = false;
    if let Some(row) = state.pending.take() {
        let mut app = state.app.borrow_mut();
        let action = app.rows().get(row).and_then(|row| row.action);
        if let Some(action) = action {
            app.activate(action);
        }
        closed = app.closed();
    }
    if !closed {
        let Err(error) = rebuild(hwnd, state) else {
            return;
        };
        state.error.set(Some(error));
    }
    // SAFETY: hwnd belongs to this thread and no state borrow is held.
    unsafe { DestroyWindow(hwnd) };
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
        WM_COMMAND if lparam == 0 => match (wparam & 0xffff) as i32 {
            // IsDialogMessageW reports Enter as IDOK and Escape as IDCANCEL.
            IDOK => request(hwnd, state, focused_row(hwnd, state)),
            // SAFETY: hwnd belongs to this thread.
            IDCANCEL if state.tray.get() => unsafe { _ = ShowWindow(hwnd, SW_HIDE) },
            // SAFETY: if the shell is unavailable, Escape must still let us exit.
            IDCANCEL => unsafe { _ = DestroyWindow(hwnd) },
            _ => {}
        },
        WM_COMMAND if wparam >> 16 == BN_CLICKED as usize => {
            // SAFETY: lparam is the handle of the clicked child.
            let id = unsafe { GetDlgCtrlID(lparam as HWND) } as usize;
            request(hwnd, state, id.checked_sub(FIRST_ID));
        }
        REFRESH => refresh(hwnd, state),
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
            if (wparam & 0xffff) == WA_INACTIVE as usize && state.tray.get() {
                // SAFETY: this thread owns the popup and can restore it from the tray.
                unsafe { ShowWindow(hwnd, SW_HIDE) };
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
            // SAFETY: end the message loop on this thread.
            unsafe { PostQuitMessage(0) };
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
    let previous = match key.wParam as u16 {
        VK_UP | VK_LEFT => 1,
        VK_DOWN | VK_RIGHT => 0,
        VK_PRIOR => {
            scroll_command(hwnd, state, SB_PAGEUP);
            return true;
        }
        VK_NEXT => {
            scroll_command(hwnd, state, SB_PAGEDOWN);
            return true;
        }
        // A held Enter key must not repeat an action.
        VK_RETURN => return key.lParam & (1 << 30) != 0,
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

fn message_loop(hwnd: HWND, state: &State) -> io::Result<()> {
    // SAFETY: msg and pointer are writable plain data, and all windows belong to this thread.
    unsafe {
        let mut msg: MSG = std::mem::zeroed();
        let mut pointer = POINT { x: 0, y: 0 };
        GetCursorPos(&mut pointer);
        loop {
            match GetMessageW(&mut msg, null_mut(), 0, 0) {
                0 => return Ok(()),
                -1 => return Err(io::Error::last_os_error()),
                _ => {}
            }
            let key = msg.message == WM_KEYDOWN;
            if key && navigate(hwnd, state, &msg) {
                continue;
            }
            // Like a menu, highlight the row under a pointer that really moved.
            if msg.message == WM_MOUSEMOVE && (msg.pt.x, msg.pt.y) != (pointer.x, pointer.y) {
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

pub(super) fn run(app: Preview) -> io::Result<()> {
    with_popup(app, |hwnd, state| {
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

struct Popup<'a> {
    hwnd: HWND,
    class: &'a WNDCLASSW,
    state: &'a State,
}

impl Drop for Popup<'_> {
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
        }
    }
}

fn with_popup(app: Preview, show: impl FnOnce(HWND, &State) -> io::Result<()>) -> io::Result<()> {
    let state = State {
        app: RefCell::new(app),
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
    let (class_name, title) = (wide("DesktopMenuPreview"), wide("Menu Preview"));
    // SAFETY: strings and structures outlive their calls. state outlives the window, which is
    // destroyed before this block ends, and its fonts are released only after that.
    unsafe {
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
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
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST,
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
        };
        check(!hwnd.is_null())?;
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, (&raw const state) as isize);
        let result = rebuild(hwnd, &state).and_then(|()| show(hwnd, &state));
        result.and(state.error.take().map_or(Ok(()), Err))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_popup_rebuilds_without_touching_the_notification_area() {
        with_popup(Preview::new("menu").unwrap(), |window, state| {
            assert_eq!(state.dots.borrow().len(), 3);
            let index = state
                .lines
                .borrow()
                .iter()
                .position(|r| r.kind == Kind::More)
                .unwrap();
            // SAFETY: exercise the hidden popup on its owning thread, before teardown.
            assert!(!unsafe { GetDlgItem(window, (FIRST_ID + index) as i32) }.is_null());
            state.pending.set(Some(index));
            refresh(window, state);
            assert!(
                state
                    .lines
                    .borrow()
                    .iter()
                    .any(|r| r.title == "Open at Login")
            );
            assert!(state.dots.borrow().is_empty());
            Ok(())
        })
        .unwrap();

        with_popup(Preview::new("storage").unwrap(), |window, state| {
            let index = state
                .lines
                .borrow()
                .iter()
                .position(|r| r.kind == Kind::Check(false))
                .unwrap();
            state.pending.set(Some(index));
            refresh(window, state);
            assert_eq!(state.lines.borrow()[index].kind, Kind::Check(true));
            assert_eq!(state.lines.borrow().last().unwrap().title, "Remove 2.4 GB…");
            Ok(())
        })
        .unwrap();
    }
}
