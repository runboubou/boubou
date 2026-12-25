use super::super::super::playback::PlaybackError;
use super::super::super::turn::{Conversation, FakeSink, Runner, Script, queue::Queue};
use super::super::clock::{Anchor, DEVICE_SLACK};
use super::super::held::Edge;
use super::super::key::raw::{Keyboard, Message, Reader, Report};
use super::super::key::{Gate, Key, Link, POLL, Sample, link};
use super::super::packets::Capture;
use super::*;
use crate::gaps::Stats;
use crate::shared::link::app::Button;
use crate::trace::{self, Refusal};
use cpal::{InputStreamTimestamp, StreamInstant};
use serde_json::json;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

const SOURCE: u64 = 5;
const RATE: u32 = 16_000;

fn ms(value: u64) -> Duration {
    Duration::from_millis(value)
}

/// The microphone's samples in `range`: nonzero, as speech would be, and unique
/// within 30,000, so a recording shows where it starts.
fn audio(range: Range<usize>) -> Vec<i16> {
    range.map(|i| (i % 30_000) as i16 + 1).collect()
}

/// The microphone as the test sees it.
#[derive(Default)]
struct Fake {
    opens: Cell<usize>,
    closed: Cell<bool>,
    /// Playback has been cleared.
    cleared: Cell<bool>,
    /// It already had been when the microphone began to open.
    cut_first: Cell<bool>,
    /// Where the clocks are anchored, in milliseconds since `base`.
    anchored: Cell<u64>,
    capture: RefCell<Option<Arc<Capture>>>,
    /// No microphone can be found.
    missing: Cell<bool>,
    /// Windows has not answered yet.
    slow: Cell<bool>,
    /// How often one was looked for.
    looks: Cell<usize>,
    on_clear: RefCell<Option<Box<dyn FnOnce()>>>,
}

impl Fake {
    fn capture(&self) -> Arc<Capture> {
        Arc::clone(self.capture.borrow().as_ref().unwrap())
    }
}

/// A stream that says when it closes.
struct Stream(Rc<Fake>);

impl Drop for Stream {
    fn drop(&mut self) {
        self.0.closed.set(true);
    }
}

/// A speaker that says when it is cleared.
struct Speaker(FakeSink, Rc<Fake>);

impl Sink for Speaker {
    fn enqueue(&mut self, pcm: &[i16]) -> Result<(), PlaybackError> {
        self.0.enqueue(pcm)
    }

    fn finish(&mut self) -> Result<(), PlaybackError> {
        self.0.finish()
    }

    fn take_stats(&mut self) -> Option<Stats> {
        self.0.take_stats()
    }

    fn clear(&mut self) -> Result<(), PlaybackError> {
        self.1.cleared.set(true);
        if let Some(action) = self.1.on_clear.borrow_mut().take() {
            action();
        }
        self.0.clear()
    }

    fn take_dropped(&mut self) -> Option<usize> {
        self.0.take_dropped()
    }

    fn pending_samples(&self) -> Result<usize, PlaybackError> {
        self.0.pending_samples()
    }

    fn check(&self) -> Result<(), PlaybackError> {
        self.0.check()
    }
}

type Open = Box<dyn FnMut() -> Result<Option<Microphone<Stream>>, MicError>>;
type Check = Box<dyn FnMut() -> Option<Result<(), MicError>>>;

/// The voice, with the key thread and the microphone played by the test. Times
/// are milliseconds since `base`, which is also where stream time starts.
struct Rig {
    base: Instant,
    link: Rc<Link>,
    mic: Rc<Fake>,
    voice: Lazy<Open, Check, Stream>,
    talk: Conversation,
    runner: Script,
    sink: Speaker,
}

/// `opening` runs while the microphone opens. It can send what the key thread
/// sends meanwhile, or refuse the microphone.
fn rig(mut opening: impl FnMut(&Link, Instant) -> Result<(), MicError> + 'static) -> Rig {
    let base = Instant::now();
    let (link, keys) = link();
    let (link, mic) = (Rc::new(link), Rc::new(Fake::default()));
    let (thread, fake) = (Rc::clone(&link), Rc::clone(&mic));
    let open: Open = Box::new(move || {
        fake.opens.set(fake.opens.get() + 1);
        fake.closed.set(false);
        fake.cut_first.set(fake.cleared.get());
        opening(&thread, base)?;
        let capture = Arc::new(Capture::new(RATE, 1).unwrap());
        *fake.capture.borrow_mut() = Some(Arc::clone(&capture));
        let at = fake.anchored.get();
        let (instant, stream) = (base + ms(at), StreamInstant::from_millis(at));
        let anchor = Anchor::sample(|| (instant, stream, instant), 1, DEVICE_SLACK);
        Ok(Some(Microphone {
            stream: Stream(Rc::clone(&fake)),
            capture,
            anchor: anchor.unwrap(),
            rate: RATE,
            source: SOURCE,
        }))
    });
    let seen = Rc::clone(&mic);
    let check: Check = Box::new(move || {
        seen.looks.set(seen.looks.get() + 1);
        let found = (!seen.missing.get())
            .then_some(())
            .ok_or(MicError::NoDevice);
        (!seen.slow.get()).then_some(found)
    });
    Rig {
        base,
        link,
        mic: Rc::clone(&mic),
        voice: Lazy::new(keys, open, check),
        talk: Conversation::new(base),
        runner: Script::default(),
        sink: Speaker(
            FakeSink {
                instant: true,
                ..FakeSink::default()
            },
            Rc::clone(&mic),
        ),
    }
}

fn plain() -> Rig {
    rig(|_, _| Ok(()))
}

impl Rig {
    fn at(&self, at: u64) -> Instant {
        self.base + ms(at)
    }

    fn send(&self, key: Key) {
        assert!(self.link.send(key));
    }

    fn press(&self, at: u64) {
        self.send(Key::StartBounds(Some(self.at(at))));
        self.send(Key::Edge(Edge::Press(self.at(at))));
    }

    fn release(&self, at: u64) {
        self.send(Key::Edge(Edge::Release(self.at(at))));
    }

    fn through(&self, at: u64) {
        self.send(Key::Through(self.at(at)));
    }

    /// Delivers the audio captured from `from` to `to` in 10-millisecond packets.
    fn record(&self, from: u64, to: u64) {
        let capture = self.mic.capture();
        for at in (from..to).step_by(10) {
            let first = at as usize * 16;
            let stamp = InputStreamTimestamp {
                capture: StreamInstant::from_millis(at),
                callback: StreamInstant::from_millis(at + 10),
            };
            capture.write(&audio(first..first + 160), stamp);
        }
    }

    fn tick(&mut self, at: u64) -> Option<Output> {
        let now = self.at(at);
        self.voice
            .tick(&mut self.talk, &mut self.runner, &mut self.sink, now)
            .unwrap()
    }

    /// One hold on the open microphone, whose audio was already captured.
    fn hold(&mut self, press: u64, release: u64) {
        self.press(press);
        self.tick(press);
        self.release(release);
        self.tick(release + 10);
    }

    /// The runner starts a reply.
    fn reply(&mut self) {
        let created = json!({"type":"response.created","response":{"id":"a"}});
        self.runner.events.push_back(Ok(created));
        self.poll();
    }

    /// The console reads one runner event.
    fn poll(&mut self) {
        self.talk
            .poll(&mut self.runner, &mut self.sink, self.base)
            .unwrap();
    }
}

