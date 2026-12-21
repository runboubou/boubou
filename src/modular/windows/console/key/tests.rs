use super::*;

fn us(value: u64) -> Duration {
    Duration::from_micros(value)
}

#[test]
fn readiness_distinguishes_console_boundaries_and_desktop_disconnects() {
    let now = Instant::now();
    for strict in [false, true] {
        let (link, mut keys) = link();
        assert!(link.send(Key::Edge(Edge::Press(now))));
        assert!(link.send(Key::Edge(Edge::Release(now))));
        assert!(matches!(keys.edge(now), Some(Edge::Press(_))));
        assert_eq!(keys.ready(strict), !strict);
        assert!(matches!(keys.edge(now), Some(Edge::Release(_))));
        drop(link);
        assert_eq!(keys.ready(strict), !strict);
        assert!(keys.disconnected());
    }

    let (link, mut keys) = link();
    assert!(link.send(Key::Edge(Edge::Press(now))));
    assert!(link.send(Key::CheckingRelease(now)));
    assert!(link.send(Key::Edge(Edge::Release(now))));
    assert!(matches!(keys.edge(now), Some(Edge::Press(_))));
    assert!(!keys.ready(false));
}

/// A sample read at `at`, taking 10 microseconds either side.
fn sample(base: Instant, at: Duration, eligible: bool, down: bool) -> Sample {
    Sample {
        eligible,
        away: !eligible,
        down,
        skipped: 0,
        checking_release: false,
        pending: None,
        up: if eligible && !down {
            Up::Clean(base + at - us(10))
        } else {
            Up::Unknown
        },
        before: base + at - us(10),
        after: base + at + us(10),
    }
}

/// Steps a gate through samples and collects what it sends.
struct Run {
    gate: Gate,
    previous: Option<Instant>,
    sent: Vec<Key>,
}

impl Run {
    fn new() -> Self {
        Self {
            gate: Gate::new(),
            previous: None,
            sent: Vec::new(),
        }
    }

    fn step(&mut self, sample: Sample) {
        let sent = &mut self.sent;
        assert!(self.gate.step(sample, self.previous, &mut |key| {
            sent.push(key);
            true
        }));
        self.previous = Some(sample.after);
    }

    /// Reads every `period` from `from` to `to`, with the key down from `down`
    /// until `up`.
    fn scan(&mut self, base: Instant, from: Duration, to: Duration, down: Duration, up: Duration) {
        let mut at = from;
        while at < to {
            self.step(sample(base, at, true, at >= down && at < up));
            at += POLL;
        }
    }

    fn edges(&self) -> Vec<Edge> {
        self.sent
            .iter()
            .filter_map(|key| match key {
                Key::Edge(edge) => Some(*edge),
                Key::StartBounds(_)
                | Key::Through(_)
                | Key::CheckingRelease(_)
                | Key::Barrier(_)
                | Key::Away
                | Key::Skipped { .. } => None,
            })
            .collect()
    }
}

#[test]
fn clean_scans_bound_starts_and_pending_does_not_advance_them() {
    let base = Instant::now();
    let mut run = Run::new();
    run.step(sample(base, us(100), true, false));
    run.step(sample(base, us(200), true, false));
    let mut pending = sample(base, us(300), true, false);
    pending.pending = Some(false);
    run.step(pending);
    run.step(sample(base, us(400), true, true));
    assert!(
        matches!(run.sent.as_slice(), [Key::StartBounds(Some(t)), Key::Edge(Edge::Press(at))]
        if *t == base + us(190) && *at == base + us(410))
    );
}

#[test]
fn early_release_and_stale_or_unknown_history_bound_the_next_start() {
    let base = Instant::now();
    let mut run = Run::new();
    run.step(sample(base, us(100), true, false));
    run.step(sample(base, us(200), true, true));
    run.step(sample(base, us(300), true, true));
    let mut release = sample(base, us(400), true, false);
    release.up = Up::Release;
    run.step(release);
    run.step(sample(base, us(500), true, true));
    assert!(
        matches!(&run.sent[4..], [Key::StartBounds(Some(t)), Key::Edge(Edge::Press(_))]
        if *t == base + us(290))
    );

    let mut stale = Run::new();
    stale.step(sample(base, us(100), true, false));
    stale.step(sample(base, MAX_GAP + us(200), true, true));
    assert!(matches!(
        stale.sent[..],
        [
            Key::Barrier(_),
            Key::StartBounds(None),
            Key::Edge(Edge::Press(_))
        ]
    ));

    let mut unknown = Run::new();
    unknown.step(sample(base, us(100), true, false));
    let mut up = sample(base, us(200), true, false);
    up.up = Up::Unknown;
    unknown.step(up);
    unknown.step(sample(base, us(300), true, true));
    assert!(matches!(unknown.sent[0], Key::StartBounds(None)));
}

