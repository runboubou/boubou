//! Correlate game key observations with monotonic Windows key edges.
use crate::trace::Refusal;
use std::collections::VecDeque;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const GUARD: Duration = Duration::from_millis(1);
const SPREAD: Duration = Duration::from_micros(250);
const LIFETIME: Duration = Duration::from_secs(1);
/// How far the clocks may move apart in [`LIFETIME`] or longer and still count as slow drift.
const DRIFT: Duration = Duration::from_micros(250);
const LIMIT: usize = 32;
/// The longest time from the start of a press to the end of the observation.
const COVERED: Duration = Duration::from_millis(500);
/// The trace names a report that missed a press by no more than this.
const NEAR: Duration = Duration::from_millis(10);

#[derive(Clone, Copy, Debug)]
pub(crate) struct Sample {
    pub(crate) before: Instant,
    pub(crate) wall: Duration,
    pub(crate) after: Instant,
}

impl Sample {
    /// A tight pair is required; a slow clock read is not a useful correlation.
    pub(crate) fn now() -> Option<Self> {
        for _ in 0..3 {
            let before = Instant::now();
            let wall = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
            let after = Instant::now();
            let sample = Self {
                before,
                wall,
                after,
            };
            if sample.valid() {
                return Some(sample);
            }
        }
        None
    }

    fn valid(self) -> bool {
        self.after
            .checked_duration_since(self.before)
            .is_some_and(|d| d <= SPREAD)
    }

    fn consistent(self, next: Self) -> bool {
        if !self.valid() || !next.valid() || next.before < self.before || next.wall < self.wall {
            return false;
        }
        let wall = next.wall - self.wall;
        let earliest = next.before.saturating_duration_since(self.after);
        let Some(latest) = next.after.checked_duration_since(self.before) else {
            return false;
        };
        wall.checked_add(GUARD).is_some_and(|d| d >= earliest)
            && latest.checked_add(GUARD).is_some_and(|d| wall <= d)
    }

    /// Whether the clocks have certainly kept within a small drift of this pair.
    fn drifted_little(self, next: Self) -> bool {
        let (Some(wall), Some(earliest), Some(latest)) = (
            next.wall.checked_sub(self.wall),
            next.before.checked_duration_since(self.after),
            next.after.checked_duration_since(self.before),
        ) else {
            return false;
        };
        latest <= wall + DRIFT && wall <= earliest + DRIFT
    }

    fn bucket(self, ms: u64) -> Option<(Instant, Instant)> {
        let base = i128::try_from(self.wall.as_nanos()).ok()?;
        let start = i128::from(ms) * 1_000_000;
        let lo = shift(self.before, start - base)?.checked_sub(GUARD)?;
        let hi = shift(self.after, start + 1_000_000 - base)?.checked_add(GUARD)?;
        Some((lo, hi))
    }
}

fn shift(at: Instant, nanos: i128) -> Option<Instant> {
    let magnitude = nanos.unsigned_abs();
    let seconds = u64::try_from(magnitude / 1_000_000_000).ok()?;
    let duration = Duration::new(seconds, (magnitude % 1_000_000_000) as u32);
    if nanos < 0 {
        at.checked_sub(duration)
    } else {
        at.checked_add(duration)
    }
}

#[derive(Clone, Copy)]
struct Report {
    /// The `s` of the app's message.
    s: u64,
    up: (Instant, Instant),
    at: (Instant, Instant),
    received: Instant,
}

/// One instance belongs to one epoch. A fence requires a fresh host-status acknowledgement
/// before `arm` is called; the caller must discard any outstanding claim when fenced. The caller
/// must also discard a press that was not held through the time `claim` returns.
pub(crate) struct Matcher {
    anchor: Option<Sample>,
    last: Option<Sample>,
    cutoff: Option<Instant>,
    reports: VecDeque<Report>,
    /// The `s` of the last report claimed, until it is taken.
    claimed: Option<u64>,
    invalidated: bool,
    /// Two reports matched one press since the last `arm`, for the trace.
    ambiguous: bool,
}

impl Matcher {
    pub(crate) fn new() -> Self {
        Self {
            anchor: None,
            last: None,
            cutoff: None,
            reports: VecDeque::new(),
            claimed: None,
            invalidated: false,
            ambiguous: false,
        }
    }

    pub(crate) fn armed(&self) -> bool {
        self.anchor.is_some()
    }

