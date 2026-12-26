use super::super::super::playback::PlaybackError;
use super::super::super::turn::{Conversation, FakeSink, Runner, Script};
use super::super::clock::{Anchor, DEVICE_SLACK};
use super::super::held::Edge;
use super::super::key::{Gate, Key, Link, POLL, Sample, Up, link};
use super::super::packets::Capture;
use super::*;
use crate::gaps::Stats;
use crate::trace::Refusal;
use cpal::{InputStreamTimestamp, StreamInstant};
use serde_json::json;
use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

mod microphone;
mod opening;
mod permission;
mod raw_input;
mod reports;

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
