use super::super::super::held::Edge;
use super::super::{Gate, Key, POLL, link, watch};
use super::*;
use std::collections::VecDeque;
use std::time::Duration;

/// Left Ctrl's scan code with the E0 prefix.
const RIGHT_CTRL: Button = Button::Key(0x1D | EXTENDED);

/// A keyboard whose reports the test queues.
#[derive(Default)]
struct Script {
    queue: VecDeque<Message>,
    held: bool,
    /// The key state never shows the key, as when a layout gives its scan
    /// code another virtual key.
    blind: bool,
    refuse: bool,
    refuse_stop: bool,
    on: bool,
    starts: usize,
    stops: usize,
}

impl Keyboard for Script {
    fn start(&mut self, _button: Button) -> bool {
        self.starts += 1;
        self.on = !self.refuse;
        self.on
    }

    fn stop(&mut self) -> bool {
        self.stops += 1;
        self.on &= self.refuse_stop;
        !self.on
    }

    fn held(&self) -> bool {
        self.held && !self.blind
    }

    fn take(&mut self) -> Option<Message> {
        self.queue.pop_front()
    }
}

/// Reads through a gate and collects its edges. The gate runs on a clock of
/// its own, one poll per read, so a slow test machine never makes a gap.
struct Run {
    reader: Reader<Script>,
    gate: Gate,
    at: Instant,
    previous: Option<Instant>,
    edges: Vec<Edge>,
}

impl Run {
    fn new() -> Self {
        Self {
            reader: Reader::new(Script::default()),
            gate: Gate::new(),
            at: Instant::now(),
            previous: None,
            edges: Vec::new(),
        }
    }

    /// Raw input on, and the gate armed with the key up.
    fn armed() -> Self {
        let mut run = Self::new();
        assert!(!run.read(true).eligible);
        assert!(run.read(true).eligible);
        run
    }

    fn keyboard(&mut self) -> &mut Script {
        &mut self.reader.keyboard
    }

    /// Queues reports, with the key state following the last press or release.
    fn queue(&mut self, reports: &[Report]) {
        let keyboard = self.keyboard();
        keyboard
            .queue
            .extend(reports.iter().copied().map(Into::into));
        if let Some(last) = reports.iter().rfind(|&&report| report != Report::Unknown) {
            keyboard.held = *last == Report::Down;
        }
    }

    fn read(&mut self, allowed: bool) -> Sample {
        self.read_with(&mut || allowed)
    }

    fn read_with(&mut self, allowed: &mut impl FnMut() -> bool) -> Sample {
        self.read_named(&mut || allowed().then_some(RIGHT_CTRL))
    }

    fn read_named(&mut self, allowed: &mut impl FnMut() -> Option<Button>) -> Sample {
        let read = self.reader.read(allowed).unwrap();
        assert!(read.before <= read.after);
        self.at += POLL;
        let sample = Sample {
            before: self.at,
            after: self.at + Duration::from_micros(10),
            ..read
        };
        let edges = &mut self.edges;
        assert!(self.gate.step(sample, self.previous, &mut |key| {
            if let Key::Edge(edge) = key {
                edges.push(edge);
            }
            true
        }));
        if sample.pending.is_none() || sample.away {
            self.previous = Some(sample.after);
        }
        sample
    }
}

#[test]
fn up_evidence_tracks_complete_scans_releases_and_loss() {
    let mut reader = Reader::new(Script::default());
    assert_eq!(
        reader.read(&mut || Some(RIGHT_CTRL)).unwrap().up,
        Up::Unknown
    );
    reader
        .keyboard
        .queue
        .extend((0..MESSAGES_PER_READ).map(|_| Message {
            changed: false,
            report: None,
        }));
    let first = reader.read(&mut || Some(RIGHT_CTRL)).unwrap();
    assert_eq!(first.up, Up::Unknown);
    let last = reader.read(&mut || Some(RIGHT_CTRL)).unwrap();
    assert_eq!(last.up, Up::Clean(first.before));

    reader.keyboard.queue.push_back(Report::Down.into());
    assert_eq!(
        reader.read(&mut || Some(RIGHT_CTRL)).unwrap().up,
        Up::Unknown
    );
    reader
        .keyboard
        .queue
        .extend([Report::Up.into(), Report::Down.into()]);
    let release = reader.read(&mut || Some(RIGHT_CTRL)).unwrap();
    assert_eq!(release.up, Up::Release);
    assert_eq!(reader.keyboard.queue.len(), 1);
    assert_eq!(
        reader.read(&mut || Some(RIGHT_CTRL)).unwrap().up,
        Up::Unknown
    );

    reader
        .keyboard
        .queue
        .extend([Report::Unknown.into(), Report::Up.into()]);
    assert_eq!(reader.read(&mut || Some(RIGHT_CTRL)).unwrap().up, Up::Loss);
    assert!(matches!(
        reader.read(&mut || Some(RIGHT_CTRL)).unwrap().up,
        Up::Clean(_)
    ));
}