#[test]
fn loss_and_skipped_starts_clear_bounds_until_a_clean_up() {
    let base = Instant::now();
    for skipped in [0, 1, 2] {
        let mut run = Run::new();
        run.step(sample(base, us(100), true, false));
        let mut uncertain = sample(base, us(200), true, false);
        if skipped == 0 {
            uncertain.pending = Some(true);
        } else {
            uncertain.skipped = skipped;
        }
        run.step(uncertain);
        run.step(sample(base, us(300), true, true));
        assert!(
            run.sent
                .iter()
                .any(|key| matches!(key, Key::StartBounds(None)))
        );
    }

    let mut run = Run::new();
    run.step(sample(base, us(100), true, false));
    run.step(sample(base, us(200), false, false));
    run.step(sample(base, us(300), true, false));
    run.step(sample(base, us(400), true, true));
    assert!(
        matches!(run.sent.as_slice(), [Key::Barrier(_), Key::Away, Key::Barrier(_), Key::StartBounds(Some(t)), Key::Edge(Edge::Press(_))]
        if *t == base + us(290))
    );
}

#[test]
fn bounds_follow_future_parked_and_equal_time_replacement_presses() {
    let base = Instant::now();
    let (link, mut keys) = link();
    assert!(link.send(Key::StartBounds(Some(base))));
    assert!(link.send(Key::Edge(Edge::Press(base + us(20)))));
    assert!(keys.edge(base).is_none());
    assert_eq!(keys.earliest(), None);
    for _ in 0..3 {
        assert!(keys.pressed(base + us(20)).is_some());
        assert_eq!(keys.earliest(), Some(base));
        assert_eq!(keys.previous(), None);
    }
    assert!(link.send(Key::Skipped {
        at: base + us(20),
        multiple: true
    }));
    assert!(link.send(Key::StartBounds(Some(base + us(10)))));
    assert!(link.send(Key::Edge(Edge::Press(base + us(20)))));
    assert!(keys.pressed(base + us(20)).is_some());
    assert_eq!(keys.earliest(), Some(base + us(10)));
    assert_eq!(keys.previous(), Some(base + us(20)));
}

#[test]
fn parked_disagreement_survives_rechecks_and_recovers() {
    let base = Instant::now();
    let (link, mut keys) = link();
    assert!(link.send(Key::Edge(Edge::Press(base))));
    assert!(link.send(Key::Through(base + us(10))));
    assert!(link.send(Key::CheckingRelease(base + us(10))));
    for _ in 0..3 {
        let down = keys.pressed(base + us(20)).unwrap();
        assert_eq!(down.through, None);
        assert_eq!(keys.through(), Through::Until(base));
    }
    assert!(link.send(Key::Through(base + us(30))));
    assert_eq!(
        keys.pressed(base + us(30)).unwrap().through,
        Some(base + us(30))
    );
}

#[test]
fn skipped_starts_update_history_at_their_time_and_stop_warm_consumers() {
    let base = Instant::now();
    let (link, mut keys) = link();
    assert!(link.send(Key::Skipped {
        at: base + us(10),
        multiple: true
    }));
    assert!(keys.edge(base).is_none());
    assert_eq!(keys.previous(), None);
    assert!(link.send(Key::Edge(Edge::Press(base + us(20)))));
    assert!(matches!(keys.edge(base + us(20)), Some(Edge::Press(_))));
    assert_eq!(keys.previous(), Some(base + us(10)));

    keys.stop_when_away();
    assert!(link.send(Key::Skipped {
        at: base + us(30),
        multiple: false
    }));
    assert!(link.send(Key::Edge(Edge::Press(base + us(40)))));
    assert!(keys.edge(base + us(40)).is_none());
    assert!(keys.away());
    keys.go_on();
    assert!(matches!(keys.edge(base + us(40)), Some(Edge::Press(_))));
    assert_eq!(keys.previous(), Some(base + us(30)));
}