#[test]
fn no_microphone_opens_before_a_press() {
    let mut rig = plain();
    rig.tick(0);
    // The ends of a press that nobody held.
    rig.release(10);
    rig.send(Key::Edge(Edge::Lost));
    rig.tick(20);
    // A press counts from its own time.
    rig.press(100);
    rig.tick(99);
    assert_eq!(rig.mic.opens.get(), 0);
    assert!(!rig.voice.busy() && !rig.voice.stopped());
    rig.tick(100);
    assert_eq!(rig.mic.opens.get(), 1);
}

#[test]
fn the_press_that_opens_the_microphone_also_cuts_the_reply() {
    let mut rig = plain();
    rig.reply();
    rig.press(100);
    assert_eq!(rig.tick(100), Some(Output::Interrupted));
    assert!(rig.mic.cut_first.get());
    assert!(rig.voice.busy());
    assert_eq!(rig.tick(110), None);
    assert_eq!(rig.runner.sent, [json!({"type":"response.cancel"})]);
    assert_eq!(rig.mic.opens.get(), 1);

    // It also cuts a finished reply that only the speaker still has.
    let mut rig = plain();
    rig.sink.0.pending = 1;
    rig.press(100);
    assert_eq!(rig.tick(100), Some(Output::Interrupted));
}

/// Counts the presses that reach the talker.
#[derive(Default)]
struct Listener {
    presses: usize,
    releases: usize,
}

impl Talk for Listener {
    fn required_through(
        &mut self,
        _: Option<Instant>,
        _: Instant,
        _: Option<Instant>,
    ) -> Option<Requirement> {
        Some(Requirement::Local)
    }

    fn press(&mut self, _: &mut impl Runner, _: &mut impl Sink) -> Result<bool> {
        self.presses += 1;
        Ok(false)
    }

    fn take_sent(&mut self, _: Instant) {}

    fn release(&mut self) {
        self.releases += 1;
    }
}

#[test]
fn cold_open_rechecks_boundaries_after_clearing() {
    for boundary in 0..6 {
        let mut rig = plain();
        let link = Rc::clone(&rig.link);
        let at = rig.at(100);
        *rig.mic.on_clear.borrow_mut() = Some(Box::new(move || {
            let key = match boundary {
                0 => Key::Edge(Edge::Release(at)),
                1 => Key::Edge(Edge::Lost),
                2 => Key::CheckingRelease(at),
                3 => Key::Away,
                4 => Key::Skipped {
                    at,
                    multiple: false,
                },
                _ => Key::Edge(Edge::Release(at)),
            };
            assert!(link.send(key));
            if boundary == 5 {
                assert!(link.send(Key::StartBounds(Some(at))));
                assert!(link.send(Key::Edge(Edge::Press(at))));
            }
        }));
        let mut talk = Listener::default();
        rig.press(100);
        rig.voice
            .tick(&mut talk, &mut rig.runner, &mut rig.sink, at)
            .unwrap();
        assert_eq!(
            (rig.mic.opens.get(), talk.presses, talk.releases),
            (0, 1, 1),
            "boundary {boundary}"
        );
        rig.voice
            .tick(&mut talk, &mut rig.runner, &mut rig.sink, at)
            .unwrap();
        if boundary == 5 {
            assert_eq!((rig.mic.opens.get(), talk.presses), (1, 2));
        } else {
            assert_eq!((rig.mic.opens.get(), talk.presses), (0, 1));
        }
    }
}

#[test]
fn cold_open_defers_queued_release_until_next_tick() {
    let mut rig = rig(|link, base| {
        assert!(link.send(Key::Edge(Edge::Release(base + ms(120)))));
        Ok(())
    });
    let mut talk = Listener::default();
    rig.press(100);
    let at = rig.at(200);
    rig.voice
        .tick(&mut talk, &mut rig.runner, &mut rig.sink, at)
        .unwrap();
    assert_eq!(
        (rig.mic.opens.get(), talk.presses, talk.releases),
        (1, 1, 0)
    );
    rig.voice
        .tick(&mut talk, &mut rig.runner, &mut rig.sink, at)
        .unwrap();
    assert_eq!((talk.presses, talk.releases), (1, 0));
    let drained = rig.at(230);
    rig.voice
        .tick(&mut talk, &mut rig.runner, &mut rig.sink, drained)
        .unwrap();
    assert_eq!((talk.presses, talk.releases), (1, 1));
}

#[test]
fn each_press_reaches_the_talker_once() {
    let mut rig = plain();
    let mut talk = Listener::default();
    let tick = |rig: &mut Rig, talk: &mut Listener, at| {
        let now = rig.at(at);
        rig.voice
            .tick(talk, &mut rig.runner, &mut rig.sink, now)
            .unwrap()
    };
    // A press that is already over opens nothing. The one after it waits in the same tick.
    rig.press(100);
    rig.release(150);
    rig.press(200);
    tick(&mut rig, &mut talk, 210);
    assert_eq!(talk.presses, 1);
    rig.release(300);
    tick(&mut rig, &mut talk, 310);
    rig.press(400);
    tick(&mut rig, &mut talk, 400);
    assert_eq!(talk.presses, 2);
}

#[test]
fn a_reply_that_the_talker_leaves_playing_stops_before_the_microphone_opens() {
    let mut rig = plain();
    rig.press(100);
    for (at, cleared) in [(99, false), (100, true)] {
        let now = rig.at(at);
        // It ignores the speaker, as a linked game does until its next pass.
        let mut talk = Listener::default();
        rig.voice
            .tick(&mut talk, &mut rig.runner, &mut rig.sink, now)
            .unwrap();
        assert_eq!(rig.mic.cleared.get(), cleared);
    }
    assert!(rig.mic.cut_first.get());
}

#[test]
fn what_a_press_stops_before_the_microphone_opens_counts_as_not_heard() {
    let mut rig = plain();
    rig.sink.0.instant = false;
    // More than the speaker takes at once, of which 100 ms play.
    let mut queue = Queue::default();
    queue.push(vec![1; 10 * 24_000], Some("said"));
    let now = rig.at(0);
    queue.refill(&mut rig.sink, now).unwrap();
    rig.sink.0.pending -= 2_400;
    rig.press(100);
    let now = rig.at(100);
    rig.voice
        .tick(
            &mut Listener::default(),
            &mut rig.runner,
            &mut rig.sink,
            now,
        )
        .unwrap();
    assert_eq!((rig.mic.opens.get(), rig.sink.0.pending), (1, 0));
    // A linked game drops the rest after this tick.
    let heard = queue.clear(&mut rig.sink).unwrap();
    assert_eq!(heard.len(), 1);
    assert_eq!(heard[0]["item_id"], "said");
    assert_eq!(heard[0]["audio_end_ms"], 100);
    assert!(queue.clear(&mut rig.sink).unwrap().is_empty());
}

#[test]
fn the_first_hold_starts_at_the_first_packet() {
    let mut rig = plain();
    rig.press(100);
    rig.tick(100);
    // The first packet comes 420 ms after the press.
    rig.record(520, 910);
    rig.release(900);
    rig.tick(910);
    // The clock's inset trims 17 samples before the release, and none at the start.
    assert_eq!(rig.runner.recordings, [audio(8_320..14_383)]);
    assert!(!rig.voice.busy());
}

#[test]
fn the_first_hold_maps_back_from_a_clock_read_after_the_press() {
    let mut rig = plain();
    // As live: the clocks are read once the microphone is open.
    rig.mic.anchored.set(500);
    rig.press(100);
    rig.tick(100);
    rig.record(520, 910);
    rig.release(900);
    rig.tick(910);
    assert_eq!(rig.runner.recordings, [audio(8_320..14_383)]);
}