#[test]
fn loss_in_an_earlier_chunk_never_proves_up() {
    let mut reader = Reader::new(Script::default());
    reader.read(&mut || Some(RIGHT_CTRL)).unwrap();
    reader.keyboard.queue.push_back(Report::Unknown.into());
    reader
        .keyboard
        .queue
        .extend((1..MESSAGES_PER_READ).map(|_| Message {
            changed: false,
            report: None,
        }));
    assert_eq!(
        reader.read(&mut || Some(RIGHT_CTRL)).unwrap().up,
        Up::Unknown
    );
    assert_eq!(reader.read(&mut || Some(RIGHT_CTRL)).unwrap().up, Up::Loss);
}

#[test]
fn disagreement_requires_release_or_a_fresh_press() {
    for recover in [false, true] {
        let mut run = Run::armed();
        run.queue(&[Report::Down]);
        let press = run.read(true);
        let trusted = run.read(true);
        run.keyboard().held = false;
        assert!(run.read(true).checking_release);
        assert!(run.read(true).checking_release);
        if recover {
            run.keyboard().held = true;
            assert!(!run.read(true).checking_release);
        }
        run.queue(&[Report::Up]);
        run.read(true);
        if recover {
            assert!(matches!(run.edges[..], [Edge::Press(at), Edge::Lost] if at == press.after));
            run.queue(&[Report::Down]);
            run.read(true);
            assert!(matches!(
                run.edges[..],
                [Edge::Press(_), Edge::Lost, Edge::Press(_)]
            ));
        } else {
            assert!(
                matches!(run.edges[..], [Edge::Press(at), Edge::Release(end)]
                if at == press.after && end == trusted.before)
            );
        }
    }
}

#[test]
fn budget_requires_real_exhaustion_before_admitting_a_hold() {
    let mut run = Run::armed();
    run.queue(&[Report::Down; MESSAGES_PER_READ]);
    let previous = run.previous;
    let sample = run.read(true);
    assert_eq!(sample.pending, Some(false));
    assert_eq!(run.previous, previous);
    assert!(run.edges.is_empty());
    assert_eq!(run.read(true).pending, None);
    assert!(matches!(run.edges.as_slice(), [Edge::Press(_)]));
}

#[test]
fn pending_press_with_queued_release_never_counts() {
    let mut run = Run::armed();
    run.queue(&[Report::Down; MESSAGES_PER_READ]);
    run.queue(&[Report::Up]);
    assert!(run.read(true).pending.is_some());
    assert!(run.edges.is_empty());
    let sample = run.read(true);
    assert_eq!(sample.skipped, 1);
    assert!(run.edges.is_empty());
}

#[test]
fn witnessed_hold_resynchronizes_after_registration_loss() {
    for first_denied in [false, true] {
        for held_across in [false, true] {
            for refuse_stop in [false, true] {
                let mut run = Run::armed();
                run.queue(&[Report::Down]);
                if first_denied {
                    let mut permissions = [true, false].into_iter();
                    assert!(run.read_with(&mut || permissions.next().unwrap()).away);
                } else {
                    run.read(true);
                    assert!(matches!(run.edges[..], [Edge::Press(_)]));
                }
                run.keyboard().refuse_stop = refuse_stop;
                run.read(false);
                run.keyboard().held = held_across;
                let registered = run.read(true);
                assert_eq!(registered.down, held_across);
                assert!(!registered.eligible);
                run.read(true);
                run.edges.clear();
                if held_across {
                    run.queue(&[Report::Down]);
                    run.read(true);
                    assert!(run.edges.is_empty());
                    run.queue(&[Report::Up]);
                    run.read(true);
                }
                run.queue(&[Report::Down]);
                run.read(true);
                assert!(
                    matches!(run.edges[..], [Edge::Press(_)]),
                    "first_denied: {first_denied}, held_across: {held_across}, refuse_stop: {refuse_stop}"
                );
            }
        }
    }
}