    pub(crate) fn fence(&mut self) {
        self.anchor = None;
        self.last = None;
        self.cutoff = None;
        self.reports.clear();
        self.claimed = None;
        self.invalidated = true;
    }

    pub(crate) fn invalidated(&self) -> bool {
        self.invalidated
    }

    /// The `s` of the report that the accepted press claimed.
    pub(crate) fn take_claimed(&mut self) -> Option<u64> {
        self.claimed.take()
    }

    /// Sticky until read, including failures after a report has been claimed.
    pub(crate) fn take_invalidated(&mut self) -> bool {
        std::mem::take(&mut self.invalidated)
    }

    pub(crate) fn arm(&mut self, sample: Sample) -> bool {
        if !sample.valid() {
            self.fence();
            return false;
        }
        self.reports.clear();
        self.ambiguous = false;
        self.anchor = Some(sample);
        self.last = Some(sample);
        self.cutoff = Some(sample.after);
        true
    }

    /// Call on each receipt and while a claim or hold is outstanding.
    pub(crate) fn check(&mut self, sample: Sample) -> bool {
        if !self.anchor.is_some_and(|anchor| anchor.consistent(sample))
            || !self.last.is_some_and(|last| last.consistent(sample))
        {
            self.fence();
            return false;
        }
        self.last = Some(sample);
        self.reports.retain(|report| {
            sample
                .after
                .checked_duration_since(report.received)
                .is_some_and(|age| age <= LIFETIME)
        });
        // The clocks always drift apart by a few microseconds each second. Follow that between
        // reports, or an idle hour looks like a clock change. A step over `DRIFT`, or an
        // adjustment faster than `DRIFT` per `LIFETIME`, still adds up against the old anchor.
        // Smaller ones move a stamp by less than `GUARD` in the time a report covers.
        if self.reports.is_empty()
            && self.anchor.is_some_and(|anchor| {
                sample
                    .before
                    .checked_duration_since(anchor.after)
                    .is_some_and(|age| age >= LIFETIME)
                    && anchor.drifted_little(sample)
            })
        {
            self.anchor = Some(sample);
        }
        true
    }

    /// Sequence replay is filtered by the epoch before calling this method.
    pub(crate) fn report(&mut self, s: u64, up: u64, at: u64, receipt: Sample) -> bool {
        if !self.check(receipt) {
            return false;
        }
        if up == 0 || up >= at {
            return false;
        }
        let Some(anchor) = self.anchor else {
            return false;
        };
        let (Some(up), Some(at)) = (anchor.bucket(up), anchor.bucket(at)) else {
            self.fence();
            return false;
        };
        // A report entirely in the future at receipt cannot become evidence later.
        if at.0 > receipt.after || up.0 < self.cutoff.unwrap() {
            return false;
        }
        if self.reports.len() == LIMIT {
            self.fence();
            return false;
        }
        self.reports.push_back(Report {
            s,
            up,
            at,
            received: receipt.after,
        });
        true
    }

    /// Whether the report can be about the press that began from `lo` to `hi`. Both times then
    /// hold its start, so they overlap. Neither has to contain the other, as both can be only a
    /// few milliseconds long. The report can still be about another press: `claim` rules out an
    /// earlier one by `previous`, and its caller a later one, which can only follow a release.
    fn overlaps(report: &Report, lo: Instant, hi: Instant, slack: Duration) -> bool {
        report.up.0 <= hi + slack && lo <= report.at.1 + slack
    }

    /// Returns the end of the observation: that of the report's `at` or the later `hi`. Each
    /// report is consumed exactly once.
    pub(crate) fn claim(
        &mut self,
        lo: Instant,
        hi: Instant,
        previous: Option<Instant>,
    ) -> Option<Instant> {
        if lo > hi || self.cutoff.is_none_or(|cutoff| lo < cutoff) {
            return None;
        }
        let mut found = None;
        for (index, report) in self.reports.iter().enumerate() {
            if Self::overlaps(report, lo, hi, Duration::ZERO)
                && previous.is_none_or(|p| p < report.up.0)
                && report.at.1.max(hi) - lo <= COVERED
            {
                if found.is_some() {
                    self.fence();
                    self.ambiguous = true;
                    return None;
                }
                found = Some(index);
            }
        }
        let report = self.reports.remove(found?)?;
        self.claimed = Some(report.s);
        Some(report.at.1.max(hi))
    }

