//! What the desktop learns about a game, and what keeps maintenance away from it.
use super::*;
use boubou_runtime::activity::{Busy, Entry, Phase};
use desktop::DesktopGroup;

fn poll(group: &mut DesktopGroup, activity: Option<&Activity>) {
    group
        .poll(activity, Waiting::Loading, false, Game::wait)
        .unwrap();
}

/// A game that has answered its challenge, and the group that has yet to read the answer.
fn confirmed(state: &Value, activity: &Activity) -> (DesktopGroup, Folder) {
    let folder = Folder::new();
    let input = folder.0.join("to_boubou.txt");
    fs::write(&input, hello("L", "reader")).unwrap();
    let mut group = DesktopGroup::new(vec![folder.0.clone()], |_| true);
    poll(&mut group, Some(activity));
    let deadline = Instant::now() + WAIT;
    let challenge = loop {
        if let Ok(bytes) = fs::read(folder.0.join("to_game.json")) {
            break serde_json::from_slice::<Value>(&bytes).unwrap();
        }
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    };
    let host = challenge["host"].as_str().unwrap();
    fs::write(input, frame("L", 2, host, 0, 0, state, &[])).unwrap();
    (group, folder)
}

fn only(activity: &Activity) -> Entry {
    let mut entries = activity.snapshot().entries;
    assert_eq!(entries.len(), 1);
    entries.pop().unwrap()
}

#[test]
fn a_new_reservation_and_maintenance_exclude_each_other() {
    let activity = Activity::default();
    let (mut group, _folder) = confirmed(&json!({"paused":false}), &activity);
    // An unanswered challenge holds nothing.
    let maintenance = activity.maintenance().ok().unwrap();
    poll(&mut group, Some(&activity));
    assert!(group.active().is_none());
    assert!(activity.snapshot().entries.is_empty());

    drop(maintenance);
    poll(&mut group, Some(&activity));
    let operation = group.active().unwrap().operation().unwrap();
    let entry = only(&activity);
    assert_eq!(entry.source, Source::Game);
    assert_eq!(entry.name.as_deref(), Some("reader"));
    assert_eq!(entry.phase, Phase::Waiting);
    assert!(!entry.connected && !entry.active);
    assert!(matches!(activity.maintenance(), Err(Busy::Game)));

    // The row goes with its binding. A worker still stopping keeps protection.
    group.active().unwrap().reset();
    assert!(activity.snapshot().entries.is_empty());
    assert!(activity.maintenance().is_err());
    drop(operation);
    assert!(activity.maintenance().is_ok());
}

#[test]
fn a_paused_game_is_protected_until_a_terminal_failure_and_again_on_retry() {
    let activity = Activity::default();
    let (mut group, _folder) = confirmed(&json!({"paused":true}), &activity);
    poll(&mut group, Some(&activity));
    assert!(group.active().is_none());
    assert!(matches!(activity.maintenance(), Err(Busy::Game)));

    poll(&mut group, None);
    assert!(activity.snapshot().entries.is_empty());
    let api = activity.admit(Source::Http, None).unwrap();
    assert!(matches!(activity.maintenance(), Err(Busy::Other)));
    drop(api);
    assert!(activity.maintenance().is_ok());

    poll(&mut group, Some(&activity));
    assert!(matches!(activity.maintenance(), Err(Busy::Game)));
}

#[test]
fn a_connected_game_is_active_only_while_it_records_plays_or_awaits_a_result() {
    let activity = Activity::default();
    let mut c = Client::open(json!({"stt":STT,"tts":TTS}));
    let active = |game: &mut Game| {
        game.track(Some(&activity));
        let entry = only(&activity);
        assert!(entry.connected);
        entry.active
    };
    assert!(!active(&mut c.game));

    // A blocked control reply is not activity. A blocked transcript is.
    let target = c.game.folder.join("to_game.json");
    fs::remove_file(&target).unwrap();
    fs::create_dir(&target).unwrap();
    c.write(&[json!({"seq":1,"type":"unknown"})]);
    c.game.tick_with(&mut c.player, false).unwrap();
    assert!(!active(&mut c.game));
    c.game.binding.as_mut().unwrap().deliver(
        1,
        json!({"type":"transcript","text":"Hello"}),
        Instant::now(),
    );
    c.game.tick_with(&mut c.player, false).unwrap();
    assert!(active(&mut c.game));
    fs::remove_dir(&target).unwrap();
    let mail = read(&c.game);
    assert!(!active(&mut c.game));

    let after = &mail["state"]["position"];
    c.send(json!({"seq":2,"type":"reply","response":{"after":after,"say":"Hello."}}));
    c.synthesize("Hello.", 24_000);
    assert!(active(&mut c.game));
    c.player.reports.push(c.player.items.pop_front().unwrap());
    c.step();
    assert!(!active(&mut c.game));

    c.arm();
    c.hold(3, 20);
    assert!(!active(&mut c.game));
    c.game.show_mic(Some(true));
    assert!(active(&mut c.game));
}