#[test]
fn witnessed_pending_hold_resynchronizes_after_registration_loss() {
    for chunks in 1..=3 {
        for held_across in [false, true] {
            for deny_after_read in [false, true] {
                let mut run = Run::armed();
                run.queue(&[Report::Down]);
                run.read(true);
                run.edges.clear();
                run.queue(&vec![Report::Down; MESSAGES_PER_READ * chunks]);
                for _ in 1..chunks {
                    assert!(run.read(true).pending.is_some());
                }
                if deny_after_read {
                    let mut permissions = [true, false].into_iter();
                    assert!(run.read_with(&mut || permissions.next().unwrap()).away);
                } else {
                    assert!(run.read(true).pending.is_some());
                    run.read(false);
                }
                run.keyboard().held = held_across;
                run.read(false);
                run.read(true);
                run.read(true);
                run.edges.clear();
                if held_across {
                    run.queue(&[Report::Down]);
                    run.read(true);
                    assert!(run.edges.is_empty());
                    run.queue(&[Report::Up]);
                    run.read(true);
                }
                run.queue(&[Report::Down]);
                run.read(true);
                assert!(matches!(run.edges[..], [Edge::Press(_)]));
            }
        }
    }
}

#[test]
fn early_loss_in_established_multichunk_scan_loses_once() {
    let mut run = Run::armed();
    run.queue(&[Report::Down]);
    run.read(true);
    run.edges.clear();
    run.queue(&[Report::Unknown]);
    run.queue(&[Report::Down; MESSAGES_PER_READ * 2]);
    assert_eq!(run.read(true).pending, Some(true));
    assert!(matches!(run.edges[..], [Edge::Lost]));
    assert_eq!(run.read(true).pending, Some(true));
    run.read(true);
    assert!(matches!(run.edges[..], [Edge::Lost]));
}

#[test]
fn guarded_discard_requires_release_after_loss() {
    for chunks in 0..=2 {
        for mode in 0..=4 {
            let mut run = Run::armed();
            run.keyboard().blind = true;
            run.queue(&[Report::Down; MESSAGES_PER_READ]);
            let mut permissions = [true, false].into_iter();
            run.read_with(&mut || permissions.next().unwrap());
            run.queue(&[Report::Up]);
            run.queue(&vec![Report::Unknown; chunks * MESSAGES_PER_READ]);
            run.keyboard().queue.push_back(Message {
                changed: mode != 0,
                report: match mode {
                    0 => Some(Report::Unknown),
                    1 => None,
                    2 => Some(Report::Up),
                    3 => Some(Report::Down),
                    _ => Some(Report::Unknown),
                },
            });
            if mode == 4 {
                run.queue(&[Report::Up]);
            }
            for _ in 0..4 {
                run.read(false);
            }
            run.read(true);
            run.read(true);
            run.queue(&[Report::Down]);
            run.read(true);
            let released = mode == 2 || mode == 4;
            assert_eq!(
                !run.edges.is_empty(),
                released,
                "chunks: {chunks}, mode: {mode}"
            );
            run.queue(&[Report::Up]);
            run.read(true);
            run.edges.clear();
            run.queue(&[Report::Down]);
            run.read(true);
            assert!(matches!(run.edges[..], [Edge::Press(_)]));
        }
    }
}

#[test]
fn denied_pending_or_ambiguous_holds_require_a_raw_release() {
    for blind in [false, true] {
        for pending in [false, true] {
            let mut run = Run::armed();
            run.keyboard().blind = blind;
            if pending {
                run.queue(&[Report::Down; MESSAGES_PER_READ]);
                let mut permissions = [true, false].into_iter();
                assert!(run.read_with(&mut || permissions.next().unwrap()).away);
            } else {
                run.queue(&[Report::Down, Report::Unknown]);
                run.read(true);
                run.read(false);
            }
            run.keyboard().held = false;
            run.read(false);
            run.read(true);
            run.read(true);
            run.queue(&[Report::Down]);
            run.read(true);
            assert!(run.edges.is_empty(), "blind: {blind}, pending: {pending}");
            run.queue(&[Report::Up]);
            run.read(true);
            run.queue(&[Report::Down]);
            run.read(true);
            assert!(
                matches!(run.edges[..], [Edge::Press(_)]),
                "blind: {blind}, pending: {pending}"
            );
        }
    }
}