#[test]
fn a_slow_open_does_not_lose_the_hold() {
    // The key thread goes on reading the key while the microphone takes 800 ms.
    let mut rig = rig(|link, base| {
        let mut at = base + ms(100);
        let mut gate = Gate::Down {
            press: at,
            last_before: at,
            checking: false,
        };
        while at < base + ms(900) {
            let previous = Some(at);
            at += POLL;
            let sample = Sample {
                eligible: true,
                away: false,
                down: true,
                skipped: 0,
                checking_release: false,
                pending: None,
                up: super::super::key::Up::Unknown,
                before: at,
                after: at,
            };
            assert!(gate.step(sample, previous, &mut |key| link.send(key)));
        }
        Ok(())
    });
    rig.press(100);
    rig.tick(100);
    assert!(rig.voice.busy());
    rig.record(920, 1_410);
    rig.release(1_400);
    rig.tick(1_410);
    assert_eq!(rig.runner.recordings, [audio(14_720..22_383)]);
}

#[test]
fn a_release_before_the_first_packet_sends_nothing() {
    for heard in [true, false] {
        // The key goes up while the microphone opens.
        let mut rig = rig(|link, base| {
            assert!(link.send(Key::Edge(Edge::Release(base + ms(500)))));
            Ok(())
        });
        rig.press(100);
        rig.tick(100);
        assert!(rig.voice.busy());
        if heard {
            rig.record(520, 540);
        }
        rig.tick(540);
        // Without any audio, the hold waits 100 ms for it.
        assert_eq!(rig.voice.busy(), !heard);
        rig.tick(600);
        assert!(!rig.voice.busy() && !rig.voice.stopped());
        assert!(rig.runner.recordings.is_empty());
        assert!(rig.runner.expected.as_ref().unwrap().revoked());
    }
}

#[test]
fn a_tap_never_opens_the_microphone_and_sends_nothing() {
    let mut rig = plain();
    rig.reply();
    // A tap that one read of the key saw ends where it began.
    rig.press(100);
    rig.release(100);
    assert_eq!(rig.tick(120), None);
    assert_eq!(rig.mic.opens.get(), 0);
    assert!(!rig.voice.busy() && rig.runner.sent.is_empty());
    // With the microphone open, one sends nothing either.
    rig.press(130);
    rig.tick(130);
    rig.release(140);
    rig.tick(150);
    rig.tick(250);
    assert!(!rig.voice.busy() && !rig.mic.closed.get());
    rig.record(150, 910);
    rig.hold(600, 900);
    assert_eq!(rig.runner.recordings, [audio(9_617..14_383)]);
    assert_eq!(rig.mic.opens.get(), 1);
}

/// Lets a press talk once it is in `seen`, and only once, as a game's report does.
#[derive(Default)]
struct Reports {
    seen: Vec<Instant>,
    observations: Vec<(Instant, Instant)>,
    requirements: Vec<(Instant, Instant)>,
    /// Every press it was asked about, with the one before it.
    asked: Vec<(Instant, Option<Instant>)>,
    presses: usize,
    mic: Option<Rc<Fake>>,
    /// How often the microphone had opened each time it was about to.
    openings: Vec<usize>,
    refusal: Option<Refusal>,
}

impl Talk for Reports {
    fn required_through(
        &mut self,
        _: Option<Instant>,
        press: Instant,
        previous: Option<Instant>,
    ) -> Option<Requirement> {
        self.asked.push((press, previous));
        if let Some(found) = self.requirements.iter().position(|(at, _)| *at == press) {
            return Some(Requirement::Observed(self.requirements.remove(found).1));
        }
        if let Some(found) = self.seen.iter().position(|at| *at == press) {
            self.seen.remove(found);
            return Some(Requirement::Local);
        }
        let found = self.observations.iter().position(|(up, at)| {
            *up <= press && press <= *at && previous.is_none_or(|previous| previous < *up)
        })?;
        Some(Requirement::Observed(self.observations.remove(found).1))
    }

    fn refusal(&self, _: Option<Instant>, _: Instant, _: Option<Instant>) -> Option<Refusal> {
        self.refusal
    }

    fn press(&mut self, _: &mut impl Runner, _: &mut impl Sink) -> Result<bool> {
        self.presses += 1;
        Ok(false)
    }

    fn opening(&mut self) {
        let opens = self.mic.as_ref().map_or(0, |mic| mic.opens.get());
        self.openings.push(opens);
    }

    fn take_sent(&mut self, _: Instant) {}

    fn release(&mut self) {}
}

impl Rig {
    fn tick_with(&mut self, talk: &mut Reports, at: u64) {
        let now = self.at(at);
        self.voice
            .tick(talk, &mut self.runner, &mut self.sink, now)
            .unwrap();
    }
}

#[test]
fn a_held_press_says_whether_the_microphone_is_ready() {
    let mut rig = plain();
    let mut talk = Reports {
        mic: Some(Rc::clone(&rig.mic)),
        ..Reports::default()
    };
    // One that waits opens nothing.
    rig.press(100);
    rig.tick_with(&mut talk, 100);
    assert_eq!((rig.voice.mic(rig.base), talk.openings.len()), (None, 0));

    talk.seen.push(rig.at(100));
    rig.through(110);
    rig.tick_with(&mut talk, 110);
    assert_eq!(
        (rig.voice.mic(rig.base), &talk.openings[..]),
        (Some(false), &[0][..])
    );
    rig.record(120, 310);
    assert_eq!(rig.voice.mic(rig.base), Some(false));
    rig.record(310, 320);
    assert_eq!(rig.voice.mic(rig.base), Some(true));
    // A gap takes it back, and the hold goes on.
    rig.mic.capture().gap();
    rig.through(330);
    rig.tick_with(&mut talk, 330);
    assert_eq!(rig.voice.mic(rig.base), Some(false));
    rig.record(340, 540);
    assert_eq!(rig.voice.mic(rig.base), Some(true));
    rig.release(500);
    rig.tick_with(&mut talk, 545);
    assert_eq!(rig.voice.mic(rig.base), None);

    // The microphone is still open, so a second press can be ready at once.
    talk.seen.push(rig.at(600));
    rig.record(540, 600);
    rig.press(600);
    rig.tick_with(&mut talk, 600);
    assert_eq!(
        (rig.voice.mic(rig.base), talk.openings.len()),
        (Some(true), 1)
    );
    // The key is up, although the end of its audio is still to come.
    rig.release(620);
    rig.tick_with(&mut talk, 620);
    assert!(rig.voice.busy());
    assert_eq!(rig.voice.mic(rig.base), None);
}

#[test]
fn released_desktop_candidate_is_refused_when_sender_disconnects() {
    for disconnected in [false, true] {
        let base = Instant::now();
        let (link, keys) = link();
        let capture = Arc::new(Capture::new(RATE, 1).unwrap());
        let anchor = Anchor::sample(|| (base, StreamInstant::ZERO, base), 1, DEVICE_SLACK).unwrap();
        let live = Live::new(anchor, capture, keys, Feeder::new(RATE).unwrap()).opened_by_press();
        let hold = Hold::new(SOURCE, &hold_config(RATE)).unwrap();
        let mut held = Held::new(live, hold, SOURCE);
        let mut talk = Reports::default();
        let mut runner = Script::default();
        let mut sink = FakeSink::default();
        let press = base + ms(140);
        let release = base + ms(400);
        talk.requirements.push((press, base + ms(200)));
        assert!(link.send(Key::StartBounds(Some(press))));
        assert!(link.send(Key::Edge(Edge::Press(press))));
        assert!(link.send(Key::Edge(Edge::Release(release))));
        let link = if disconnected {
            drop(link);
            None
        } else {
            Some(link)
        };
        held.tick(&mut talk, &mut runner, &mut sink, release)
            .unwrap();
        assert_eq!(held.refused(), disconnected);
        assert_eq!(talk.presses, usize::from(!disconnected));
        if disconnected {
            assert!(runner.expected.is_none());
            assert!(runner.recordings.is_empty());
        }
        drop(link);
    }
}

