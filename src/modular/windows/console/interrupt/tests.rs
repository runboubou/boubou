use super::*;

/// The window closed, the user signed out, or Windows is shutting down.
const ENDS: [u32; 3] = [2, 5, 6];

#[test]
fn the_first_interrupt_stops_and_the_second_ends_the_process() {
    for kind in [CTRL_C, CTRL_BREAK] {
        let stop = AtomicBool::new(false);
        assert_eq!(respond(kind, &stop), Response::Stop);
        assert!(stop.load(Ordering::Acquire));
        assert_eq!(respond(kind, &stop), Response::End);
        assert!(stop.load(Ordering::Acquire));
    }
}

#[test]
fn a_closing_console_waits_for_the_runner_to_stop() {
    for kind in ENDS {
        let stop = AtomicBool::new(false);
        assert_eq!(respond(kind, &stop), Response::Wait);
        assert!(stop.load(Ordering::Acquire));
        // Also after Ctrl+C, while the runner is still stopping.
        assert_eq!(respond(kind, &stop), Response::Wait);
    }
}

#[cfg(windows)]
#[test]
fn the_handler_sets_the_flag_that_the_owner_watches() {
    use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, CTRL_C_EVENT};

    assert_eq!([CTRL_C, CTRL_BREAK], [CTRL_C_EVENT, CTRL_BREAK_EVENT]);
    let stop = watch().unwrap();
    assert!(!stop.load(Ordering::Acquire));
    // SAFETY: the handler takes any control type.
    assert_eq!(unsafe { handler(CTRL_C_EVENT) }, 1);
    assert!(stop.load(Ordering::Acquire));
    // SAFETY: as above.
    assert_eq!(unsafe { handler(CTRL_C_EVENT) }, 0);
}