#[test]
fn denial_invalidates_a_pending_blind_hold() {
    let mut run = Run::armed();
    run.keyboard().blind = true;
    run.queue(&[Report::Down; MESSAGES_PER_READ]);
    let mut permissions = [true, false].into_iter();
    assert!(run.read_with(&mut || permissions.next().unwrap()).away);
    run.read(false);
    run.read(true);
    run.queue(&[Report::Down]);
    run.read(true);
    assert!(run.edges.is_empty());
    run.queue(&[Report::Up]);
    run.read(true);
    run.queue(&[Report::Down]);
    run.read(true);
    assert!(matches!(run.edges.as_slice(), [Edge::Press(_)]));
}

#[test]
fn discarded_release_and_new_down_still_require_a_release() {
    let mut run = Run::armed();
    run.keyboard().blind = true;
    run.queue(&[Report::Down; MESSAGES_PER_READ]);
    let mut permissions = [true, false].into_iter();
    run.read_with(&mut || permissions.next().unwrap());
    run.queue(&[Report::Up, Report::Down]);
    run.read(false);
    run.read(true);
    run.queue(&[Report::Down]);
    run.read(true);
    assert!(run.edges.is_empty());
    run.queue(&[Report::Up]);
    run.read(true);
    run.queue(&[Report::Down]);
    run.read(true);
    assert!(matches!(run.edges.as_slice(), [Edge::Press(_)]));
}

#[test]
fn idle_discarded_change_does_not_latch() {
    let mut run = Run::new();
    run.keyboard().queue.push_back(Message {
        changed: true,
        report: None,
    });
    run.read(false);
    run.read(true);
    run.read(true);
    run.queue(&[Report::Down]);
    run.read(true);
    assert!(matches!(run.edges[..], [Edge::Press(_)]));
}

#[test]
fn unrelated_and_coincident_messages_are_scanned_in_order() {
    struct Messages(VecDeque<Message>);
    impl Keyboard for Messages {
        fn start(&mut self, _button: Button) -> bool {
            true
        }
        fn stop(&mut self) -> bool {
            true
        }
        fn held(&self) -> bool {
            false
        }
        fn take(&mut self) -> Option<Message> {
            self.0.pop_front()
        }
    }

    let mut reader = Reader::new(Messages(VecDeque::new()));
    reader.read(&mut || Some(RIGHT_CTRL)).unwrap();
    reader.read(&mut || Some(RIGHT_CTRL)).unwrap();
    reader.keyboard.0.extend([
        Report::Down.into(),
        Message {
            changed: false,
            report: None,
        },
        Message {
            changed: true,
            report: Some(Report::Up),
        },
    ]);
    let sample = reader.read(&mut || Some(RIGHT_CTRL)).unwrap();
    assert!(sample.eligible);
    assert!(!sample.down);
    assert_eq!(sample.skipped, 1);
    reader.keyboard.0.push_back(Report::Down.into());
    let next = reader.read(&mut || Some(RIGHT_CTRL)).unwrap();
    assert!(next.eligible && next.down);
}

#[test]
fn only_the_named_key_or_mouse_button_counts() {
    let (left_ctrl, v) = (Button::Key(0x1D), Button::Key(0x2F));
    for (button, code, prefix) in [(RIGHT_CTRL, 0x1D, E0), (left_ctrl, 0x1D, 0), (v, 0x2F, 0)] {
        assert_eq!(decode(button, code, prefix), Some(Report::Down));
        assert_eq!(decode(button, code, prefix | BREAK), Some(Report::Up));
        // Its counterpart, Pause and other keys.
        let others = [
            (code, prefix ^ E0),
            (code, E1),
            (code, E0 | E1),
            (0x38, E0),
            (0x1E, 0),
        ];
        for (code, flags) in others {
            assert_eq!(decode(button, code, flags), None, "{button:?}");
        }
        assert_eq!(decode_mouse(button, 0x3FF), None);
    }
    for number in 1..=5 {
        let button = Button::Mouse(number);
        let (down, up) = (1 << (2 * number - 2), 1 << (2 * number - 1));
        // The other buttons say nothing.
        for others in [0, 0x3FF & !(down | up)] {
            assert_eq!(decode_mouse(button, others), None);
            assert_eq!(decode_mouse(button, others | down), Some(Report::Down));
            assert_eq!(decode_mouse(button, others | up), Some(Report::Up));
        }
        assert_eq!(decode_mouse(button, down | up), Some(Report::Unknown));
        assert_eq!(decode(button, 0x1D, E0), None);
    }
}

