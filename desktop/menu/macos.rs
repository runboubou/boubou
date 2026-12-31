//! AppKit owns both the menu and its last rendered actions on the main thread.
use super::{Action, App, Kind, Page, Row};
use std::ffi::{CString, c_char, c_int, c_void};

unsafe extern "C" {
    fn menu_run(context: *mut c_void, svg: *const u8, length: usize, preview: bool);
    fn menu_reset(view: *mut c_void);
    fn menu_row(
        view: *mut c_void,
        kind: c_int,
        title: *const c_char,
        detail: *const c_char,
        value: c_int,
        paused: bool,
        index: c_int,
        enabled: bool,
        submenu: bool,
        leaves: bool,
    );
}

struct Context<'a> {
    app: &'a mut dyn App,
    shown: Vec<Row>,
    more: Vec<Row>,
}

pub fn run(app: &mut dyn App, preview: bool) {
    let icon = include_bytes!("../macos/MenuTemplate.svg");
    let mut context = Context {
        app,
        shown: Vec::new(),
        more: Vec::new(),
    };
    // SAFETY: AppKit returns after removing its event handlers. All callbacks
    // are synchronous on this thread and the context outlives the run loop.
    unsafe {
        menu_run(
            (&raw mut context).cast(),
            icon.as_ptr(),
            icon.len(),
            preview,
        )
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn menu_render(context: *mut c_void, view: *mut c_void) {
    // SAFETY: menu_run serializes snapshots and actions on the main thread.
    let context = unsafe { &mut *context.cast::<Context>() };
    let next = context.app.rows();
    let more = if next.iter().any(|row| row.kind == Kind::More) {
        context.app.more()
    } else {
        Vec::new()
    };
    if next == context.shown && more == context.more {
        return;
    }
    // Don't dismiss the native submenu or reset the keyboard highlight on each
    // progress tick. A change of action still requires a fresh menu item.
    let status = |r: &Row| {
        matches!(
            r.kind,
            Kind::Header | Kind::Connected | Kind::Active | Kind::Text | Kind::Transfer { .. }
        )
    };
    let same_control = |a: &Row, b: &Row| match (a.action, b.action) {
        (Some(x), Some(y)) => x.same_control(y),
        _ => a.action == b.action,
    };
    let keep = more == context.more
        && next.len() == context.shown.len()
        && next
            .iter()
            .zip(&context.shown)
            .all(|(a, b)| a == b || (status(a) && status(b) && same_control(a, b)));
    if !keep {
        // SAFETY: the delegate owns the two menus for this render pass.
        unsafe { menu_reset(view) };
    }
    for (submenu, rows) in [(false, &next), (true, &more)] {
        for (index, row) in rows.iter().enumerate().skip(usize::from(submenu)) {
            if keep && (submenu || context.shown[index] == *row) {
                continue;
            }
            let paused = matches!(row.kind, Kind::Transfer { paused: true, .. });
            let (kind, value) = match row.kind {
                Kind::Header => (0, 0),
                Kind::Connected => (1, 0),
                Kind::Active => (2, 0),
                Kind::Transfer { percent, .. } => (3, i32::from(percent)),
                Kind::Text => (4, 0),
                Kind::Item => (5, 0),
                Kind::More => (6, 0),
                Kind::Check(checked) => (7, i32::from(checked)),
                Kind::Destructive => (8, 0),
                Kind::Disabled => (9, 0),
                Kind::Separator => (10, 0),
            };
            let title = CString::new(row.title.as_str()).unwrap_or_default();
            let detail = CString::new(row.detail.as_str()).unwrap_or_default();
            // SAFETY: the calling view copies both strings before returning.
            unsafe {
                menu_row(
                    view,
                    kind,
                    title.as_ptr(),
                    detail.as_ptr(),
                    value,
                    paused,
                    index as i32,
                    row.action.is_some(),
                    submenu,
                    matches!(
                        row.action,
                        Some(
                            Action::Docs
                                | Action::UpdateNow
                                | Action::Updates
                                | Action::Login
                                | Action::Microphone
                        )
                    ),
                )
            };
        }
    }
    context.shown = next;
    context.more = more;
}

#[unsafe(no_mangle)]
unsafe extern "C" fn menu_activate(context: *mut c_void, index: c_int, submenu: bool) -> bool {
    // SAFETY: the menu retains the exact actions presented to the user.
    let Context { app, shown, more } = unsafe { &mut *context.cast::<Context>() };
    let rows = if submenu { more } else { shown };
    if let Some(action) = rows.get(index as usize).and_then(|row| row.action) {
        if submenu {
            app.activate(Action::Show(Page::More));
        }
        app.activate(action);
        if submenu && matches!(action, Action::Login | Action::Updates) {
            app.back();
        }
    }
    app.closed()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn menu_open(context: *mut c_void) {
    // SAFETY: called by AppKit before the next independent opening.
    let context = unsafe { &mut *context.cast::<Context>() };
    context.app.open();
}

#[unsafe(no_mangle)]
unsafe extern "C" fn menu_can_stop(context: *mut c_void) -> bool {
    // SAFETY: AppKit sends termination requests on the main thread.
    unsafe { &mut *context.cast::<Context>() }.app.can_stop()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn menu_shutdown(context: *mut c_void) {
    // SAFETY: called by AppKit before the application exits.
    unsafe { &mut *context.cast::<Context>() }.app.shutdown();
}
