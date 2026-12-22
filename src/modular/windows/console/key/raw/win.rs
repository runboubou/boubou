//! Raw keyboard input for the desktop app's talk key (#181 §3.6). The key
//! thread keeps a hidden message-only window that takes keyboard reports with
//! `RIDEV_INPUTSINK` while the caller allows it, so Right Ctrl reaches BouBou
//! while the game is in front. Keys are only read: nothing is suppressed or
//! injected.

use super::super::{Link, watch};
use super::{CONTROL, Keyboard, Message, Reader, Report, decode};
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
    GetAsyncKeyState, GetKeyboardLayout, MAPVK_VSC_TO_VK_EX, MapVirtualKeyExW, VK_RCONTROL,
};
use windows_sys::Win32::UI::Input::{
    GetRawInputData, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER, RAWKEYBOARD, RID_INPUT,
    RIDEV_DEVNOTIFY, RIDEV_INPUTSINK, RIDEV_REMOVE, RIM_TYPEKEYBOARD, RegisterRawInputDevices,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetForegroundWindow,
    GetWindowThreadProcessId, HWND_MESSAGE, MSG, MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx,
    PM_REMOVE, PeekMessageW, QS_ALLINPUT, RegisterClassExW, WM_INPUT, WM_INPUT_DEVICE_CHANGE,
    WNDCLASSEXW,
};

const CLASS: &str = "BouBou.TalkKey";
/// The generic desktop usage page, and its keyboard usage.
const GENERIC: u16 = 0x01;
const KEYBOARD: u16 = 0x06;
/// The longest wait in milliseconds, so a wait never becomes endless.
const LONGEST: u32 = 1_000;

thread_local! {
    /// A keyboard came or went since this thread's window last looked.
    static CHANGED: Cell<bool> = const { Cell::new(false) };
}

/// Starts the desktop app's key thread. It takes raw keyboard input only while
/// `allowed`, which the caller makes true only while the linked game is in
/// front and may take held speech, and ends once the console drops its `Keys` or
/// Windows keeps refusing that input. A process has one raw keyboard target, so
/// join the previous key thread before starting another.
pub(in crate::windows) fn spawn(
    link: Link,
    allowed: impl FnMut() -> bool + Send + 'static,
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

/// The window procedure. It records a keyboard change here because Windows may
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

/// A hidden message-only window on the key thread that takes raw keyboard
/// input.
struct Window {
    handle: HWND,
    /// Keyboard reports go to this window.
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
            Ok(Self { handle, on: false })
        }
    }
}

impl Keyboard for Window {
    fn start(&mut self) -> bool {
        let started = device(RIDEV_INPUTSINK | RIDEV_DEVNOTIFY, self.handle);
        // A refusal leaves an earlier registration in place.
        self.on |= started;
        started
    }

    fn stop(&mut self) -> bool {
        // A removal names no window.
        let stopped = device(RIDEV_REMOVE, ptr::null_mut());
        self.on &= !stopped;
        stopped
    }

    fn held(&self) -> bool {
        // SAFETY: GetAsyncKeyState takes a virtual-key code and reads key
        // state. The most significant bit is set while the key is down.
        unsafe { GetAsyncKeyState(i32::from(right_ctrl())) < 0 }
    }

    fn take(&mut self) -> Option<Message> {
        // Looking for a message also runs the procedure for sent ones.
        let next = message();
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

/// The virtual key that Right Ctrl's scan code has in the layout of the app in
/// front, which need not be `VK_RCONTROL`: Canadian Multilingual Standard
/// makes it `VK_OEM_8`, and Korean 101 type A `VK_HANJA`.
fn right_ctrl() -> u16 {
    // SAFETY: the calls only read window and keyboard layout state. A null
    // window or process pointer is allowed, and thread 0 is this thread.
    let key = unsafe {
        let thread = GetWindowThreadProcessId(GetForegroundWindow(), ptr::null_mut());
        MapVirtualKeyExW(
            0xE000 | u32::from(CONTROL),
            MAPVK_VSC_TO_VK_EX,
            GetKeyboardLayout(thread),
        )
    };
    match u16::try_from(key) {
        Ok(0) | Err(_) => VK_RCONTROL,
        Ok(key) => key,
    }
}

/// Points this process's keyboard reports at `target`, or removes them.
fn device(flags: u32, target: HWND) -> bool {
    let device = RAWINPUTDEVICE {
        usUsagePage: GENERIC,
        usUsage: KEYBOARD,
        dwFlags: flags,
        hwndTarget: target,
    };
    // SAFETY: one device of the declared size.
    unsafe { RegisterRawInputDevices(&device, 1, mem::size_of::<RAWINPUTDEVICE>() as u32) != 0 }
}

/// The next message of this thread: `Some(None)` for one that says nothing
/// about Right Ctrl.
fn message() -> Option<Option<Report>> {
    let mut message = MSG::default();
    // SAFETY: PeekMessageW fills the MSG. The report is read before
    // DispatchMessageW, whose default procedure frees it.
    unsafe {
        if PeekMessageW(&mut message, ptr::null_mut(), 0, 0, PM_REMOVE) == 0 {
            return None;
        }
        let report = match message.message {
            WM_INPUT => keyboard(message.lParam as HRAWINPUT),
            _ => None,
        };
        DispatchMessageW(&message);
        Some(report)
    }
}

/// Right Ctrl in one raw input report. A report that cannot be read may hide
/// a keystroke.
fn keyboard(input: HRAWINPUT) -> Option<Report> {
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
    if data.header.dwType != RIM_TYPEKEYBOARD {
        return None;
    }
    // SAFETY: the header says the report holds keyboard data.
    let keyboard = unsafe { data.data.keyboard };
    decode(keyboard.MakeCode, keyboard.Flags)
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
        INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP,
        KEYEVENTF_SCANCODE, SendInput,
    };
    use windows_sys::Win32::UI::Input::{GetRegisteredRawInputDevices, RIDEV_NOLEGACY};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        PostMessageW, RI_KEY_BREAK, RI_KEY_E0, RI_KEY_E1, SendMessageW,
    };

