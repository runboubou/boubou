use super::approved::tests::Folder;
use super::*;
use std::time::Duration;

const GAME: App = App::Named("projectzomboid");
const PROGRAM: &str =
    r"C:\Program Files (x86)\Steam\steamapps\common\ProjectZomboid\ProjectZomboid64.exe";
const SECOND: Duration = Duration::from_secs(1);
const RIGHT_CTRL: Button = Button::Key(157);

impl Grant {
    /// Whether any key counts at `now`.
    pub(in crate::windows) fn allows<'a>(
        &self,
        now: Instant,
        front: impl FnOnce() -> Option<&'a Image>,
    ) -> bool {
        self.button(now, front).is_some()
    }
}

/// The program in front, for the rest of the test run.
fn front(path: impl Into<PathBuf>) -> Option<&'static Image> {
    Some(Box::leak(Box::new(Image::new(path))))
}

/// A grant for `app` that lasts one second from the time returned.
fn granted(app: App) -> (Grant, Instant) {
    let (grant, now) = (Grant::default(), Instant::now());
    grant.set(Some((app, RIGHT_CTRL, now + SECOND)));
    (grant, now)
}

#[test]
fn only_the_games_own_program_counts() {
    let (grant, now) = granted(GAME);
    for path in [PROGRAM, r"D:\Games\PZ\projectzomboid64.EXE"] {
        assert!(grant.allows(now, || front(path)), "{path}");
    }
    for path in [
        "",
        r"C:\Windows\explorer.exe",
        r"C:\Program Files\Java\bin\java.exe",
        r"C:\Games\PZ\ProjectZomboid32.exe",
        r"C:\Games\PZ\NotProjectZomboid64.exe",
        r"C:\Games\PZ\ProjectZomboid64.exe.bak",
        r"C:\Games\ProjectZomboid64.exe\other.exe",
    ] {
        assert!(!grant.allows(now, || front(path)), "{path}");
    }
    // Windows could not read the program in front.
    assert!(!grant.allows(now, || None));
}

#[test]
fn a_game_without_a_known_program_gets_no_held_speech() {
    let (grant, now) = granted(GAME);
    assert!(grant.knows(GAME) && grant.allows(now, || front(PROGRAM)));
    for game in ["example", "", "ProjectZomboid", "projectzomboid2"] {
        // It also ends what the game before it had.
        grant.set(Some((GAME, RIGHT_CTRL, now + SECOND)));
        grant.set(Some((App::Named(game), RIGHT_CTRL, now + SECOND)));
        assert!(!grant.knows(App::Named(game)), "{game}");
        assert!(!grant.allows(now, || front(PROGRAM)), "{game}");
    }
}

#[test]
fn every_known_game_has_a_short_plain_name() {
    assert_eq!(name("projectzomboid"), Some("Project Zomboid"));
    for known in &*KNOWN {
        let name = name(&known.id).unwrap();
        assert!(name == known.name && !name.is_empty() && name.len() <= 60);
        assert!(!known.programs.is_empty(), "{name}");
        // A menu starts a column at a tab and underlines the letter after an `&`.
        assert!(!name.contains(['\t', '\n', '&']), "{name}");
    }
}

#[test]
fn held_speech_lapses_at_its_deadline_unless_a_newer_one_replaces_it() {
    let (grant, now) = granted(GAME);
    let until = now + SECOND;
    let allows = |at| grant.allows(at, || front(PROGRAM));
    assert!(allows(now) && allows(until - Duration::from_millis(1)));
    assert!(!allows(until) && !allows(until + SECOND));
    grant.set(Some((GAME, RIGHT_CTRL, until + SECOND)));
    assert!(allows(until) && !allows(until + SECOND));
}

#[test]
fn the_key_is_the_one_that_the_app_named_last() {
    let (grant, now) = granted(GAME);
    let button = || grant.button(now, || front(PROGRAM));
    assert_eq!(button(), Some(RIGHT_CTRL));
    grant.set(Some((GAME, Button::Mouse(4), now + SECOND)));
    assert_eq!(button(), Some(Button::Mouse(4)));
}

