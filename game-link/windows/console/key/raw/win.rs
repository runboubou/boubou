//! Raw keyboard and mouse input for the desktop app's talk key (#181 §3.6). The
//! key thread keeps a hidden message-only window that takes reports with
//! `RIDEV_INPUTSINK` while the caller allows it, so the talk key reaches BouBou
//! while the game is in front. Input is only read: nothing is suppressed or
//! injected.

use super::super::{Link, watch};
use super::{EXTENDED, Keyboard, Message, Reader, Report, decode, decode_mouse};
use crate::link::app::Button;
use std::cell::Cell;
use std::io;
use std::mem;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr;
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Duration;
use windows_sys::Win32::Foundation::{
    ERROR_CLASS_ALREADY_EXISTS, HANDLE, HWND, LPARAM, LRESULT, WAIT_FAILED, WPARAM,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, SYNCHRONIZATION_SYNCHRONIZE,
    SetWaitableTimer, TIMER_MODIFY_STATE,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetKeyboardLayout, MAPVK_VSC_TO_VK_EX, MapVirtualKeyExW, VK_ADD, VK_DECIMAL,
    VK_LBUTTON, VK_MBUTTON, VK_NUMPAD0, VK_NUMPAD1, VK_NUMPAD2, VK_NUMPAD3, VK_NUMPAD4, VK_NUMPAD5,
    VK_NUMPAD6, VK_NUMPAD7, VK_NUMPAD8, VK_NUMPAD9, VK_RBUTTON, VK_SUBTRACT, VK_XBUTTON1,
    VK_XBUTTON2,
};
use windows_sys::Win32::UI::Input::{
    GetRawInputData, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER, RAWKEYBOARD, RID_INPUT,
    RIDEV_DEVNOTIFY, RIDEV_INPUTSINK, RIDEV_REMOVE, RIM_TYPEKEYBOARD, RIM_TYPEMOUSE,
    RegisterRawInputDevices,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetForegroundWindow,
    GetWindowThreadProcessId, HWND_MESSAGE, MSG, MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx,
    PM_REMOVE, PeekMessageW, QS_ALLINPUT, RegisterClassExW, WM_INPUT, WM_INPUT_DEVICE_CHANGE,
    WNDCLASSEXW,
};

const CLASS: &str = "BouBou.TalkKey";
/// The generic desktop usage page, and its mouse and keyboard usages.
const GENERIC: u16 = 0x01;
const MOUSE: u16 = 0x02;
const KEYBOARD: u16 = 0x06;
/// The longest wait in milliseconds, so a wait never becomes endless.
const LONGEST: u32 = 1_000;

thread_local! {
    /// A keyboard or mouse came or went since this thread's window last looked.
    static CHANGED: Cell<bool> = const { Cell::new(false) };
}

/// Starts the desktop app's key thread. It takes raw input only while `allowed`
/// names a key, which the caller does only while the linked game is in front and
/// may take held speech, and ends once the console drops its `Keys` or Windows
/// keeps refusing that input. A process has one raw input target, so join the
/// previous key thread before starting another.
pub(in crate::windows) fn spawn(
    link: Link,
    allowed: impl FnMut() -> Option<Button> + Send + 'static,
) -> io::Result<JoinHandle<()>> {
    let (opened, open) = mpsc::sync_channel(1);
    let thread = thread::Builder::new()
        .name("talk key".into())
        .spawn(move || {
            let mut allowed = allowed;
            let window = match Window::open() {
                Ok(window) => window,
                Err(error) => {
                    let _ = opened.send(Err(error));
                    return;
                }
            };
            let _ = opened.send(Ok(()));
            let mut reader = Reader::new(window);
            let alarm = Alarm::new();
            watch(
                || reader.read(&mut allowed),
                |period| alarm.wait(period),
                &link,
            );
        })?;
    match open.recv() {
        Ok(Ok(())) => Ok(thread),
        Ok(Err(error)) => {
            let _ = thread.join();
            Err(error)
        }
        Err(_) => {
            let _ = thread.join();
            Err(io::Error::other(
                "the talk key thread ended before its window opened",
            ))
        }
    }
}