    /// A process has one raw keyboard target, so tests that set it take turns.
    static RAW: Mutex<()> = Mutex::new(());

    fn raw() -> MutexGuard<'static, ()> {
        RAW.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Where this process's keyboard reports go, with the flags asked for.
    fn registered() -> Option<(HWND, u32)> {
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
            .find(|device| device.usUsagePage == GENERIC && device.usUsage == KEYBOARD)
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

    /// Ctrl held down by an injected scan code and released on drop, even when a
    /// test fails. `right` adds the E0 prefix of Right Ctrl.
    struct Pressed {
        right: bool,
    }

    impl Pressed {
        fn new(right: bool) -> Self {
            assert!(
                inject(right, false),
                "SendInput: {}",
                io::Error::last_os_error()
            );
            Self { right }
        }
    }

    impl Drop for Pressed {
        fn drop(&mut self) {
            inject(self.right, true);
        }
    }

    fn inject(right: bool, up: bool) -> bool {
        let mut flags = KEYEVENTF_SCANCODE;
        if right {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        if up {
            flags |= KEYEVENTF_KEYUP;
        }
        let input = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: 0,
                    // Ctrl's scan code.
                    wScan: 0x1D,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        // SAFETY: one keyboard input of the declared size.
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
    fn right_ctrls_scan_code_maps_to_its_virtual_key() {
        assert_eq!(right_ctrl(), VK_RCONTROL);
    }

    #[test]
    fn the_key_thread_opens_its_window_and_ends_once_the_console_lets_go() {
        let (link, keys) = link();
        let thread = spawn(link, || false).unwrap();
        assert_eq!(thread.thread().name(), Some("talk key"));
        drop(keys);
        thread.join().unwrap();
    }

    #[test]
    fn raw_keyboard_input_is_on_only_between_start_and_stop() {
        let _raw = raw();
        let mut window = Window::open().unwrap();
        // The class is registered by now, which opening again accepts.
        drop(Window::open().unwrap());
        assert_eq!(registered(), None);
        assert!(window.start());
        let (target, flags) = registered().unwrap();
        assert_eq!(target, window.handle);
        assert_ne!(flags & RIDEV_INPUTSINK, 0);
        // Windows does not report RIDEV_DEVNOTIFY back, so it goes unchecked.
        // Nothing is suppressed.
        assert_eq!(flags & RIDEV_NOLEGACY, 0);
        assert!(window.stop());
        assert_eq!(registered(), None);
        assert!(window.start());
        drop(window);
        assert_eq!(registered(), None);
    }

    #[test]
    fn the_key_thread_takes_raw_input_only_while_allowed_and_lets_go_at_the_end() {
        let _raw = raw();
        let allowed = Arc::new(AtomicBool::new(false));
        let asked = Arc::clone(&allowed);
        let (link, keys) = link();
        let thread = spawn(link, move || asked.load(Ordering::Relaxed)).unwrap();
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
        let thread = spawn(link, || true).unwrap();
        assert!(until(|| registered().is_some()));
        let (window, _) = registered().unwrap();

        for posted in [false, true] {
            // Let the gate see the key up.
            thread::sleep(Duration::from_millis(200));
            let right = Pressed::new(true);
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
    fn an_injected_right_ctrl_reaches_the_console_and_left_ctrl_does_not() {
        let _raw = raw();
        let (link, mut keys) = link();
        let thread = spawn(link, || true).unwrap();
        assert!(until(|| registered().is_some()));
        // Let the gate see the key up.
        thread::sleep(Duration::from_millis(200));

        let left = Pressed::new(false);
        thread::sleep(Duration::from_millis(50));
        drop(left);
        let seen = edges(&mut keys, Duration::from_millis(300));
        assert!(seen.is_empty(), "{seen:?}");

        let right = Pressed::new(true);
        let mut seen = None;
        assert!(until(|| {
            seen = keys.edge(Instant::now());
            seen.is_some()
        }));
        assert!(matches!(seen, Some(Edge::Press(_))), "{seen:?}");
        let Some(Edge::Press(press)) = seen else {
            unreachable!()
        };
        drop(right);
        let seen = edges(&mut keys, Duration::from_secs(2));
        assert!(
            matches!(seen[..], [Edge::Release(release)] if press <= release),
            "{seen:?}"
        );

        drop(keys);
        thread.join().unwrap();
    }
}
