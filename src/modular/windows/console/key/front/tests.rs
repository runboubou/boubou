use super::*;
use std::time::Duration;

const GAME: &str = "projectzomboid";
const PROGRAM: &str =
    r"C:\Program Files (x86)\Steam\steamapps\common\ProjectZomboid\ProjectZomboid64.exe";
const SECOND: Duration = Duration::from_secs(1);

/// A grant for `game` that lasts one second from the time returned.
fn granted(game: &str) -> (Grant, Instant) {
    let (grant, now) = (Grant::default(), Instant::now());
    grant.set(Some((game, now + SECOND)));
    (grant, now)
}

#[test]
fn only_the_games_own_program_counts() {
    let (grant, now) = granted(GAME);
    for path in [PROGRAM, r"D:\Games\PZ\projectzomboid64.EXE"] {
        assert!(grant.allows(now, || Some(path)), "{path}");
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
        assert!(!grant.allows(now, || Some(path)), "{path}");
    }
    // Windows could not read the program in front.
    assert!(!grant.allows(now, || None));
}

#[test]
fn a_game_without_a_known_program_gets_no_held_speech() {
    let (grant, now) = granted(GAME);
    assert!(known(GAME) && grant.allows(now, || Some(PROGRAM)));
    for game in ["example", "", "ProjectZomboid", "projectzomboid2"] {
        // It also ends what the game before it had.
        grant.set(Some((GAME, now + SECOND)));
        grant.set(Some((game, now + SECOND)));
        assert!(!known(game), "{game}");
        assert!(!grant.allows(now, || Some(PROGRAM)), "{game}");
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
    let allows = |at| grant.allows(at, || Some(PROGRAM));
    assert!(allows(now) && allows(until - Duration::from_millis(1)));
    assert!(!allows(until) && !allows(until + SECOND));
    grant.set(Some((GAME, until + SECOND)));
    assert!(allows(until) && !allows(until + SECOND));
}

#[test]
fn a_withdrawn_grant_is_not_extended() {
    let (grant, now) = granted(GAME);
    let until = now + SECOND;
    let allows = |at| grant.allows(at, || Some(PROGRAM));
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
        assert!(!grant.allows(now + SECOND, || Some(PROGRAM)));
    }
    let (grant, now) = granted(GAME);
    assert!(grant.extend_if_live(Duration::ZERO, || now));
    assert!(grant.allows(now + SECOND - Duration::from_millis(1), || Some(PROGRAM)));
    assert!(grant.extend_if_live(SECOND, || now + Duration::from_millis(500)));
    assert!(grant.allows(now + SECOND, || Some(PROGRAM)));
    assert!(!grant.allows(now + SECOND + Duration::from_millis(500), || Some(PROGRAM)));
}

#[test]
fn held_speech_stops_at_once_when_withdrawn() {
    let (grant, now) = granted(GAME);
    assert!(grant.allows(now, || Some(PROGRAM)));
    grant.set(None);
    assert!(!grant.allows(now, || Some(PROGRAM)));
}

#[test]
fn the_program_in_front_is_read_only_while_a_grant_lasts() {
    let front = || -> Option<&'static str> { panic!("read the program in front") };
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
    let front = |at, path| grant.allows(at, || Some(path));
    grant.look(Some((GAME, now + SECOND)));
    assert!(!front(now, r"C:\Program Files\Java\bin\java.exe") && !grant.seen());
    // The look is over.
    assert!(!front(now + SECOND, PROGRAM) && !grant.seen());
    assert!(!front(now, PROGRAM) && grant.seen());
    // Once found, the program in front is not read for that any more.
    assert!(!grant.allows(now, || panic!("read the program in front")));
    grant.forget();
    assert!(!grant.seen());
    grant.look(Some(("example", now + SECOND)));
    assert!(!front(now, PROGRAM) && !grant.seen());
}