#[test]
fn a_withdrawn_grant_is_not_extended() {
    let (grant, now) = granted(GAME);
    let until = now + SECOND;
    let allows = |at| grant.allows(at, || front(PROGRAM));
    assert!(grant.extend_if_live(SECOND + SECOND, || now));
    assert!(allows(until) && !allows(until + SECOND));
    grant.set(None);
    assert!(!grant.extend_if_live(SECOND, || now));
    assert!(!allows(now));
}

#[test]
fn extension_requires_a_live_grant_and_never_shortens_it() {
    for elapsed in [SECOND, SECOND + Duration::from_millis(1)] {
        let (grant, now) = granted(GAME);
        assert!(!grant.extend_if_live(SECOND, || now + elapsed));
        assert!(!grant.allows(now + SECOND, || front(PROGRAM)));
    }
    let (grant, now) = granted(GAME);
    assert!(grant.extend_if_live(Duration::ZERO, || now));
    assert!(grant.allows(now + SECOND - Duration::from_millis(1), || front(PROGRAM)));
    assert!(grant.extend_if_live(SECOND, || now + Duration::from_millis(500)));
    assert!(grant.allows(now + SECOND, || front(PROGRAM)));
    assert!(!grant.allows(now + SECOND + Duration::from_millis(500), || front(PROGRAM)));
}

#[test]
fn held_speech_stops_at_once_when_withdrawn() {
    let (grant, now) = granted(GAME);
    assert!(grant.allows(now, || front(PROGRAM)));
    grant.set(None);
    assert!(!grant.allows(now, || front(PROGRAM)));
}

#[test]
fn the_program_in_front_is_read_only_while_a_grant_lasts() {
    let front = || -> Option<&'static Image> { panic!("read the program in front") };
    let now = Instant::now();
    assert!(!Grant::default().allows(now, front));
    let (grant, now) = granted(GAME);
    assert!(!grant.allows(now + SECOND, front));
    grant.set(None);
    assert!(!grant.allows(now, front));
}

#[test]
fn a_look_finds_the_games_program_and_allows_nothing() {
    let (grant, now) = (Grant::default(), Instant::now());
    let look = |at, path| grant.allows(at, || front(path));
    grant.look(Some((GAME, now + SECOND)));
    assert!(!look(now, r"C:\Program Files\Java\bin\java.exe") && !grant.seen());
    // The look is over.
    assert!(!look(now + SECOND, PROGRAM) && !grant.seen());
    assert!(!look(now, PROGRAM) && grant.seen());
    // Once found, the program in front is not read for that any more.
    assert!(!grant.allows(now, || panic!("read the program in front")));
    grant.forget();
    assert!(!grant.seen());
    grant.look(Some((App::Named("example"), now + SECOND)));
    assert!(!look(now, PROGRAM) && !grant.seen());
}

const READER: App = App::Shared("com.example.reader");

fn stored<const N: usize>(programs: [(String, PathBuf); N]) -> Grant {
    Grant::new(Approvals::new(Approved::new(), programs.into()).into())
}

/// A folder with a program that is approved for `READER`, and a grant for that.
fn approved() -> (Folder, PathBuf, Grant) {
    let folder = Folder::new();
    let program = folder.add("Reader/Reader.exe");
    let real = program.canonicalize().unwrap();
    let grant = stored([("com.example.reader".into(), real)]);
    (folder, program, grant)
}

#[test]
fn only_the_approved_program_counts_for_an_app_in_the_shared_folder() {
    let (folder, program, grant) = approved();
    let now = Instant::now();
    let counts = |app, path: &Path| {
        grant.set(Some((app, RIGHT_CTRL, now + SECOND)));
        grant.allows(now, || front(path))
    };
    assert!(grant.knows(READER) && counts(READER, &program));
    assert!(counts(
        READER,
        &folder.0.join("Reader/../Reader/Reader.exe")
    ));
    for other in [
        // The same name in another folder.
        folder.add("Copy/Reader.exe"),
        folder.add("Reader/Other.exe"),
        folder.0.join("Reader/Absent.exe"),
        PROGRAM.into(),
    ] {
        assert!(!counts(READER, &other), "{other:?}");
    }
    // Windows could not read the program in front.
    assert!(!grant.allows(now, || None));
    // Another app, one that only says it is this one, and one that took the ID of a known game.
    for app in [
        App::Shared("com.example.writer"),
        App::Named("com.example.reader"),
        App::Shared("projectzomboid"),
    ] {
        assert!(!grant.knows(app), "{app:?}");
        for path in [&*program, Path::new(PROGRAM)] {
            assert!(!counts(app, path), "{app:?} {path:?}");
        }
    }
    // The approval takes nothing from the known game.
    assert!(counts(GAME, Path::new(PROGRAM)) && !counts(GAME, &program));
}

