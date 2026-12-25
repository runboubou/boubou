use super::*;
use crate::windows::{
    adapter::Unfit,
    log::tests::logged,
    turn::Script,
    verify::{
        NoSpace,
        install::{Release, install},
        runner_until,
    },
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::sync::atomic::AtomicUsize;
use std::sync::mpsc::{Receiver, Sender, channel};

const PIN: &str = "pin";
const TOTAL: u64 = 4_000_000;

/// The folder and the menu of one test, and how often each step of its stand-in runner ran.
struct Desk {
    home: PathBuf,
    controls: Controls,
    stop: AtomicBool,
    /// Whether a game waits for BouBou.
    game: AtomicBool,
    downloads: Arc<AtomicUsize>,
    replies: Arc<AtomicUsize>,
}

impl Desk {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let name = format!(
            "boubou-setup-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let home = std::env::temp_dir().join(name);
        fs::create_dir_all(&home).unwrap();
        Self {
            home,
            controls: Controls {
                paused: Box::leak(Box::default()),
                menu: Box::leak(Box::default()),
                complete: Box::leak(Box::default()),
                trouble: Box::leak(Box::default()),
                card: Box::leak(Box::default()),
            },
            stop: AtomicBool::new(false),
            game: AtomicBool::new(false),
            downloads: Arc::default(),
            replies: Arc::default(),
        }
    }

    /// Runs the setup until it ends, as the desktop app does. `person` sees what the menu says
    /// and what the games are told after each pass.
    fn run(
        &self,
        select: impl Fn() -> Result<()> + Send + Sync + 'static,
        download: impl Fn(&dyn Fn() -> Result<()>, &dyn Fn(u64, u64)) -> Result<()>
        + Send
        + Sync
        + 'static,
        reply: impl Fn(&Work) -> Result<()> + Send + Sync + 'static,
        mut person: impl FnMut(Option<Setup>, Option<Trouble>, Option<&'static str>),
    ) -> Option<PathBuf> {
        let deadline = Instant::now() + Duration::from_secs(20);
        let (home, downloads, replies) = (
            self.home.clone(),
            self.downloads.clone(),
            self.replies.clone(),
        );
        run(
            &self.controls,
            &self.stop,
            move |work| {
                work.prepare(
                    &home,
                    PIN,
                    |_| select(),
                    |check, progress| {
                        downloads.fetch_add(1, Ordering::Relaxed);
                        download(check, progress)?;
                        Ok(home.join("runner"))
                    },
                    |_| {
                        replies.fetch_add(1, Ordering::Relaxed);
                        reply(work)
                    },
                )
            },
            |fix| {
                assert!(Instant::now() < deadline, "the setup hangs");
                let menu = *lock(self.controls.menu);
                let trouble = *lock(self.controls.trouble);
                person(menu, trouble, fix);
                Ok(self.game.load(Ordering::Acquire))
            },
        )
        .unwrap()
    }

    fn counts(&self) -> (usize, usize) {
        let count = |count: &AtomicUsize| count.load(Ordering::Relaxed);
        (count(&self.downloads), count(&self.replies))
    }

    fn retry(&self) {
        *lock(self.controls.trouble) = None;
    }
}

impl Drop for Desk {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.home);
    }
}

/// A step that waits until the test lets it go on.
fn gate() -> (Sender<()>, impl Fn() -> Result<()> + Send + Sync) {
    let (open, gate): (_, Receiver<()>) = channel();
    let gate = Mutex::new(gate);
    (open, move || {
        Ok(gate.lock().unwrap().recv_timeout(Duration::from_secs(20))?)
    })
}