#[test]
fn an_overrun_counts_as_missing_keystrokes() {
    assert_eq!(decode(RIGHT_CTRL, 0xFF, 0), Some(Report::Unknown));
    assert_eq!(decode(RIGHT_CTRL, 0xFF, BREAK), Some(Report::Unknown));
}

#[test]
fn a_change_of_key_ends_the_hold_and_the_new_key_needs_a_fresh_press() {
    // The app can also have named no key in between.
    for gap in [false, true] {
        let mut run = Run::armed();
        run.queue(&[Report::Down]);
        run.read(true);
        assert!(matches!(run.edges[..], [Edge::Press(_)]));
        run.queue(&[Report::Unknown]);
        run.read(true);
        run.edges.clear();
        if gap {
            run.read(false);
        }
        // The last key is still down, and its release will not be seen.
        run.keyboard().held = false;
        let new = &mut || Some(Button::Mouse(4));
        assert_eq!(run.read_named(new).away, !gap);
        run.read_named(new);
        run.read_named(new);
        assert!(run.edges.is_empty(), "gap: {gap}");
        run.queue(&[Report::Down]);
        run.read_named(new);
        assert!(matches!(run.edges[..], [Edge::Press(_)]), "gap: {gap}");
    }
}

#[test]
fn raw_input_is_on_only_while_allowed() {
    let mut run = Run::new();
    assert!(!run.read(false).eligible);
    assert_eq!(run.keyboard().starts, 0);
    assert!(!run.read(true).eligible);
    assert!(run.keyboard().on);
    assert!(run.read(true).eligible);
    assert!(run.read(true).eligible);
    assert_eq!(run.keyboard().starts, 1);
    assert!(!run.read(false).eligible);
    assert!(!run.read(false).eligible);
    assert!(!run.keyboard().on);
    assert_eq!(run.keyboard().stops, 1);
}

#[test]
fn the_read_that_loses_permission_is_ineligible() {
    let mut run = Run::armed();
    run.queue(&[Report::Down]);
    let mut answers = [true, false].into_iter();
    let sample = run.read_with(&mut || answers.next().unwrap());
    assert!(!sample.eligible && sample.away);
    assert!(run.edges.is_empty());
    assert!(run.keyboard().on);
    run.read(false);
    assert!(!run.keyboard().on);
    run.read(true);
    run.queue(&[Report::Up]);
    run.read(true);
    run.queue(&[Report::Down]);
    run.read(true);
    assert!(matches!(run.edges[..], [Edge::Press(_)]));
}

#[test]
fn a_refused_start_reads_nothing_and_tries_again() {
    let mut run = Run::new();
    run.keyboard().refuse = true;
    assert!(!run.read(true).eligible);
    assert!(!run.read(true).eligible);
    assert_eq!(run.keyboard().starts, 2);
    run.keyboard().refuse = false;
    assert!(!run.read(true).eligible);
    assert!(run.read(true).eligible);
    assert_eq!(run.keyboard().starts, 3);
}

#[test]
fn a_start_refused_too_often_in_a_row_ends_the_reading() {
    let mut run = Run::new();
    run.keyboard().refuse = true;
    // Leaving the game starts the count over.
    for allowed in [true, false, true] {
        for _ in 1..REFUSED_STARTS {
            run.read(allowed);
        }
    }
    assert!(run.reader.read(&mut || Some(RIGHT_CTRL)).is_none());
    assert_eq!(run.keyboard().starts, 2 * usize::from(REFUSED_STARTS) - 1);
}

#[test]
fn a_refused_stop_is_tried_again() {
    let mut run = Run::armed();
    run.keyboard().refuse_stop = true;
    run.read(false);
    run.read(false);
    assert!(run.keyboard().on);
    assert_eq!(run.keyboard().stops, 2);
    run.keyboard().refuse_stop = false;
    run.read(false);
    run.read(false);
    assert!(!run.keyboard().on);
    assert_eq!(run.keyboard().stops, 3);
}

