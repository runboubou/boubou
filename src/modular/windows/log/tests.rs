use super::*;
use crate::windows::{exit, verify::NoSpace};
use anyhow::anyhow;
use std::{cell::RefCell, process::Command};

thread_local! {
    /// The log of this thread, while `logged` runs.
    pub(super) static HERE: RefCell<Option<Log>> = const { RefCell::new(None) };
}

/// A folder for one test, removed when it ends.
struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Self {
        let name = format!("boubou-log-{name}-{}", std::process::id());
        let folder = std::env::temp_dir().join(name);
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir(&folder).unwrap();
        Self(folder)
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Runs this with a real log for what this thread notes, and returns the events in its newest part.
/// `name` is that of a folder which no other test uses.
pub(in crate::windows) fn logged(name: &str, run: impl FnOnce()) -> Vec<String> {
    logged_in(&Folder::new(name), run)
}

fn logged_in(folder: &Folder, run: impl FnOnce()) -> Vec<String> {
    HERE.set(Log::open(&folder.0));
    run();
    HERE.take().unwrap().flush();
    events(&read(&folder.0))
}

fn read(folder: &Path) -> String {
    fs::read_to_string(folder.join(PARTS[0])).unwrap_or_default()
}

/// The lines without their times.
fn events(text: &str) -> Vec<String> {
    text.lines()
        .map(|line| {
            let (time, event) = line.split_once(' ').unwrap();
            assert!(time.parse::<f64>().unwrap() > 1.7e9, "{line}");
            event.into()
        })
        .collect()
}

#[test]
fn a_full_log_replaces_its_oldest_part() {
    let folder = Folder::new("parts");
    let line = |number: usize| format!("{number:0999}\n");
    let count = 5 * PART_SIZE as usize / 1_000;
    for number in 0..count {
        write(&folder.0, &line(number)).unwrap();
    }
    let mut kept = String::new();
    for part in PARTS.iter().rev() {
        let part = fs::read_to_string(folder.0.join(part)).unwrap();
        assert!(part.len() as u64 <= PART_SIZE && part.len() > 1_000);
        kept += &part;
    }
    assert_eq!(fs::read_dir(&folder.0).unwrap().count(), PARTS.len());
    // The newest lines, without a hole.
    let first = count - kept.len() / 1_000;
    assert!(first > 0);
    assert_eq!(kept, (first..count).map(line).collect::<String>());
}

#[test]
fn a_log_that_cannot_be_written_changes_nothing_else_and_goes_on_later() {
    let folder = Folder::new("refused");
    let path = folder.0.join(PARTS[0]);
    fs::create_dir(&path).unwrap();
    let events = logged_in(&folder, || {
        note(Event::Started);
        HERE.with_borrow(|log| log.as_ref().unwrap().flush());
        fs::remove_dir(&path).unwrap();
        note(Event::Quit);
    });
    assert_eq!(events, ["quit"]);

    // An old part that cannot be replaced does not let the log grow.
    fs::write(&path, vec![b'x'; PART_SIZE as usize]).unwrap();
    fs::write(folder.0.join(PARTS[1]), "").unwrap();
    fs::create_dir_all(folder.0.join(PARTS[2]).join("held")).unwrap();
    assert!(write(&folder.0, "line\n").is_err());
    assert_eq!(fs::metadata(&path).unwrap().len(), PART_SIZE);
}

#[cfg(target_os = "linux")]
#[test]
fn a_full_disk_loses_only_the_line() {
    let folder = Folder::new("full");
    std::os::unix::fs::symlink("/dev/full", folder.0.join(PARTS[0])).unwrap();
    let error = write(&folder.0, "line\n").unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::StorageFull);
}

#[cfg(target_os = "linux")]
#[test]
fn a_disk_that_does_not_answer_holds_nobody_up() {
    let folder = Folder::new("silent");
    // Nobody reads this pipe, so opening it never returns.
    let made = Command::new("mkfifo").arg(folder.0.join(PARTS[0])).status();
    assert!(made.unwrap().success());
    let log = Log::open(&folder.0).unwrap();
    let begun = Instant::now();
    for _ in 0..10 * QUEUED {
        log.note(Event::Started);
    }
    assert!(begun.elapsed() < FLUSH);
    log.flush();
    assert!(begun.elapsed() < 2 * FLUSH);
}

