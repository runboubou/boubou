//! Key timing is a local device concern.
#[cfg(all(test, any(windows, target_os = "linux")))]
pub(crate) use boubou_runtime::trace::traced;
#[cfg(any(windows, all(test, target_os = "linux")))]
pub(crate) use boubou_runtime::trace::tracing;

/// Why no key report of the game matched a press of the talk key. The Windows console and the
/// game link share only this module on every platform that tests them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Refusal {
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

impl Refusal {
    /// The one that came closer to a match. `self` if neither had a report.
    pub fn nearer(self, other: Self) -> Self {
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