fn primed(warm: bool) -> (Rig, Reports) {
    let mut rig = plain();
    let mut talk = Reports::default();
    if warm {
        talk.seen.push(rig.at(0));
        rig.press(0);
        rig.tick_with(&mut talk, 0);
        rig.release(20);
        rig.tick_with(&mut talk, 120);
    }
    rig.mic.cleared.set(false);
    (rig, talk)
}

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
                super::super::key::Up::Clean(_) => super::super::key::Up::Clean(rig.at(at)),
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
fn one_hitch_report_cannot_cut_either_press() {
    for warm in [false, true] {
        for first_waits in [false, true] {
            for report_time in 0..3 {
                let (mut rig, mut talk) = primed(warm);
                let opens = rig.mic.opens.get();
                let presses = talk.presses;
                if report_time == 0 {
                    talk.observations.push((rig.at(80), rig.at(396)));
                }
                rig.press(140);
                rig.through(300);
                if first_waits {
                    rig.tick_with(&mut talk, 400);
                    assert_eq!((rig.mic.opens.get(), talk.presses), (opens, presses));
                    assert!(!rig.mic.cleared.get() && !rig.voice.busy());
                }
                rig.release(310);
                rig.press(345);
                rig.through(400);
                if report_time == 1 {
                    talk.observations.push((rig.at(80), rig.at(396)));
                }
                rig.tick_with(&mut talk, 402);
                if report_time == 2 {
                    talk.observations.push((rig.at(80), rig.at(396)));
                    rig.tick_with(&mut talk, 403);
                }
                assert_eq!((rig.mic.opens.get(), talk.presses), (opens, presses));
                assert!(!rig.mic.cleared.get() && !rig.voice.busy());
                assert!(rig.runner.recordings.is_empty());
                rig.release(600);
                rig.tick_with(&mut talk, 700);
                if warm {
                    assert!(rig.mic.closed.get());
                }
                talk.observations.push((rig.at(750), rig.at(820)));
                rig.press(800);
                rig.through(820);
                rig.tick_with(&mut talk, 820);
                assert_eq!(talk.presses, presses + 1);
                assert_eq!(rig.mic.opens.get(), opens + 1);
            }
        }
    }
}

#[test]
fn a_report_waits_for_its_own_down_mark_once() {
    for warm in [false, true] {
        for report_first in [false, true] {
            let (mut rig, mut talk) = primed(warm);
            let presses = talk.presses;
            rig.press(140);
            if report_first {
                talk.observations.push((rig.at(130), rig.at(300)));
            }
            rig.through(250);
            rig.tick_with(&mut talk, 260);
            if !report_first {
                talk.observations.push((rig.at(130), rig.at(300)));
                rig.tick_with(&mut talk, 270);
            }
            assert_eq!(talk.presses, presses);
            rig.through(300);
            rig.tick_with(&mut talk, 300);
            assert_eq!(talk.presses, presses + 1);
            assert!(talk.observations.is_empty());
            rig.tick_with(&mut talk, 301);
            assert_eq!(talk.presses, presses + 1);
        }
    }
}

#[test]
fn separate_reports_can_confirm_each_press_without_reusing_a_claim() {
    for warm in [false, true] {
        let (mut rig, mut talk) = primed(warm);
        let baseline = talk.presses;
        rig.press(140);
        rig.through(300);
        rig.release(310);
        rig.press(345);
        rig.through(400);
        talk.observations.push((rig.at(80), rig.at(300)));
        talk.observations.push((rig.at(330), rig.at(396)));
        rig.tick_with(&mut talk, 400);
        assert_eq!(talk.presses, baseline + if warm { 2 } else { 1 });
        rig.release(450);
        rig.press(500);
        rig.through(550);
        rig.tick_with(&mut talk, 550);
        assert_eq!(talk.presses, baseline + if warm { 2 } else { 1 });
    }
}

#[test]
fn a_previous_press_at_the_report_start_is_ambiguous() {
    for warm in [false, true] {
        let (mut rig, mut talk) = primed(warm);
        let baseline = talk.presses;
        rig.press(140);
        rig.release(310);
        rig.press(345);
        rig.through(400);
        talk.observations.push((rig.at(140), rig.at(396)));
        rig.tick_with(&mut talk, 400);
        assert_eq!(talk.presses, baseline);
    }
}

#[test]
fn a_cold_claim_is_dropped_on_release_loss_or_discard() {
    for end in 0..3 {
        let mut rig = plain();
        let mut talk = Reports::default();
        rig.press(100);
        rig.through(200);
        talk.observations.push((rig.at(90), rig.at(300)));
        rig.tick_with(&mut talk, 250);
        assert!(talk.observations.is_empty());
        match end {
            0 => rig.release(310),
            1 => rig.send(Key::Edge(Edge::Lost)),
            _ => {
                let now = rig.at(260);
                rig.voice.discard(now);
            }
        }
        rig.tick_with(&mut talk, 320);
        assert_eq!((rig.mic.opens.get(), talk.presses), (0, 0));
        assert!(!rig.mic.cleared.get());
    }
}

#[test]
fn a_disconnected_sender_drops_a_cached_cold_claim() {
    let base = Instant::now();
    let (link, keys) = link();
    let opens = Cell::new(0);
    let mut voice = Lazy::new(
        keys,
        || -> Result<Option<Microphone<()>>, MicError> {
            opens.set(opens.get() + 1);
            Err(MicError::NoDevice)
        },
        || Some(Ok(())),
    );
    let mut talk = Reports::default();
    let mut runner = Script::default();
    let mut sink = FakeSink::default();
    assert!(link.send(Key::Edge(Edge::Press(base))));
    talk.requirements.push((base, base + ms(200)));
    voice
        .tick(&mut talk, &mut runner, &mut sink, base + ms(100))
        .unwrap();
    assert!(talk.requirements.is_empty());
    drop(link);
    voice
        .tick(&mut talk, &mut runner, &mut sink, base + ms(200))
        .unwrap();
    assert_eq!((opens.get(), talk.presses), (0, 0));
}

struct CheckingDuringLookup {
    link: Rc<Link>,
    reports: Reports,
    checking: bool,
}

impl Talk for CheckingDuringLookup {
    fn required_through(
        &mut self,
        earliest: Option<Instant>,
        press: Instant,
        previous: Option<Instant>,
    ) -> Option<Requirement> {
        if std::mem::take(&mut self.checking) {
            assert!(self.link.send(Key::CheckingRelease(press)));
        }
        self.reports.required_through(earliest, press, previous)
    }

    fn press(&mut self, runner: &mut impl Runner, sink: &mut impl Sink) -> Result<bool> {
        self.reports.press(runner, sink)
    }

    fn take_sent(&mut self, now: Instant) {
        self.reports.take_sent(now);
    }

    fn release(&mut self) {
        self.reports.release();
    }
}

#[test]
fn disagreement_during_permission_lookup_suspends_cold_and_warm() {
    for warm in [false, true] {
        let (mut rig, reports) = primed(warm);
        let at = rig.at(140);
        let mut talk = CheckingDuringLookup {
            link: Rc::clone(&rig.link),
            reports,
            checking: true,
        };
        let presses = talk.reports.presses;
        talk.reports.requirements.push((at, at));
        rig.press(140);
        rig.voice
            .tick(&mut talk, &mut rig.runner, &mut rig.sink, at)
            .unwrap();
        assert_eq!(talk.reports.presses, presses);
        assert!(!rig.mic.cleared.get());
        rig.through(150);
        rig.voice
            .tick(
                &mut talk,
                &mut rig.runner,
                &mut rig.sink,
                rig.base + ms(150),
            )
            .unwrap();
        assert_eq!(talk.reports.presses, presses + 1);
    }
}