#[test]
fn skipped_equal_stamps_invalidate_a_parked_press_without_deduplication() {
    let base = Instant::now();
    let (link, mut keys) = link();
    assert!(link.send(Key::Edge(Edge::Press(base))));
    assert!(keys.pressed(base).is_some());
    assert!(keys.pressed(base).is_some());
    assert!(link.send(Key::Skipped {
        at: base,
        multiple: true
    }));
    assert!(link.send(Key::Edge(Edge::Press(base))));
    assert!(keys.pressed(base).is_some());
    assert_eq!(keys.previous(), Some(base));
}

fn press_release(edges: &[Edge]) -> (Instant, Instant) {
    match edges {
        [Edge::Press(press), Edge::Release(release)] => (*press, *release),
        other => panic!("expected a press and a release, got {other:?}"),
    }
}

#[test]
fn press_and_release_stamps_are_inside_the_true_hold() {
    let base = Instant::now();
    // Every phase of the key against the reads, one microsecond apart.
    for shift in 0..4_000 {
        let down = Duration::from_millis(100) + us(shift);
        let up = down + Duration::from_millis(250);
        let mut run = Run::new();
        run.scan(base, us(1_000), Duration::from_millis(500), down, up);
        let (press, release) = press_release(&run.edges());
        assert!(press >= base + down, "shift {shift}");
        assert!(release <= base + up, "shift {shift}");
        // At most one period and the read time are trimmed at each end.
        assert!(press <= base + down + POLL + us(10), "shift {shift}");
        assert!(release + POLL + us(10) >= base + up, "shift {shift}");
    }
}

#[test]
fn autorepeat_never_makes_edges() {
    let base = Instant::now();
    let mut run = Run::new();
    run.step(sample(base, us(0), true, false));
    for k in 1..=100 {
        run.step(sample(base, POLL * k, true, true));
    }
    assert_eq!(run.edges().len(), 1);
    assert!(matches!(run.edges()[0], Edge::Press(_)));
    // Every down sample after the first reports how far the key stayed down.
    let through: Vec<Instant> = run
        .sent
        .iter()
        .filter_map(|key| match key {
            Key::Through(at) => Some(*at),
            Key::StartBounds(_)
            | Key::Edge(_)
            | Key::CheckingRelease(_)
            | Key::Barrier(_)
            | Key::Away
            | Key::Skipped { .. } => None,
        })
        .collect();
    assert_eq!(through.len(), 99);
    assert_eq!(through[98], base + POLL * 100 - us(10));
}

#[test]
fn a_key_held_at_start_needs_a_fresh_press() {
    let base = Instant::now();
    let mut run = Run::new();
    for k in 0..10 {
        run.step(sample(base, POLL * k, true, true));
    }
    assert!(run.sent.is_empty());
    assert_eq!(run.gate.period(), BLOCKED_POLL);
    run.step(sample(base, POLL * 10, true, false));
    assert_eq!(run.gate.period(), POLL);
    run.step(sample(base, POLL * 11, true, true));
    assert!(matches!(run.edges()[..], [Edge::Press(_)]));
}

#[test]
fn focus_loss_mid_hold_is_lost_and_needs_a_fresh_press() {
    let base = Instant::now();
    let mut run = Run::new();
    run.step(sample(base, POLL, true, false));
    run.step(sample(base, POLL * 2, true, true));
    run.step(sample(base, POLL * 3, false, true));
    assert!(matches!(
        run.sent[..],
        [
            Key::StartBounds(_),
            Key::Edge(Edge::Press(_)),
            Key::Barrier(_),
            Key::Edge(Edge::Lost),
            Key::Away
        ]
    ));
    // Focus comes back with the key still down: nothing until it is let go.
    run.step(sample(base, POLL * 4, true, true));
    run.step(sample(base, POLL * 5, true, true));
    assert_eq!(run.edges().len(), 2);
    run.step(sample(base, POLL * 6, true, false));
    run.step(sample(base, POLL * 7, true, true));
    assert!(matches!(run.edges()[2..], [Edge::Press(_)]));
}

#[test]
fn a_press_without_focus_does_not_count() {
    let base = Instant::now();
    let mut run = Run::new();
    run.step(sample(base, POLL, true, false));
    run.step(sample(base, POLL * 2, false, true));
    run.step(sample(base, POLL * 3, true, true));
    run.step(sample(base, POLL * 4, true, false));
    // Losing focus while up is told once, and needs the key to be seen up again.
    assert!(matches!(
        run.sent[..],
        [Key::Barrier(_), Key::Away, Key::Barrier(_)]
    ));
    run.step(sample(base, POLL * 5, false, false));
    run.step(sample(base, POLL * 6, false, false));
    run.step(sample(base, POLL * 7, true, true));
    assert!(matches!(
        run.sent[..],
        [
            Key::Barrier(_),
            Key::Away,
            Key::Barrier(_),
            Key::Barrier(_),
            Key::Away
        ]
    ));
}