/// Downloads until it is cancelled.
fn endless(check: &dyn Fn() -> Result<()>, progress: &dyn Fn(u64, u64)) -> Result<()> {
    progress(1_000_000, TOTAL);
    loop {
        check()?;
        thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn the_menu_follows_each_step_and_games_only_have_to_wait() {
    let desk = Desk::new();
    let (selected, select) = gate();
    let (downloaded, download) = gate();
    let (replied, reply) = gate();
    let part = Setup::Downloading {
        done: 1_000_000,
        total: TOTAL,
    };
    let mut seen = Vec::new();
    let folder = desk.run(
        select,
        move |_, progress| {
            progress(1_000_000, TOTAL);
            download()?;
            progress(TOTAL, TOTAL);
            Ok(())
        },
        move |_| reply(),
        |menu, trouble, fix| {
            assert_eq!((trouble, fix), (None, None));
            let menu = menu.unwrap();
            if seen.last() == Some(&menu) {
                return;
            }
            seen.push(menu);
            match menu {
                Setup::Checking => selected.send(()).unwrap(),
                Setup::CheckingFiles => {}
                Setup::Downloading { .. } => downloaded.send(()).unwrap(),
                Setup::Testing => replied.send(()).unwrap(),
                Setup::Standby | Setup::Paused => panic!("nothing to wait for"),
                Setup::Ready => {}
            }
        },
    );
    assert_eq!(folder, Some(desk.home.join("runner")));
    // Each check of the files can be too short to see.
    seen.retain(|&step| step != Setup::CheckingFiles);
    assert_eq!(seen, [Setup::Checking, part, Setup::Testing, Setup::Ready]);
    assert_eq!(desk.counts(), (1, 1));
}

#[test]
fn nothing_is_downloaded_before_the_first_app_asks() {
    let desk = Desk::new();
    let home = desk.home.clone();
    let launch = |mut person: Box<dyn FnMut(Option<Setup>) + '_>| {
        let home = home.clone();
        desk.run(
            || Ok(()),
            // As `install` does before it asks for anything.
            move |_, _| Ok(fs::create_dir_all(&home)?),
            |_| Ok(()),
            |menu, trouble, fix| {
                assert_eq!((trouble, fix), (None, None));
                person(menu);
            },
        )
    };
    fs::remove_dir_all(&home).unwrap();
    // Launched, and nobody comes.
    let mut passes = 0;
    let folder = launch(Box::new(|menu| {
        passes += u32::from(menu == Some(Setup::Standby));
        desk.stop.store(passes >= 5, Ordering::Release);
    }));
    assert_eq!((folder, desk.counts()), (None, (0, 0)));
    assert!(!home.exists());

    desk.stop.store(false, Ordering::Release);
    let folder = launch(Box::new(|menu| {
        // Once the app has asked, the download can begin before the menu stops saying so.
        if menu == Some(Setup::Standby) && !desk.game.load(Ordering::Acquire) {
            assert_eq!(desk.counts(), (0, 0));
            desk.game.store(true, Ordering::Release);
        }
    }));
    assert_eq!((folder.is_some(), desk.counts()), (true, (1, 1)));

    // It has been used, so later launches keep it complete without an app.
    desk.game.store(false, Ordering::Release);
    let folder = launch(Box::new(|menu| assert_ne!(menu, Some(Setup::Standby))));
    assert_eq!((folder.is_some(), desk.counts()), (true, (2, 1)));
}

#[test]
fn an_unsupported_pc_downloads_nothing_until_that_is_corrected() {
    let desk = Desk::new();
    let fits = Arc::new(AtomicBool::new(false));
    let corrected = fits.clone();
    let checks = Arc::new(AtomicUsize::new(0));
    let checked = checks.clone();
    let mut refused = 0;
    let folder = desk.run(
        move || {
            checked.fetch_add(1, Ordering::Relaxed);
            ensure!(fits.load(Ordering::Acquire), Unfit::Driver);
            Ok(())
        },
        |_, _| Ok(()),
        |_| Ok(()),
        |_, trouble, fix| {
            let Some(trouble) = trouble else { return };
            assert_eq!(trouble, Trouble::Driver);
            assert_eq!(desk.counts(), (0, 0));
            if fix.is_none() {
                return;
            }
            assert_eq!(fix, Some("Open BouBou to see why it could not get ready."));
            // Nothing tries again before the person does.
            assert_eq!(checks.load(Ordering::Relaxed), 1);
            refused += 1;
            if refused == 3 {
                corrected.store(true, Ordering::Release);
                desk.retry();
            }
        },
    );
    assert!(folder.is_some() && refused == 3);
    assert_eq!(desk.counts(), (1, 1));
}

#[test]
fn the_log_has_each_step_once_and_why_a_try_failed() {
    let events = logged("setup", || {
        let desk = Desk::new();
        let tries = AtomicUsize::new(0);
        let mut passes = 0;
        let folder = desk.run(
            move || {
                ensure!(tries.fetch_add(1, Ordering::Relaxed) > 0, Unfit::Driver);
                Ok(())
            },
            |_, _| Ok(()),
            |_| {
                // Several passes see this step.
                thread::sleep(Duration::from_millis(350));
                Ok(())
            },
            |_, trouble, _| {
                passes += usize::from(trouble.is_some());
                if passes == 3 {
                    desk.retry();
                }
            },
        );
        assert!(folder.is_some());
    });
    assert_eq!(events[..2], ["setup=Checking", "trouble=Driver"]);
    // The steps before these can end before anyone sees them.
    let tested = events.iter().position(|event| event == "setup=Testing");
    assert_eq!(events[tested.unwrap()..], ["setup=Testing", "setup=Ready"]);
}

#[test]
fn a_pause_ends_the_download_and_resume_starts_one_more() {
    let desk = Desk::new();
    let paused = desk.controls.paused;
    let running = Arc::new(AtomicUsize::new(0));
    let active = running.clone();
    let first = AtomicBool::new(true);
    let mut waited = 0;
    let folder = desk.run(
        || Ok(()),
        move |check, progress| {
            assert_eq!(active.fetch_add(1, Ordering::AcqRel), 0);
            let result = if first.swap(false, Ordering::AcqRel) {
                endless(check, progress)
            } else {
                Ok(())
            };
            active.fetch_sub(1, Ordering::AcqRel);
            result
        },
        |_| Ok(()),
        |menu, trouble, fix| {
            assert_eq!(trouble, None);
            match menu.unwrap() {
                Setup::Downloading { .. } => paused.store(true, Ordering::Release),
                Setup::Paused => {
                    let told = "Open BouBou to go on with its setup, which is paused.";
                    assert_eq!(fix, Some(told));
                    waited += 1;
                    if waited == 5 {
                        assert_eq!(running.load(Ordering::Acquire), 0);
                        assert_eq!(desk.counts(), (1, 0));
                        paused.store(false, Ordering::Release);
                    }
                }
                _ => assert_eq!(fix, None),
            }
        },
    );
    assert!(folder.is_some() && waited == 5);
    assert_eq!(desk.counts(), (2, 1));
}

#[test]
fn a_setup_that_starts_paused_does_nothing_and_quit_ends_it() {
    let desk = Desk::new();
    desk.controls.paused.store(true, Ordering::Release);
    let mut passes = 0;
    let folder = desk.run(
        || Ok(()),
        |_, _| Ok(()),
        |_| Ok(()),
        |menu, _, _| {
            assert_eq!(menu, Some(Setup::Paused));
            passes += 1;
            desk.stop.store(passes == 3, Ordering::Release);
        },
    );
    assert_eq!((folder, desk.counts()), (None, (0, 0)));
}

#[test]
fn quit_ends_a_download_and_a_test_soon() {
    for testing in [false, true] {
        let desk = Desk::new();
        let mut asked = None;
        let folder = desk.run(
            || Ok(()),
            move |check, progress| {
                if testing {
                    return Ok(());
                }
                endless(check, progress)
            },
            |work| {
                loop {
                    work.check()?;
                    thread::sleep(Duration::from_millis(1));
                }
            },
            |menu, _, _| {
                let far = if testing {
                    menu == Some(Setup::Testing)
                } else {
                    matches!(menu, Some(Setup::Downloading { .. }))
                };
                if far {
                    asked.get_or_insert_with(Instant::now);
                    desk.stop.store(true, Ordering::Release);
                }
            },
        );
        assert_eq!(folder, None);
        assert!(asked.unwrap().elapsed() < Duration::from_secs(2));
        // A later launch has to try the reply again.
        assert!(!desk.home.join("tested").exists());
    }
}

#[test]
fn each_failure_waits_for_the_person_and_says_why() {
    let desk = Desk::new();
    let failures = Mutex::new(vec!["panic", "damaged", "refused", "full"]);
    let silent = AtomicBool::new(true);
    let mut seen = Vec::new();
    let folder = desk.run(
        || Ok(()),
        move |_, _| {
            let failure = failures.lock().unwrap().pop();
            match failure {
                Some("full") => Err(anyhow::Error::msg(NoSpace(5_000_000))),
                Some("refused") => Err(anyhow!(r"C:\Users\Mara\runner")),
                Some("damaged") => {
                    let absent = Path::new("absent");
                    runner_until(absent, absent, &"0".repeat(64), true, || Ok(())).map(|_| ())
                }
                Some(_) => panic!("expected by this test"),
                None => Ok(()),
            }
        },
        move |_| {
            ensure!(!silent.swap(false, Ordering::AcqRel), "No sound.");
            Ok(())
        },
        |_, trouble, _| {
            if let Some(trouble) = trouble {
                seen.push(trouble);
                desk.retry();
            }
        },
    );
    assert!(folder.is_some());
    assert_eq!(
        seen,
        [
            Trouble::Space(NoSpace(5_000_000)),
            Trouble::Prepare,
            // The app can repair what it downloaded.
            Trouble::Damaged,
            Trouble::Failed,
            Trouble::Reply
        ]
    );
}

#[test]
fn only_a_failed_connection_blames_the_internet() {
    // Answers each try, and then closes the connection.
    let serve = |answer: &'static str| {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}/runner", listener.local_addr().unwrap());
        thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let request = BufReader::new(&stream).lines();
                request.map_while(Result::ok).find(String::is_empty);
                let _ = stream.write_all(answer.as_bytes());
            }
        });
        address
    };
    let cut = serve("HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{");
    let down = serve("HTTP/1.1 503 Down\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    let gone = serve("");
    let desk = Desk::new();
    let file = desk.home.join("file");
    fs::write(&file, "").unwrap();
    for (home, address, expected) in [
        (&desk.home, &gone, Trouble::Download),
        (&desk.home, &cut, Trouble::Download),
        (&desk.home, &down, Trouble::Prepare),
        (&file.join("runner"), &gone, Trouble::Prepare),
    ] {
        let release = Release {
            archive_url: address,
            index_url: address,
            index_size: 100,
            index_sha256: &"0".repeat(64),
        };
        let work = Work {
            cancelled: Arc::default(),
            asked: Arc::new(AtomicBool::new(true)),
            step: Mutex::new(Setup::Checking),
        };
        let error = work
            .prepare(
                home,
                PIN,
                |_| Ok(()),
                |check, progress| install(home, &release, true, check, progress),
                |_| Ok(()),
            )
            .unwrap_err();
        let text = format!("{error:#}");
        assert_eq!(Trouble::from(error), expected, "{text}");
    }
}

