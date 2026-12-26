use super::super::super::playback::PlaybackError;
use super::super::super::turn::{FakeSink, Requirement, Runner, Script};
use super::super::clock::{Anchor, DEVICE_SLACK};
use super::super::key::front::Image;
use super::super::key::raw::{self, Reader, Report};
use super::super::key::{Gate, POLL, Sample, Up, watch};
use super::super::packets::Capture;
use super::*;
use crate::gaps::Stats;
use crate::link::app::Button;
use cpal::{InputStreamTimestamp, StreamInstant};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

mod approvals;
mod failures;
mod holds;
mod shutdown;

const GAME: App = App::Named("projectzomboid");
const OTHER: App = App::Named("example");
const RIGHT_CTRL: Button = Button::Key(157);
static PROGRAM: LazyLock<Image> = LazyLock::new(|| Image::new(r"C:\Games\PZ\ProjectZomboid64.exe"));
const RATE: u32 = 16_000;
const ALWAYS: [(u64, u64); 1] = [(0, u64::MAX)];

fn ms(value: u64) -> Duration {
    Duration::from_millis(value)
}

type Menu = &'static Mutex<Option<VoiceOff>>;

fn menu() -> Menu {
    Box::leak(Box::default())
}

/// Why the menu says that voice is off.
fn says(menu: Menu) -> Option<VoiceOff> {
    *menu.lock().unwrap()
}

/// The game's program is in front, and the key thread looks.
fn in_front<S>(speech: &mut Speech<S>) {
    speech.offers(GAME);
    speech.grant.allows(Instant::now(), || Some(&*PROGRAM));
}

/// Waits for what another thread does within moments.
fn soon(mut done: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < end, "it never happened");
        thread::sleep(ms(1));
    }
}

/// The linked game.
#[derive(Default)]
struct Linked {
    /// Another app than `GAME`.
    app: Option<App<'static>>,
    /// Until when its latest status lets the player talk.
    until: Option<Instant>,
    /// It has been told of a press, and not yet that the press is over.
    open: bool,
    reports: Option<VecDeque<Instant>>,
}

impl Talk for Linked {
    fn required_through(
        &mut self,
        _: Option<Instant>,
        _: Instant,
        _: Option<Instant>,
    ) -> Option<Requirement> {
        match &mut self.reports {
            Some(reports) => reports.pop_front().map(Requirement::Observed),
            None => Some(Requirement::Local),
        }
    }

    fn press(&mut self, _: &mut impl Runner, _: &mut impl Sink) -> Result<bool> {
        self.open = true;
        Ok(false)
    }

    fn take_sent(&mut self, _: Instant) {}

    fn release(&mut self) {
        self.open = false;
    }

    fn talk_until(&self) -> Option<(App<'_>, Button, Instant)> {
        Some((self.app.unwrap_or(GAME), RIGHT_CTRL, self.until?))
    }
}

fn during(spans: &[(u64, u64)], at: u64) -> bool {
    spans.iter().any(|&(from, to)| (from..to).contains(&at))
}

/// Right Ctrl and the window in front, read as the key thread reads them. Times are
/// milliseconds since `base`.
struct Keyboard {
    base: Instant,
    /// What the key thread was started with.
    started: Option<(Arc<Link>, Arc<Grant>)>,
    gate: Gate,
    /// The last read.
    at: u64,
    /// When the key is down.
    down: Vec<(u64, u64)>,
    /// When the game is in front.
    front: Vec<(u64, u64)>,
    /// The game's program.
    program: &'static Image,
}

impl Keyboard {
    fn read_until(&mut self, end: u64) {
        let period = POLL.as_millis() as u64;
        while self.at + period <= end {
            self.read_at(self.at + period);
        }
    }

    fn read_at(&mut self, at: u64) {
        let (link, grant) = self.started.as_ref().unwrap();
        let previous = self.base + ms(self.at);
        self.at = at;
        let now = self.base + ms(self.at);
        let front = || during(&self.front, self.at).then_some(self.program);
        let sample = Sample {
            eligible: grant.allows(now, front),
            away: !grant.allows(now, front),
            down: during(&self.down, self.at),
            skipped: 0,
            checking_release: false,
            pending: None,
            up: if grant.allows(now, front) && !during(&self.down, self.at) {
                Up::Clean(now)
            } else {
                Up::Unknown
            },
            before: now,
            after: now,
        };
        let send = &mut |key| link.send(key);
        assert!(self.gate.step(sample, Some(previous), send));
    }
}

fn microphone<S>(stream: S, capture: Arc<Capture>, base: Instant) -> Microphone<S> {
    let anchor = Anchor::sample(|| (base, StreamInstant::ZERO, base), 1, DEVICE_SLACK);
    Microphone {
        stream,
        capture,
        anchor: anchor.unwrap(),
        rate: RATE,
        source: 5,
    }
}

struct Speaker {
    inner: FakeSink,
    clock: Rc<Cell<Instant>>,
    clear_at: Option<Instant>,
}

impl std::ops::Deref for Speaker {
    type Target = FakeSink;
    fn deref(&self) -> &FakeSink {
        &self.inner
    }
}

impl std::ops::DerefMut for Speaker {
    fn deref_mut(&mut self) -> &mut FakeSink {
        &mut self.inner
    }
}

impl Sink for Speaker {
    fn enqueue(&mut self, pcm: &[i16]) -> Result<(), PlaybackError> {
        self.inner.enqueue(pcm)
    }
    fn finish(&mut self) -> Result<(), PlaybackError> {
        self.inner.finish()
    }
    fn take_stats(&mut self) -> Option<Stats> {
        self.inner.take_stats()
    }
    fn clear(&mut self) -> Result<(), PlaybackError> {
        if let Some(at) = self.clear_at.take() {
            self.clock.set(at);
        }
        self.inner.clear()
    }
    fn take_dropped(&mut self) -> Option<usize> {
        self.inner.take_dropped()
    }
    fn pending_samples(&self) -> Result<usize, PlaybackError> {
        self.inner.pending_samples()
    }
    fn check(&self) -> Result<(), PlaybackError> {
        self.inner.check()
    }
}

