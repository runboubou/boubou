use std::{sync::OnceLock, time::Instant};

/// When the trace began, or `None` while it is off.
fn started() -> Option<Instant> {
    static START: OnceLock<Option<Instant>> = OnceLock::new();
    *START.get_or_init(|| {
        std::env::var("BOUBOU_TRACE")
            .is_ok_and(|value| value == "1")
            .then(Instant::now)
    })
}

/// Whether the trace is on, for details that take work to find.
#[cfg(any(windows, all(any(test, feature = "test-support"), target_os = "linux")))]
pub fn tracing() -> bool {
    #[cfg(any(test, feature = "test-support"))]
    if KEPT.with_borrow(Option::is_some) {
        return true;
    }
    started().is_some()
}

// Opt-in control metadata only: never pass speech, transcripts, or PCM here.
pub fn trace(event: &'static str, details: std::fmt::Arguments<'_>) {
    #[cfg(any(test, feature = "test-support"))]
    KEPT.with_borrow_mut(|kept| {
        if let Some(lines) = kept {
            lines.push(format!("{event} {details}"));
        }
    });
    if let Some(started) = started() {
        eprintln!(
            "\r\n[trace +{}ms] {event} {details}\r",
            started.elapsed().as_millis()
        );
    }
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    /// The lines of this thread, while `traced` runs.
    static KEPT: std::cell::RefCell<Option<Vec<String>>> = const { std::cell::RefCell::new(None) };
}

/// Runs this with the trace on, and returns its lines.
#[cfg(any(test, feature = "test-support"))]
pub fn traced(run: impl FnOnce()) -> Vec<String> {
    KEPT.set(Some(Vec::new()));
    run();
    KEPT.take().unwrap()
}