#[test]
fn a_refused_stop_still_needs_a_fresh_press_afterwards() {
    let mut run = Run::armed();
    run.keyboard().refuse_stop = true;
    // Pressed while not allowed, so its report is dropped.
    run.queue(&[Report::Down]);
    run.read(false);
    assert!(!run.read(true).eligible);
    assert_eq!(run.keyboard().starts, 2);
    assert!(run.read(true).down);
    assert!(run.edges.is_empty(), "{:?}", run.edges);
}

#[test]
fn reports_from_before_the_start_are_dropped() {
    let mut run = Run::new();
    // The key itself stays up.
    run.keyboard().queue.push_back(Report::Down.into());
    assert!(!run.read(false).down);
    assert!(run.keyboard().queue.is_empty());
    run.keyboard().queue.push_back(Report::Down.into());
    assert!(!run.read(true).down);
    assert!(run.keyboard().queue.is_empty());
    let sample = run.read(true);
    assert!(sample.eligible && !sample.down);
    assert!(run.edges.is_empty(), "{:?}", run.edges);
}

#[test]
fn a_key_down_at_the_start_needs_a_release_first() {
    let mut run = Run::new();
    run.keyboard().held = true;
    assert!(run.read(true).down);
    let sample = run.read(true);
    assert!(sample.eligible && sample.down);
    assert!(run.edges.is_empty(), "{:?}", run.edges);
    run.queue(&[Report::Up]);
    run.read(true);
    run.queue(&[Report::Down]);
    run.read(true);
    assert!(matches!(run.edges[..], [Edge::Press(_)]), "{:?}", run.edges);
}

#[test]
fn a_press_and_release_taken_in_together_are_suppressed() {
    let mut run = Run::armed();
    run.queue(&[Report::Down, Report::Up]);
    let sample = run.read(true);
    assert!(!sample.down);
    assert_eq!(sample.skipped, 1);
    assert!(run.keyboard().queue.is_empty());
    assert!(run.edges.is_empty());
}

#[test]
fn multiple_skipped_starts_reach_history_only_after_the_read() {
    let mut run = Run::armed();
    let (link, mut keys) = link();
    run.queue(&[Report::Down, Report::Up, Report::Down, Report::Up]);
    let read = run.reader.read(&mut || Some(RIGHT_CTRL)).unwrap();
    run.at += POLL;
    let sample = Sample {
        before: run.at,
        after: run.at + Duration::from_micros(10),
        ..read
    };
    assert_eq!(sample.skipped, 2);
    assert!(
        run.gate
            .step(sample, run.previous, &mut |key| link.send(key))
    );
    assert!(keys.edge(sample.before).is_none());
    assert_eq!(keys.previous(), None);
    assert!(keys.edge(sample.after).is_none());
    assert_eq!(keys.previous(), Some(sample.after));
    assert_eq!(keys.through(), super::super::Through::Open);
}

#[test]
fn an_ambiguous_hold_survives_a_contradictory_async_level() {
    for blind in [false, true] {
        let mut run = Run::armed();
        run.keyboard().blind = blind;
        run.queue(&[Report::Down, Report::Up, Report::Down]);
        assert_eq!(run.read(true).skipped, 2);
        run.keyboard().held = false;
        for _ in 0..=MISSED_RELEASE {
            run.read(true);
        }
        run.queue(&[Report::Down]);
        run.read(true);
        assert!(run.edges.is_empty(), "blind: {blind}");
        run.queue(&[Report::Up]);
        run.read(true);
        run.queue(&[Report::Down]);
        run.read(true);
        assert!(matches!(run.edges[..], [Edge::Press(_)]), "blind: {blind}");
    }
}

#[test]
fn ambiguous_batches_need_a_raw_release_before_a_new_press() {
    for blind in [false, true] {
        for batch in [
            vec![Report::Down, Report::Up, Report::Down],
            vec![Report::Down, Report::Unknown],
            vec![Report::Down, Report::Unknown, Report::Down],
        ] {
            let mut run = Run::armed();
            run.keyboard().blind = blind;
            run.queue(&batch);
            assert!(run.read(true).skipped > 0);
            assert!(run.keyboard().queue.is_empty());
            for _ in 0..5 {
                run.queue(&[Report::Down]);
                run.read(true);
                run.read(true);
                assert!(run.edges.is_empty(), "{batch:?}");
            }
            run.queue(&[Report::Up]);
            run.read(true);
            run.queue(&[Report::Down]);
            run.read(true);
            assert!(matches!(run.edges[..], [Edge::Press(_)]), "{batch:?}");
        }
    }
}