#[test]
fn disagreement_during_open_does_not_repeat_the_committed_press() {
    let mut rig = rig(|link, base| {
        assert!(link.send(Key::CheckingRelease(base + ms(100))));
        Ok(())
    });
    let mut talk = Listener::default();
    rig.press(100);
    let at = rig.at(100);
    rig.voice
        .tick(&mut talk, &mut rig.runner, &mut rig.sink, at)
        .unwrap();
    assert_eq!(talk.presses, 1);
    rig.through(200);
    let at = rig.at(200);
    rig.voice
        .tick(&mut talk, &mut rig.runner, &mut rig.sink, at)
        .unwrap();
    assert_eq!(talk.presses, 1);
    rig.record(110, 310);
    rig.release(300);
    let at = rig.at(310);
    rig.voice
        .tick(&mut talk, &mut rig.runner, &mut rig.sink, at)
        .unwrap();
    assert_eq!(talk.presses, 1);
    assert_eq!(rig.runner.recordings, [audio(1_760..4_783)]);
    assert!(!rig.voice.busy());
}

struct Replacing {
    link: Rc<Link>,
    reports: Reports,
    replace: bool,
}

impl Talk for Replacing {
    fn required_through(
        &mut self,
        earliest: Option<Instant>,
        press: Instant,
        previous: Option<Instant>,
    ) -> Option<Requirement> {
        if std::mem::take(&mut self.replace) {
            assert!(self.link.send(Key::Edge(Edge::Release(press))));
            assert!(self.link.send(Key::StartBounds(Some(press))));
            assert!(self.link.send(Key::Edge(Edge::Press(press))));
        }
        self.reports.required_through(earliest, press, previous)
    }

    fn press(&mut self, runner: &mut impl Runner, sink: &mut impl Sink) -> Result<bool> {
        self.reports.press(runner, sink)
    }

    fn take_sent(&mut self, now: Instant) {
        self.reports.take_sent(now);
    }

    fn release(&mut self) {
        self.reports.release();
    }
}

#[test]
fn equal_time_replacement_during_lookup_needs_its_own_claim() {
    let mut rig = plain();
    let at = rig.at(100);
    let mut talk = Replacing {
        link: Rc::clone(&rig.link),
        reports: Reports::default(),
        replace: true,
    };
    talk.reports.requirements.push((at, at));
    rig.press(100);
    rig.voice
        .tick(&mut talk, &mut rig.runner, &mut rig.sink, at)
        .unwrap();
    assert_eq!((rig.mic.opens.get(), talk.reports.presses), (0, 0));
    assert!(talk.reports.requirements.is_empty());
    talk.reports.requirements.push((at, at));
    rig.voice
        .tick(&mut talk, &mut rig.runner, &mut rig.sink, at)
        .unwrap();
    assert_eq!((rig.mic.opens.get(), talk.reports.presses), (1, 1));
    assert!(talk.reports.requirements.is_empty());
}

#[test]
fn observation_age_is_not_mailbox_or_release_age() {
    for (required, admitted) in [(99, false), (599, true), (600, true), (601, false)] {
        let mut rig = plain();
        let mut talk = Reports::default();
        rig.press(100);
        rig.through(650);
        talk.requirements.push((rig.at(100), rig.at(required)));
        rig.tick_with(&mut talk, 750);
        assert_eq!(rig.mic.opens.get() == 1, admitted, "required {required}");
    }
    for (now, admitted) in [(1099, true), (1100, false)] {
        let mut rig = plain();
        let mut talk = Reports::default();
        rig.press(100);
        rig.tick_with(&mut talk, 100);
        rig.through(600);
        talk.requirements.push((rig.at(100), rig.at(600)));
        rig.tick_with(&mut talk, now);
        assert_eq!(rig.mic.opens.get() == 1, admitted, "tick {now}");
    }
    let mut rig = plain();
    let mut talk = Reports::default();
    rig.press(100);
    talk.requirements.push((rig.at(100), rig.at(600)));
    rig.tick_with(&mut talk, 100);
    rig.tick_with(&mut talk, 1100);
    rig.through(600);
    rig.tick_with(&mut talk, 1101);
    assert_eq!(rig.mic.opens.get(), 0);
}

#[test]
fn a_closed_microphone_opens_only_once_the_press_may_talk() {
    let mut rig = plain();
    let mut talk = Reports::default();
    rig.press(100);
    for at in [100, 500, 1_099] {
        rig.tick_with(&mut talk, at);
        assert_eq!(rig.mic.opens.get(), 0);
        assert!(!rig.mic.cleared.get() && !rig.voice.busy() && talk.presses == 0);
    }
    talk.seen.push(rig.at(100));
    rig.tick_with(&mut talk, 1_099);
    assert_eq!((rig.mic.opens.get(), talk.presses), (1, 1));
    assert!(rig.mic.cut_first.get() && rig.voice.busy());
    rig.record(1_200, 1_510);
    rig.release(1_500);
    rig.tick_with(&mut talk, 1_510);
    assert_eq!(rig.runner.recordings.len(), 1);
    assert_eq!(talk.presses, 1);
}

#[test]
fn a_press_that_ends_or_waits_too_long_opens_nothing() {
    type End = fn(&Rig);
    let ends: [(End, u64); 5] = [
        (|rig| rig.release(300), 310),
        (|rig| rig.send(Key::Edge(Edge::Lost)), 310),
        (
            |rig| {
                rig.send(Key::Edge(Edge::Lost));
                rig.send(Key::Away);
            },
            310,
        ),
        (
            |rig| {
                rig.release(300);
                rig.press(305);
            },
            310,
        ),
        (|_| {}, 1_100),
    ];
    for (end, at) in ends {
        let mut rig = plain();
        let mut talk = Reports::default();
        rig.press(100);
        rig.tick_with(&mut talk, 100);
        end(&rig);
        rig.tick_with(&mut talk, at);
        let first = rig.at(100);
        let asked = |talk: &Reports| talk.asked.iter().filter(|(at, _)| *at == first).count();
        let before = asked(&talk);
        talk.seen.push(rig.at(100));
        rig.tick_with(&mut talk, at + 10);
        assert_eq!((rig.mic.opens.get(), talk.presses), (0, 0));
        assert_eq!(asked(&talk), before, "it is asked about no more");
        // A fresh press still works.
        rig.release(at + 20);
        rig.press(at + 30);
        talk.seen.push(rig.at(at + 30));
        rig.tick_with(&mut talk, at + 30);
        assert_eq!((rig.mic.opens.get(), talk.presses), (1, 1));
    }
}