#[test]
fn a_long_gap_while_down_is_lost() {
    let base = Instant::now();
    let mut run = Run::new();
    run.step(sample(base, POLL, true, false));
    run.step(sample(base, POLL * 2, true, true));
    // Exactly the limit between the ends of two reads is still fine.
    let at = POLL * 2 + MAX_GAP;
    run.step(sample(base, at, true, true));
    assert_eq!(run.edges().len(), 1);
    run.step(sample(base, at + MAX_GAP + us(1), true, true));
    assert!(matches!(run.edges()[..], [Edge::Press(_), Edge::Lost]));
    assert_eq!(run.gate.period(), BLOCKED_POLL);
}

#[test]
fn a_stall_inside_a_read_while_down_is_lost() {
    let base = Instant::now();
    let mut run = Run::new();
    run.step(sample(base, POLL, true, false));
    run.step(sample(base, POLL * 2, true, true));
    let previous = run.previous.unwrap();
    // The thread stalled between the start of the read and the read itself.
    run.step(Sample {
        eligible: true,
        away: false,
        down: true,
        skipped: 0,
        checking_release: false,
        pending: None,
        up: Up::Unknown,
        before: previous + POLL,
        after: previous + POLL + MAX_GAP,
    });
    assert!(matches!(run.edges()[..], [Edge::Press(_), Edge::Lost]));
}

#[test]
fn a_long_gap_while_up_is_harmless() {
    let base = Instant::now();
    let mut run = Run::new();
    run.step(sample(base, POLL, true, false));
    run.step(sample(base, POLL + MAX_GAP * 3, true, true));
    assert!(matches!(run.edges()[..], [Edge::Press(_)]));
}

#[test]
fn a_one_sample_tap_ends_where_it_begins() {
    let base = Instant::now();
    let mut run = Run::new();
    run.step(sample(base, POLL, true, false));
    run.step(sample(base, POLL * 2, true, true));
    run.step(sample(base, POLL * 3, true, false));
    let (press, release) = press_release(&run.edges());
    assert_eq!(press, base + POLL * 2 + us(10));
    assert_eq!(release, press);
}

#[test]
fn watch_polls_at_the_gate_period_and_stops_with_the_console() {
    let base = Instant::now();
    let (link, keys) = link();
    let script = [true, false, true, true, true, false, true, false];
    let mut reads = 0;
    let mut sleeps = Vec::new();
    let mut keys = Some(keys);
    let mut seen = Vec::new();
    watch(
        || {
            assert!(reads <= script.len(), "watch kept reading");
            // The console goes away with the key up, once the script runs out.
            if reads == script.len()
                && let Some(mut keys) = keys.take()
            {
                while let Some(edge) = keys.edge(base + Duration::from_secs(1)) {
                    seen.push(edge);
                    assert!(seen.len() <= 8, "{seen:?}");
                }
            }
            let down = script.get(reads).copied().unwrap_or(false);
            reads += 1;
            Some(sample(base, POLL * reads as u32, true, down))
        },
        |period| sleeps.push(period),
        &link,
    );
    // Blocked until the key is seen up, then fast while it can count.
    assert_eq!(sleeps[..2], [BLOCKED_POLL, POLL]);
    assert!(sleeps[2..].iter().all(|period| *period == POLL));
    assert_eq!(reads, script.len() + 1);
    assert!(matches!(
        seen[..],
        [
            Edge::Press(_),
            Edge::Release(_),
            Edge::Press(_),
            Edge::Release(_),
        ]
    ));
}

#[test]
fn watch_measures_the_gap_from_the_read_before() {
    let base = Instant::now();
    let (link, keys) = link();
    // Each read takes 10 ms. The ends of the reads at 12 and 112 ms are 100 ms
    // apart, which is fine; those at 140 and 241 ms are 101 ms apart.
    let script = [
        (4, false),
        (8, false),
        (12, true),
        (112, true),
        (130, false),
        (140, true),
        (241, true),
    ];
    let mut reads = 0;
    let mut keys = Some(keys);
    let mut seen = Vec::new();
    watch(
        || {
            assert!(reads <= script.len(), "watch kept reading");
            if reads == script.len()
                && let Some(mut keys) = keys.take()
            {
                while let Some(edge) = keys.edge(base + Duration::from_secs(1)) {
                    seen.push(edge);
                    assert!(seen.len() <= 8, "{seen:?}");
                }
            }
            let (at, down) = script.get(reads).copied().unwrap_or((300, false));
            reads += 1;
            Some(Sample {
                eligible: true,
                away: false,
                down,
                skipped: 0,
                checking_release: false,
                pending: None,
                up: if !down {
                    Up::Clean(base + Duration::from_millis(at))
                } else {
                    Up::Unknown
                },
                before: base + Duration::from_millis(at),
                after: base + Duration::from_millis(at + 10),
            })
        },
        |_| {},
        &link,
    );
    assert!(matches!(
        seen[..],
        [Edge::Press(_), Edge::Release(_), Edge::Press(_), Edge::Lost]
    ));
}

