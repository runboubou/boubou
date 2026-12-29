//! What the desktop learns about a game, and what keeps maintenance away from it.
use super::*;
use boubou_runtime::activity::{Busy, Entry, Phase};
use desktop::DesktopGroup;

fn poll(group: &mut DesktopGroup, activity: &Activity) {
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
    poll(&mut group, activity);
    let host = answer(&folder, "L", "setup");
    fs::write(input, frame("L", 2, &host, 0, 0, state, &[])).unwrap();
    (group, folder)
}

/// Waits for `load` to reach `status`, and returns the host that answered.
fn answer(folder: &Folder, load: &str, status: &str) -> String {
    let deadline = Instant::now() + WAIT;
    loop {
        if let Ok(bytes) = fs::read(folder.0.join("to_game.json")) {
            let mail: Value = serde_json::from_slice(&bytes).unwrap();
            if mail["load"] == load && mail["state"]["status"] == status {
                return mail["host"].as_str().unwrap().to_owned();
            }
        }
        assert!(Instant::now() < deadline, "{load} never reached {status}");
        std::thread::yield_now();
    }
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
    poll(&mut group, &activity);
    assert!(group.active().is_none());
    assert!(activity.snapshot().entries.is_empty());

    drop(maintenance);
    poll(&mut group, &activity);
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
    let (mut group, folder) = confirmed(&json!({"paused":false}), &activity);
    poll(&mut group, &activity);
    let host = group.active().unwrap().reserved().unwrap().to_owned();
    let paused = frame("L", 3, &host, 0, 0, &json!({"paused":true}), &[]);
    fs::write(folder.0.join("to_boubou.txt"), paused).unwrap();
    group
        .poll(&activity, Waiting::Loading, true, Game::wait)
        .unwrap();
    assert!(!group.active().unwrap().eligible());
    assert!(matches!(activity.maintenance(), Err(Busy::Game)));

    group.active().unwrap().halt(Waiting::Failed);
    poll(&mut group, &activity);
    assert!(activity.snapshot().entries.is_empty());
    let api = activity.admit(Source::Http, None).unwrap();
    assert!(matches!(activity.maintenance(), Err(Busy::Other)));
    drop(api);
    assert!(activity.maintenance().is_ok());
    group.retry();

    poll(&mut group, &activity);
    assert!(matches!(activity.maintenance(), Err(Busy::Game)));
}

#[test]
fn a_refused_download_stays_refused_until_a_retry_or_a_fresh_binding() {
    let activity = Activity::default();
    let (mut group, folder) = confirmed(&json!({"paused":false}), &activity);
    let input = folder.0.join("to_boubou.txt");
    poll(&mut group, &activity);
    let game = group.active().unwrap();
    let host = game.reserved().unwrap().to_owned();
    game.halt(Waiting::MissingFiles);
    // The game then publishes nothing for three seconds.
    game.binding.as_mut().unwrap().heard -= Duration::from_secs(3);
    poll(&mut group, &activity);
    answer(&folder, "L", "missing_files");
    for (publication, paused) in [(3, false), (4, true), (5, false)] {
        let state = json!({"paused":paused});
        let line = frame("L", publication, &host, 0, 0, &state, &[]);
        fs::write(&input, line).unwrap();
        poll(&mut group, &activity);
        assert!(group.active().is_none() && group.halted());
        assert!(activity.snapshot().entries.is_empty());
        assert!(activity.maintenance().is_ok());
    }

    group.retry();
    poll(&mut group, &activity);
    assert_eq!(
        group.active().unwrap().reserved(),
        Some(host.as_str()),
        "a retry keeps the same binding"
    );
    answer(&folder, "L", "loading");

    group.active().unwrap().halt(Waiting::MissingFiles);
    poll(&mut group, &activity);
    fs::write(&input, hello("M", "reader")).unwrap();
    poll(&mut group, &activity);
    assert!(!group.halted());
    let host = answer(&folder, "M", "setup");
    let state = json!({"paused":false});
    fs::write(&input, frame("M", 2, &host, 0, 0, &state, &[])).unwrap();
    poll(&mut group, &activity);
    assert_eq!(
        group.active().unwrap().reserved(),
        Some(host.as_str()),
        "a fresh load may ask again"
    );
}

#[test]
fn a_refused_download_lets_the_next_game_in() {
    let activity = Activity::default();
    let folders = [Folder::new(), Folder::new()];
    for folder in &folders {
        fs::write(folder.0.join("to_boubou.txt"), hello("L", "reader")).unwrap();
    }
    let paths: Vec<_> = folders.iter().map(|folder| folder.0.clone()).collect();
    let mut group = DesktopGroup::new(paths, |_| true);
    poll(&mut group, &activity);
    let hosts = folders.each_ref().map(|folder| {
        let host = answer(folder, "L", "setup");
        let state = json!({"paused":false});
        let line = frame("L", 2, &host, 0, 0, &state, &[]);
        fs::write(folder.0.join("to_boubou.txt"), line).unwrap();
        host
    });
    poll(&mut group, &activity);
    let refused = group.active().unwrap();
    assert_eq!(refused.reserved(), Some(hosts[0].as_str()));
    refused.halt(Waiting::MissingFiles);
    // The first poll closes the refused selection. The second fills its place.
    poll(&mut group, &activity);
    assert!(group.active().is_none());
    poll(&mut group, &activity);
    assert_eq!(group.active().unwrap().reserved(), Some(hosts[1].as_str()));
    answer(&folders[0], "L", "missing_files");
    assert_eq!(only(&activity).source, Source::Game);
}

#[test]
fn a_connected_game_is_active_only_while_it_records_plays_or_awaits_a_result() {
    let activity = Activity::default();
    let mut c = Client::open(json!({"stt":STT,"tts":TTS}));
    let active = |game: &mut Game| {
        game.track(&activity);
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