#[test]
fn a_download_shows_its_size_in_the_unit_of_its_total() {
    for (done, total, line) in [
        (100_000, 300_000, "Downloading: 0 of 1 MB"),
        (12_900_000, 597_000_000, "Downloading: 12 of 597 MB"),
        (12_000_000, 6_287_000_000, "Downloading: 0.0 of 6.3 GB"),
        (2_389_000_000, 6_287_000_000, "Downloading: 2.4 of 6.3 GB"),
    ] {
        assert_eq!(Setup::Downloading { done, total }.line().unwrap(), line);
    }
}

#[test]
fn a_runner_that_has_replied_is_tried_again_only_after_a_download() {
    let desk = Desk::new();
    let launch = |downloads: bool| {
        let folder = desk.run(
            || Ok(()),
            move |_, progress| {
                if downloads {
                    progress(TOTAL, TOTAL);
                }
                Ok(())
            },
            |_| Ok(()),
            |_, trouble, _| assert_eq!(trouble, None),
        );
        assert!(folder.is_some());
        desk.counts().1
    };
    assert_eq!(
        [true, false, false, true, false].map(launch),
        [1, 1, 1, 2, 2]
    );
    // Another release has another digest.
    fs::write(desk.home.join("tested"), "other").unwrap();
    assert_eq!(launch(false), 3);
}