#[test]
fn watch_keeps_disagreement_cadence_and_enforces_gap() {
    let base = Instant::now();
    let (link, mut keys) = link();
    let mut reads = 0;
    let mut sleeps = Vec::new();
    watch(
        || {
            let (at, down, checking) = match reads {
                0 => (4, false, false),
                1 => (8, true, false),
                2 => (108, true, true),
                3 => (212, true, true),
                _ => return None,
            };
            reads += 1;
            let mut value = sample(base, Duration::from_millis(at), true, down);
            value.checking_release = checking;
            Some(value)
        },
        |period| sleeps.push(period),
        &link,
    );
    assert_eq!(sleeps, [POLL, POLL, POLL, BLOCKED_POLL]);
    assert!(matches!(
        keys.edge(base + Duration::from_secs(1)),
        Some(Edge::Press(_))
    ));
    assert!(matches!(
        keys.edge(base + Duration::from_secs(1)),
        Some(Edge::Lost)
    ));
}

#[test]
fn watch_stops_when_a_send_fails() {
    let base = Instant::now();
    let (link, keys) = link();
    let mut reads = 0;
    // The receiver is gone but the flag is not set: only a send can tell.
    let (tx, rx) = std::sync::mpsc::channel();
    drop(rx);
    let broken = Link {
        keys: tx,
        gone: Arc::clone(&link.gone),
    };
    watch(
        || {
            reads += 1;
            assert!(reads < 10, "watch kept reading");
            Some(sample(base, POLL * reads, true, reads > 1))
        },
        |_| {},
        &broken,
    );
    assert_eq!(reads, 2);
    drop(keys);
}

#[test]
fn keys_hand_over_edges_in_order_and_hold_back_later_ones() {
    let base = Instant::now();
    let (link, mut keys) = link();
    assert_eq!(keys.through(), Through::Open);
    link.keys
        .send(Key::Edge(Edge::Press(base + us(100))))
        .unwrap();
    link.keys.send(Key::Through(base + us(200))).unwrap();
    link.keys
        .send(Key::Edge(Edge::Release(base + us(300))))
        .unwrap();
    assert!(keys.edge(base + us(99)).is_none());
    assert_eq!(keys.through(), Through::Open);
    assert!(matches!(keys.edge(base + us(100)), Some(Edge::Press(at)) if at == base + us(100)));
    assert_eq!(keys.through(), Through::Until(base + us(100)));
    // The release is read but stamped after `now`: it waits, and the
    // watermark stops at the last time before it.
    assert!(keys.edge(base + us(250)).is_none());
    assert_eq!(keys.through(), Through::Until(base + us(200)));
    assert!(keys.edge(base + us(299)).is_none());
    assert!(matches!(keys.edge(base + us(300)), Some(Edge::Release(at)) if at == base + us(300)));
    assert_eq!(keys.through(), Through::Open);
    assert!(keys.edge(base + us(400)).is_none());
}

#[test]
fn a_parked_future_press_and_its_marks_wait_for_their_time() {
    let base = Instant::now();
    let (link, mut keys) = link();
    link.keys
        .send(Key::Edge(Edge::Press(base + us(100))))
        .unwrap();
    link.keys.send(Key::Through(base + us(200))).unwrap();
    assert!(keys.pressed(base + us(200)).is_some());
    assert!(keys.edge(base + us(99)).is_none());
    assert_eq!(keys.through(), Through::Until(base + us(100)));
    assert!(matches!(keys.edge(base + us(100)), Some(Edge::Press(at)) if at == base + us(100)));
    assert!(keys.edge(base + us(200)).is_none());
    assert_eq!(keys.through(), Through::Until(base + us(200)));
}