#[test]
fn the_real_path_of_a_program_is_looked_up_once() {
    let (_folder, program, grant) = approved();
    let now = Instant::now();
    let (seen, late) = (front(&program), front(&program));
    grant.set(Some((READER, RIGHT_CTRL, now + SECOND)));
    assert!(grant.allows(now, || seen));
    std::fs::remove_file(&program).unwrap();
    assert!(grant.allows(now, || seen) && !grant.allows(now, || late));
    std::fs::write(&program, "").unwrap();
    assert!(!grant.allows(now, || late), "a failure stays too");
}

#[test]
fn the_case_of_an_approved_path_does_not_matter() {
    let folder = Folder::new();
    let program = folder.add("Reader.exe").canonicalize().unwrap();
    let renamed = program.with_file_name("READER.EXE");
    let grant = stored([("com.example.reader".into(), renamed)]);
    let now = Instant::now();
    grant.set(Some((READER, RIGHT_CTRL, now + SECOND)));
    assert!(grant.allows(now, || front(program)));
}

#[test]
fn a_program_read_for_the_last_app_says_nothing_about_the_next() {
    let (folder, program, _) = approved();
    let real = program.canonicalize().unwrap();
    let next = folder.add("Writer.exe").canonicalize().unwrap();
    let grant = stored([
        ("com.example.reader".into(), real),
        ("com.example.writer".into(), next),
    ]);
    let now = Instant::now();
    let until = |app| Some((app, now + SECOND));
    let talk = |app| Some((app, RIGHT_CTRL, now + SECOND));
    grant.look(until(READER));
    grant.set(talk(READER));
    // The console goes on while the key thread reads the program in front.
    let gone = || {
        grant.forget();
        grant.look(until(App::Shared("com.example.writer")));
        grant.set(talk(App::Shared("com.example.writer")));
        front(&program)
    };
    assert!(!grant.allows(now, gone) && !grant.seen());
    grant.look(until(READER));
    grant.set(talk(READER));
    assert!(grant.allows(now, || front(&program)) && grant.seen());
    let withdrawn = || {
        grant.set(None);
        front(&program)
    };
    assert!(!grant.allows(now, withdrawn));
}

/// The console sets nothing in between, as while a microphone opens.
#[test]
fn a_withdrawn_approval_stops_the_key_at_once() {
    let (folder, program, grant) = approved();
    let now = Instant::now();
    let until = Some((READER, now + SECOND));
    let talk = Some((READER, RIGHT_CTRL, now + SECOND));
    grant.set(talk);
    grant.look(until);
    let allows = || grant.allows(now, || front(&program));
    assert!(allows() && grant.seen() && grant.extend_if_live(SECOND, || now));
    grant.approvals.withdraw("com.example.reader");
    assert!(!grant.knows(READER) && !allows() && !grant.extend_if_live(SECOND, || now));

    // The same program approved again is a new approval, which only the console can use.
    let windows = folder.0.join("Windows");
    std::fs::create_dir(&windows).unwrap();
    let again = grant
        .approvals
        .approve("com.example.reader", &program, &windows);
    assert!(again.is_ok() && !allows());
    grant.set(talk);
    grant.look(until);
    assert!(!grant.seen() && allows() && grant.seen());

    // It goes while the key thread reads the program in front.
    let gone = || {
        grant.approvals.withdraw("com.example.reader");
        front(&program)
    };
    assert!(!grant.allows(now, gone));
}
