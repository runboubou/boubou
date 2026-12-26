use super::*;
use crate::host::console::key::raw::{Keyboard, Message, Reader, Report};
use crate::link::app::Button;
use std::collections::VecDeque;

#[derive(Default)]
struct RawScript(Rc<RefCell<VecDeque<Report>>>, Rc<Cell<bool>>);

impl Keyboard for RawScript {
    fn start(&mut self, _button: Button) -> bool {
        true
    }
    fn stop(&mut self) -> bool {
        true
    }
    fn held(&self) -> bool {
        self.1.get()
    }
    fn take(&mut self) -> Option<Message> {
        self.0.borrow_mut().pop_front().map(Into::into)
    }
}

struct RawPath {
    reader: Reader<RawScript>,
    queue: Rc<RefCell<VecDeque<Report>>>,
    held: Rc<Cell<bool>>,
    gate: Gate,
    previous: Option<Instant>,
}

impl RawPath {
    fn new() -> Self {
        let keyboard = RawScript::default();
        Self {
            queue: Rc::clone(&keyboard.0),
            held: Rc::clone(&keyboard.1),
            reader: Reader::new(keyboard),
            gate: Gate::new(),
            previous: None,
        }
    }

    fn read(&mut self, rig: &Rig, at: u64, reports: &[Report]) {
        self.queue.borrow_mut().extend(reports);
        let sample = self.reader.read(&mut || Some(Button::Key(157))).unwrap();
        let sample = Sample {
            before: rig.at(at),
            after: rig.at(at),
            up: match sample.up {
                Up::Clean(_) => Up::Clean(rig.at(at)),
                other => other,
            },
            ..sample
        };
        assert!(
            self.gate
                .step(sample, self.previous, &mut |key| rig.link.send(key))
        );
        if sample.pending.is_none() || sample.away {
            self.previous = Some(sample.after);
        }
    }
}

#[test]
fn disputed_raw_hold_cannot_resume_on_agreement_even_with_prior_permission() {
    for warm in [false, true] {
        for required in [140, 400, 404] {
            for recover in [false, true] {
                let (mut rig, mut talk) = primed(warm);
                if warm {
                    rig.record(130, 450);
                }
                let mut raw = RawPath::new();
                raw.read(&rig, 121, &[]);
                raw.read(&rig, 125, &[]);
                raw.held.set(true);
                raw.read(&rig, 140, &[Report::Down]);
                for at in [196, 292, 388, 400] {
                    raw.read(&rig, at, &[]);
                }
                talk.requirements.push((rig.at(140), rig.at(required)));
                let (opens, presses) = (rig.mic.opens.get(), talk.presses);
                raw.held.set(false);
                raw.read(&rig, 404, &[]);
                rig.tick_with(&mut talk, 404);
                raw.read(&rig, 408, &[]);
                rig.tick_with(&mut talk, 408);
                rig.tick_with(&mut talk, 409);
                assert_eq!((rig.mic.opens.get(), talk.presses), (opens, presses));
                assert!(!rig.mic.cleared.get());
                if recover {
                    raw.held.set(true);
                    raw.read(&rig, 416, &[]);
                    rig.tick_with(&mut talk, 420);
                    assert_eq!(talk.presses, presses);
                    assert_eq!(rig.mic.opens.get(), opens);
                    if warm {
                        assert!(rig.mic.closed.get());
                    }
                } else {
                    raw.read(&rig, 416, &[Report::Up]);
                    rig.tick_with(&mut talk, 420);
                    rig.tick_with(&mut talk, 450);
                    assert_eq!(rig.mic.opens.get(), opens);
                    assert_eq!(talk.presses, presses + usize::from(warm && required <= 400));
                    let expected = if warm && required <= 400 {
                        vec![audio(2_257..6_383)]
                    } else {
                        vec![]
                    };
                    assert_eq!(rig.runner.recordings, expected);
                    rig.tick_with(&mut talk, 1_300);
                    assert!(!rig.voice.busy());
                    assert_eq!(rig.runner.recordings, expected);
                }
            }
        }
    }
}

#[test]
fn disputed_loss_or_expiry_allows_a_fresh_press() {
    for warm in [false, true] {
        for lost in [false, true] {
            let (mut rig, mut talk) = primed(warm);
            let mut raw = RawPath::new();
            raw.read(&rig, 121, &[]);
            raw.read(&rig, 125, &[]);
            raw.held.set(true);
            raw.read(&rig, 140, &[Report::Down]);
            raw.read(&rig, 212, &[]);
            talk.requirements.push((rig.at(140), rig.at(214)));
            let presses = talk.presses;
            raw.held.set(false);
            raw.read(&rig, 216, &[]);
            rig.tick_with(&mut talk, 216);
            raw.read(&rig, 220, &[]);
            rig.tick_with(&mut talk, 220);
            if lost {
                raw.read(&rig, 224, &[]);
                rig.tick_with(&mut talk, 224);
            } else {
                raw.read(&rig, 224, &[Report::Up]);
                rig.tick_with(&mut talk, 1_300);
            }
            assert_eq!(talk.presses, presses);
            assert!(rig.runner.recordings.is_empty());
            raw.read(&rig, 1_304, &[Report::Up]);
            raw.held.set(true);
            raw.read(&rig, 1_308, &[Report::Down]);
            talk.seen.push(rig.at(1_308));
            rig.tick_with(&mut talk, 1_308);
            assert_eq!(talk.presses, presses + 1);
        }
    }
}

