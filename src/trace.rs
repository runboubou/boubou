use std::{sync::OnceLock, time::Instant};

// Opt-in control metadata only: never pass speech, transcripts, or PCM here.
pub(crate) fn trace(event: &'static str, details: std::fmt::Arguments<'_>) {
    static START: OnceLock<Option<Instant>> = OnceLock::new();
    if let Some(started) = START.get_or_init(|| {
        std::env::var("BOUBOU_TRACE")
            .is_ok_and(|value| value == "1")
            .then(Instant::now)
    }) {
        eprintln!(
            "\r\n[trace +{}ms] {event} {details}\r",
            started.elapsed().as_millis()
        );
    }
}
