//! AppKit owns both the menu and its last rendered actions on the main thread.
use super::{App, Kind, Row};
use std::ffi::{CString, c_char, c_int, c_void};

unsafe extern "C" {
    fn menu_run(context: *mut c_void, svg: *const u8, length: usize, preview: bool);
    fn menu_row(
        view: *mut c_void,
        kind: c_int,
        title: *const c_char,
        detail: *const c_char,
        value: c_int,
        paused: bool,
        action: c_int,
    );
}

struct Context<'a> {
    app: &'a mut dyn App,
    shown: Vec<Row>,
}

pub fn run(app: &mut dyn App, preview: bool) {
    let icon = include_bytes!("../macos/MenuTemplate.svg");
    let mut context = Context {
        app,
        shown: Vec::new(),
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
unsafe extern "C" fn menu_changed(context: *mut c_void) -> bool {
    // SAFETY: menu_run serializes snapshots and actions on the main thread.
    let context = unsafe { &mut *context.cast::<Context>() };
    let next = context.app.rows();
    if next == context.shown {
        return false;
    }
    context.shown = next;
    true
}

#[unsafe(no_mangle)]
unsafe extern "C" fn menu_render(context: *const c_void, view: *mut c_void) {
    // SAFETY: the view synchronously requests rows from the current context.
    let context = unsafe { &*context.cast::<Context>() };
    for (index, row) in context.shown.iter().enumerate() {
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
            Kind::Reconnect => (11, 0),
        };
        let action = if row.action.is_some() {
            index as i32
        } else {
            -1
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
                action,
            )
        };
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn menu_activate(context: *mut c_void, index: c_int) -> bool {
    // SAFETY: no render or other button dispatch can overlap this call.
    let Context { app, shown } = unsafe { &mut *context.cast::<Context>() };
    match index {
        -1 => return !app.back(),
        -2 => app.quit(),
        -4 => app.shutdown(),
        -3 => while app.back() {},
        _ => {
            if let Some(action) = shown.get(index as usize).and_then(|row| row.action) {
                app.activate(action);
            }
        }
    }
    app.closed()
}