#[test]
fn a_test_reply_needs_words_and_sound() {
    let event = |kind: &str, delta: &str| -> Value {
        json!({"type": kind, "response_id": "r1", "delta": delta})
    };
    let words = |text| event("response.output_audio_transcript.delta", text);
    let sound = |pcm: &[u8]| event("response.output_audio.delta", &STANDARD.encode(pcm));
    for (said, complete) in [
        (vec![words("Hello."), sound(&[0, 1])], true),
        (vec![words("Hello."), sound(&[0, 0])], false),
        (vec![words("Hello.")], false),
        (vec![words(" "), sound(&[0, 1])], false),
    ] {
        let mut runner = Script::default();
        let response = |status: &str| json!({"id": "r1", "status": status});
        let created = json!({"type": "response.created", "response": response("in_progress")});
        let done = json!({"type": "response.done", "response": response("completed")});
        let events = [vec![created], said, vec![done]].concat();
        runner.events.extend(events.into_iter().map(Ok));
        assert_eq!(reply(&mut runner).is_ok(), complete);
        assert_eq!(runner.sent.len(), 2);
    }
}

#[test]
fn the_window_shows_each_step_until_nothing_is_left_to_prepare() {
    let half = Setup::Downloading {
        done: 3_200_000_000,
        total: 6_400_000_000,
    };
    let keep = "You can keep using your computer.";
    let pause = Some((Action::Pause, "Pause"));
    let resume = Some((Action::Resume, "Resume"));
    let step = |heading, detail: &str, bar, startup, action| Page {
        card: "Example Card · 12 GB".into(),
        heading,
        detail: detail.into(),
        bar,
        startup,
        action,
        ..Page::default()
    };
    let done = |heading, detail| Page {
        done: true,
        ..step(heading, detail, Bar::Hidden, false, None)
    };
    let ready = done(
        "BouBou is ready.",
        "Go back to your app. You can reopen BouBou from the Start menu.",
    );
    let connected = |app: Option<&str>| State::Connected(app.map(Into::into), None, true);
    let long = "x".repeat(64);
    let card = || Some("Example Card · 12 GB".into());
    for (setup, state, page) in [
        (
            Some(Setup::Checking),
            None,
            step("Checking your computer", keep, Bar::Busy, true, pause),
        ),
        (
            Some(Setup::Standby),
            None,
            step(
                "BouBou is installed.",
                "Open an app that uses BouBou. The download starts then.",
                Bar::Hidden,
                true,
                None,
            ),
        ),
        (
            Some(Setup::CheckingFiles),
            None,
            step("Checking files", keep, Bar::Busy, true, pause),
        ),
        (
            Some(half),
            None,
            Page {
                amount: "3.2 of 6.4 GB".into(),
                ..step("Getting ready", keep, Bar::Percent(50), true, pause)
            },
        ),
        (
            Some(Setup::Paused),
            None,
            step(
                "Paused",
                "Your progress is saved.",
                Bar::Hidden,
                true,
                resume,
            ),
        ),
        (
            Some(Setup::Testing),
            None,
            step(
                "Trying a local reply",
                "Sound and microphone are off.",
                Bar::Busy,
                false,
                pause,
            ),
        ),
        (Some(Setup::Ready), None, ready),
        (
            None,
            None,
            done(
                "BouBou is running.",
                "You can reopen it from the Start menu.",
            ),
        ),
        (
            Some(Setup::Ready),
            Some(State::Preparing),
            done("Preparing", "BouBou is loading for your app."),
        ),
        (
            Some(Setup::Ready),
            Some(connected(Some(&long))),
            done("Connected", &long),
        ),
        (
            None,
            Some(connected(None)),
            done("Connected", "An app is using BouBou."),
        ),
    ] {
        assert_eq!(Page::new(None, setup, state.as_ref(), card()), page);
        for (trouble, retry) in [
            (Trouble::Damaged, "Repair"),
            (Trouble::Space(NoSpace(1)), "Try again"),
        ] {
            let page = step(
                "Needs attention",
                &format!("{}\n{}", trouble.cause(), trouble.advice()),
                Bar::Hidden,
                false,
                Some((Action::TryAgain, retry)),
            );
            assert_eq!(
                Page::new(Some(trouble), setup, state.as_ref(), card()),
                page
            );
        }
    }
}