#[test]
fn idle_loss_recovers_and_counts_tainted_starts() {
    for blind in [false, true] {
        for (batch, skipped) in [
            (vec![Report::Unknown], 0),
            (vec![Report::Down, Report::Unknown, Report::Up], 1),
            (vec![Report::Unknown, Report::Down, Report::Up], 1),
        ] {
            let mut run = Run::armed();
            run.keyboard().blind = blind;
            run.queue(&batch);
            let sample = run.read(true);
            assert!(sample.eligible && !sample.down, "{batch:?}, blind: {blind}");
            assert_eq!(sample.skipped, skipped);
            assert!(run.edges.is_empty());
            run.queue(&[Report::Down]);
            run.read(true);
            assert!(
                matches!(run.edges[..], [Edge::Press(_)]),
                "{batch:?}, blind: {blind}"
            );
        }
    }
}

#[test]
fn tainted_suffix_cannot_revive_a_blocked_repeat() {
    for blind in [false, true] {
        let mut run = Run::armed();
        run.keyboard().blind = blind;
        run.queue(&[Report::Down, Report::Unknown]);
        run.read(true);
        run.queue(&[Report::Unknown, Report::Up, Report::Down]);
        assert_eq!(run.read(true).skipped, 1);
        run.queue(&[Report::Down]);
        run.read(true);
        assert!(run.edges.is_empty(), "blind: {blind}");
        run.queue(&[Report::Up]);
        run.read(true);
        run.queue(&[Report::Down]);
        run.read(true);
        assert!(matches!(run.edges[..], [Edge::Press(_)]), "blind: {blind}");
    }
}

#[test]
fn repeated_downs_before_release_count_as_one_skipped_start() {
    let mut run = Run::armed();
    run.queue(&[Report::Down, Report::Down, Report::Down, Report::Up]);
    let sample = run.read(true);
    assert_eq!(sample.skipped, 1);
    assert!(!sample.down);
    assert!(run.edges.is_empty());
    assert!(run.keyboard().queue.is_empty());
}

#[test]
fn a_release_and_press_taken_in_together_end_the_hold_first() {
    let mut run = Run::armed();
    run.queue(&[Report::Down]);
    run.read(true);
    run.queue(&[Report::Up, Report::Down]);
    assert!(!run.read(true).down);
    assert!(run.read(true).down);
    assert!(
        matches!(
            run.edges[..],
            [Edge::Press(_), Edge::Release(_), Edge::Press(_)]
        ),
        "{:?}",
        run.edges
    );
}

#[test]
fn repeats_while_held_make_one_press() {
    let mut run = Run::armed();
    run.queue(&[Report::Down, Report::Down, Report::Down]);
    assert!(run.read(true).down);
    assert!(run.keyboard().queue.is_empty());
    assert!(matches!(run.edges[..], [Edge::Press(_)]));
    assert!(run.read(true).down);
    run.queue(&[Report::Down, Report::Down, Report::Up]);
    assert!(!run.read(true).down);
    assert!(
        matches!(run.edges[..], [Edge::Press(_), Edge::Release(_)]),
        "{:?}",
        run.edges
    );
}

#[test]
fn missing_keystrokes_lose_the_hold_and_need_a_fresh_press() {
    let mut run = Run::armed();
    run.queue(&[Report::Down]);
    run.read(true);
    run.keyboard().held = true;
    run.queue(&[Report::Unknown, Report::Up, Report::Down]);
    let sample = run.read(true);
    assert!(!sample.eligible && sample.down);
    assert!(run.keyboard().queue.is_empty());
    assert!(!run.read(true).eligible);
    assert!(
        matches!(run.edges[..], [Edge::Press(_), Edge::Lost]),
        "{:?}",
        run.edges
    );
    run.queue(&[Report::Up]);
    run.read(true);
    run.queue(&[Report::Down]);
    run.read(true);
    assert!(
        matches!(run.edges[..], [Edge::Press(_), Edge::Lost, Edge::Press(_)]),
        "{:?}",
        run.edges
    );
}