/// Ends the key thread's waits on time. A wait's own timeout ends on the system
/// clock tick, 15.6 ms apart by default, which would make a read find the key
/// up long before a press and blur when the press began.
struct Alarm {
    /// A high-resolution timer. Without one, waits end on the tick.
    timer: Option<OwnedHandle>,
}

impl Alarm {
    fn new() -> Self {
        // SAFETY: a timer needs neither attributes nor a name. Waiting on it
        // and setting it are the two rights asked for.
        let timer = unsafe {
            CreateWaitableTimerExW(
                ptr::null(),
                ptr::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                SYNCHRONIZATION_SYNCHRONIZE | TIMER_MODIFY_STATE,
            )
        };
        Self {
            // SAFETY: the call returned a new handle that nothing else owns.
            timer: (!timer.is_null()).then(|| unsafe { OwnedHandle::from_raw_handle(timer) }),
        }
    }

    /// Waits for input on this thread for at most about `period`.
    fn wait(&self, period: Duration) {
        let timer = self.start(period);
        let millis =
            u32::try_from(period.as_millis()).map_or(LONGEST, |millis| millis.min(LONGEST));
        // SAFETY: the slice holds the timer, which `self` keeps open, or nothing.
        // Input and the timeout end the wait too.
        let woke = unsafe {
            MsgWaitForMultipleObjectsEx(
                timer.as_slice().len() as u32,
                timer.as_slice().as_ptr(),
                millis,
                QS_ALLINPUT,
                MWMO_INPUTAVAILABLE,
            )
        };
        if woke == WAIT_FAILED {
            thread::sleep(period);
        }
    }

    /// Starts the timer over. `None` if there is no timer or Windows refuses.
    fn start(&self, period: Duration) -> Option<HANDLE> {
        let timer = self.timer.as_ref()?.as_raw_handle();
        // A negative time counts from now, in units of 100 ns.
        let due = -i64::try_from(period.as_nanos() / 100).ok()?;
        // SAFETY: the timer is open, `due` outlives the call, and no routine
        // runs at the end.
        let started = unsafe { SetWaitableTimer(timer, &due, 0, None, ptr::null(), 0) != 0 };
        started.then_some(timer)
    }
}