/// The piece, with the key thread and the microphone played by the test. Stream time starts at
/// `base` too.
struct Rig {
    base: Instant,
    clock: Rc<Cell<Instant>>,
    menu: Menu,
    keyboard: Rc<RefCell<Keyboard>>,
    opens: Rc<Cell<usize>>,
    /// The key thread can no longer read the key.
    unreadable: Arc<AtomicBool>,
    capture: Arc<Capture>,
    /// No microphone can be found.
    missing: Rc<Cell<bool>>,
    speech: Speech<()>,
    game: Linked,
    runner: Script,
    sink: Speaker,
}

/// `opening` runs while the microphone opens.
fn rig(
    down: &[(u64, u64)],
    front: &[(u64, u64)],
    opening: impl FnMut(&mut Keyboard) -> Result<(), MicError> + 'static,
) -> Rig {
    rig_at(Instant::now(), Arc::default(), down, front, opening)
}

fn rig_at(
    base: Instant,
    approvals: Arc<Approvals>,
    down: &[(u64, u64)],
    front: &[(u64, u64)],
    mut opening: impl FnMut(&mut Keyboard) -> Result<(), MicError> + 'static,
) -> Rig {
    let keyboard = Rc::new(RefCell::new(Keyboard {
        base,
        started: None,
        gate: Gate::new(),
        at: 0,
        down: down.to_vec(),
        front: front.to_vec(),
        program: &PROGRAM,
    }));
    let opens = Rc::new(Cell::new(0));
    let unreadable = Arc::new(AtomicBool::new(false));
    let failed = Arc::clone(&unreadable);
    let capture = Arc::new(Capture::new(RATE, 1).unwrap());
    let (keys, opened, ring) = (
        Rc::clone(&keyboard),
        Rc::clone(&opens),
        Arc::clone(&capture),
    );
    let menu = menu();
    let missing = Rc::new(Cell::new(false));
    let gone = Rc::clone(&missing);
    let clock = Rc::new(Cell::new(base));
    let now = Rc::clone(&clock);
    let speech = Speech::new(
        menu,
        approvals,
        false,
        |link, grant| {
            let link = Arc::new(link);
            keyboard.borrow_mut().started = Some((Arc::clone(&link), grant));
            // The test reads the key. The thread only ends when the real one would.
            let idle = move || Sample {
                eligible: false,
                away: true,
                down: false,
                skipped: 0,
                checking_release: false,
                pending: None,
                up: Up::Unknown,
                before: base,
                after: base,
            };
            let read = move || (!failed.load(Ordering::SeqCst)).then(idle);
            Ok(thread::spawn(move || {
                watch(read, |_| thread::sleep(ms(1)), &link);
            }))
        },
        move || {
            opened.set(opened.get() + 1);
            opening(&mut keys.borrow_mut())?;
            Ok(microphone((), Arc::clone(&ring), base))
        },
        move || Some((!gone.get()).then_some(()).ok_or(MicError::NoDevice)),
        move || now.get(),
    );
    Rig {
        base,
        clock: Rc::clone(&clock),
        menu,
        keyboard,
        opens,
        unreadable,
        capture,
        missing,
        speech,
        game: Linked::default(),
        runner: Script::default(),
        sink: Speaker {
            inner: FakeSink::default(),
            clock,
            clear_at: None,
        },
    }
}

/// The player presses the key at 100 in a game whose last status came at 0. The microphone is
/// open at `ready`, and the key is read all the while.
fn pressed(down: &[(u64, u64)], front: &[(u64, u64)], ready: u64) -> Rig {
    let mut rig = rig(down, front, move |keyboard| {
        keyboard.read_until(ready);
        Ok(())
    });
    rig.status(0);
    rig.tick(0);
    rig.tick(110);
    assert_eq!(rig.opens.get(), 1);
    rig
}

impl Rig {
    /// The link reads a status at `at`, which lets the player talk for two seconds.
    fn status(&mut self, at: u64) {
        self.game.until = Some(self.base + ms(at + 2_000));
    }

    /// One pass of the console at `at`, after every read of the key until then.
    fn tick(&mut self, at: u64) {
        self.keyboard.borrow_mut().read_until(at);
        let now = self.base + ms(at);
        self.clock.set(now);
        self.speech
            .tick(&mut self.game, &mut self.runner, &mut self.sink, now)
            .unwrap();
    }

    /// Delivers the audio captured from `from` to `to` in 10-millisecond packets.
    fn record(&self, from: u64, to: u64) {
        for at in (from..to).step_by(10) {
            let stamp = InputStreamTimestamp {
                capture: StreamInstant::from_millis(at),
                callback: StreamInstant::from_millis(at + 10),
            };
            self.capture.write(&[1_000_i16; 160], stamp);
        }
    }

    /// No hold is open, and the game knows.
    fn over(&self) -> bool {
        !self.speech.busy() && !self.game.open
    }

    fn sent(&self) -> usize {
        self.runner.recordings.len()
    }
}

fn unopened() -> Result<Microphone<()>, MicError> {
    panic!("opened the microphone")
}

/// A session in which Windows denies the microphone from the start.
fn denied(menu: Menu, approvals: Arc<Approvals>) -> Speech<()> {
    Speech::new(
        menu,
        approvals,
        true,
        |_, _| panic!("started the key thread"),
        unopened,
        || Some(Ok(())),
        Instant::now,
    )
}
