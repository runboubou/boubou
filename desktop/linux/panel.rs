//! A small GTK 3 window over the shared menu rows. GTK is loaded when the panel
//! opens, so the service, CLI and installer never need it.
use anyhow::{Result, ensure};
use boubou_desktop::{Action, Kind, Page, Row};
use std::{
    cell::RefCell,
    ffi::{CStr, CString, c_char, c_double, c_float, c_int, c_uint, c_ulong, c_void},
    mem::{ManuallyDrop, discriminant},
    ptr::{null, null_mut},
    time::{Duration, Instant},
};

/// Milliseconds between checks for rows that changed on their own.
const TICK: c_uint = 500;
/// The second half of a double-click must not press a control that just appeared,
/// such as Download.
const SETTLE: Duration = Duration::from_millis(500);
const WIDTH: c_int = 306;
const MAX_HEIGHT: c_int = 520;
const ESCAPE: c_uint = 0xff1b;
const STYLE: &CStr = c"
.panel { padding: 5px; border: 1px solid alpha(currentColor, 0.22); background: @theme_base_color; }
.panel label { font-size: 13px; }
.panel .ready { color: #168a3c; }
.panel .line { border: 0; box-shadow: none; }
.panel button.line:hover, .panel button.line:focus { background: alpha(currentColor, 0.08); }
.panel progressbar trough, .panel progressbar progress { min-height: 5px; border-radius: 3px; }
.panel progressbar progress { background: #1876d3; }
.panel separator { margin: 4px 10px; }
.panel progressbar { margin-top: 6px; }
.line { min-height: 21px; padding: 5px 10px; border-radius: 6px; }
.heading { font-weight: 700; }
.destructive { color: @error_color; }
.dot { min-width: 8px; min-height: 8px; border-radius: 4px; background: #168a3c; }
.active { box-shadow: 0 0 0 3px alpha(@success_color, 0.3); }
.offline { background: alpha(currentColor, 0.4); }
";

pub(super) enum Event {
    /// The person opened the panel.
    Open,
    Tick,
    /// An index into the rows `refresh` last returned.
    Click(usize),
    /// The window is hidden. The panel keeps running.
    Close,
}

/// Runs until the host exits. An empty row list keeps the panel hidden.
pub(super) fn show(
    hidden: bool,
    refresh: impl FnMut(Event) -> Result<Option<Vec<Row>>> + 'static,
) -> Result<()> {
    let gtk = Gtk::load()?;
    // SAFETY: GTK stays on this thread. The window and sources that hold `data`
    // are gone before `panel` moves.
    unsafe {
        // Wayland associates a window with its .desktop file by this ID.
        gtk.g_set_prgname(c"com.runboubou.boubou".as_ptr());
        ensure!(
            gtk.gtk_init_check(null_mut(), null_mut()) != 0,
            "GTK cannot open the display"
        );
        let css = gtk.gtk_css_provider_new();
        gtk.gtk_css_provider_load_from_data(css, STYLE.as_ptr(), -1, null_mut());
        gtk.gtk_style_context_add_provider_for_screen(gtk.gdk_screen_get_default(), css, 600);

        let window = gtk.gtk_window_new(0);
        gtk.gtk_window_set_title(window, c"BouBou".as_ptr());
        gtk.gtk_window_set_icon_name(window, c"boubou".as_ptr());
        gtk.gtk_window_set_position(window, 1); // CENTER
        gtk.gtk_window_set_resizable(window, 0);
        gtk.gtk_window_set_decorated(window, 0);
        let scroll = gtk.gtk_scrolled_window_new(null_mut(), null_mut());
        gtk.gtk_scrolled_window_set_policy(scroll, 2, 1); // NEVER, AUTOMATIC
        gtk.gtk_scrolled_window_set_propagate_natural_height(scroll, 1);
        gtk.gtk_scrolled_window_set_max_content_height(scroll, MAX_HEIGHT);
        gtk.gtk_container_add(window, scroll);
        let list = gtk.gtk_box_new(1, 0);
        gtk.style(list, c"panel");
        gtk.gtk_widget_set_size_request(list, WIDTH, -1);
        gtk.gtk_container_add(scroll, list);
        gtk.gtk_widget_show_all(scroll);

        let panel = Panel {
            gtk,
            window,
            list,
            view: RefCell::new(View {
                refresh: Box::new(refresh),
                rows: Vec::new(),
                lines: Vec::new(),
                end: None,
            }),
        };
        let gtk = &panel.gtk;
        let data = (&raw const panel).cast_mut().cast();
        gtk.connect(window, c"delete-event", on_close as *const c_void, data);
        gtk.connect(window, c"key-press-event", on_key as *const c_void, data);
        let timer = gtk.g_timeout_add(TICK, on_tick, data);
        gtk.connect(window, c"focus-out-event", on_close as *const c_void, data);
        if hidden {
            panel.send(Event::Tick);
        } else {
            panel.send(Event::Open);
        }
        while panel.view.borrow().end.is_none() {
            gtk.gtk_main_iteration();
        }
        gtk.g_source_remove(timer);
        gtk.gtk_widget_destroy(window);
        panel.view.into_inner().end.unwrap_or(Ok(()))
    }
}

type Widget = *mut c_void;

struct Panel {
    gtk: Gtk,
    window: Widget,
    list: Widget,
    view: RefCell<View>,
}

struct View {
    refresh: Box<dyn FnMut(Event) -> Result<Option<Vec<Row>>>>,
    rows: Vec<Row>,
    /// One for each row.
    lines: Vec<Line>,
    end: Option<Result<()>>,
}

/// The widgets a row does not use are null.
struct Line {
    root: Widget,
    title: Widget,
    detail: Widget,
    icon: Widget,
    progress: Widget,
    /// When this position last got a different action.
    since: Instant,
}

impl Panel {
    fn send(&self, event: Event) {
        // GTK also reports a click when `update` changes a check button.
        let Ok(mut view) = self.view.try_borrow_mut() else {
            return;
        };
        let view = &mut *view;
        let deliberate = !matches!(event, Event::Tick);
        match (view.refresh)(event) {
            Ok(Some(rows)) => {
                if rows.is_empty() {
                    // No widget or focus from a previous question may survive a close.
                    for line in view.lines.drain(..) {
                        unsafe { self.gtk.gtk_widget_destroy(line.root) };
                    }
                    view.rows.clear();
                    // SAFETY: the panel owns this window throughout the callback.
                    unsafe { self.gtk.gtk_widget_hide(self.window) };
                    return;
                }
                // A click also flips a check button before the host answers.
                if deliberate || rows != view.rows {
                    // A second launch reveals the hidden panel on a Tick.
                    // Give it the same safe initial focus as the first open.
                    // SAFETY: the window lives throughout this callback.
                    let reveal = unsafe { self.gtk.gtk_widget_get_visible(self.window) == 0 };
                    self.draw(view, rows, deliberate || reveal);
                    if reveal {
                        unsafe { self.gtk.gtk_window_present(self.window) };
                    }
                }
            }
            Ok(None) => view.end = Some(Ok(())),
            Err(error) => view.end = Some(Err(error)),
        }
    }

    fn close(&self) {
        // SAFETY: the window lives until `show` returns.
        unsafe {
            if self.gtk.gtk_widget_get_visible(self.window) == 0 {
                return;
            }
            self.gtk.gtk_widget_hide(self.window);
        }
        self.send(Event::Close);
    }

    fn click(&self, button: Widget) {
        let index = {
            let Ok(view) = self.view.try_borrow() else {
                return;
            };
            let Some(index) = view.lines.iter().position(|line| line.root == button) else {
                return;
            };
            if view.lines[index].since.elapsed() < SETTLE {
                drop(view);
                let view = self.view.borrow_mut();
                self.update(&view.lines[index], &view.rows[index]);
                return;
            }
            index
        };
        self.send(Event::Click(index));
    }

    /// Goes back like the row that offers it. The first page closes instead.
    fn escape(&self) {
        let back = {
            let rows = &self.view.borrow().rows;
            let home = rows.iter().any(|row| row.kind == Kind::More);
            rows.iter()
                .position(|row| {
                    matches!(row.action, Some(Action::Show(Page::Home | Page::Storage)))
                })
                .filter(|_| !home)
        };
        match back {
            Some(index) => self.send(Event::Click(index)),
            None => self.close(),
        }
    }

    fn draw(&self, view: &mut View, rows: Vec<Row>, deliberate: bool) {
        let gtk = &self.gtk;
        // Progress must not take away a button that is being pressed or read aloud.
        let keep = same_layout(&rows, &view.rows);
        let now = Instant::now();
        let since = |index: usize, row: &Row| match view.rows.get(index) {
            Some(old)
                if same_control(old.action, row.action)
                    && old.action.map(|a| discriminant(&a))
                        == row.action.map(|a| discriminant(&a)) =>
            {
                view.lines[index].since
            }
            _ => now,
        };
        let since: Vec<_> = rows
            .iter()
            .enumerate()
            .map(|(i, row)| since(i, row))
            .collect();
        if keep {
            for (line, since) in view.lines.iter_mut().zip(since) {
                line.since = since;
            }
        } else {
            // SAFETY: every line is a live child of this window.
            unsafe {
                let focused = gtk.gtk_window_get_focus(self.window);
                let focus = view.lines.iter().position(|line| line.root == focused);
                let focus = focus.and_then(|index| view.rows[index].action);
                for line in view.lines.drain(..) {
                    gtk.gtk_widget_destroy(line.root);
                }
                view.lines.extend(
                    rows.iter()
                        .zip(since)
                        .map(|(row, since)| self.line(row, since)),
                );
                // A control that vanished must not hand the next Enter to another app.
                let target = rows
                    .iter()
                    .position(|row| focus.is_some() && same_control(focus, row.action))
                    .or_else(|| {
                        rows.iter().position(|row| {
                            deliberate
                                && row.action.is_some()
                                && !matches!(row.action, Some(Action::Download(_)))
                        })
                    });
                let target = target.map_or(null_mut(), |index| view.lines[index].root);
                gtk.gtk_window_set_focus(self.window, target);
            }
        }
        for (line, row) in view.lines.iter().zip(&rows) {
            self.update(line, row);
        }
        view.rows = rows;
    }

    /// Adds the widgets that `update` fills in.
    fn line(&self, row: &Row, since: Instant) -> Line {
        let gtk = &self.gtk;
        let mut line = Line {
            root: null_mut(),
            title: null_mut(),
            detail: null_mut(),
            icon: null_mut(),
            progress: null_mut(),
            since,
        };
        // SAFETY: each new widget is owned by the parent it is added to.
        unsafe {
            if row.kind == Kind::Separator {
                line.root = gtk.gtk_separator_new(0);
                gtk.gtk_container_add(self.list, line.root);
                gtk.gtk_widget_show_all(line.root);
                return line;
            }
            line.root = if matches!(row.kind, Kind::Check(_)) {
                let check = gtk.gtk_check_button_new();
                gtk.gtk_widget_set_direction(check, 2); // Puts the box after the text.
                check
            } else if row.action.is_some() || row.kind == Kind::Disabled {
                let button = gtk.gtk_button_new();
                gtk.gtk_button_set_relief(button, 2); // NONE
                button
            } else {
                gtk.gtk_box_new(1, 0)
            };
            gtk.style(line.root, c"line");
            if row.action.is_some() {
                let data = (&raw const *self).cast_mut().cast();
                gtk.connect(line.root, c"clicked", on_click as *const c_void, data);
            } else if row.kind == Kind::Disabled {
                gtk.gtk_widget_set_sensitive(line.root, 0);
            }

            let body = gtk.gtk_box_new(1, 0);
            gtk.gtk_container_add(line.root, body);
            let across = gtk.gtk_box_new(0, 10);
            gtk.gtk_container_add(body, across);
            {
                line.title = gtk.gtk_label_new(null());
                gtk.gtk_label_set_xalign(line.title, 0.0);
                // The window's fixed width decides, not the length of the text.
                gtk.gtk_label_set_max_width_chars(
                    line.title,
                    if matches!(row.kind, Kind::Header | Kind::Text) {
                        31
                    } else {
                        1
                    },
                );
                gtk.gtk_widget_set_hexpand(line.title, 1);
                if matches!(row.kind, Kind::Header | Kind::Text) {
                    gtk.gtk_label_set_line_wrap(line.title, 1);
                    gtk.gtk_label_set_line_wrap_mode(line.title, 2); // WORD_CHAR
                } else {
                    gtk.gtk_label_set_ellipsize(line.title, 3); // END
                }
                match row.kind {
                    Kind::Header => gtk.style(line.title, c"heading"),
                    Kind::Destructive => gtk.style(line.title, c"destructive"),
                    _ => {}
                }
                gtk.gtk_container_add(across, line.title);
            }
            if matches!(row.kind, Kind::Connected | Kind::Active)
                || row.kind == Kind::Header && !row.detail.is_empty()
            {
                let dot = gtk.gtk_box_new(0, 0);
                gtk.style(dot, c"dot");
                if row.kind == Kind::Active {
                    gtk.style(dot, c"active");
                }
                if row.detail == "Offline" {
                    gtk.style(dot, c"offline");
                }
                gtk.gtk_widget_set_valign(dot, 3);
                gtk.gtk_container_add(across, dot);
            }
            if !row.detail.is_empty() {
                line.detail = gtk.gtk_label_new(null());
                gtk.gtk_label_set_ellipsize(line.detail, 3);
                gtk.gtk_label_set_max_width_chars(line.detail, 22);
                gtk.style(
                    line.detail,
                    if row.kind == Kind::Header && row.detail == "Ready" {
                        c"ready"
                    } else {
                        c"dim-label"
                    },
                );
                gtk.gtk_container_add(across, line.detail);
            }
            if matches!(row.kind, Kind::More | Kind::Transfer { .. }) {
                line.icon = gtk.gtk_image_new();
                gtk.gtk_container_add(across, line.icon);
            }
            if matches!(row.kind, Kind::Transfer { .. }) {
                line.progress = gtk.gtk_progress_bar_new();
                gtk.gtk_container_add(body, line.progress);
            }
            gtk.gtk_container_add(self.list, line.root);
            gtk.gtk_widget_show_all(line.root);
        }
        line
    }

    fn update(&self, line: &Line, row: &Row) {
        let gtk = &self.gtk;
        let text = |text: &str| CString::new(text).unwrap_or_default();
        // SAFETY: GTK copies the strings. `line` made these widgets for this kind of row.
        unsafe {
            if !line.title.is_null() {
                gtk.gtk_label_set_text(line.title, text(&row.title).as_ptr());
            }
            if !line.detail.is_null() {
                gtk.gtk_label_set_text(line.detail, text(&row.detail).as_ptr());
            }
            let icon = match row.kind {
                Kind::More => Some(c"go-next-symbolic"),
                Kind::Transfer { paused: true, .. } => Some(c"media-playback-start-symbolic"),
                Kind::Transfer { .. } => Some(c"media-playback-pause-symbolic"),
                _ => None,
            };
            if let Some(icon) = icon {
                gtk.gtk_image_set_from_icon_name(line.icon, icon.as_ptr(), 1); // MENU
            }
            if let Kind::Check(checked) = row.kind {
                gtk.gtk_toggle_button_set_active(line.root, checked.into());
            }
            if let Kind::Transfer { percent, .. } = row.kind {
                gtk.gtk_progress_bar_set_fraction(line.progress, f64::from(percent) / 100.0);
            }
            if row.action.is_some() {
                let verb = match row.kind {
                    Kind::Transfer { paused: true, .. } => "Resume ",
                    Kind::Transfer { .. } => "Pause ",
                    _ => "",
                };
                let name = format!("{verb}{} {}", row.title, row.detail);
                gtk.atk_object_set_name(
                    gtk.gtk_widget_get_accessible(line.root),
                    text(name.trim()).as_ptr(),
                );
            }
        }
    }
}

/// Pausing and resuming one download is one control, whatever its current token.
fn same_control(a: Option<Action>, b: Option<Action>) -> bool {
    a == b || a.zip(b).is_some_and(|(a, b)| a.same_control(b))
}

/// Whether every widget can stay and keep its action.
fn same_layout(new: &[Row], old: &[Row]) -> bool {
    new.len() == old.len()
        && new.iter().zip(old).all(|(new, old)| {
            discriminant(&new.kind) == discriminant(&old.kind)
                && new.detail.is_empty() == old.detail.is_empty()
                && (new.kind != Kind::Header || new.detail == old.detail)
                && same_control(new.action, old.action)
        })
}

/// # Safety
/// `data` is the panel that `show` registered.
unsafe fn panel<'a>(data: *mut c_void) -> &'a Panel {
    // SAFETY: `show` keeps the panel in place while GTK can call back.
    unsafe { &*data.cast::<Panel>() }
}

unsafe extern "C" fn on_click(button: Widget, data: *mut c_void) {
    // SAFETY: registered by `Panel::line`.
    unsafe { panel(data) }.click(button);
}

unsafe extern "C" fn on_close(_: Widget, _: *mut c_void, data: *mut c_void) -> c_int {
    // SAFETY: registered by `show`.
    unsafe { panel(data) }.close();
    1
}

unsafe extern "C" fn on_key(_: Widget, event: *mut c_void, data: *mut c_void) -> c_int {
    // SAFETY: registered by `show`. GTK passes a live key event.
    let panel = unsafe { panel(data) };
    let mut key = 0;
    // SAFETY: as above.
    unsafe { panel.gtk.gdk_event_get_keyval(event, &mut key) };
    if key != ESCAPE {
        return 0;
    }
    panel.escape();
    1
}

unsafe extern "C" fn on_tick(data: *mut c_void) -> c_int {
    // SAFETY: registered by `show`.
    unsafe { panel(data) }.send(Event::Tick);
    1
}

type Source = unsafe extern "C" fn(*mut c_void) -> c_int;

macro_rules! gtk {
    ($(fn $name:ident($($arg:ident: $type:ty),*) $(-> $output:ty)?;)*) => {
        struct Gtk {
            $($name: unsafe extern "C" fn($($type),*) $(-> $output)?,)*
        }

        impl Gtk {
            fn load() -> Result<Self> {
                // SAFETY: these are the GTK 3.22 signatures. Its symbols include those of
                // the libraries it links. GLib cannot be unloaded.
                unsafe {
                    let library = ManuallyDrop::new(libloading::Library::new("libgtk-3.so.0")?);
                    Ok(Self { $($name: *library.get(stringify!($name))?,)* })
                }
            }

            $(unsafe fn $name(&self, $($arg: $type),*) $(-> $output)? {
                // SAFETY: the caller passes live GTK objects on the GTK thread.
                unsafe { (self.$name)($($arg),*) }
            })*
        }
    };
}

gtk! {
    fn atk_object_set_name(object: *mut c_void, name: *const c_char);
    fn g_set_prgname(name: *const c_char);
    fn g_signal_connect_data(
        object: *mut c_void, signal: *const c_char, handler: *const c_void,
        data: *mut c_void, destroy: *const c_void, flags: c_uint
    ) -> c_ulong;
    fn g_source_remove(source: c_uint) -> c_int;
    fn g_timeout_add(interval: c_uint, handler: Source, data: *mut c_void) -> c_uint;
    fn gdk_event_get_keyval(event: *const c_void, key: *mut c_uint) -> c_int;
    fn gdk_screen_get_default() -> *mut c_void;
    fn gtk_box_new(orientation: c_int, spacing: c_int) -> Widget;
    fn gtk_button_new() -> Widget;
    fn gtk_button_set_relief(button: Widget, relief: c_int);
    fn gtk_check_button_new() -> Widget;
    fn gtk_container_add(container: Widget, child: Widget);
    fn gtk_css_provider_load_from_data(
        css: *mut c_void, data: *const c_char, length: isize, error: *mut *mut c_void
    ) -> c_int;
    fn gtk_css_provider_new() -> *mut c_void;
    fn gtk_image_new() -> Widget;
    fn gtk_image_set_from_icon_name(image: Widget, name: *const c_char, size: c_int);
    fn gtk_init_check(count: *mut c_int, arguments: *mut *mut *mut c_char) -> c_int;
    fn gtk_label_new(text: *const c_char) -> Widget;
    fn gtk_label_set_ellipsize(label: Widget, mode: c_int);
    fn gtk_label_set_line_wrap(label: Widget, wrap: c_int);
    fn gtk_label_set_line_wrap_mode(label: Widget, mode: c_int);
    fn gtk_label_set_max_width_chars(label: Widget, count: c_int);
    fn gtk_label_set_text(label: Widget, text: *const c_char);
    fn gtk_label_set_xalign(label: Widget, align: c_float);
    fn gtk_main_iteration() -> c_int;
    fn gtk_progress_bar_new() -> Widget;
    fn gtk_progress_bar_set_fraction(bar: Widget, fraction: c_double);
    fn gtk_scrolled_window_new(horizontal: *mut c_void, vertical: *mut c_void) -> Widget;
    fn gtk_scrolled_window_set_max_content_height(scroll: Widget, height: c_int);
    fn gtk_scrolled_window_set_policy(scroll: Widget, horizontal: c_int, vertical: c_int);
    fn gtk_scrolled_window_set_propagate_natural_height(scroll: Widget, propagate: c_int);
    fn gtk_separator_new(orientation: c_int) -> Widget;
    fn gtk_style_context_add_class(style: *mut c_void, class: *const c_char);
    fn gtk_style_context_add_provider_for_screen(
        screen: *mut c_void, css: *mut c_void, priority: c_uint
    );
    fn gtk_toggle_button_set_active(button: Widget, active: c_int);
    fn gtk_widget_destroy(widget: Widget);
    fn gtk_widget_get_accessible(widget: Widget) -> *mut c_void;
    fn gtk_widget_get_style_context(widget: Widget) -> *mut c_void;
    fn gtk_widget_hide(widget: Widget);
    fn gtk_widget_set_direction(widget: Widget, direction: c_int);
    fn gtk_widget_set_hexpand(widget: Widget, expand: c_int);
    fn gtk_widget_set_sensitive(widget: Widget, sensitive: c_int);
    fn gtk_widget_set_size_request(widget: Widget, width: c_int, height: c_int);
    fn gtk_widget_set_valign(widget: Widget, align: c_int);
    fn gtk_widget_show_all(widget: Widget);
    fn gtk_window_get_focus(window: Widget) -> Widget;
    fn gtk_window_new(kind: c_int) -> Widget;
    fn gtk_window_present(window: Widget);
    fn gtk_window_set_focus(window: Widget, focus: Widget);
    fn gtk_window_set_icon_name(window: Widget, name: *const c_char);
    fn gtk_window_set_position(window: Widget, position: c_int);
    fn gtk_window_set_resizable(window: Widget, resizable: c_int);
    fn gtk_window_set_decorated(window: Widget, decorated:c_int);
    fn gtk_widget_get_visible(widget: Widget) -> c_int;
    fn gtk_window_set_title(window: Widget, title: *const c_char);
}

impl Gtk {
    unsafe fn connect(
        &self,
        widget: Widget,
        signal: &CStr,
        handler: *const c_void,
        data: *mut c_void,
    ) {
        // SAFETY: the caller pairs the signal with its handler type.
        unsafe { self.g_signal_connect_data(widget, signal.as_ptr(), handler, data, null(), 0) };
    }

    unsafe fn style(&self, widget: Widget, class: &CStr) {
        // SAFETY: the caller passes a live widget.
        unsafe {
            let style = self.gtk_widget_get_style_context(widget);
            self.gtk_style_context_add_class(style, class.as_ptr());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use boubou_desktop::{Activity, Client, Menu};

    fn rows(token: u64, operation: u64, activity: Activity) -> Vec<Row> {
        let mut client = Client::new(token, "Audiobook Reader", activity);
        client.operation = Some(operation);
        let mut menu = Menu::default();
        menu.clients.push(client);
        menu.rows()
    }

    #[test]
    fn a_button_stays_only_for_its_own_operation() {
        let transfer = |done, paused| Activity::Transfer {
            done,
            total: 100,
            paused,
        };
        let shown = rows(1, 7, transfer(10, false));
        assert!(same_layout(&rows(2, 7, transfer(20, true)), &shown));
        assert!(!same_layout(&rows(1, 8, transfer(10, false)), &shown));
        let asked = rows(1, 7, Activity::Permission(100));
        assert!(!same_layout(&rows(2, 7, Activity::Permission(200)), &asked));
        assert!(!same_layout(&shown, &asked));
    }
}
