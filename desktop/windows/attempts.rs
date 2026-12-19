//! Answers games in attempts. When one fails, the next waits until the person tries again.
//! Nothing here needs Windows, so every platform runs its tests.

use std::{
    panic::{self, AssertUnwindSafe},
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

/// Runs `attempt` until one ends without trouble or `stop` is set. After a failure `trouble`
/// says why, and clearing it starts the next attempt. A panic counts as `panicked`.
pub(super) fn run<T: Copy>(
    trouble: &Mutex<Option<T>>,
    stop: &AtomicBool,
    panicked: T,
    mut attempt: impl FnMut() -> Result<(), T>,
) {
    let trouble = || trouble.lock().unwrap_or_else(PoisonError::into_inner);
    while !stop.load(Ordering::Acquire) {
        // Without the catch, a panic would leave the menu quiet and games unanswered.
        let ended = panic::catch_unwind(AssertUnwindSafe(&mut attempt));
        let Err(why) = ended.unwrap_or(Err(panicked)) else {
            return;
        };
        *trouble() = Some(why);
        while trouble().is_some() && !stop.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(100));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    const PANICKED: &str = "panicked";

    /// Sets `stop` when dropped, also while a failed assertion unwinds, so the attempt thread
    /// ends and `thread::scope` returns the failure instead of waiting for it forever.
    struct StopOnDrop<'a>(&'a AtomicBool);

    impl Drop for StopOnDrop<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    /// A person at the menu: waits until it gives a reason, and returns it.
    fn read(trouble: &Mutex<Option<&'static str>>) -> &'static str {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(why) = *trouble.lock().unwrap() {
                return why;
            }
            assert!(Instant::now() < deadline, "the attempt never failed");
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn each_retry_runs_one_attempt_and_a_panic_is_a_failure_too() {
        let (trouble, stop) = (Mutex::new(None), AtomicBool::new(false));
        let mut left = vec!["again", "panic", "first"];
        thread::scope(|scope| {
            let _stop = StopOnDrop(&stop);
            let attempts = scope.spawn(|| {
                run(&trouble, &stop, PANICKED, || match left.pop() {
                    Some("panic") => panic!("expected by this test"),
                    Some(why) => Err(why),
                    None => Ok(()),
                });
            });
            for why in ["first", PANICKED, "again"] {
                assert_eq!(read(&trouble), why);
                *trouble.lock().unwrap() = None;
            }
            attempts.join().unwrap();
        });
        assert_eq!(*trouble.lock().unwrap(), None);
    }

    #[test]
    fn nothing_runs_again_until_the_person_asks_and_quit_ends_the_wait() {
        let (trouble, stop) = (Mutex::new(None), AtomicBool::new(false));
        let mut runs = 0;
        thread::scope(|scope| {
            let _stop = StopOnDrop(&stop);
            let attempts = scope.spawn(|| {
                run(&trouble, &stop, PANICKED, || {
                    runs += 1;
                    // A loop that never waits for the person ends here, and the test fails.
                    if runs > 3 { Ok(()) } else { Err("failed") }
                });
            });
            read(&trouble);
            thread::sleep(Duration::from_millis(300));
            // Quit wins over a retry that the thread has not seen yet.
            stop.store(true, Ordering::Release);
            *trouble.lock().unwrap() = None;
            attempts.join().unwrap();
        });
        assert_eq!(runs, 1);
    }

    #[test]
    fn a_failure_during_quit_waits_for_nobody() {
        let (trouble, stop) = (Mutex::new(None), AtomicBool::new(false));
        run(&trouble, &stop, PANICKED, || {
            stop.store(true, Ordering::Release);
            Err("failed")
        });
        assert_eq!(*trouble.lock().unwrap(), Some("failed"));
    }
}