#[test]
fn a_missed_press_traces_once_why_while_the_microphone_is_closed() {
    type End = fn(&mut Rig);
    let none = Refusal::NoReport;
    let ends: [(End, u64, Refusal, &str); 5] = [
        (|_| {}, 1_100, none, "Unseen why=NoReport"),
        (|rig| rig.release(300), 310, none, "Ended why=NoReport"),
        (
            |rig| {
                rig.release(300);
                rig.press(305);
            },
            310,
            none,
            "Ended why=NoReport",
        ),
        // The desktop stopped waiting, so the missing report is not why.
        (
            |rig| rig.voice.discard(rig.at(300)),
            310,
            none,
            "Interrupted",
        ),
        (
            |rig| rig.voice.discard(rig.at(300)),
            310,
            Refusal::Unarmed,
            "Interrupted why=Unarmed",
        ),
    ];
    for (end, at, refusal, reason) in ends {
        let mut rig = plain();
        let mut talk = Reports {
            refusal: Some(refusal),
            ..Reports::default()
        };
        rig.press(100);
        let lines = trace::traced(|| {
            rig.tick_with(&mut talk, 100);
            rig.tick_with(&mut talk, 200);
            end(&mut rig);
            rig.tick_with(&mut talk, at);
            rig.tick_with(&mut talk, at + 10);
        });
        let missed = lines.iter().filter(|line| line.starts_with("key.missed"));
        assert_eq!(
            missed.collect::<Vec<_>>(),
            [&format!("key.missed reason={reason}")]
        );
    }
}

#[test]
fn a_press_that_opens_no_microphone_traces_one_reason() {
    fn clearing(rig: &Rig, end: fn(&Link, Instant)) {
        let (link, at) = (Rc::clone(&rig.link), rig.at(100));
        *rig.mic.on_clear.borrow_mut() = Some(Box::new(move || end(&link, at)));
    }
    type End = fn(&mut Rig);
    let ends: [(End, &str); 6] = [
        // The key goes up, or its release is being checked, before the microphone opens.
        (
            |rig| {
                clearing(rig, |link, at| {
                    assert!(link.send(Key::Edge(Edge::Release(at))))
                })
            },
            "Ended",
        ),
        (
            |rig| clearing(rig, |link, at| assert!(link.send(Key::CheckingRelease(at)))),
            "Unconfirmed",
        ),
        (|rig| rig.voice.open = Box::new(|| Ok(None)), "Withdrawn"),
        (
            |rig| rig.voice.open = Box::new(|| Err(MicError::NoDevice)),
            "NoDevice",
        ),
        (
            |rig| {
                rig.mic.missing.set(true);
                rig.voice.off = Some((VoiceOff::Missing, rig.at(0)));
            },
            "Off",
        ),
        (|rig| rig.voice.discard(rig.at(100)), "Interrupted"),
    ];
    for (end, reason) in ends {
        let mut rig = plain();
        rig.press(100);
        let lines = trace::traced(|| {
            end(&mut rig);
            rig.tick(100);
            rig.tick(110);
            rig.voice.discard(rig.at(120));
        });
        let unsent = lines.iter().filter(|line| line.starts_with("hold.unsent"));
        let reasons: Vec<_> = unsent.map(|line| line.split(' ').nth(1).unwrap()).collect();
        assert_eq!(reasons, [format!("reason={reason}")], "{lines:?}");
    }

    // One that waited for its report has one line too.
    let mut rig = plain();
    let mut talk = Reports::default();
    rig.press(100);
    let lines = trace::traced(|| {
        rig.tick_with(&mut talk, 100);
        rig.voice.discard(rig.at(200));
    });
    let unsent = lines.iter().filter(|line| line.starts_with("hold.unsent"));
    assert_eq!(unsent.count(), 1, "{lines:?}");
}

#[test]
fn a_late_answer_opens_the_microphone_only_for_a_press_that_never_waited() {
    for waited in [true, false] {
        let mut rig = plain();
        let mut talk = Reports::default();
        rig.press(100);
        if waited {
            rig.tick_with(&mut talk, 100);
        }
        talk.seen.push(rig.at(100));
        rig.tick_with(&mut talk, 1_100);
        assert_eq!(rig.mic.opens.get(), usize::from(!waited));
        assert_eq!(rig.mic.cleared.get(), !waited);
        rig.tick_with(&mut talk, 1_110);
        assert_eq!(talk.presses, usize::from(!waited));
    }
}

#[test]
fn the_talker_learns_the_press_before() {
    let mut rig = plain();
    let mut talk = Reports::default();
    // The first one is over before anyone looks.
    rig.press(100);
    rig.release(150);
    rig.press(200);
    talk.seen.push(rig.at(200));
    rig.tick_with(&mut talk, 210);
    assert_eq!(talk.asked, [(rig.at(200), Some(rig.at(100)))]);
    // With the microphone open.
    rig.release(300);
    rig.press(400);
    rig.tick_with(&mut talk, 400);
    assert_eq!(talk.asked[1..], [(rig.at(400), Some(rig.at(200)))]);
}

#[test]
fn the_opening_press_lets_no_later_press_talk() {
    for second in [100, 300] {
        let mut rig = rig(move |link, base| {
            let release = if second == 100 { 100 } else { 200 };
            assert!(link.send(Key::Edge(Edge::Release(base + ms(release)))));
            assert!(link.send(Key::StartBounds(Some(base + ms(second)))));
            assert!(link.send(Key::Edge(Edge::Press(base + ms(second)))));
            Ok(())
        });
        let mut talk = Reports::default();
        rig.press(100);
        talk.requirements.push((rig.at(100), rig.at(100)));
        rig.tick_with(&mut talk, 100);
        rig.tick_with(&mut talk, 320);
        assert_eq!((rig.mic.opens.get(), talk.presses), (1, 1));
        talk.requirements.push((rig.at(second), rig.at(second)));
        rig.tick_with(&mut talk, 320);
        assert_eq!(talk.presses, 2);
        assert!(talk.requirements.is_empty());
    }
}

#[test]
fn an_open_microphone_closes_after_a_press_that_never_may_talk() {
    let open = || {
        let mut rig = plain();
        let mut talk = Reports::default();
        rig.press(100);
        talk.seen.push(rig.at(100));
        rig.tick_with(&mut talk, 100);
        rig.record(110, 1_900);
        rig.release(400);
        rig.tick_with(&mut talk, 410);
        assert!(!rig.voice.busy() && rig.runner.recordings.len() == 1);
        (rig, talk)
    };
    let (mut rig, mut talk) = open();
    rig.press(600);
    rig.tick_with(&mut talk, 600);
    rig.tick_with(&mut talk, 1_599);
    assert!(!rig.mic.closed.get() && !rig.voice.busy());
    rig.tick_with(&mut talk, 1_600);
    assert!(rig.mic.closed.get() && !rig.voice.stopped());
    assert_eq!((talk.presses, rig.runner.recordings.len()), (1, 1));
    // The key is still down. A fresh press opens it again.
    rig.tick_with(&mut talk, 1_620);
    rig.release(1_700);
    rig.press(1_800);
    talk.seen.push(rig.at(1_800));
    rig.tick_with(&mut talk, 1_800);
    assert_eq!((rig.mic.opens.get(), talk.presses), (2, 2));

    // A newer press closes the stream before its own admission.
    let (mut rig, mut talk) = open();
    rig.press(600);
    rig.tick_with(&mut talk, 600);
    rig.release(650);
    rig.press(700);
    rig.tick_with(&mut talk, 710);
    assert!(rig.mic.closed.get());
    rig.send(Key::Edge(Edge::Lost));
    rig.tick_with(&mut talk, 720);

    // Leaving invalidates a press that has not yet been admitted.
    for seen in [true, false] {
        let (mut rig, mut talk) = open();
        rig.press(600);
        rig.release(900);
        rig.send(Key::Away);
        rig.tick_with(&mut talk, 910);
        assert!(rig.mic.closed.get());
        if seen {
            talk.seen.push(rig.at(600));
        }
        rig.tick_with(&mut talk, 950);
        assert_eq!(rig.runner.recordings.len(), 1);
        rig.tick_with(&mut talk, 1_000);
        assert!(rig.mic.closed.get());
    }
}