#[test]
fn a_release_that_is_never_reported_loses_the_hold() {
    let mut run = Run::armed();
    run.queue(&[Report::Down]);
    run.read(true);
    run.keyboard().held = false;
    assert!(run.read(true).eligible);
    assert!(run.read(true).eligible);
    let sample = run.read(true);
    assert!(!sample.eligible && !sample.down);
    assert!(run.read(true).eligible);
    run.queue(&[Report::Down]);
    run.read(true);
    assert!(
        matches!(run.edges[..], [Edge::Press(_), Edge::Lost, Edge::Press(_)]),
        "{:?}",
        run.edges
    );
}

#[test]
fn a_key_state_that_never_shows_the_key_loses_no_hold() {
    let mut run = Run::armed();
    run.keyboard().blind = true;
    run.queue(&[Report::Down]);
    run.read(true);
    for _ in 0..2 * MISSED_RELEASE {
        assert!(run.read(true).eligible);
    }
    // Typematic repeats.
    for _ in 0..2 * MISSED_RELEASE {
        run.queue(&[Report::Down]);
        let sample = run.read(true);
        assert!(sample.eligible && sample.down);
    }
    run.queue(&[Report::Up]);
    run.read(true);
    assert!(
        matches!(run.edges[..], [Edge::Press(_), Edge::Release(_)]),
        "{:?}",
        run.edges
    );
}

#[test]
fn a_hold_the_key_state_showed_does_not_vouch_for_the_next() {
    let mut run = Run::armed();
    run.queue(&[Report::Down]);
    run.read(true);
    run.queue(&[Report::Up]);
    run.read(true);
    run.keyboard().blind = true;
    run.queue(&[Report::Down]);
    for _ in 0..2 * MISSED_RELEASE {
        assert!(run.read(true).eligible);
    }
    assert!(
        matches!(
            run.edges[..],
            [Edge::Press(_), Edge::Release(_), Edge::Press(_)]
        ),
        "{:?}",
        run.edges
    );
}

#[test]
fn a_key_state_ahead_of_its_release_report_is_still_a_release() {
    let mut run = Run::armed();
    run.queue(&[Report::Down]);
    run.read(true);
    run.keyboard().held = false;
    run.read(true);
    run.read(true);
    run.queue(&[Report::Up]);
    assert!(run.read(true).eligible);
    assert!(
        matches!(run.edges[..], [Edge::Press(_), Edge::Release(_)]),
        "{:?}",
        run.edges
    );
}

#[test]
fn losing_permission_while_held_loses_the_hold() {
    let mut run = Run::armed();
    run.queue(&[Report::Down]);
    run.read(true);
    run.keyboard().held = true;
    assert!(!run.read(false).eligible);
    assert_eq!(run.keyboard().stops, 1);
    run.read(true);
    assert_eq!(run.keyboard().starts, 2);
    assert!(run.read(true).down);
    assert!(
        matches!(run.edges[..], [Edge::Press(_), Edge::Lost]),
        "{:?}",
        run.edges
    );
    run.queue(&[Report::Up]);
    run.read(true);
    run.queue(&[Report::Down]);
    run.read(true);
    assert!(
        matches!(run.edges[..], [Edge::Press(_), Edge::Lost, Edge::Press(_)]),
        "{:?}",
        run.edges
    );
}

#[test]
fn watch_follows_the_reader_until_the_console_lets_go() {
    let base = Instant::now();
    let (link, keys) = link();
    let script = [None, None, Some(Report::Down), None, Some(Report::Up)];
    let mut reader = Reader::new(Script::default());
    let mut reads = 0;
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
                    assert!(seen.len() <= 4, "{seen:?}");
                }
            }
            let report = script.get(reads).copied().flatten();
            reader.keyboard.queue.extend(report.map(Into::into));
            reads += 1;
            let at = base + POLL * reads as u32;
            Some(Sample {
                before: at,
                after: at + Duration::from_micros(10),
                ..reader.read(&mut || Some(RIGHT_CTRL))?
            })
        },
        |_| {},
        &link,
    );
    assert_eq!(reads, script.len() + 1);
    assert!(
        matches!(seen[..], [Edge::Press(_), Edge::Release(_)]),
        "{seen:?}"
    );
}