    /// Why `claim` just refused this press, for the trace.
    pub(crate) fn refusal(
        &self,
        lo: Option<Instant>,
        hi: Instant,
        previous: Option<Instant>,
    ) -> Refusal {
        let Some(cutoff) = self.cutoff else {
            return if self.ambiguous {
                Refusal::Ambiguous
            } else {
                Refusal::Unarmed
            };
        };
        let Some(lo) = lo.filter(|lo| *lo <= hi) else {
            return Refusal::NoStart;
        };
        if lo < cutoff {
            return Refusal::BeforeCutoff;
        }
        self.reports
            .iter()
            // One further away is about another press.
            .filter(|report| Self::overlaps(report, lo, hi, NEAR))
            .map(|report| Refusal::Report {
                lower: millis(report.up.0, hi),
                upper: millis(lo, report.at.1),
                previous: previous.map(|p| millis(p, report.up.0)),
                age: millis(report.at.1.max(hi), lo + COVERED),
            })
            .fold(Refusal::NoReport, Refusal::nearer)
    }
}

/// The milliseconds from one time to another, negative if that came first.
fn millis(from: Instant, to: Instant) -> f64 {
    let ms = |time: Duration| time.as_secs_f64() * 1_000.0;
    match to.checked_duration_since(from) {
        Some(after) => ms(after),
        None => -ms(from - to),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(base: Instant, ms: u64) -> Sample {
        let at = base + Duration::from_millis(ms);
        Sample {
            before: at,
            wall: Duration::from_millis(1_700_000_000_000 + ms),
            after: at,
        }
    }
    fn stamp(ms: u64) -> u64 {
        1_700_000_000_000 + ms
    }

    #[test]
    fn maps_buckets_and_claims_once_at_exact_age() {
        let base = Instant::now();
        let mut m = Matcher::new();
        assert!(m.arm(sample(base, 0)));
        assert!(m.report(7, stamp(5), stamp(510), sample(base, 520)));
        let press = base + Duration::from_millis(12);
        assert_eq!(
            m.claim(press, press, None),
            Some(press + Duration::from_millis(500))
        );
        assert_eq!(m.claim(press, press, None), None);
        assert!(m.report(7, stamp(5), stamp(510), sample(base, 520)));
        assert_eq!(m.claim(press - Duration::from_nanos(1), press, None), None);
    }

    #[test]
    fn a_refusal_gives_both_margins_of_the_time_comparison() {
        let base = Instant::now();
        let at = |micros| base + Duration::from_micros(micros);
        // The game saw the key up at 90 ms and down at 123 ms.
        for (lo, hi, line) in [
            (86_400, 102_000, ""),
            (85_000, 89_000, ""),
            (
                85_000,
                88_900,
                "why=lower lower=-0.10ms upper=+40.00ms age=+460.00ms",
            ),
            (75_000, 78_900, "why=NoReport"),
            (125_000, 129_000, ""),
            (
                125_100,
                129_000,
                "why=upper lower=+40.00ms upper=-0.10ms age=+496.10ms",
            ),
            (135_100, 139_000, "why=NoReport"),
        ] {
            let mut m = Matcher::new();
            assert!(m.arm(sample(base, 0)));
            assert!(m.report(7, stamp(90), stamp(123), sample(base, 134)));
            let claim = m.claim(at(lo), at(hi), None);
            assert_eq!(claim.is_some(), line.is_empty(), "{lo} to {hi}");
            if claim.is_none() {
                let refusal = m.refusal(Some(at(lo)), at(hi), None);
                assert_eq!(refusal.to_string(), line);
                // Asking uses nothing up.
                assert!(m.claim(at(98_000), at(102_000), None).is_some());
            }
        }
    }

    #[test]
    fn a_refusal_names_each_reason() {
        let base = Instant::now();
        let at = |ms| base + Duration::from_millis(ms);
        let mut m = Matcher::new();
        assert_eq!(m.refusal(Some(at(50)), at(50), None), Refusal::Unarmed);
        assert!(m.arm(sample(base, 10)));
        assert_eq!(m.refusal(None, at(50), None), Refusal::NoStart);
        assert_eq!(m.refusal(Some(at(9)), at(50), None), Refusal::BeforeCutoff);
        assert_eq!(m.refusal(Some(at(50)), at(50), None), Refusal::NoReport);
        assert!(m.report(7, stamp(20), stamp(560), sample(base, 570)));
        for (lo, hi, previous, line) in [
            (
                563,
                564,
                None,
                "why=upper lower=+545.00ms upper=-1.00ms age=+499.00ms",
            ),
            (
                100,
                100,
                Some(19),
                "why=previous lower=+81.00ms upper=+462.00ms previous=+0.00ms age=+38.00ms",
            ),
            (
                50,
                50,
                Some(18),
                "why=age lower=+31.00ms upper=+512.00ms previous=+1.00ms age=-12.00ms",
            ),
            (
                100,
                610,
                None,
                "why=age lower=+591.00ms upper=+462.00ms age=-10.00ms",
            ),
            (
                14,
                16,
                Some(30),
                "why=lower+previous+age lower=-3.00ms upper=+548.00ms previous=-11.00ms age=-48.00ms",
            ),
        ] {
            let previous = previous.map(at);
            assert_eq!(m.claim(at(lo), at(hi), previous), None, "{line}");
            let refusal = m.refusal(Some(at(lo)), at(hi), previous);
            assert_eq!(refusal.to_string(), line);
        }
    }

    #[test]
    fn a_refusal_is_about_the_nearest_report() {
        let base = Instant::now();
        let at = |ms| base + Duration::from_millis(ms);
        let mut m = Matcher::new();
        assert!(m.arm(sample(base, 0)));
        for (up, down) in [(10, 40), (90, 120), (300, 330)] {
            assert!(m.report(7, stamp(up), stamp(down), sample(base, 340)));
        }
        let near = m.refusal(Some(at(80)), at(85), None);
        assert!(matches!(near, Refusal::Report { lower: -4.0, .. }));
        let far = m.refusal(Some(at(80)), at(81), None);
        assert!(matches!(far, Refusal::Report { lower: -8.0, .. }));
        assert_eq!((near.nearer(far), far.nearer(near)), (near, near));
        // Those about other presses, before and after this one, say nothing of it.
        assert_eq!(m.refusal(Some(at(200)), at(210), None), Refusal::NoReport);
        // It stays once the report has expired.
        assert_eq!(Refusal::NoReport.nearer(near), near);
        assert_eq!(Refusal::Closed.nearer(Refusal::NoReport), Refusal::Closed);
    }

    #[test]
    fn a_refusal_tells_two_matching_reports_from_an_unarmed_clock() {
        let base = Instant::now();
        let press = base + Duration::from_millis(200);
        let mut m = Matcher::new();
        assert!(m.arm(sample(base, 0)));
        for s in [7, 8] {
            assert!(m.report(s, stamp(100), stamp(400), sample(base, 410)));
        }
        assert_eq!(m.claim(press, press, None), None);
        // The link fences it once more.
        m.fence();
        let refusal = m.refusal(Some(press), press, None);
        assert_eq!(refusal, Refusal::Ambiguous);
        assert_eq!(Refusal::Unarmed.nearer(refusal), refusal);
        assert!(m.arm(sample(base, 420)));
        m.fence();
        assert_eq!(m.refusal(Some(press), press, None), Refusal::Unarmed);
    }

    /// The 31 missed holds that the Windows run on Issue 769 traced at 144 fps or faster: the
    /// time from `up` to `at` in ms, and by how many hundredths of one the desktop's interval lay
    /// inside the certain part of the game's.
    #[test]
    fn measured_holds_match_although_neither_interval_contains_the_other() {
        let holds = [
            (5, -149, 63),
            (13, -23, 770),
            (3, -306, -26),
            (3, -134, -120),
            (3, -170, -54),
            (3, -89, -24),
            (2, -142, -99),
            (2, -353, -176),
            (4, 54, -46),
            (2, -230, -68),
            (3, -337, -64),
            (2, -434, -103),
            (2, -438, -36),
            (2, -13, -174),
            (2, -200, -67),
            (14, -306, 1029),
            (14, -45, 682),
            (8, -77, 326),
            (8, -178, 580),
            (9, 457, -92),
            (8, -163, 397),
            (9, 202, -46),
            (8, -10, 432),
            (8, -226, 268),
            (8, -216, 282),
            (8, -217, 259),
            (9, -120, 202),
            (7, -43, 140),
            (9, 542, -33),
            (9, -195, 404),
            (8, -503, 538),
        ];
        let base = Instant::now();
        let at = |micros: i64| base + Duration::from_micros(micros as u64);
        for (window, lower, upper) in holds {
            let mut m = Matcher::new();
            assert!(m.arm(sample(base, 0)));
            let down = 100 + window;
            assert!(m.report(7, stamp(100), stamp(down), sample(base, 130)));
            let (lo, hi) = (
                at(102_000 + 10 * lower),
                at(1_000 * (down as i64 - 1) - 10 * upper),
            );
            // A press just before could be the one that the game saw.
            assert_eq!(m.claim(lo, hi, Some(at(99_000))), None);
            let end = at(1_000 * (down as i64 + 2));
            assert_eq!(m.claim(lo, hi, Some(at(98_999))), Some(end), "{lower}");
            assert_eq!(m.claim(lo, hi, None), None);
        }
    }

    #[test]
    fn an_overlay_press_never_costs_the_next_press_its_report() {
        let base = Instant::now();
        let at = |micros| base + Duration::from_micros(micros);
        let (lo, hi) = (at(201_000), at(204_000));
        // The desktop saw two presses, the game only the second.
        for (overlay, kept) in [(198_999, true), (199_000, false), (200_500, false)] {
            let mut m = Matcher::new();
            assert!(m.arm(sample(base, 0)));
            assert!(m.report(7, stamp(200), stamp(204), sample(base, 210)));
            let claim = m.claim(at(195_000), at(overlay), None);
            assert_eq!(claim.is_none(), kept);
            // Either way it was released before the second, so before the observation ended.
            assert!(claim.is_none_or(|end| end == at(206_000) && end > hi));
            // It only takes a report that could be about either press.
            let mut m = Matcher::new();
            assert!(m.arm(sample(base, 0)));
            assert!(m.report(7, stamp(200), stamp(204), sample(base, 210)));
            assert_eq!(m.claim(lo, hi, Some(at(overlay))).is_some(), kept);
        }
    }

    #[test]
    fn wide_interval_previous_and_queue() {
        let base = Instant::now();
        let mut m = Matcher::new();
        assert!(m.arm(sample(base, 0)));
        assert!(m.report(7, stamp(10), stamp(642), sample(base, 650)));
        assert!(m.report(7, stamp(700), stamp(800), sample(base, 810)));
        let p = base + Duration::from_millis(400);
        assert_eq!(m.claim(p, p, Some(base + Duration::from_millis(9))), None);
        assert!(m.claim(p, p, None).is_some());
        let p = base + Duration::from_millis(750);
        assert!(m.claim(p, p, None).is_some());
    }

    #[test]
    fn invalid_timestamps_and_clock_steps_fence() {
        let base = Instant::now();
        let mut m = Matcher::new();
        assert!(m.arm(sample(base, 0)));
        for (up, at) in [
            (0, 1),
            (stamp(2), stamp(2)),
            (stamp(3), stamp(2)),
            (stamp(2), u64::MAX),
            (stamp(2), stamp(100)),
        ] {
            assert!(!m.report(7, up, at, sample(base, 10)));
        }
        assert!(!m.check(Sample {
            wall: Duration::from_millis(1),
            ..sample(base, 20)
        }));
        assert!(m.take_invalidated());
        assert!(!m.take_invalidated());
        assert!(m.arm(sample(base, 20)));
        assert!(!m.check(Sample {
            wall: Duration::from_millis(1_700_000_001_000),
            ..sample(base, 30)
        }));
        assert!(m.take_invalidated());
    }

    /// `sample(base, ms)` after the wall clock gained `micros`, or lost them if negative.
    fn gained(base: Instant, ms: u64, micros: i64) -> Sample {
        let sample = sample(base, ms);
        let change = Duration::from_micros(micros.unsigned_abs());
        Sample {
            wall: if micros < 0 {
                sample.wall - change
            } else {
                sample.wall + change
            },
            ..sample
        }
    }

    #[test]
    fn an_idle_hour_of_slow_drift_keeps_permission() {
        const HOUR: u64 = 3_600_000;
        let base = Instant::now();
        for sign in [1, -1] {
            let mut m = Matcher::new();
            assert!(m.arm(sample(base, 0)));
            for ms in (0..=HOUR).step_by(50) {
                assert!(m.check(gained(base, ms, sign * (ms / 200) as i64)), "{ms}");
            }
            assert!(!m.take_invalidated());
            // The wall clock is 18 ms off by now, and a report still maps to the right press.
            let game = |ms| stamp(HOUR + ms).saturating_add_signed(sign * 18);
            let receipt = gained(base, HOUR + 60, sign * 18_000);
            assert!(m.report(7, game(10), game(40), receipt));
            let press = |ms| base + Duration::from_millis(HOUR + ms);
            assert!(m.claim(press(8), press(8), None).is_none());
            assert!(m.claim(press(43), press(43), None).is_none());
            assert!(m.claim(press(20), press(20), None).is_some());
        }
    }

    #[test]
    fn steps_and_fast_adjustments_are_not_followed() {
        let base = Instant::now();
        // Half a millisecond each second, then steps too small to fence on their own.
        for change in [|ms| ms / 2, |ms| 600 * (ms / 5_000)] {
            for sign in [1, -1] {
                let mut m = Matcher::new();
                assert!(m.arm(sample(base, 0)));
                let fenced = (0..=20_000)
                    .step_by(50)
                    .find(|&ms| !m.check(gained(base, ms, sign * change(ms) as i64)));
                assert!(fenced.is_some_and(|ms| change(ms) <= 1_200), "{fenced:?}");
                assert!(m.take_invalidated());
            }
        }
    }

    #[test]
    fn a_waiting_report_keeps_its_anchor() {
        let base = Instant::now();
        let mut m = Matcher::new();
        assert!(m.arm(sample(base, 0)));
        assert!(m.report(7, stamp(500), stamp(520), sample(base, 530)));
        assert!(m.check(gained(base, 1_400, 200)));
        assert_eq!(m.anchor.unwrap().wall, sample(base, 0).wall);
        assert!(m.check(gained(base, 1_600, 200)));
        assert_eq!(m.anchor.unwrap().wall, gained(base, 1_600, 200).wall);
    }

    #[test]
    fn fractional_anchor_and_boundary_uncertainty() {
        let base = Instant::now();
        let mut anchor = sample(base, 0);
        anchor.wall += Duration::from_micros(500);
        anchor.after += Duration::from_micros(100);
        let (lo, hi) = anchor.bucket(stamp(10)).unwrap();
        assert_eq!(lo, base + Duration::from_micros(8500));
        assert_eq!(hi, base + Duration::from_micros(11600));
        assert!(anchor.bucket(u64::MAX).is_none_or(|(lo, _)| lo > base));
    }

    #[test]
    fn delayed_receipt_and_edge_bounds() {
        let base = Instant::now();
        let mut m = Matcher::new();
        assert!(m.arm(sample(base, 0)));
        assert!(m.report(7, stamp(10), stamp(300), sample(base, 750)));
        let p = base + Duration::from_millis(100);
        // The desktop can learn of the press after the game's observation has ended.
        let late = base + Duration::from_millis(303);
        assert_eq!(m.claim(p, late, None), Some(late));
        assert!(!m.check(Sample {
            wall: Duration::from_millis(1_700_000_000_749),
            ..sample(base, 751)
        }));
        assert!(m.take_invalidated());
    }

    #[test]
    fn unresolved_age_and_previous_start_are_not_proof() {
        let base = Instant::now();
        let mut m = Matcher::new();
        assert!(m.arm(sample(base, 0)));
        assert!(m.report(7, stamp(10), stamp(510), sample(base, 520)));
        let p = base + Duration::from_millis(11);
        assert!(m.claim(p, p, None).is_none());
        let p = base + Duration::from_millis(12);
        assert!(
            m.claim(p, p, Some(base + Duration::from_millis(10)))
                .is_none()
        );
        assert!(
            m.claim(p, p, Some(base + Duration::from_millis(9)))
                .is_none()
        );
        assert!(
            m.claim(p, p, Some(base + Duration::from_millis(8)))
                .is_some()
        );
    }

    #[test]
    fn expiry_overflow_and_ambiguity_fail_closed() {
        let base = Instant::now();
        let mut m = Matcher::new();
        assert!(m.arm(sample(base, 0)));
        assert!(m.report(7, stamp(10), stamp(20), sample(base, 30)));
        assert!(m.check(sample(base, 1031)));
        let p = base + Duration::from_millis(15);
        assert!(m.claim(p, p, None).is_none());
        for _ in 0..LIMIT {
            assert!(m.report(7, stamp(1100), stamp(1200), sample(base, 1210)));
        }
        assert!(!m.report(7, stamp(1100), stamp(1200), sample(base, 1210)));
        assert!(m.take_invalidated());
        assert!(m.arm(sample(base, 1300)));
        for _ in 0..2 {
            assert!(m.report(7, stamp(1310), stamp(1320), sample(base, 1330)));
        }
        let p = base + Duration::from_millis(1315);
        assert!(m.claim(p, p, None).is_none());
        assert!(m.take_invalidated());
    }
}