#[test]
fn a_second_click_on_pause_keeps_the_pause() {
    for (action, setup, paused) in [
        (Action::Pause, Some(Setup::Testing), true),
        (Action::Pause, Some(Setup::Paused), true),
        (Action::Pause, Some(Setup::Standby), false),
        (Action::Pause, Some(Setup::Ready), false),
        (Action::Pause, None, false),
        (Action::Resume, Some(Setup::Paused), false),
    ] {
        assert_eq!(action.pauses(setup), paused, "{action:?} {setup:?}");
    }
}

#[test]
fn only_an_unfinished_setup_is_there_to_show() {
    let desk = Desk::new();
    let controls = desk.controls;
    // Another launch prepares nothing.
    assert!(!controls.unfinished());
    controls.begin(&desk.home, PIN);
    assert!(controls.unfinished());
    let run = |seen: &mut Vec<_>, damaged: bool| {
        desk.run(
            || Ok(()),
            move |_, progress| {
                if damaged {
                    // The files are checked once more after the download.
                    for done in [1_000_000, TOTAL] {
                        progress(done, TOTAL);
                        thread::sleep(Duration::from_millis(300));
                    }
                }
                Ok(())
            },
            |_| Ok(()),
            |menu, _, _| seen.push((menu != Some(Setup::Ready), controls.unfinished())),
        );
    };
    let mut seen = Vec::new();
    run(&mut seen, true);
    assert_eq!(seen.pop(), Some((false, false)));
    assert!(!seen.is_empty() && seen.iter().all(|&seen| seen == (true, true)));

    // The next launch only checks it, unless the person paused that or a file is damaged.
    controls.begin(&desk.home, PIN);
    assert!(!controls.unfinished());
    run(&mut seen, false);
    controls.paused.store(true, Ordering::Release);
    controls.begin(&desk.home, PIN);
    assert!(controls.unfinished());
    controls.paused.store(false, Ordering::Release);
    controls.begin(&desk.home, PIN);
    let mut seen = Vec::new();
    run(&mut seen, true);
    seen.dedup();
    assert_eq!(seen, [(true, false), (true, true), (false, false)]);
}