/// Starts the test of this name again, in a process of its own with its log in `folder`.
fn apart(name: &str, folder: &Path) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    // Without the name of the crate.
    let (_, module) = module_path!().split_once("::").unwrap();
    command.args(["--exact", &format!("{module}::{name}"), "--nocapture"]);
    command.env("BOUBOU_TEST_LOG", folder);
    command
}

#[test]
fn a_panic_and_a_quit_are_written_before_the_process_ends() {
    const MARK: &str = "marked words of a panic";
    if let Some(folder) = std::env::var_os("BOUBOU_TEST_LOG") {
        // `open` keeps this hook and calls it last. So what is in the file was there before.
        panic::set_hook(Box::new(|_| {
            if thread::current().name().is_none() {
                std::process::abort();
            }
        }));
        let open = open(Path::new(&folder));
        if std::env::var_os("BOUBOU_TEST_PANIC").is_none() {
            drop(open);
            std::process::exit(0);
        }
        for name in [Some("game link"), Some(MARK), None] {
            let mut thread = thread::Builder::new();
            if let Some(name) = name {
                thread = thread.name(name.into());
            }
            let panicked = thread.spawn(|| panic!("{MARK}")).unwrap();
            assert!(panicked.join().is_err());
        }
        unreachable!("the last panic ends the process");
    }
    let folder = Folder::new("ends");
    let run = |panics: bool| {
        let name = "a_panic_and_a_quit_are_written_before_the_process_ends";
        let mut command = apart(name, &folder.0);
        if panics {
            command.env("BOUBOU_TEST_PANIC", "1");
        }
        assert_eq!(command.output().unwrap().status.success(), !panics);
    };
    run(false);
    run(true);
    run(false);
    let text = read(&folder.0);
    assert!(!text.contains(MARK), "{text}");
    let started = concat!("started version=", env!("CARGO_PKG_VERSION"));
    let events = events(&text);
    assert_eq!(events[..3], [started, "quit", started]);
    assert_eq!(events[6..], [started, "quit"]);
    for (panic, thread) in events[3..6].iter().zip([" thread=\"game link\"", "", ""]) {
        let place = panic.strip_prefix("panic=").unwrap();
        let place = place.strip_suffix(thread).unwrap();
        let (file, line) = place.split_once(':').unwrap();
        assert!(file.ends_with("modular/windows/log/tests.rs"), "{panic}");
        assert!(line.parse::<u32>().is_ok(), "{panic}");
    }
}

#[test]
fn a_panic_in_another_package_names_no_place() {
    // Through a pointer, this returns its own place in the standard library.
    let place: fn() -> &'static Location<'static> = Location::caller;
    let events = logged("elsewhere", || note(Event::Panic(place())));
    assert_eq!(events, ["panic=elsewhere"], "{}", place());
}

#[test]
fn every_other_event_is_a_line_of_fixed_words_and_numbers() {
    let events = logged("words", || {
        for event in [
            Event::Setup(Setup::Downloading { done: 1, total: 2 }),
            Event::Trouble(Trouble::Space(NoSpace(3))),
            Event::VoiceOff(VoiceOff::Denied),
            Event::ActionsOff(ActionsOff::NoSpace(NoSpace(4))),
        ] {
            note(event);
        }
    });
    assert_eq!(
        events,
        [
            "setup=Downloading { done: 1, total: 2 }",
            "trouble=Space(NoSpace(3))",
            "voice_off=Denied",
            "actions_off=NoSpace(NoSpace(4))",
        ]
    );
}

#[test]
fn a_runner_that_ends_leaves_its_status_and_the_trouble() {
    let events = logged("runner", || {
        for (status, error) in [
            (Some(71), exit::unexpected(71)),
            (Some(1), exit::unclean(1)),
            (None, anyhow!(r"C:\Users\Marked\runner timed out")),
        ] {
            note(Event::Loading(version("0123456789abcdef0123456789abcdef")));
            note(Event::Ended(status));
            note(Event::Trouble(error.into()));
        }
        note(Event::Loading(version("marked secret of a person")));
        note(Event::Loading(version("short")));
    });
    let loading = "runner=Loading profile=T1 version=0123456789abcdef";
    assert_eq!(
        events,
        [
            loading,
            "runner=Ended status=71",
            "trouble=Model",
            loading,
            "runner=Ended status=1",
            "trouble=Failed",
            loading,
            "runner=Killed",
            "trouble=Failed",
            "runner=Loading profile=T1",
            "runner=Loading profile=T1",
        ]
    );
}