#[test]
fn input_lost_while_the_microphone_opens_drops_the_hold() {
    let mut first = true;
    let mut rig = rig(move |link, _| {
        if std::mem::take(&mut first) {
            assert!(link.send(Key::Edge(Edge::Lost)));
        }
        Ok(())
    });
    rig.press(100);
    rig.tick(100);
    assert_eq!(rig.mic.opens.get(), 1);
    rig.tick(101);
    assert!(!rig.voice.busy() && !rig.voice.stopped());
    // The lost stream closes; a fresh press opens another and records.
    assert!(rig.mic.closed.get());
    rig.press(800);
    rig.tick(800);
    rig.record(810, 1_210);
    rig.release(1_200);
    rig.tick(1_210);
    assert_eq!(rig.runner.recordings, [audio(12_960..19_183)]);
    assert_eq!(rig.mic.opens.get(), 2);
}

#[test]
fn a_microphone_that_does_not_open_says_why() {
    let mut rig = rig(|_, _| Err(MicError::NoDevice));
    rig.reply();
    rig.press(100);
    // The reply was cut before the open was tried.
    assert_eq!(rig.tick(100), Some(Output::Interrupted));
    assert!(rig.mic.cut_first.get());
    assert!(rig.voice.stopped() && !rig.voice.busy());
    // Nothing opens again while held speech is off.
    rig.press(300);
    assert_eq!(rig.tick(300), None);
    assert_eq!(rig.voice.off(), Some(VoiceOff::Missing));
    assert_eq!(rig.mic.opens.get(), 1);
    assert_eq!(rig.runner.sent, [json!({"type":"response.cancel"})]);
    // Nothing is left held: a later typed turn's reply plays.
    let done = json!({"type":"response.done","response":{"id":"a","status":"cancelled"}});
    rig.runner.events.push_back(Ok(done));
    rig.poll();
    rig.talk
        .say(&mut rig.runner, &rig.sink, "hello", rig.base)
        .unwrap();
    let created = json!({"type":"response.created","response":{"id":"b"}});
    let delta = json!({"type":"response.output_audio.delta","response_id":"b","delta":"AQACAA=="});
    let done = json!({"type":"response.done","response":{"id":"b","status":"completed"}});
    rig.runner.events.extend([Ok(created), Ok(delta), Ok(done)]);
    for _ in 0..3 {
        rig.poll();
    }
    assert_eq!(rig.sink.0.played, [1, 2]);
    let cancel = json!({"type":"response.cancel"});
    assert_eq!(rig.runner.sent.iter().filter(|e| **e == cancel).count(), 1);
}

#[test]
fn the_limit_counts_from_the_press_that_opened_the_microphone() {
    let mut rig = plain();
    rig.press(100);
    rig.tick(100);
    rig.record(520, 1_000);
    for at in (1_000..31_000).step_by(1_000) {
        rig.through(at);
        rig.tick(at);
        assert!(rig.voice.busy());
        rig.record(at, at + 1_000);
    }
    rig.through(30_110);
    rig.tick(30_110);
    // From the first packet to 30 seconds after the press, less the inset.
    assert!(rig.runner.recordings == [audio(8_320..481_583)]);
    assert!(!rig.voice.busy());
    // The key is still down. Only its release arms it again.
    rig.through(30_500);
    rig.tick(30_500);
    assert_eq!(rig.runner.recordings.len(), 1);
    rig.release(30_600);
    rig.tick(30_600);
    rig.hold(30_700, 30_900);
    assert_eq!(rig.runner.recordings[1..], [audio(491_217..494_383)]);
}

#[test]
fn a_microphone_that_stops_is_closed_and_says_why() {
    let mut rig = plain();
    rig.press(100);
    rig.tick(100);
    rig.record(110, 400);
    rig.through(390);
    rig.tick(400);
    assert!(rig.voice.busy() && !rig.voice.stopped());
    rig.mic.missing.set(true);
    rig.mic.capture().fail();
    // The hold needs audio past the failure.
    rig.through(410);
    rig.tick(410);
    assert!(rig.mic.closed.get() && rig.voice.stopped() && !rig.voice.busy());
    assert!(rig.runner.recordings.is_empty());
    rig.release(420);
    rig.tick(420);
    assert_eq!(rig.voice.off(), Some(VoiceOff::Missing));
    assert_eq!(rig.mic.opens.get(), 1);

    // One that stops between holds is closed without a press.
    let mut rig = plain();
    rig.press(100);
    rig.tick(100);
    rig.release(100);
    rig.tick(120);
    rig.mic.missing.set(true);
    rig.mic.capture().fail();
    rig.tick(130);
    assert!(rig.mic.closed.get());
    assert_eq!(rig.voice.off(), Some(VoiceOff::Missing));
}

#[test]
fn a_stopped_microphone_is_closed_only_after_the_open_press() {
    // It stopped after the release, which is still on its way.
    let mut rig = plain();
    rig.press(100);
    rig.tick(100);
    rig.record(110, 610);
    rig.through(595);
    rig.tick(606);
    rig.mic.missing.set(true);
    rig.mic.capture().fail();
    rig.tick(612);
    assert!(rig.voice.stopped() && rig.voice.busy() && !rig.mic.closed.get());
    rig.release(600);
    rig.tick(620);
    assert_eq!(rig.runner.recordings, [audio(1_760..9_583)]);
    assert!(rig.mic.closed.get() && rig.voice.stopped());

    // A press seen with the failure gets no hold. Its release lets replies play.
    let mut rig = plain();
    rig.press(100);
    rig.tick(100);
    rig.release(100);
    rig.tick(120);
    rig.mic.missing.set(true);
    rig.mic.capture().fail();
    rig.press(200);
    rig.tick(200);
    assert!(rig.voice.busy() && !rig.mic.closed.get());
    rig.release(300);
    rig.tick(300);
    assert!(!rig.voice.busy() && rig.mic.closed.get());
    rig.reply();
    assert!(rig.runner.sent.is_empty());
}

#[test]
fn a_microphone_that_stops_while_presses_are_discarded_is_closed_too() {
    let mut rig = plain();
    rig.press(100);
    rig.tick(100);
    rig.mic.missing.set(true);
    rig.mic.capture().fail();
    // A game has the floor, so the open press goes with its hold.
    rig.voice.discard(rig.base + ms(120));
    assert!(rig.mic.closed.get() && rig.voice.stopped() && !rig.voice.busy());
    rig.voice.discard(rig.base + ms(130));
    rig.tick(140);
    assert_eq!(rig.voice.off(), Some(VoiceOff::Missing));
}

#[test]
fn later_holds_use_the_open_microphone() {
    let mut rig = plain();
    rig.press(100);
    rig.tick(100);
    rig.record(110, 1_000);
    rig.release(400);
    rig.tick(410);
    rig.hold(600, 900);
    // The second hold starts at its press, inside the clock's inset.
    let holds = [audio(1_760..6_383), audio(9_617..14_383)];
    assert_eq!(rig.runner.recordings, holds);
    // Audio missing inside a later hold still loses it.
    rig.record(1_000, 1_200);
    rig.mic.capture().gap();
    rig.record(1_200, 1_500);
    rig.hold(1_100, 1_400);
    assert!(!rig.voice.busy());
    assert_eq!(rig.runner.recordings.len(), 2);
    assert_eq!(rig.mic.opens.get(), 1);
}