#[test]
fn watermarks_behind_an_undelivered_edge_stay_unread() {
    let base = Instant::now();
    let (link, mut keys) = link();
    link.keys.send(Key::Edge(Edge::Press(base))).unwrap();
    assert!(keys.edge(base).is_some());
    link.keys
        .send(Key::Edge(Edge::Release(base + us(500))))
        .unwrap();
    link.keys
        .send(Key::Edge(Edge::Press(base + us(600))))
        .unwrap();
    link.keys.send(Key::Through(base + us(900))).unwrap();
    assert!(keys.edge(base + us(100)).is_none());
    assert_eq!(keys.through(), Through::Until(base));
    assert!(matches!(
        keys.edge(base + us(1_000)),
        Some(Edge::Release(_))
    ));
    assert!(matches!(keys.edge(base + us(1_000)), Some(Edge::Press(_))));
    assert_eq!(keys.through(), Through::Until(base + us(600)));
    assert!(keys.edge(base + us(1_000)).is_none());
    assert_eq!(keys.through(), Through::Until(base + us(900)));
    // A stale watermark never moves it back.
    link.keys.send(Key::Through(base + us(700))).unwrap();
    assert!(keys.edge(base + us(1_000)).is_none());
    assert_eq!(keys.through(), Through::Until(base + us(900)));
}

#[test]
fn the_watermark_never_passes_a_later_release() {
    let base = Instant::now();
    for shift in 0..400 {
        let down = Duration::from_millis(10) + us(shift * 7);
        let up = down + Duration::from_millis(40) + us(shift * 3);
        let mut run = Run::new();
        run.scan(base, us(500), Duration::from_millis(120), down, up);
        let (link, mut keys) = link();
        for key in &run.sent {
            link.keys.send(*key).unwrap();
        }
        drop(link);
        let (_, release) = press_release(&run.edges());
        // The console ticks at coarse times that may fall before the edges.
        let mut now = base;
        let mut edges = Vec::new();
        while edges.len() < 2 {
            while let Some(edge) = keys.edge(now) {
                edges.push(edge);
                assert!(edges.len() <= 2, "shift {shift}: {edges:?}");
            }
            if edges.len() < 2
                && let Through::Until(known) = keys.through()
            {
                assert!(known <= release, "shift {shift}");
            }
            now += Duration::from_millis(3);
        }
        assert_eq!(keys.through(), Through::Open);
        assert!(keys.edge(now).is_none(), "no loss after a release");
    }
}

#[test]
fn a_key_thread_gone_while_down_is_lost_once() {
    let base = Instant::now();
    let (link, mut keys) = link();
    link.keys.send(Key::Edge(Edge::Press(base))).unwrap();
    link.keys.send(Key::Through(base + us(10))).unwrap();
    drop(link);
    assert!(matches!(keys.edge(base + us(20)), Some(Edge::Press(_))));
    assert!(matches!(keys.edge(base + us(20)), Some(Edge::Lost)));
    assert_eq!(keys.through(), Through::Open);
    assert!(keys.edge(base + us(30)).is_none());
    assert!(keys.edge(base + us(40)).is_none());

    // Gone while up: nothing to report.
    let (link, mut keys) = super::link();
    drop(link);
    assert!(keys.edge(base).is_none());
    assert!(keys.edge(base).is_none());
}

#[test]
fn a_waiting_press_is_seen_without_being_taken() {
    let base = Instant::now();
    let (link, mut keys) = link();
    assert!(keys.pressed(base).is_none());
    for key in [
        Key::Edge(Edge::Release(base)),
        Key::Edge(Edge::Lost),
        Key::Edge(Edge::Press(base + us(100))),
        Key::Through(base + us(200)),
    ] {
        assert!(link.send(key));
    }
    // The ends of earlier presses are dropped, and the press waits for its time.
    assert!(keys.pressed(base + us(99)).is_none());
    // Looking twice changes nothing, and reads nothing past the press.
    assert_eq!(
        keys.pressed(base + us(100)).map(|d| d.at),
        Some(base + us(100))
    );
    assert_eq!(
        keys.pressed(base + us(100)).map(|d| d.at),
        Some(base + us(100))
    );
    assert!(link.send(Key::Edge(Edge::Release(base + us(300)))));
    assert!(matches!(keys.edge(base + us(250)), Some(Edge::Press(at)) if at == base + us(100)));
    assert_eq!(keys.through(), Through::Until(base + us(100)));
    assert!(keys.edge(base + us(250)).is_none());
    assert_eq!(keys.through(), Through::Until(base + us(200)));
    assert!(matches!(keys.edge(base + us(300)), Some(Edge::Release(at)) if at == base + us(300)));
    // A key thread gone with the key up is no press.
    drop(link);
    assert!(keys.pressed(base + us(400)).is_none());
}