#[test]
fn disputed_release_keeps_exact_trusted_audio() {
    let mut rig = plain();
    let mut raw = RawPath::new();
    raw.read(&rig, 80, &[]);
    raw.read(&rig, 84, &[]);
    raw.held.set(true);
    raw.read(&rig, 100, &[Report::Down]);
    rig.tick(100);
    rig.record(110, 400);
    for at in [196, 292, 388, 400] {
        raw.read(&rig, at, &[]);
    }
    rig.tick(400);
    raw.held.set(false);
    raw.read(&rig, 404, &[]);
    rig.tick(404);
    raw.read(&rig, 408, &[]);
    rig.tick(408);
    raw.read(&rig, 412, &[Report::Up]);
    rig.record(400, 420);
    rig.tick(420);
    assert_eq!(rig.runner.recordings, [audio(1_760..6_383)]);
}

#[test]
fn disputed_raw_hold_does_not_interrupt_a_reply() {
    for warm in [false, true] {
        let (mut rig, _) = primed(warm);
        let mut raw = RawPath::new();
        raw.read(&rig, 121, &[]);
        raw.read(&rig, 125, &[]);
        rig.reply();
        raw.held.set(true);
        raw.read(&rig, 140, &[Report::Down]);
        raw.held.set(false);
        raw.read(&rig, 144, &[]);
        assert_ne!(rig.tick(144), Some(Output::Interrupted));
        assert!(!rig.mic.cleared.get());
        assert!(rig.runner.sent.is_empty());
    }
}

#[test]
fn rejected_raw_batches_do_not_open_or_interrupt_a_reply() {
    for batch in [
        vec![Report::Down, Report::Up],
        vec![Report::Down, Report::Down, Report::Down, Report::Up],
        vec![Report::Down, Report::Up, Report::Down],
        vec![Report::Down, Report::Unknown],
        vec![Report::Down, Report::Unknown, Report::Down],
    ] {
        let mut rig = plain();
        let mut raw = RawPath::new();
        raw.read(&rig, 0, &[]);
        rig.tick(0);
        raw.read(&rig, 4, &[]);
        rig.tick(4);
        rig.reply();
        raw.read(&rig, 140, &batch);
        assert_ne!(rig.tick(140), Some(Output::Interrupted), "{batch:?}");
        assert_eq!(rig.mic.opens.get(), 0);
        assert!(!rig.mic.cleared.get() && !rig.voice.busy());
        assert!(rig.runner.sent.is_empty() && rig.runner.recordings.is_empty());
    }
}

#[test]
fn rejected_raw_batch_closes_a_warm_stream_before_a_fresh_press() {
    for batch in [
        vec![Report::Down, Report::Up],
        vec![Report::Down, Report::Up, Report::Down],
        vec![Report::Down, Report::Unknown],
        vec![Report::Down, Report::Unknown, Report::Down],
    ] {
        let (mut rig, mut talk) = primed(true);
        let mut raw = RawPath::new();
        raw.read(&rig, 121, &[]);
        rig.tick_with(&mut talk, 121);
        raw.read(&rig, 125, &[]);
        rig.tick_with(&mut talk, 125);
        let (opens, presses) = (rig.mic.opens.get(), talk.presses);
        raw.read(&rig, 140, &batch);
        rig.tick_with(&mut talk, 140);
        assert!(rig.mic.closed.get());
        assert_eq!((rig.mic.opens.get(), talk.presses), (opens, presses));
        assert!(!rig.mic.cleared.get() && !rig.voice.busy());
        raw.read(&rig, 150, &[Report::Up]);
        rig.tick_with(&mut talk, 150);
        talk.seen.push(rig.at(160));
        raw.read(&rig, 160, &[Report::Down]);
        rig.tick_with(&mut talk, 160);
        assert_eq!(
            (rig.mic.opens.get(), talk.presses),
            (opens + 1, presses + 1)
        );
    }
}

