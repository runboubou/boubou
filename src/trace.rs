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
#[cfg(any(windows, all(test, target_os = "linux")))]
pub(crate) fn tracing() -> bool {
    #[cfg(test)]
    if KEPT.with_borrow(Option::is_some) {
        return true;
    }
    started().is_some()
}

// Opt-in control metadata only: never pass speech, transcripts, or PCM here.
pub(crate) fn trace(event: &'static str, details: std::fmt::Arguments<'_>) {
    #[cfg(test)]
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

#[cfg(test)]
thread_local! {
    /// The lines of this thread, while `traced` runs.
    static KEPT: std::cell::RefCell<Option<Vec<String>>> = const { std::cell::RefCell::new(None) };
}

/// Runs this with the trace on, and returns its lines.
#[cfg(test)]
pub(crate) fn traced(run: impl FnOnce()) -> Vec<String> {
    KEPT.set(Some(Vec::new()));
    run();
    KEPT.take().unwrap()
}

/// Why no key report of the game matched a press of the talk key. The Windows console and the
/// game link share only this module on every platform that tests them.
#[cfg(any(windows, test))]
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Refusal {
    /// The desktop closed the key just before it asked about the press. A press made while the
    /// key is closed, as during a pending decision write, has no line of its own. The trace shows
    /// that time from `key.closed` to `key.opened`.
    Closed,
    /// The clock is not armed, as after a clock change or a new welcome.
    Unarmed,
    /// Two reports matched a press, and the clock is not armed again since.
    Ambiguous,
    /// No earliest time of the press is known.
    NoStart,
    /// The press may be from before the clock was armed.
    BeforeCutoff,
    /// No report is about this press.
    NoReport,
    /// How far, in milliseconds, the nearest report was inside each check. A negative margin
    /// refused it, and so does zero for `previous`.
    Report {
        /// From the start of the report's `up` to the latest start of the press.
        lower: f64,
        /// From the earliest start of the press to the end of the report's `at`.
        upper: f64,
        /// From the press before, if any, to the start of the report's `up`.
        previous: Option<f64>,
        /// What is left of the 500 ms from the earliest start to the end of the observation.
        age: f64,
    },
}

#[cfg(any(windows, test))]
impl Refusal {
    /// The one that came closer to a match. `self` if neither had a report.
    pub(crate) fn nearer(self, other: Self) -> Self {
        let short = |refusal| match refusal {
            Self::Report {
                lower,
                upper,
                previous,
                age,
            } => -lower
                .min(upper)
                .min(age)
                .min(previous.unwrap_or(0.0))
                .min(0.0),
            Self::Ambiguous => 0.0,
            _ => f64::INFINITY,
        };
        if short(other) < short(self) {
            other
        } else {
            self
        }
    }
}

#[cfg(any(windows, test))]
impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self::Report {
            lower,
            upper,
            previous,
            age,
        } = *self
        else {
            return write!(f, "why={self:?}");
        };
        let mut why = Vec::new();
        for (name, refused) in [
            ("lower", lower < 0.0),
            ("upper", upper < 0.0),
            ("previous", previous.is_some_and(|margin| margin <= 0.0)),
            ("age", age < 0.0),
        ] {
            if refused {
                why.push(name);
            }
        }
        write!(
            f,
            "why={} lower={lower:+.2}ms upper={upper:+.2}ms",
            why.join("+")
        )?;
        if let Some(previous) = previous {
            write!(f, " previous={previous:+.2}ms")?;
        }
        write!(f, " age={age:+.2}ms")
    }
}