/// The window procedure. It records a device change here because Windows may
/// send the message rather than post it, and a sent message never comes out of
/// `PeekMessageW`.
unsafe extern "system" fn procedure(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == WM_INPUT_DEVICE_CHANGE {
        CHANGED.set(true);
    }
    // SAFETY: the arguments are the ones this procedure was called with.
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

/// A hidden message-only window on the key thread that takes raw input.
struct Window {
    handle: HWND,
    /// The key that the last start was for.
    button: Option<Button>,
    /// Reports go to this window.
    on: bool,
}

impl Window {
    fn open() -> io::Result<Self> {
        let class = wide(CLASS);
        // SAFETY: the class name is NUL-terminated and outlives the calls, the
        // structure has its declared size, and `procedure` has the window
        // procedure's signature.
        unsafe {
            let instance = GetModuleHandleW(ptr::null());
            let window_class = WNDCLASSEXW {
                cbSize: mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(procedure),
                hInstance: instance,
                lpszClassName: class.as_ptr(),
                ..mem::zeroed()
            };
            // Every key thread opens a window of this class.
            if RegisterClassExW(&window_class) == 0 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(ERROR_CLASS_ALREADY_EXISTS as i32) {
                    return Err(error);
                }
            }
            let handle = CreateWindowExW(
                0,
                class.as_ptr(),
                ptr::null(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                ptr::null_mut(),
                instance,
                ptr::null(),
            );
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            Ok(Self {
                handle,
                button: None,
                on: false,
            })
        }
    }
}

impl Keyboard for Window {
    fn start(&mut self, button: Button) -> bool {
        let started = device(button, RIDEV_INPUTSINK | RIDEV_DEVNOTIFY, self.handle);
        // A refusal leaves an earlier registration in place.
        if started {
            self.button = Some(button);
            self.on = true;
        }
        started
    }

    fn stop(&mut self) -> bool {
        // A removal names no window.
        let stopped =
            (self.button).is_none_or(|button| device(button, RIDEV_REMOVE, ptr::null_mut()));
        self.on &= !stopped;
        stopped
    }

    fn held(&self) -> bool {
        // SAFETY: GetAsyncKeyState takes a virtual-key code and reads key
        // state. The most significant bit is set while the key is down.
        let down = |key| unsafe { GetAsyncKeyState(key) < 0 };
        (self.button).is_some_and(|button| down(virtual_key(button)) || down(digit(button)))
    }

    fn take(&mut self) -> Option<Message> {
        // Looking for a message also runs the procedure for sent ones.
        let next = message(self.button);
        let changed = CHANGED.replace(false);
        if !changed && next.is_none() {
            return None;
        }
        Some(Message {
            changed,
            report: next.flatten(),
        })
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        if self.on {
            self.stop();
        }
        // SAFETY: this thread created the window and destroys it once.
        unsafe { DestroyWindow(self.handle) };
    }
}

/// The virtual key of a mouse button, or the one that a scan code has in the
/// layout of the app in front. That of Right Ctrl need not be `VK_RCONTROL`:
/// Canadian Multilingual Standard makes it `VK_OEM_8`, and Korean 101 type A
/// `VK_HANJA`. It is 0, which is never down, if the layout has none.
fn virtual_key(button: Button) -> i32 {
    let key = match button {
        Button::Mouse(number) => {
            let keys = [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON, VK_XBUTTON1, VK_XBUTTON2];
            return i32::from(keys[usize::from(number) - 1]);
        }
        Button::Key(key) => key,
    };
    let prefix = if key & EXTENDED == 0 { 0 } else { 0xE000 };
    let scan = prefix | u32::from(key & !EXTENDED);
    // SAFETY: the calls only read window and keyboard layout state. A null
    // window or process pointer is allowed, and thread 0 is this thread.
    unsafe {
        let thread = GetWindowThreadProcessId(GetForegroundWindow(), ptr::null_mut());
        MapVirtualKeyExW(scan, MAPVK_VSC_TO_VK_EX, GetKeyboardLayout(thread)) as i32
    }
}

/// The virtual key of a number pad key while Num Lock is on. `MapVirtualKeyExW` only
/// names the one it has while Num Lock is off. It is 0, which is never down, for every
/// other key.
fn digit(button: Button) -> i32 {
    /// From scan code 0x47.
    const PAD: [u16; 13] = [
        VK_NUMPAD7,
        VK_NUMPAD8,
        VK_NUMPAD9,
        VK_SUBTRACT,
        VK_NUMPAD4,
        VK_NUMPAD5,
        VK_NUMPAD6,
        VK_ADD,
        VK_NUMPAD1,
        VK_NUMPAD2,
        VK_NUMPAD3,
        VK_NUMPAD0,
        VK_DECIMAL,
    ];
    match button {
        Button::Key(key @ 0x47..=0x53) => i32::from(PAD[usize::from(key - 0x47)]),
        _ => 0,
    }
}

/// Points this process's reports from the keyboard or the mouse, whichever has
/// `button`, at `target`, or removes them.
fn device(button: Button, flags: u32, target: HWND) -> bool {
    let device = RAWINPUTDEVICE {
        usUsagePage: GENERIC,
        usUsage: match button {
            Button::Key(_) => KEYBOARD,
            Button::Mouse(_) => MOUSE,
        },
        dwFlags: flags,
        hwndTarget: target,
    };
    // SAFETY: one device of the declared size.
    unsafe { RegisterRawInputDevices(&device, 1, mem::size_of::<RAWINPUTDEVICE>() as u32) != 0 }
}

/// The next message of this thread: `Some(None)` for one that says nothing
/// about the talk key.
fn message(button: Option<Button>) -> Option<Option<Report>> {
    let mut message = MSG::default();
    // SAFETY: PeekMessageW fills the MSG. The report is read before
    // DispatchMessageW, whose default procedure frees it.
    unsafe {
        if PeekMessageW(&mut message, ptr::null_mut(), 0, 0, PM_REMOVE) == 0 {
            return None;
        }
        let report = match message.message {
            WM_INPUT => button.and_then(|button| report(button, message.lParam as HRAWINPUT)),
            _ => None,
        };
        DispatchMessageW(&message);
        Some(report)
    }
}

/// The talk key in one raw input report. A report that cannot be read may hide
/// a keystroke.
fn report(button: Button, input: HRAWINPUT) -> Option<Report> {
    let mut data = RAWINPUT::default();
    let mut size = mem::size_of::<RAWINPUT>() as u32;
    let header = mem::size_of::<RAWINPUTHEADER>();
    // SAFETY: the buffer is a RAWINPUT of the size passed, and the handle came
    // with WM_INPUT on this thread.
    let read = unsafe {
        GetRawInputData(
            input,
            RID_INPUT,
            (&raw mut data).cast(),
            &mut size,
            header as u32,
        )
    };
    if read == u32::MAX || (read as usize) < header + mem::size_of::<RAWKEYBOARD>() {
        return Some(Report::Unknown);
    }
    // SAFETY: the header says which data the report holds.
    unsafe {
        match data.header.dwType {
            RIM_TYPEKEYBOARD => {
                let keyboard = data.data.keyboard;
                decode(button, keyboard.MakeCode, keyboard.Flags)
            }
            RIM_TYPEMOUSE => {
                decode_mouse(button, data.data.mouse.Anonymous.Anonymous.usButtonFlags)
            }
            _ => None,
        }
    }
}

/// UTF-16 with the terminating NUL that Windows expects.
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

#[cfg(test)]
mod tests {
    use super::super::super::super::held::Edge;
    use super::super::super::{Keys, link};
    use super::super::{BREAK, E0, E1};
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
    use std::time::Instant;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
        KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT,
        SendInput, VK_LCONTROL, VK_RCONTROL, VK_V,
    };
    use windows_sys::Win32::UI::Input::{GetRegisteredRawInputDevices, RIDEV_NOLEGACY};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        PostMessageW, RI_KEY_BREAK, RI_KEY_E0, RI_KEY_E1, SendMessageW,
    };

    const LEFT_CTRL: Button = Button::Key(0x1D);
    const RIGHT_CTRL: Button = Button::Key(0x1D | EXTENDED);

    /// A process has one raw input target, so tests that set it take turns.
    static RAW: Mutex<()> = Mutex::new(());

    fn raw() -> MutexGuard<'static, ()> {
        RAW.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Where this process's keyboard reports go, with the flags asked for.
    fn registered() -> Option<(HWND, u32)> {
        registered_for(KEYBOARD)
    }

    fn registered_for(usage: u16) -> Option<(HWND, u32)> {
        let mut devices = [RAWINPUTDEVICE::default(); 16];
        let mut count = devices.len() as u32;
        // SAFETY: the buffer holds `count` devices of the declared size.
        let found = unsafe {
            GetRegisteredRawInputDevices(
                devices.as_mut_ptr(),
                &mut count,
                mem::size_of::<RAWINPUTDEVICE>() as u32,
            )
        };
        assert_ne!(found, u32::MAX, "{}", io::Error::last_os_error());
        devices[..found as usize]
            .iter()
            .find(|device| device.usUsagePage == GENERIC && device.usUsage == usage)
            .map(|device| (device.hwndTarget, device.dwFlags))
    }

    /// Polls `done` for up to two seconds.
    fn until(mut done: impl FnMut() -> bool) -> bool {
        let end = Instant::now() + Duration::from_secs(2);
        while Instant::now() < end {
            if done() {
                return true;
            }
            thread::sleep(Duration::from_millis(5));
        }
        done()
    }

    /// A key held down by its injected scan code, or a side button of the mouse, and
    /// released on drop, even when a test fails.
    struct Pressed(Button);

    impl Pressed {
        fn new(button: Button) -> Self {
            assert!(
                inject(button, false),
                "SendInput: {}",
                io::Error::last_os_error()
            );
            Self(button)
        }
    }

    impl Drop for Pressed {
        fn drop(&mut self) {
            inject(self.0, true);
        }
    }

    fn inject(button: Button, up: bool) -> bool {
        let input = match button {
            Button::Key(key) => {
                let mut flags = KEYEVENTF_SCANCODE;
                if key & EXTENDED != 0 {
                    flags |= KEYEVENTF_EXTENDEDKEY;
                }
                if up {
                    flags |= KEYEVENTF_KEYUP;
                }
                INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wScan: u16::from(key & !EXTENDED),
                            dwFlags: flags,
                            ..Default::default()
                        },
                    },
                }
            }
            Button::Mouse(number) => INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        // `XBUTTON1` or `XBUTTON2`.
                        mouseData: u32::from(number) - 3,
                        dwFlags: if up {
                            MOUSEEVENTF_XUP
                        } else {
                            MOUSEEVENTF_XDOWN
                        },
                        ..Default::default()
                    },
                },
            },
        };
        // SAFETY: one input of the declared size.
        unsafe { SendInput(1, &input, mem::size_of::<INPUT>() as i32) == 1 }
    }

    /// The default timer ends a wait on the 15.6 ms system tick instead.
    #[test]
    fn a_wait_lasts_about_the_poll_period() {
        const PERIOD: Duration = Duration::from_millis(4);
        let alarm = Alarm::new();
        let mut waits: Vec<Duration> = (0..51)
            .map(|_| {
                let start = Instant::now();
                alarm.wait(PERIOD);
                start.elapsed()
            })
            .collect();
        waits.sort_unstable();
        // The median ignores the odd wait that a busy machine stretches.
        let median = waits[waits.len() / 2];
        assert!(
            (Duration::from_millis(3)..Duration::from_millis(8)).contains(&median),
            "{waits:?}"
        );
    }

    /// The edges the console sees within `span`, up to the end of a hold.
    fn edges(keys: &mut Keys, span: Duration) -> Vec<Edge> {
        let end = Instant::now() + span;
        let mut edges = Vec::new();
        while Instant::now() < end && edges.len() < 4 {
            match keys.edge(Instant::now()) {
                Some(edge) => {
                    edges.push(edge);
                    if matches!(edge, Edge::Release(_) | Edge::Lost) {
                        break;
                    }
                }
                None => thread::sleep(Duration::from_millis(5)),
            }
        }
        edges
    }

    #[test]
    fn decode_reads_the_flags_windows_sets() {
        assert_eq!(u32::from(BREAK), RI_KEY_BREAK);
        assert_eq!(u32::from(E0), RI_KEY_E0);
        assert_eq!(u32::from(E1), RI_KEY_E1);
    }

    /// The test machine has a US layout.
    #[test]
    fn a_key_or_mouse_button_maps_to_its_virtual_key() {
        for (button, key) in [
            (RIGHT_CTRL, VK_RCONTROL),
            (LEFT_CTRL, VK_LCONTROL),
            (Button::Key(0x2F), VK_V),
            (Button::Mouse(1), VK_LBUTTON),
            (Button::Mouse(5), VK_XBUTTON2),
        ] {
            assert_eq!(virtual_key(button), i32::from(key), "{button:?}");
        }
    }

    #[test]
    fn the_state_of_a_number_pad_key_is_read_with_num_lock_on_and_off() {
        const NUM_LOCK: Button = Button::Key(0x45);
        let _raw = raw();
        let mut window = Window::open().unwrap();
        // The second press of Num Lock puts it back.
        for _ in 0..2 {
            for button in (0x47..=0x53).map(Button::Key) {
                window.button = Some(button);
                assert!(!window.held(), "{button:?}");
                let pressed = Pressed::new(button);
                let seen = until(|| window.held());
                drop(pressed);
                assert!(seen, "{button:?}");
                assert!(until(|| !window.held()), "{button:?}");
            }
            Pressed::new(NUM_LOCK);
        }
    }

    #[test]
    fn the_key_thread_opens_its_window_and_ends_once_the_console_lets_go() {
        let (link, keys) = link();
        let thread = spawn(link, || None).unwrap();
        assert_eq!(thread.thread().name(), Some("talk key"));
        drop(keys);
        thread.join().unwrap();
    }

    #[test]
    fn raw_input_is_on_only_between_start_and_stop() {
        let _raw = raw();
        let mut window = Window::open().unwrap();
        // The class is registered by now, which opening again accepts.
        drop(Window::open().unwrap());
        assert_eq!(registered(), None);
        assert!(window.start(RIGHT_CTRL));
        let (target, flags) = registered().unwrap();
        assert_eq!(target, window.handle);
        assert_ne!(flags & RIDEV_INPUTSINK, 0);
        // Windows does not report RIDEV_DEVNOTIFY back, so it goes unchecked.
        // Nothing is suppressed.
        assert_eq!(flags & RIDEV_NOLEGACY, 0);
        assert!(window.stop());
        assert_eq!(registered(), None);
        // The mouse, whose moves are many, only for one of its buttons.
        assert_eq!(registered_for(MOUSE), None);
        assert!(window.start(Button::Mouse(4)));
        assert_eq!(registered_for(MOUSE).unwrap().0, window.handle);
        assert_eq!(registered(), None);
        assert!(window.stop());
        assert_eq!(registered_for(MOUSE), None);
        assert!(window.start(RIGHT_CTRL));
        drop(window);
        assert_eq!(registered(), None);
    }

    #[test]
    fn the_key_thread_takes_raw_input_only_while_allowed_and_lets_go_at_the_end() {
        let _raw = raw();
        let allowed = Arc::new(AtomicBool::new(false));
        let asked = Arc::clone(&allowed);
        let (link, keys) = link();
        let thread = spawn(link, move || {
            asked.load(Ordering::Relaxed).then_some(RIGHT_CTRL)
        })
        .unwrap();
        thread::sleep(Duration::from_millis(200));
        assert_eq!(registered(), None);
        allowed.store(true, Ordering::Relaxed);
        assert!(until(|| registered().is_some()));
        allowed.store(false, Ordering::Relaxed);
        assert!(until(|| registered().is_none()));
        allowed.store(true, Ordering::Relaxed);
        assert!(until(|| registered().is_some()));
        drop(keys);
        thread.join().unwrap();
        assert_eq!(registered(), None);
    }

    #[test]
    fn a_keyboard_change_loses_the_hold_whether_sent_or_posted() {
        let _raw = raw();
        let (link, mut keys) = link();
        let lost = Arc::clone(&link.lost);
        let thread = spawn(link, || Some(RIGHT_CTRL)).unwrap();
        assert!(until(|| registered().is_some()));
        let (window, _) = registered().unwrap();

        for posted in [false, true] {
            // Let the gate see the key up.
            thread::sleep(Duration::from_millis(200));
            assert!(
                !lost.load(Ordering::Acquire),
                "registration revoked the grant"
            );
            let right = Pressed::new(RIGHT_CTRL);
            let mut seen = None;
            assert!(until(|| {
                seen = keys.edge(Instant::now());
                seen.is_some()
            }));
            assert!(matches!(seen, Some(Edge::Press(_))), "{seen:?}");
            // SAFETY: the window lives until the key thread is joined, and the
            // message carries no pointers.
            unsafe {
                if posted {
                    assert_ne!(PostMessageW(window, WM_INPUT_DEVICE_CHANGE, 0, 0), 0);
                } else {
                    SendMessageW(window, WM_INPUT_DEVICE_CHANGE, 0, 0);
                }
            }
            let seen = edges(&mut keys, Duration::from_secs(2));
            assert!(lost.swap(false, Ordering::Acquire));
            assert!(
                matches!(seen[..], [Edge::Lost]),
                "posted {posted}: {seen:?}"
            );
            drop(right);
        }

        drop(keys);
        thread.join().unwrap();
    }

    #[test]
    fn only_the_injected_key_that_was_named_reaches_the_console() {
        let _raw = raw();
        for (named, other, usage) in [
            (RIGHT_CTRL, LEFT_CTRL, KEYBOARD),
            (Button::Mouse(4), Button::Mouse(5), MOUSE),
        ] {
            let (link, mut keys) = link();
            let thread = spawn(link, move || Some(named)).unwrap();
            assert!(until(|| registered_for(usage).is_some()));
            // Let the gate see the key up.
            thread::sleep(Duration::from_millis(200));

            let pressed = Pressed::new(other);
            thread::sleep(Duration::from_millis(50));
            drop(pressed);
            let seen = edges(&mut keys, Duration::from_millis(300));
            assert!(seen.is_empty(), "{seen:?}");

            let pressed = Pressed::new(named);
            let mut seen = None;
            assert!(until(|| {
                seen = keys.edge(Instant::now());
                seen.is_some()
            }));
            let Some(Edge::Press(press)) = seen else {
                panic!("{named:?}: {seen:?}")
            };
            drop(pressed);
            let seen = edges(&mut keys, Duration::from_secs(2));
            assert!(
                matches!(seen[..], [Edge::Release(release)] if press <= release),
                "{named:?}: {seen:?}"
            );

            drop(keys);
            thread.join().unwrap();
        }
    }
}