#[test]
fn a_discarded_press_opens_nothing() {
    let mut rig = plain();
    rig.press(100);
    rig.voice.discard(rig.base + ms(120));
    rig.tick(130);
    rig.release(200);
    rig.tick(200);
    assert_eq!(rig.mic.opens.get(), 0);
    rig.press(300);
    rig.tick(300);
    assert!(rig.voice.busy());
    assert_eq!(rig.mic.opens.get(), 1);
    // Play was interrupted, so the microphone closes. Voice still works.
    rig.voice.discard(rig.base + ms(320));
    assert!(!rig.voice.busy() && rig.mic.closed.get() && !rig.voice.stopped());
    // The key is still down. Only a fresh press opens it again, as its first hold.
    rig.release(350);
    rig.tick(360);
    assert_eq!(rig.mic.opens.get(), 1);
    rig.press(400);
    rig.tick(400);
    assert_eq!(rig.mic.opens.get(), 2);
    rig.record(520, 910);
    rig.release(900);
    rig.tick(910);
    assert_eq!(rig.runner.recordings, [audio(8_320..14_383)]);
}

#[test]
fn the_microphone_closes_once_the_key_stops_counting() {
    // Between holds, with the key up.
    let mut rig = plain();
    rig.press(100);
    rig.tick(100);
    rig.record(110, 410);
    rig.release(400);
    rig.tick(410);
    assert!(!rig.mic.closed.get());
    rig.send(Key::Away);
    rig.tick(420);
    assert!(rig.mic.closed.get() && !rig.voice.stopped());
    // Back in the game. Nothing opens until a press, even if the player leaves again.
    rig.send(Key::Away);
    rig.tick(430);
    assert_eq!(rig.mic.opens.get(), 1);
    rig.press(500);
    rig.tick(500);
    assert!(rig.voice.busy() && !rig.mic.closed.get());
    rig.record(520, 910);

    // With the key down, the hold goes too.
    rig.send(Key::Edge(Edge::Lost));
    rig.send(Key::Away);
    rig.tick(910);
    assert!(rig.mic.closed.get() && !rig.voice.busy());
    assert_eq!(rig.runner.recordings, [audio(1_760..6_383)]);

    // Away and back before the console looks: a new microphone takes the press.
    rig.press(1_000);
    rig.tick(1_000);
    rig.send(Key::Edge(Edge::Lost));
    rig.send(Key::Away);
    rig.press(1_100);
    rig.tick(1_110);
    assert!(rig.mic.closed.get());
    rig.tick(1_120);
    assert!(rig.voice.busy() && !rig.mic.closed.get());
    assert_eq!(rig.mic.opens.get(), 4);
}

#[test]
fn a_hold_released_just_before_leaving_is_still_sent() {
    let mut rig = plain();
    rig.press(100);
    rig.tick(100);
    rig.record(110, 390);
    rig.release(400);
    rig.send(Key::Away);
    // Its last audio is still on the way.
    rig.tick(401);
    assert!(rig.voice.busy() && !rig.mic.closed.get());
    rig.record(390, 410);
    rig.tick(415);
    assert_eq!(rig.runner.recordings, [audio(1_760..6_383)]);
    assert!(rig.mic.closed.get());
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

#[test]
fn a_second_press_before_the_first_packet_is_kept_too() {
    let mut rig = plain();
    rig.press(100);
    rig.tick(100);
    rig.release(150);
    rig.press(200);
    rig.tick(210);
    rig.record(520, 910);
    rig.release(900);
    rig.tick(910);
    assert_eq!(rig.runner.recordings, [audio(8_320..14_383)]);
}

#[cfg(windows)]
#[test]
fn the_real_microphone_fits() {
    use super::super::mic::aside;
    let (_link, keys) = link();
    let voice = Lazy::new(
        keys,
        || Microphone::open_unless_denied().map(Some),
        aside(Microphone::check),
    );
    assert!(!voice.busy() && !voice.stopped());
}

#[test]
fn a_new_default_microphone_waits_for_a_fresh_press() {
    let mut rig = plain();
    rig.press(100);
    rig.tick(100);
    rig.record(110, 400);
    rig.through(390);
    rig.tick(400);
    // The default one changes during the hold, and the new one works.
    rig.mic.capture().fail();
    rig.through(410);
    rig.tick(410);
    assert!(rig.mic.closed.get() && !rig.voice.busy() && !rig.voice.stopped());
    assert_eq!(rig.voice.trouble(), None);
    // The key is still down, and its release opens nothing.
    rig.through(500);
    rig.release(510);
    rig.tick(520);
    assert_eq!(rig.mic.opens.get(), 1);
    rig.press(600);
    rig.tick(600);
    assert_eq!(rig.mic.opens.get(), 2);
    rig.record(620, 910);
    rig.release(900);
    rig.tick(910);
    assert_eq!(rig.runner.recordings, [audio(9_920..14_383)]);
}

#[test]
fn a_missing_microphone_is_looked_for_once_a_second_and_never_opened() {
    let mut rig = plain();
    rig.press(100);
    rig.tick(100);
    rig.release(100);
    rig.tick(120);
    rig.mic.missing.set(true);
    rig.mic.capture().fail();
    for at in (200..2_200).step_by(10) {
        rig.tick(at);
        assert!(rig.voice.stopped());
    }
    assert_eq!(rig.mic.looks.get(), 2);
    // A press meanwhile does nothing, not even later.
    rig.press(2_195);
    rig.mic.missing.set(false);
    // A paused game discards instead.
    rig.voice.discard(rig.base + ms(2_300));
    assert!(!rig.voice.stopped());
    rig.tick(2_310);
    assert_eq!((rig.mic.opens.get(), rig.mic.looks.get()), (1, 3));
    rig.press(2_400);
    rig.tick(2_400);
    assert_eq!(rig.mic.opens.get(), 2);
}

#[test]
fn a_press_while_voice_is_off_opens_nothing_once_it_is_back() {
    let mut rig = plain();
    rig.press(100);
    rig.tick(100);
    rig.release(100);
    rig.tick(120);
    rig.mic.missing.set(true);
    rig.mic.capture().fail();
    rig.tick(200);
    rig.mic.missing.set(false);
    // This pass reads the press and finds the microphone.
    rig.press(1_250);
    rig.tick(1_300);
    rig.tick(1_310);
    assert!(!rig.voice.stopped());
    assert_eq!(rig.mic.opens.get(), 1);
}

#[test]
fn a_press_tries_again_after_one_that_opened_nothing() {
    let busy = Rc::new(Cell::new(true));
    let other = Rc::clone(&busy);
    let mut rig = rig(move |_, _| (!other.get()).then_some(()).ok_or(MicError::Failed));
    rig.press(100);
    rig.tick(100);
    assert_eq!(rig.voice.off(), Some(VoiceOff::Unopened));
    // It looks usable, and only a press can tell. The reason stays until one works.
    rig.tick(60_000);
    assert!(!rig.voice.stopped());
    assert_eq!(rig.voice.trouble(), Some(VoiceOff::Unopened));
    assert_eq!(rig.mic.opens.get(), 1);
    busy.set(false);
    rig.press(60_100);
    rig.tick(60_100);
    assert!(rig.voice.busy());
    assert_eq!((rig.voice.trouble(), rig.mic.opens.get()), (None, 2));
}

#[test]
fn held_speech_stays_off_until_the_check_answers() {
    let mut rig = plain();
    rig.press(100);
    rig.tick(100);
    rig.release(100);
    rig.tick(120);
    rig.mic.slow.set(true);
    rig.mic.capture().fail();
    rig.tick(200);
    rig.tick(210);
    assert_eq!(rig.voice.off(), Some(VoiceOff::Stopped));
    // The answer counts as soon as it comes.
    rig.mic.slow.set(false);
    rig.tick(220);
    assert!(!rig.voice.stopped() && rig.mic.opens.get() == 1);
}
