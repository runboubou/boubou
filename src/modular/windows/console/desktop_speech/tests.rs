use super::super::super::playback::PlaybackError;
use super::super::super::turn::{FakeSink, Requirement, Runner, Script, queue::Queue};
use super::super::clock::{Anchor, DEVICE_SLACK};
use super::super::key::front::{Image, approved::tests::Folder};
use super::super::key::raw::{self, Reader, Report};
use super::super::key::{Gate, POLL, Sample, watch};
use super::super::packets::Capture;
use super::super::{Console, Floor, Guest, converse};
use super::*;
use crate::gaps::Stats;
use crate::shared::link::app::Button;
use crate::windows::log::tests::logged;
use anyhow::bail;
use cpal::{InputStreamTimestamp, StreamInstant};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::io::Write;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, OnceLock, mpsc};
use std::thread;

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
                super::super::key::Up::Clean(now)
            } else {
                super::super::key::Up::Unknown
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
                up: super::super::key::Up::Unknown,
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

#[test]
fn stalled_clear_cannot_revive_a_grant_or_reopen_the_same_press() {
    for observed in [false, true] {
        for clear_at in [1960, 1999, 2000, 2040] {
            let mut r = rig(&[(1900, 2200), (2300, 2700)], &ALWAYS, |_| Ok(()));
            in_front(&mut r.speech);
            r.status(0);
            r.tick(0);
            if observed {
                r.game.reports = Some(VecDeque::from([r.base + ms(1936)]));
            }
            r.sink.pending = 100;
            r.sink.clear_at = Some(r.base + ms(clear_at));
            r.tick(1960);
            assert_eq!(r.sink.pending, 0);
            let grant = Arc::clone(&r.speech.grant);
            if clear_at < 2000 {
                assert_eq!(r.opens.get(), 1);
                assert!(r.speech.busy());
                assert!(r.runner.expected.is_some());
                assert!(grant.allows(r.base + ms(clear_at) + OPENING - ms(1), || Some(&*PROGRAM)));
                assert!(!grant.allows(r.base + ms(clear_at) + OPENING, || Some(&*PROGRAM)));
                continue;
            }
            assert_eq!(r.opens.get(), 0);
            assert!(r.over());
            assert!(r.runner.expected.is_none());
            assert_eq!(r.sent(), 0);
            assert!(!r.speech.stopped());
            assert_eq!(says(r.menu), None);
            assert!(r.speech.offers(GAME));
            assert!(!grant.allows(r.base + ms(clear_at), || Some(&*PROGRAM)));

            r.status(2044);
            r.clock.set(r.base + ms(2044));
            assert_eq!(
                r.speech
                    .tick(&mut r.game, &mut r.runner, &mut r.sink, r.clock.get())
                    .unwrap(),
                None
            );
            r.keyboard.borrow_mut().read_at(2044);
            assert_eq!(
                r.speech
                    .tick(&mut r.game, &mut r.runner, &mut r.sink, r.clock.get())
                    .unwrap(),
                None
            );
            assert_eq!(r.opens.get(), 0);
            r.tick(2200);
            if observed {
                r.game
                    .reports
                    .as_mut()
                    .unwrap()
                    .push_back(r.base + ms(2336));
            }
            r.tick(2360);
            assert_eq!(r.opens.get(), 1);
            r.record(2370, 2710);
            r.tick(2710);
            assert_eq!(r.sent(), 1);
        }
    }
}

#[cfg(windows)]
#[test]
fn stalled_mailbox_report_does_not_open_a_microphone() {
    use super::super::game::ObservedGame;
    use crate::shared::link::DesktopKeyFixture;

    let mut fixture = DesktopKeyFixture::new();
    let base = fixture.base();
    let mut r = rig_at(base, Arc::default(), &[(100, 480)], &ALWAYS, |_| Ok(()));
    in_front(&mut r.speech);
    r.speech
        .tick(
            &mut ObservedGame(&mut fixture.game),
            &mut r.runner,
            &mut r.sink,
            base,
        )
        .unwrap();
    r.keyboard.borrow_mut().read_until(112);
    r.clock.set(base + ms(112));
    r.speech
        .tick(
            &mut ObservedGame(&mut fixture.game),
            &mut r.runner,
            &mut r.sink,
            base + ms(112),
        )
        .unwrap();
    fixture.key(32, 164);
    r.sink.pending = 4500;
    r.sink.clear_at = Some(fixture.game.talk_until().unwrap().2 + ms(40));
    r.keyboard.borrow_mut().read_until(200);
    r.clock.set(base + ms(200));
    r.speech
        .tick(
            &mut ObservedGame(&mut fixture.game),
            &mut r.runner,
            &mut r.sink,
            base + ms(200),
        )
        .unwrap();
    assert_eq!(r.sink.pending, 0);
    assert_eq!(r.opens.get(), 0);
    assert!(r.runner.expected.is_none());
    assert!(r.runner.recordings.is_empty());
    assert!(!r.speech.stopped());
}

#[cfg(windows)]
#[test]
fn desktop_mailbox_report_admits_only_the_matching_press() {
    use super::super::game::ObservedGame;
    use crate::shared::link::DesktopKeyFixture;

    for (down, report, polls, accepted) in [
        (&[(100, 480)][..], true, &[112, 200, 500][..], true),
        (&[(100, 480)][..], false, &[112, 200, 500][..], false),
        (
            &[(92, 124), (200, 632)][..],
            true,
            &[104, 384, 652][..],
            false,
        ),
    ] {
        let mut fixture = DesktopKeyFixture::new();
        let base = fixture.base();
        let mut r = rig_at(base, Arc::default(), down, &ALWAYS, |_| Ok(()));
        r.sink.pending = 4500;
        in_front(&mut r.speech);
        r.speech
            .tick(
                &mut ObservedGame(&mut fixture.game),
                &mut r.runner,
                &mut r.sink,
                base,
            )
            .unwrap();

        for (index, &at) in polls.iter().enumerate() {
            if index == 1 && report {
                if accepted {
                    fixture.key(32, 164);
                } else {
                    fixture.key(32, 348);
                }
            }
            if index == 2 && accepted {
                r.record(210, 500);
            }
            r.keyboard.borrow_mut().read_until(at);
            r.clock.set(base + ms(at));
            r.speech
                .tick(
                    &mut ObservedGame(&mut fixture.game),
                    &mut r.runner,
                    &mut r.sink,
                    base + ms(at),
                )
                .unwrap();
            if index == 1 && accepted {
                // Told before the open, without another pass of the link.
                fixture.reads_mic(serde_json::json!({"key": 5, "state": "preparing"}));
            }
            assert_eq!(
                r.speech.mic(base),
                (accepted && index == 1).then_some(false)
            );
            let count = |kind: &str| r.runner.sent.iter().filter(|e| e["type"] == kind).count();
            let admitted = accepted && index >= 1;
            assert_eq!(count("response.cancel"), usize::from(admitted));
            assert_eq!(count("boubou.link.hold"), usize::from(admitted));
            assert_eq!(r.opens.get(), usize::from(admitted));
            assert_eq!(r.sink.pending, if admitted { 0 } else { 4500 });
            assert_eq!(r.runner.expected.is_some(), admitted && index < 2);
            assert_eq!(
                r.runner.recordings.len(),
                usize::from(admitted && index == 2)
            );
        }
        r.speech
            .tick(
                &mut ObservedGame(&mut fixture.game),
                &mut r.runner,
                &mut r.sink,
                base + ms(*polls.last().unwrap()),
            )
            .unwrap();
        if accepted {
            assert_eq!(r.runner.recordings[0].len(), 4239);
            assert_eq!(r.runner.recordings.len(), 1);
            assert!(r.runner.expected.is_none());
        }
    }
}

#[cfg(windows)]
#[test]
fn a_press_without_a_game_report_says_so_in_the_trace() {
    use super::super::game::ObservedGame;
    use crate::shared::link::DesktopKeyFixture;

    let mut fixture = DesktopKeyFixture::new();
    let base = fixture.base();
    let mut r = rig_at(base, Arc::default(), &[(100, 480)], &ALWAYS, |_| Ok(()));
    in_front(&mut r.speech);
    let lines = crate::trace::traced(|| {
        for at in [0, 112, 500] {
            r.keyboard.borrow_mut().read_until(at);
            r.clock.set(base + ms(at));
            r.speech
                .tick(
                    &mut ObservedGame(&mut fixture.game),
                    &mut r.runner,
                    &mut r.sink,
                    base + ms(at),
                )
                .unwrap();
        }
    });
    let missed = lines.iter().filter(|line| line.starts_with("key.missed"));
    assert_eq!(
        missed.collect::<Vec<_>>(),
        ["key.missed reason=Ended why=NoReport"]
    );
}

#[test]
fn the_trace_tells_when_the_key_was_closed_to_a_press() {
    let mut r = rig(&[(1_000, 4_000)], &ALWAYS, |_| Ok(()));
    in_front(&mut r.speech);
    let lines = crate::trace::traced(|| {
        r.status(0);
        r.tick(0);
        r.tick(30);
        r.game.until = None;
        for at in (50..5_250).step_by(50) {
            r.tick(at);
        }
        r.status(5_250);
        r.tick(5_250);
        r.tick(5_300);
    });
    assert_eq!(lines, ["key.opened ", "key.closed ", "key.opened "]);
    assert_eq!(r.opens.get(), 0);
}

#[test]
fn raw_disagreement_requires_a_fresh_desktop_press() {
    struct RawKey {
        reports: Rc<RefCell<VecDeque<Report>>>,
        held: Rc<Cell<bool>>,
    }
    impl raw::Keyboard for RawKey {
        fn start(&mut self, _button: Button) -> bool {
            true
        }
        fn stop(&mut self) -> bool {
            true
        }
        fn held(&self) -> bool {
            self.held.get()
        }
        fn take(&mut self) -> Option<raw::Message> {
            self.reports.borrow_mut().pop_front().map(Into::into)
        }
    }

    let mut rig = rig(&[], &ALWAYS, |_| Ok(()));
    rig.status(0);
    rig.tick(0);
    let (link, grant) = rig.keyboard.borrow().started.clone().unwrap();
    let reports = Rc::new(RefCell::new(VecDeque::new()));
    let held = Rc::new(Cell::new(false));
    let mut reader = Reader::new(RawKey {
        reports: Rc::clone(&reports),
        held: Rc::clone(&held),
    });
    let mut gate = Gate::new();
    let mut previous = None;
    let base = rig.base;
    let mut read = |at, report| {
        if let Some(report) = report {
            reports.borrow_mut().push_back(report);
        }
        let now = base + ms(at);
        let sample = reader
            .read(&mut || grant.button(now, || Some(&*PROGRAM)))
            .unwrap();
        let sample = Sample {
            before: now,
            after: now,
            ..sample
        };
        assert!(gate.step(sample, previous, &mut |key| link.send(key)));
        previous = Some(now);
    };
    read(4, None);
    read(8, None);
    held.set(true);
    read(100, Some(Report::Down));
    read(104, None);
    held.set(false);
    read(108, None);
    rig.speech
        .tick(
            &mut rig.game,
            &mut rig.runner,
            &mut rig.sink,
            rig.base + ms(108),
        )
        .unwrap();
    assert_eq!(rig.opens.get(), 0);
    assert!(!rig.game.open);
    held.set(true);
    read(112, None);
    rig.speech
        .tick(
            &mut rig.game,
            &mut rig.runner,
            &mut rig.sink,
            rig.base + ms(112),
        )
        .unwrap();
    assert_eq!(rig.opens.get(), 0);
    assert!(!rig.game.open);
    held.set(false);
    read(116, Some(Report::Up));
    held.set(true);
    read(120, Some(Report::Down));
    rig.clock.set(rig.base + ms(120));
    rig.speech
        .tick(
            &mut rig.game,
            &mut rig.runner,
            &mut rig.sink,
            rig.base + ms(120),
        )
        .unwrap();
    assert_eq!(rig.opens.get(), 1);
    assert!(rig.game.open);
}

#[test]
fn only_a_press_in_the_linked_game_opens_the_microphone() {
    let down = [(100, 200), (300, 400), (500, 600)];
    let mut rig = rig(&down, &[(0, 250), (450, 900)], |_| Ok(()));
    // Pressed before the game takes held speech, and still down when it does.
    rig.tick(0);
    rig.tick(150);
    rig.status(160);
    rig.tick(160);
    rig.tick(210);
    // Pressed in another window.
    rig.tick(410);
    assert_eq!(rig.opens.get(), 0);
    rig.tick(510);
    assert_eq!(rig.opens.get(), 1);
}

#[test]
fn a_slow_microphone_keeps_the_first_hold() {
    // It takes three seconds, and the status before it counts for two.
    let mut rig = pressed(&[(100, 3_600)], &ALWAYS, 3_100);
    assert!(rig.speech.busy() && rig.game.open);
    // The key is read a few times more before this pass, the first with a newer status.
    rig.status(3_120);
    rig.tick(3_120);
    assert!(rig.speech.busy() && rig.game.open);
    rig.record(3_120, 3_610);
    rig.tick(3_610);
    assert_eq!(rig.sent(), 1);
    assert!(rig.over());
}

#[test]
fn leaving_the_game_while_the_microphone_opens_ends_the_hold() {
    // The player is back before the microphone is open, with the key still down.
    let front = [(0, 1_000), (2_000, 9_000)];
    let mut rig = pressed(&[(100, 3_600), (3_700, 4_100)], &front, 3_100);
    rig.status(3_120);
    rig.tick(3_120);
    assert!(rig.over());
    rig.record(3_100, 3_610);
    rig.tick(3_610);
    assert_eq!(rig.sent(), 0);
    // A fresh press talks.
    rig.record(3_610, 4_110);
    rig.tick(3_710);
    rig.tick(4_110);
    assert_eq!(rig.sent(), 1);
}

#[test]
fn a_pause_seen_after_the_microphone_opened_sends_nothing() {
    let mut rig = pressed(&[(100, 3_600), (3_700, 4_100)], &ALWAYS, 3_100);
    assert!(rig.speech.busy() && rig.game.open);
    rig.record(3_100, 3_610);
    // The key has just gone up, and this pass reads that the game is paused.
    rig.game.until = None;
    rig.tick(3_610);
    assert!(rig.over());
    rig.status(3_620);
    rig.tick(3_620);
    assert_eq!(rig.sent(), 0);
    // A fresh press talks.
    rig.record(3_610, 4_110);
    rig.tick(3_710);
    rig.tick(4_110);
    assert_eq!(rig.sent(), 1);
}

#[test]
fn a_microphone_that_takes_too_long_loses_the_hold() {
    let mut rig = pressed(&[(100, 90_000)], &ALWAYS, 60_000);
    rig.tick(60_000);
    assert!(rig.over());
}

/// A game link that takes `steps` in turn and runs the voice on `Speech`. The second part of a
/// step is whether the game lets the player talk.
struct Steps {
    steps: VecDeque<(Floor, bool)>,
    grant: Arc<Grant>,
    /// Whether the talk key counted before each step.
    counted: Vec<bool>,
}

impl<R: Holds, S: Sink> Guest<R, S> for Steps {
    fn tick(
        &mut self,
        runner: &mut R,
        sink: &mut S,
        _: &mut Queue,
        voice: &mut impl Voice,
        _: &mut Console<'_, impl Write>,
    ) -> Result<Floor> {
        let now = Instant::now();
        self.counted
            .push(self.grant.allows(now, || Some(&*PROGRAM)));
        let (floor, talks) = self.steps.pop_front().unwrap();
        if matches!(floor, Floor::Speech) {
            let mut game = Linked {
                app: None,
                until: talks.then_some(now + ms(60_000)),
                open: false,
                reports: None,
            };
            voice.tick(&mut game, runner, sink, now)?;
        }
        Ok(floor)
    }
}

#[test]
fn the_talk_key_counts_only_while_the_game_takes_held_speech() {
    let mut rig = rig(&[], &ALWAYS, |_| Ok(()));
    let (_, grant) = rig.keyboard.borrow().started.clone().unwrap();
    let talks = (Floor::Speech, true);
    let steps = [
        talks,
        // Linked, but paused or silent, or it has not read that voice is available.
        (Floor::Speech, false),
        talks,
        // It has just linked, or its session is being set up.
        (Floor::Game, true),
        talks,
        // It is no longer linked.
        (Floor::Waiting, true),
        talks,
        (Floor::Back, true),
        talks,
        // Another game is selected, or BouBou quits.
        (Floor::Release, true),
    ];
    let mut link = Steps {
        steps: steps.into(),
        grant: Arc::clone(&grant),
        counted: Vec::new(),
    };
    let (_lines, typed) = mpsc::channel();
    converse(
        &mut link,
        &mut rig.runner,
        &mut rig.sink,
        &mut rig.speech,
        &typed,
        &mut io::sink(),
        Instant::now,
    )
    .unwrap();
    let (t, f) = (true, false);
    assert_eq!(link.counted, [f, t, f, t, f, t, f, t, f, t]);
    assert!(!grant.allows(Instant::now(), || Some(&*PROGRAM)));
}

#[test]
fn voice_is_offered_only_where_it_can_work() {
    let mut rig = rig(&[(100, 200)], &ALWAYS, |_| Err(MicError::NoDevice));
    in_front(&mut rig.speech);
    assert!(rig.speech.offers(GAME) && !rig.speech.offers(OTHER));
    // The microphone does not open.
    rig.status(0);
    rig.tick(0);
    rig.tick(110);
    assert!(rig.speech.stopped() && !rig.speech.offers(GAME));

    // Windows denies the microphone, so not even the key is read.
    let mut speech = denied(menu(), Arc::default());
    in_front(&mut speech);
    assert!(speech.stopped() && !speech.offers(GAME));

    let refused = |_, _| Err(io::Error::other("no window"));
    let menu = menu();
    let mut speech = Speech::new(
        menu,
        Arc::default(),
        false,
        refused,
        unopened,
        || Some(Ok(())),
        Instant::now,
    );
    in_front(&mut speech);
    assert!(speech.stopped() && !speech.offers(GAME));
    assert_eq!(says(menu), Some(VoiceOff::Failed));
    drop(speech);

    // The key thread ends while the game is linked.
    let (stay, left) = mpsc::channel::<()>();
    let thread = |_, _| {
        Ok(thread::spawn(move || {
            let _ = left.recv();
        }))
    };
    let mut speech = Speech::new(
        menu,
        Arc::default(),
        false,
        thread,
        unopened,
        || Some(Ok(())),
        Instant::now,
    );
    // Dropped before `speech`, which waits for the thread, if an assertion fails.
    let stay = stay;
    in_front(&mut speech);
    assert!(!speech.stopped() && speech.offers(GAME));
    assert_eq!(says(menu), None);
    drop(stay);
    soon(|| speech.stopped());
    speech.discard(Instant::now());
    assert_eq!(says(menu), Some(VoiceOff::Failed));
    assert!(!speech.offers(GAME));
}

#[test]
fn voice_waits_until_the_games_own_program_has_been_in_front() {
    let mut rig = rig(&[(100, 200), (300, 400)], &ALWAYS, |_| Ok(()));
    let (_, grant) = rig.keyboard.borrow().started.clone().unwrap();
    let front = |path| {
        let image = Image::new(path);
        grant.allows(Instant::now(), || Some(&image))
    };
    let program = r"C:\Games\PZ\ProjectZomboid64.exe";
    assert!(!rig.speech.offers_first(GAME));
    // Started from a `.bat` file, the game is this program for as long as it runs.
    for _ in 0..3 {
        assert!(!front(r"C:\Games\PZ\jre64\bin\java.exe"));
        assert!(!rig.speech.offers(GAME));
    }
    // Nothing is broken, so the menu names no reason.
    assert_eq!(says(rig.menu), None);
    // Looking takes no key.
    assert!(!front(program));
    assert_eq!(rig.opens.get(), 0);
    assert!(rig.speech.offers(GAME));
    // Another window, a pause and a change of game do not take that back.
    front(r"C:\Windows\explorer.exe");
    rig.speech.discard(Instant::now());
    assert!(!rig.speech.offers(OTHER) && rig.speech.offers(GAME));
    // The next conversation can belong to another program.
    assert!(!rig.speech.offers_first(GAME));
    front(program);
    assert!(rig.speech.offers(GAME));
}

/// The person chooses this program for the app.
fn approve(approvals: &Approvals, windows: &Folder, program: &Path) {
    let windows = windows.0.join("Windows");
    std::fs::create_dir_all(&windows).unwrap();
    let chosen = approvals.approve("com.example.reader", program, &windows);
    assert_eq!(chosen, Ok(program.canonicalize().unwrap()));
}

/// An app in the shared folder, what the host approved for it, and that program in front.
fn approved_app() -> (Folder, App<'static>, Arc<Approvals>, &'static Image) {
    let folder = Folder::new();
    let program = folder.add("Reader.exe");
    let approvals = Arc::<Approvals>::default();
    approve(&approvals, &folder, &program);
    let image = Box::leak(Box::new(Image::new(program)));
    (folder, App::Shared("com.example.reader"), approvals, image)
}

#[test]
fn an_approved_app_gets_voice_from_its_program_in_front_and_loses_a_hold_with_it() {
    let (folder, app, approvals, program) = approved_app();
    let down = [(100, 500), (600, 900), (1_100, 1_300)];
    let front = [(0, 700), (1_000, 2_000)];
    let mut rig = rig_at(Instant::now(), approvals, &down, &front, |_| Ok(()));
    rig.game.app = Some(app);
    rig.keyboard.borrow_mut().program = program;
    let grant = Arc::clone(&rig.speech.grant);
    let look = |image: &Image| grant.allows(Instant::now(), || Some(image));
    assert!(!rig.speech.offers_first(app));
    for other in [&*PROGRAM, &Image::new(folder.add("Copy/Reader.exe"))] {
        assert!(!look(other) && !rig.speech.offers(app));
    }
    // Looking takes no key.
    assert!(!look(program) && rig.speech.offers(app));
    // Nor does it help an app that has no approval.
    for other in [App::Shared("projectzomboid"), OTHER] {
        assert!(!rig.speech.offers(other));
    }

    rig.status(0);
    rig.tick(0);
    rig.tick(110);
    rig.record(110, 510);
    rig.tick(510);
    assert_eq!((rig.opens.get(), rig.sent()), (1, 1));
    // The app loses the foreground in the middle of the next hold.
    rig.tick(610);
    assert!(rig.speech.busy());
    rig.record(610, 910);
    rig.tick(710);
    assert!(rig.over() && !rig.speech.stopped());
    rig.tick(910);
    assert_eq!((rig.opens.get(), rig.sent()), (1, 1));
    // Back in front, only a fresh press talks. It has to open the microphone again.
    rig.tick(1_050);
    assert_eq!(rig.opens.get(), 1);
    rig.tick(1_110);
    assert_eq!(rig.opens.get(), 2);
}

#[test]
fn an_approval_in_the_middle_of_a_session_counts_once_its_program_is_in_front() {
    let (folder, app, approvals, program) = approved_app();
    approvals.withdraw("com.example.reader");
    let mut rig = rig_at(Instant::now(), approvals.clone(), &[], &ALWAYS, |_| Ok(()));
    let grant = Arc::clone(&rig.speech.grant);
    let look = |image: &Image| grant.allows(Instant::now(), || Some(image));
    let on = |rig: &Rig| rig.speech.switch(app).unwrap().on;
    assert!(!rig.speech.offers_first(app) && !on(&rig));
    look(program);
    assert!(!rig.speech.offers(app));

    approve(&approvals, &folder, &folder.0.join("Reader.exe"));
    assert!(!rig.speech.offers(app) && on(&rig));
    look(program);
    assert!(rig.speech.offers(app));
    // Nobody approved anything for the next app.
    let writer = App::Shared("com.example.writer");
    assert!(!rig.speech.offers(writer) && !rig.speech.switch(writer).unwrap().on);

    // Another program for the same app has to be in front itself, even if no pass came between.
    let other = folder.add("Other.exe");
    approvals.withdraw("com.example.reader");
    approve(&approvals, &folder, &other);
    assert!(!rig.speech.offers(app));
    look(program);
    assert!(!rig.speech.offers(app));
    look(&Image::new(other));
    assert!(rig.speech.offers(app));
}

/// The microphone is open while the menu says that voice is on.
#[test]
fn withdrawing_the_approval_ends_a_hold_and_closes_the_microphone_first() {
    // The key is still down, or it is up and the audio is complete but not sent yet.
    for up in [900, 500] {
        let (folder, app, approvals, program) = approved_app();
        let down = [(100, up), (1_000, 1_300)];
        let mut rig = rig_at(
            Instant::now(),
            approvals.clone(),
            &down,
            &ALWAYS,
            |_| Ok(()),
        );
        rig.game.app = Some(app);
        rig.keyboard.borrow_mut().program = program;
        rig.status(0);
        rig.tick(0);
        rig.tick(110);
        rig.record(110, 510);
        assert!(rig.speech.busy());
        let closed = Arc::strong_count(&rig.capture) - 1;
        rig.keyboard.borrow_mut().read_until(508);

        approvals.withdraw("com.example.reader");
        let on = |rig: &Rig| rig.speech.switch(app).unwrap().on;
        assert!(!rig.speech.offers(app) && on(&rig), "still open");
        rig.tick(510);
        assert!(rig.over() && !on(&rig));
        assert_eq!(Arc::strong_count(&rig.capture), closed);
        // Neither the rest of that hold nor a fresh press does anything.
        rig.tick(910);
        rig.tick(1_010);
        rig.tick(1_310);
        assert_eq!((rig.opens.get(), rig.sent()), (1, 0));

        // The same program approved again does not bring the old hold back.
        approve(&approvals, &folder, &folder.0.join("Reader.exe"));
        rig.tick(1_320);
        assert_eq!((rig.opens.get(), rig.sent()), (1, 0));
    }
}

#[test]
fn an_approval_withdrawn_while_the_microphone_opens_sends_nothing() {
    // The key is still down, or it went up before.
    for up in [900, 400] {
        let (folder, app, approvals, program) = approved_app();
        let gone = approvals.clone();
        let mut rig = rig_at(
            Instant::now(),
            approvals,
            &[(100, up)],
            &ALWAYS,
            move |keyboard| {
                keyboard.read_until(420);
                gone.withdraw("com.example.reader");
                keyboard.read_until(500);
                // Back before the link looks again.
                approve(&gone, &folder, &folder.0.join("Reader.exe"));
                Ok(())
            },
        );
        rig.game.app = Some(app);
        rig.keyboard.borrow_mut().program = program;
        rig.status(0);
        rig.tick(0);
        rig.tick(110);
        assert!(rig.speech.busy());
        rig.record(110, 510);
        rig.tick(510);
        assert!(rig.over());
        rig.tick(520);
        assert_eq!((rig.opens.get(), rig.sent()), (1, 0));
    }
}

#[test]
fn the_menu_can_switch_voice_only_for_an_app_in_the_shared_folder() {
    let (folder, app, _, _) = approved_app();
    let program = folder.0.join("Reader.exe").canonicalize().unwrap();
    let approved = [("com.example.reader".into(), program)];
    for (given, fixed) in [(true, true), (false, false)] {
        let (options, stored) = if given {
            (approved.clone().into(), Default::default())
        } else {
            (Default::default(), approved.clone().into())
        };
        // As `serve` holds it.
        let speech = Some(denied(menu(), Arc::new(Approvals::new(options, stored))));
        let switch = Switch {
            app_id: "com.example.reader".into(),
            on: true,
            fixed,
        };
        assert_eq!(speech.switch(app), Some(switch));
        for other in [GAME, App::Named("com.example.reader")] {
            assert_eq!(speech.switch(other), None);
        }
    }
}

#[test]
fn an_approved_app_gets_no_voice_while_windows_denies_the_microphone() {
    let (_folder, app, approvals, program) = approved_app();
    let menu = menu();
    let mut speech = denied(menu, approvals);
    assert!(!speech.offers_first(app));
    speech.grant.allows(Instant::now(), || Some(program));
    assert!(speech.grant.seen() && !speech.offers(app));
    assert_eq!(says(menu), Some(VoiceOff::Denied));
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

#[test]
fn the_menu_says_why_the_microphone_did_not_open() {
    for (error, why) in [
        (MicError::Denied, VoiceOff::Denied),
        (MicError::NoDevice, VoiceOff::Missing),
        (MicError::Unsupported, VoiceOff::Format),
        (MicError::Failed, VoiceOff::Unopened),
        (MicError::Storage, VoiceOff::Failed),
        (MicError::Clock, VoiceOff::Failed),
    ] {
        let mut rig = rig(&[(100, 200)], &ALWAYS, move |_| Err(error));
        in_front(&mut rig.speech);
        assert!(rig.speech.offers(GAME));
        rig.status(0);
        rig.tick(0);
        assert_eq!(says(rig.menu), None);
        rig.tick(110);
        assert_eq!(says(rig.menu), Some(why));
        assert!(!rig.speech.offers(GAME));
        // The next press may work, so the game is offered voice. The reason stays if only
        // that press can tell.
        rig.speech.discard(rig.base + ms(60_000));
        assert!(rig.speech.offers(GAME));
        let settled = matches!(why, VoiceOff::Missing | VoiceOff::Format);
        assert_eq!(says(rig.menu), (!settled).then_some(why));
    }
}

#[test]
fn the_log_says_once_why_voice_is_off() {
    let events = logged("voice", || {
        let mut rig = rig(&[(100, 200)], &ALWAYS, |_| Err(MicError::Denied));
        in_front(&mut rig.speech);
        assert!(rig.speech.offers(GAME));
        rig.status(0);
        for at in [0, 110, 120] {
            rig.tick(at);
        }
    });
    assert_eq!(events, ["voice_off=Denied"]);
}

#[test]
fn the_menu_says_that_the_microphone_is_gone_until_there_is_one() {
    for paused in [false, true] {
        let mut rig = pressed(&[(100, 200)], &ALWAYS, 110);
        in_front(&mut rig.speech);
        assert!(rig.speech.offers(GAME));
        rig.tick(210);
        assert_eq!(says(rig.menu), None);
        rig.missing.set(true);
        rig.capture.fail();
        if paused {
            rig.game.until = None;
        }
        rig.tick(220);
        assert_eq!(says(rig.menu), Some(VoiceOff::Missing));
        assert!(!rig.speech.offers(GAME));
        rig.missing.set(false);
        rig.speech.discard(rig.base + ms(1_220));
        assert_eq!(says(rig.menu), None);
        assert!(rig.speech.offers(GAME) && rig.opens.get() == 1);
    }
}

#[test]
fn the_microphone_closes_once_the_key_can_no_longer_be_read() {
    let mut rig = pressed(&[(100, 200)], &ALWAYS, 110);
    in_front(&mut rig.speech);
    assert!(rig.speech.offers(GAME));
    rig.tick(210);
    // An open microphone holds its audio, and so does what opens it.
    assert_eq!(Arc::strong_count(&rig.capture), 3);
    rig.unreadable.store(true, Ordering::SeqCst);
    soon(|| rig.speech.stopped());
    // The game is told, and takes no held speech any more.
    rig.game.until = None;
    rig.tick(220);
    assert_eq!(Arc::strong_count(&rig.capture), 1);
    assert_eq!(says(rig.menu), Some(VoiceOff::Failed));
    assert!(rig.speech.stopped() && rig.over());
}

/// Raw keyboard input that Windows refuses `refusals` times, then holds Right Ctrl.
#[derive(Default)]
struct Raw {
    refusals: usize,
    on: bool,
    down: bool,
    reads: u8,
}

impl raw::Keyboard for Raw {
    fn start(&mut self, _button: Button) -> bool {
        self.on = self.refusals == 0;
        self.refusals = self.refusals.saturating_sub(1);
        self.on
    }

    fn stop(&mut self) -> bool {
        self.on = false;
        self.down = false;
        self.reads = 0;
        true
    }

    fn held(&self) -> bool {
        self.down
    }

    fn take(&mut self) -> Option<raw::Message> {
        if !self.on {
            return None;
        }
        self.reads = self.reads.saturating_add(1);
        if self.reads == 3 {
            self.down = true;
            Some(Report::Down.into())
        } else {
            None
        }
    }
}

#[test]
fn voice_turns_off_only_if_windows_keeps_refusing_the_key() {
    let menu = menu();
    // The last session follows one that Windows refused.
    for (refusals, off) in [(1, None), (usize::MAX, Some(VoiceOff::Failed)), (0, None)] {
        let thread = |link, grant: Arc<Grant>| {
            let mut reader = Reader::new(Raw {
                refusals,
                ..Raw::default()
            });
            let mut allowed = move || grant.button(Instant::now(), || Some(&*PROGRAM));
            Ok(thread::spawn(move || {
                watch(
                    || reader.read(&mut allowed),
                    |_| thread::sleep(ms(1)),
                    &link,
                );
            }))
        };
        // A press that gets through opens the microphone.
        let opened = Rc::new(Cell::new(false));
        let opens = Rc::clone(&opened);
        let open = move || {
            opens.set(true);
            let capture = Arc::new(Capture::new(RATE, 1).unwrap());
            Ok(microphone((), capture, Instant::now()))
        };
        let mut speech = Speech::new(
            menu,
            Arc::default(),
            false,
            thread,
            open,
            || Some(Ok(())),
            Instant::now,
        );
        soon(|| speech.offers(GAME));
        let mut game = Linked {
            app: None,
            until: Some(Instant::now() + ms(60_000)),
            open: false,
            reports: None,
        };
        let (mut runner, mut sink) = (Script::default(), FakeSink::default());
        soon(|| {
            let now = Instant::now();
            let pass = speech.tick(&mut game, &mut runner, &mut sink, now);
            pass.unwrap();
            opened.get() || speech.stopped()
        });
        assert_eq!(opened.get(), off.is_none());
        speech.discard(Instant::now());
        assert_eq!(says(menu), off);
        assert_eq!(speech.offers(GAME), off.is_none());
    }
}

#[test]
fn only_a_game_that_would_get_voice_puts_a_reason_in_the_menu() {
    let menu = menu();
    let mut speech = denied(menu, Arc::default());
    // No game has asked yet.
    speech.discard(Instant::now());
    assert_eq!(says(menu), None);
    // The last one has loaded another save, which asks again.
    for (app, why) in [
        (OTHER, None),
        (GAME, Some(VoiceOff::Denied)),
        (OTHER, None),
        (GAME, Some(VoiceOff::Denied)),
        (GAME, Some(VoiceOff::Denied)),
    ] {
        assert!(!speech.offers(app));
        assert_eq!(says(menu), why);
        speech.discard(Instant::now());
        assert_eq!(says(menu), why);
    }
}

/// What one session has running, as its key thread and its microphone see it.
#[derive(Default)]
struct Session {
    grant: OnceLock<Arc<Grant>>,
    reading: AtomicBool,
    capturing: AtomicBool,
    /// The talk key no longer counted when the microphone began to close.
    withdrawn_first: AtomicBool,
}

impl Session {
    fn counts(&self) -> bool {
        let grant = self.grant.get().unwrap();
        grant.allows(Instant::now(), || Some(&*PROGRAM))
    }
}

/// A stream whose own thread delivers packets until it is dropped, as cpal's does.
struct Stream {
    session: Arc<Session>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Stream {
    fn new(session: Arc<Session>, capture: Arc<Capture>) -> Self {
        session.capturing.store(true, Ordering::SeqCst);
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let stamp = InputStreamTimestamp {
            capture: StreamInstant::ZERO,
            callback: StreamInstant::ZERO,
        };
        let thread = thread::spawn(move || {
            while !stopped.load(Ordering::SeqCst) {
                capture.write(&[1_000_i16; 160], stamp);
                thread::sleep(ms(1));
            }
        });
        Self {
            session,
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        let withdrawn = !self.session.counts();
        let first = &self.session.withdrawn_first;
        first.store(withdrawn, Ordering::SeqCst);
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.thread.take().unwrap().join();
        self.session.capturing.store(false, Ordering::SeqCst);
    }
}

/// Talks until the microphone is open, and then ends the session as `end` does.
fn talk(session: &Arc<Session>, end: fn() -> Result<()>) -> Result<()> {
    let (keys, microphones) = (Arc::clone(session), Arc::clone(session));
    let mut speech = Speech::new(
        menu(),
        Arc::default(),
        false,
        move |link, grant| {
            assert!(keys.grant.set(grant).is_ok());
            keys.reading.store(true, Ordering::SeqCst);
            Ok(thread::spawn(move || {
                // Down at every other read, so it always has something to send.
                let mut down = false;
                let mut read = || {
                    down = !down;
                    let now = Instant::now();
                    Sample {
                        eligible: keys.counts(),
                        away: !keys.counts(),
                        down,
                        skipped: 0,
                        checking_release: false,
                        pending: None,
                        up: if keys.counts() && !down {
                            super::super::key::Up::Clean(now)
                        } else {
                            super::super::key::Up::Unknown
                        },
                        before: now,
                        after: now,
                    }
                };
                watch(|| Some(read()), |_| thread::sleep(ms(1)), &link);
                // Long enough to show whether anyone waits for it.
                thread::sleep(ms(20));
                keys.reading.store(false, Ordering::SeqCst);
            }))
        },
        move || {
            let capture = Arc::new(Capture::new(RATE, 1).unwrap());
            let stream = Stream::new(Arc::clone(&microphones), Arc::clone(&capture));
            Ok(microphone(stream, capture, Instant::now()))
        },
        || Some(Ok(())),
        Instant::now,
    );
    let (mut runner, mut sink) = (Script::default(), FakeSink::default());
    let until = Instant::now() + ms(60_000);
    let mut game = Linked {
        app: None,
        until: Some(until),
        open: false,
        reports: None,
    };
    while !session.capturing.load(Ordering::SeqCst) {
        assert!(Instant::now() < until, "the microphone never opened");
        speech.tick(&mut game, &mut runner, &mut sink, Instant::now())?;
        thread::sleep(ms(1));
    }
    end()
}

const ENDS: [fn() -> Result<()>; 3] = [
    || Ok(()),
    || bail!("The T1 runner stopped."),
    || panic!("a bug"),
];

#[test]
fn every_end_withdraws_the_key_closes_the_microphone_and_waits_for_the_key_thread() {
    for end in ENDS {
        let session = Arc::default();
        let _ = catch_unwind(|| talk(&session, end));
        assert!(session.withdrawn_first.load(Ordering::SeqCst) && !session.counts());
        assert!(!session.capturing.load(Ordering::SeqCst));
        // So the next session can start its own.
        assert!(!session.reading.load(Ordering::SeqCst));
    }
}

#[test]
fn every_end_takes_the_reason_out_of_the_menu() {
    let menu = menu();
    for end in ENDS {
        let mut said = None;
        let _ = catch_unwind(AssertUnwindSafe(|| {
            let mut speech = denied(menu, Arc::default());
            speech.offers(GAME);
            said = says(menu);
            end()
        }));
        assert_eq!(said, Some(VoiceOff::Denied));
        assert_eq!(says(menu), None);
    }
}

/// As when the game connects again.
#[cfg(windows)]
#[test]
fn two_sessions_in_turn_start_the_real_key_thread() {
    for _ in 0..2 {
        let mut speech = Speech::start(true, menu(), Arc::default()).unwrap();
        in_front(&mut speech);
        assert_eq!(speech.offers(GAME), !super::super::mic::consent::denied());
    }
}

#[cfg(windows)]
#[test]
fn a_launch_without_held_speech_offers_none_and_says_nothing_about_it() {
    let (_folder, app, approvals, _) = approved_app();
    let menu = menu();
    let mut speech = Speech::start(false, menu, approvals);
    assert!(speech.is_none());
    for app in [GAME, app] {
        assert!(!speech.offers_first(app) && !speech.offers(app));
        assert_eq!(speech.switch(app), None);
    }
    assert_eq!(says(menu), None);
}

#[test]
fn an_interruption_closes_the_microphone_and_a_fresh_press_opens_it_again() {
    // The game, the opener and an open microphone hold its audio.
    let open = |rig: &Rig| Arc::strong_count(&rig.capture) == 3;
    // Between holds, the player uses another window from 500 to 700.
    let down = [(100, 400), (800, 1_100), (1_300, 1_600)];
    let mut rig = pressed(&down, &[(0, 500), (700, 9_000)], 110);
    rig.record(110, 410);
    rig.tick(410);
    assert!(open(&rig) && rig.sent() == 1);
    rig.tick(510);
    assert!(!open(&rig) && rig.over() && !rig.speech.stopped());
    // Being back is not enough.
    rig.tick(790);
    assert!(!open(&rig) && rig.opens.get() == 1);
    rig.tick(810);
    assert!(open(&rig) && rig.opens.get() == 2);
    // The test's microphones share one buffer, so this one starts before the press.
    rig.record(790, 1_110);
    rig.tick(1_110);
    assert_eq!(rig.sent(), 2);
    // The game pauses, and says so.
    rig.game.until = None;
    rig.tick(1_150);
    assert!(!open(&rig) && !rig.speech.stopped());
    rig.status(1_200);
    rig.tick(1_200);
    rig.tick(1_290);
    assert!(!open(&rig));
    rig.tick(1_310);
    assert!(open(&rig) && rig.opens.get() == 3);
    assert_eq!(says(rig.menu), None);
}