#[test]
fn rejected_raw_history_prevents_an_ambiguous_delayed_claim() {
    for warm in [false, true] {
        for start in [80, 330] {
            let (mut rig, mut talk) = primed(warm);
            let mut raw = RawPath::new();
            raw.read(&rig, 121, &[]);
            rig.tick_with(&mut talk, 121);
            raw.read(&rig, 125, &[]);
            rig.tick_with(&mut talk, 125);
            let presses = talk.presses;
            raw.read(&rig, 140, &[Report::Down, Report::Up]);
            rig.tick_with(&mut talk, 140);
            raw.read(&rig, 200, &[]);
            raw.read(&rig, 260, &[]);
            raw.read(&rig, 330, &[]);
            rig.tick_with(&mut talk, 330);
            raw.read(&rig, 345, &[Report::Down]);
            rig.tick_with(&mut talk, 345);
            talk.observations.push((rig.at(start), rig.at(396)));
            raw.read(&rig, 400, &[]);
            rig.tick_with(&mut talk, 400);
            assert_eq!(talk.presses, presses + usize::from(start == 330));
        }
    }
}

#[test]
fn raw_idle_loss_and_gap_fence_later_reports() {
    for warm in [false, true] {
        for gap in [false, true] {
            for up in [130, 272] {
                let (mut rig, mut talk) = primed(warm);
                let mut raw = RawPath::new();
                raw.read(&rig, 124, &[]);
                raw.read(&rig, 128, &[]);
                raw.read(&rig, 144, &[]);
                if !gap {
                    raw.read(&rig, 160, &[Report::Unknown]);
                    raw.read(&rig, 214, &[]);
                }
                for at in [250, 260, 280, 296] {
                    raw.read(&rig, at, &[]);
                }
                raw.held.set(true);
                raw.read(&rig, 300, &[Report::Down]);
                raw.read(&rig, 316, &[]);
                talk.observations.push((rig.at(up), rig.at(316)));
                let presses = talk.presses;
                rig.tick_with(&mut talk, 338);
                rig.tick_with(&mut talk, 342);
                assert_eq!(talk.presses, presses + usize::from(up == 272));
            }
        }
    }
}

#[test]
fn idle_raw_loss_refuses_a_released_unconfirmed_press() {
    for tick_after_release in [false, true] {
        let (mut rig, mut talk) = primed(true);
        let mut raw = RawPath::new();
        raw.read(&rig, 124, &[]);
        raw.read(&rig, 128, &[]);
        raw.held.set(true);
        raw.read(&rig, 140, &[Report::Down]);
        raw.read(&rig, 160, &[]);
        raw.held.set(false);
        raw.read(&rig, 180, &[Report::Up]);
        let presses = talk.presses;
        if tick_after_release {
            rig.tick_with(&mut talk, 180);
        }
        raw.read(&rig, 190, &[Report::Unknown]);
        talk.requirements.push((rig.at(140), rig.at(160)));
        rig.tick_with(&mut talk, 195);
        assert_eq!(talk.presses, presses);
        assert!(rig.mic.closed.get());
    }
}

#[test]
fn disputed_next_press_keeps_the_previous_recording() {
    let mut rig = plain();
    let mut raw = RawPath::new();
    raw.read(&rig, 80, &[]);
    raw.read(&rig, 84, &[]);
    raw.held.set(true);
    raw.read(&rig, 100, &[Report::Down]);
    rig.tick(100);
    rig.record(110, 390);
    for at in [196, 292, 388, 400] {
        raw.read(&rig, at, &[]);
    }
    rig.tick(400);
    raw.read(&rig, 401, &[Report::Up]);
    raw.read(&rig, 402, &[Report::Down]);
    raw.held.set(false);
    raw.read(&rig, 404, &[]);
    rig.tick(404);
    rig.record(390, 410);
    rig.tick(415);
    assert_eq!(rig.runner.recordings, [audio(1_760..6_383)]);
    assert_eq!(rig.mic.opens.get(), 1);
}

#[test]
fn a_rejected_batch_keeps_the_previous_released_recording() {
    let mut rig = plain();
    let mut raw = RawPath::new();
    raw.read(&rig, 0, &[]);
    rig.tick(0);
    raw.read(&rig, 4, &[]);
    rig.tick(4);
    raw.read(&rig, 100, &[Report::Down]);
    rig.tick(100);
    rig.record(110, 390);
    for at in [196, 292, 388] {
        raw.read(&rig, at, &[]);
    }
    raw.read(&rig, 400, &[]);
    rig.tick(400);
    raw.read(&rig, 401, &[Report::Up]);
    raw.read(&rig, 402, &[Report::Down, Report::Up]);
    rig.tick(402);
    assert!(rig.voice.busy() && !rig.mic.closed.get());
    rig.record(390, 410);
    rig.tick(415);
    assert_eq!(rig.runner.recordings, [audio(1_760..6_383)]);
    assert!(rig.mic.closed.get());
}
