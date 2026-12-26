use super::*;
use anyhow::bail;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::OnceLock;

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
                            Up::Clean(now)
                        } else {
                            Up::Unknown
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
        let mut speech = Speech::start(menu(), Arc::default());
        in_front(&mut speech);
        assert_eq!(speech.offers(GAME), !crate::host::console::mic::denied());
    }
}