#[test]
fn cold_lookahead_stops_at_the_first_end_and_replays_its_marks() {
    let base = Instant::now();
    let (link, mut keys) = link();
    assert!(link.send(Key::Edge(Edge::Press(base))));
    assert!(link.send(Key::Through(base + us(30))));
    assert!(link.send(Key::Through(base + us(20))));
    let down = keys.pressed(base + us(10)).unwrap();
    assert_eq!(down.through, Some(base + us(10)));
    assert!(!down.resumed);
    assert_eq!(keys.through(), Through::Until(base));
    assert!(keys.pressed(base + us(40)).unwrap().resumed);
    assert!(matches!(keys.edge(base + us(40)), Some(Edge::Press(_))));
    assert_eq!(keys.through(), Through::Until(base));
    assert!(keys.edge(base + us(40)).is_none());
    assert_eq!(keys.through(), Through::Until(base + us(30)));

    assert!(link.send(Key::Edge(Edge::Release(base + us(100)))));
    assert!(link.send(Key::Edge(Edge::Press(base + us(110)))));
    assert!(link.send(Key::Through(base + us(120))));
    assert!(keys.pressed(base + us(50)).is_none());
    assert_eq!(keys.through(), Through::Until(base + us(30)));
    assert_eq!(keys.pressed(base + us(120)).unwrap().at, base + us(110));
}

#[test]
fn a_disconnected_key_cannot_supply_a_cold_press() {
    let base = Instant::now();
    let (link, mut keys) = link();
    assert!(link.send(Key::Edge(Edge::Press(base))));
    assert!(link.send(Key::Through(base + us(10))));
    drop(link);
    assert!(keys.pressed(base + us(20)).is_none());
    assert_eq!(keys.through(), Through::Open);
    assert!(keys.edge(base + us(20)).is_none());
}

#[test]
fn rechecking_a_parked_press_is_not_a_second_equal_time_edge() {
    let base = Instant::now();
    let (link, mut keys) = link();
    assert!(link.send(Key::Edge(Edge::Press(base))));
    assert!(!keys.pressed(base).unwrap().resumed);
    assert!(keys.pressed(base).unwrap().resumed);
    assert_eq!(keys.previous(), None);
    assert!(link.send(Key::Edge(Edge::Release(base))));
    assert!(link.send(Key::Edge(Edge::Press(base))));
    assert!(!keys.pressed(base).unwrap().resumed);
    assert_eq!(keys.previous(), Some(base));
}

#[test]
fn every_press_is_remembered_once_even_if_nobody_held_it() {
    let base = Instant::now();
    let at = |k| base + POLL * k;
    let (link, mut keys) = link();
    let send = |key| assert!(link.send(key));
    send(Key::Edge(Edge::Press(at(1))));
    assert_eq!(keys.pressed(at(1)).map(|d| d.at), Some(at(1)));
    assert_eq!(keys.pressed(at(1)).map(|d| d.at), Some(at(1)));
    assert_eq!(keys.previous(), None);
    // It ends before anybody takes it.
    send(Key::Edge(Edge::Release(at(2))));
    assert_eq!(keys.pressed(at(2)), None);
    send(Key::Edge(Edge::Press(at(3))));
    assert_eq!(keys.pressed(at(3)).map(|d| d.at), Some(at(3)));
    assert_eq!(keys.previous(), Some(at(1)));
    keys.drop_press();
    assert_eq!(keys.pressed(at(3)), None);
    send(Key::Edge(Edge::Release(at(4))));
    send(Key::Edge(Edge::Press(at(5))));
    while keys.edge(at(5)).is_some() {}
    assert_eq!(keys.previous(), Some(at(3)));
}

#[test]
fn edges_stop_at_the_loss_of_the_key_only_when_asked() {
    let base = Instant::now();
    let (press, again) = (base + POLL, base + POLL * 2);
    for stops in [false, true] {
        let (link, mut keys) = link();
        if stops {
            keys.stop_when_away();
        }
        for key in [
            Key::Edge(Edge::Press(press)),
            Key::Edge(Edge::Lost),
            Key::Away,
            Key::Edge(Edge::Press(again)),
        ] {
            assert!(link.send(key));
        }
        assert!(matches!(keys.edge(again), Some(Edge::Press(at)) if at == press));
        assert!(matches!(keys.edge(again), Some(Edge::Lost)));
        if stops {
            assert!(keys.edge(again).is_none() && keys.edge(again).is_none());
            keys.go_on();
        }
        assert!(!keys.away());
        assert!(matches!(keys.edge(again), Some(Edge::Press(at)) if at == again));
    }
}

