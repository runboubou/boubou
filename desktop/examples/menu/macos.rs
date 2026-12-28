//! AppKit invokes the example on its main thread.
use super::{Kind, Preview};
use std::ffi::{CString, c_char, c_int, c_void};

unsafe extern "C" {
    fn preview_run(context: *mut c_void, icon: *const c_char);
    fn preview_row(
        view: *mut c_void,
        kind: c_int,
        title: *const c_char,
        detail: *const c_char,
        value: c_int,
        paused: bool,
        action: c_int,
    );
}

pub(super) fn run(mut app: Preview) {
    let icon = CString::new(concat!(env!("CARGO_MANIFEST_DIR"), "/windows/boubou.ico")).unwrap();
    // SAFETY: main thread, both arguments outlive the synchronous AppKit loop.
    unsafe { preview_run((&raw mut app).cast(), icon.as_ptr()) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn preview_render(context: *const c_void, view: *mut c_void) {
    // SAFETY: called synchronously by preview_run, outside button dispatch.
    let app = unsafe { &*context.cast::<Preview>() };
    for (index, row) in app.rows().into_iter().enumerate() {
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
        let title = CString::new(row.title).unwrap_or_default();
        let detail = CString::new(row.detail).unwrap_or_default();
        // SAFETY: the calling view is live. AppKit copies both strings immediately.
        unsafe {
            preview_row(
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
unsafe extern "C" fn preview_activate(context: *mut c_void, index: c_int) -> bool {
    // SAFETY: AppKit serializes actions and rendering on the main thread.
    let app = unsafe { &mut *context.cast::<Preview>() };
    if let Some(action) = app.rows().get(index as usize).and_then(|row| row.action) {
        app.activate(action);
    }
    app.closed()
}