/// A read that says nothing sure about the key, while it is still meant for BouBou.
fn unclear(base: Instant, at: Duration) -> Sample {
    Sample {
        eligible: false,
        away: false,
        ..sample(base, at, true, false)
    }
}

#[test]
fn an_unclear_read_needs_a_fresh_press_but_is_no_interruption() {
    let base = Instant::now();
    let mut run = Run::new();
    run.step(sample(base, POLL, true, false));
    run.step(unclear(base, POLL * 2));
    assert!(matches!(run.sent[..], [Key::Barrier(_)]));
    // Leaving after it is still told, and only once.
    run.step(unclear(base, POLL * 3));
    run.step(sample(base, POLL * 4, false, false));
    run.step(sample(base, POLL * 5, false, false));
    assert!(matches!(
        run.sent[..],
        [Key::Barrier(_), Key::Barrier(_), Key::Away]
    ));
    // With the key down, the hold is lost, and again nothing more.
    run.step(sample(base, POLL * 6, true, false));
    run.step(sample(base, POLL * 7, true, true));
    run.step(unclear(base, POLL * 8));
    run.step(sample(base, POLL * 9, true, false));
    assert!(matches!(
        run.sent[3..],
        [
            Key::Barrier(_),
            Key::StartBounds(_),
            Key::Edge(Edge::Press(_)),
            Key::Barrier(_),
            Key::Edge(Edge::Lost),
            Key::Barrier(_)
        ]
    ));
}

#[test]
fn a_suspend_is_an_interruption_even_if_the_game_is_still_in_front() {
    let base = Instant::now();
    for down in [false, true] {
        let mut run = Run::new();
        run.step(sample(base, POLL, true, false));
        run.step(sample(base, POLL * 2, true, down));
        let before = run.sent.len();
        run.step(sample(base, POLL * 2 + SUSPEND + us(1), true, down));
        assert!(matches!(run.sent[run.sent.len() - 1], Key::Away));
        let lost = matches!(run.sent.get(before + 1), Some(Key::Edge(Edge::Lost)));
        assert_eq!(
            (lost, run.sent.len() - before),
            (down, 2 + usize::from(down))
        );
    }
}

#[test]
fn continuity_barrier_fences_history_without_a_start() {
    let base = Instant::now();
    for desktop in [false, true] {
        let (link, mut keys) = link();
        if desktop {
            keys.stop_when_away();
        }
        assert!(link.send(Key::Barrier(base + us(20))));
        assert!(link.send(Key::StartBounds(Some(base + us(30)))));
        assert!(link.send(Key::Edge(Edge::Press(base + us(40)))));
        assert!(keys.edge(base + us(19)).is_none());
        if desktop {
            assert!(matches!(keys.edge(base + us(20)), Some(Edge::Lost)));
        } else {
            assert!(keys.edge(base + us(20)).is_none());
        }
        assert!(matches!(keys.edge(base + us(40)), Some(Edge::Press(_))));
        assert_eq!(keys.previous(), Some(base + us(20)));
        assert_eq!(keys.earliest(), Some(base + us(30)));
    }
}

#[test]
fn a_press_that_has_already_ended_is_not_reported() {
    let base = Instant::now();
    let at = |k| base + POLL * k;
    let (link, mut keys) = link();
    let send = |key| assert!(link.send(key));
    for end in [Edge::Lost, Edge::Release(at(2))] {
        for left in [false, true] {
            send(Key::Edge(Edge::Press(at(1))));
            send(Key::Through(at(2)));
            send(Key::Edge(end));
            if left {
                send(Key::Away);
            }
            assert!(keys.pressed(at(9)).is_none());
        }
    }
    // The newest one counts while it is held.
    send(Key::Edge(Edge::Press(at(3))));
    send(Key::Edge(Edge::Release(at(4))));
    send(Key::Edge(Edge::Press(at(5))));
    send(Key::Through(at(6)));
    assert_eq!(keys.pressed(at(9)).map(|d| d.at), Some(at(5)));
    assert!(matches!(keys.edge(at(9)), Some(Edge::Press(when)) if when == at(5)));
    assert!(keys.edge(at(9)).is_none());
}
