//! What the desktop learns about a game, and what keeps maintenance away from it.
use super::*;
use boubou_runtime::{
    AfterVerification,
    activity::{Busy, Entry, Phase},
};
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
    group.retry(group.retries()[0].0);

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
        assert!(group.active().is_none() && group.failure() == Some(Waiting::MissingFiles));
        assert!(activity.snapshot().entries.is_empty());
        assert!(activity.maintenance().is_ok());
    }

    group.retry(group.retries()[0].0);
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
    assert!(group.failure().is_none());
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
    group.active().unwrap().halt(Waiting::DiskSpace(None));
    poll(&mut group, &activity);
    let retries = group.retries();
    assert_eq!(retries.len(), 2);
    let second = retries[1].0;
    assert!(group.failure() == Some(Waiting::DiskSpace(None)));
    group.retry(second);
    assert!(group.failure() == Some(Waiting::MissingFiles));
    poll(&mut group, &activity);
    let game = group.active().unwrap();
    assert_eq!(game.reserved(), Some(hosts[1].as_str()));
    game.halt(Waiting::Failed);
    poll(&mut group, &activity);
    group.retry(second);
    assert!(group.failure() == Some(Waiting::Failed));
    assert_eq!(
        group.retries().len(),
        2,
        "a second failure gets a new token"
    );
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

#[test]
fn paused_setup_needs_a_fresh_idle_echo_and_cannot_take_the_session() {
    let activity = Activity::default();
    let [setup, play] = [Folder::new(), Folder::new()];
    let original = hello("S", "reader")
        .replace("\"game\":", "\"prepare_only\":true,\"game\":")
        .replace("\"paused\":false", "\"paused\":true");
    let input = setup.0.join("to_boubou.txt");
    fs::write(&input, original).unwrap();
    fs::write(play.0.join("to_boubou.txt"), hello("P", "reader")).unwrap();
    let mut group = DesktopGroup::new(vec![setup.0.clone(), play.0.clone()], |_| true);
    poll(&mut group, &activity);
    let host = answer(&setup, "S", "setup");
    let other = answer(&play, "P", "setup");
    let paused = json!({"paused":true});
    let send = |n, state: &Value, records: &[Value]| {
        fs::write(&input, frame("S", n, &host, 0, 0, state, records)).unwrap();
    };
    send(2, &json!({"paused":true,"key":{"key":20}}), &[]);
    poll(&mut group, &activity);
    assert!(group.prepare(false).is_none());
    send(
        3,
        &paused,
        &[json!({"seq":1,"type":"record","user_text":"late"})],
    );
    poll(&mut group, &activity);
    assert!(activity.snapshot().entries.is_empty());
    send(4, &paused, &[]);
    poll(&mut group, &activity);
    assert!(group.active().is_none());
    let (pending, _, operation) = group.prepare(false).unwrap();
    assert_eq!(pending, host);
    operation.set_phase(Phase::Consent(67));
    poll(&mut group, &activity);
    answer(&setup, "S", "awaiting_approval");
    fs::write(
        play.0.join("to_boubou.txt"),
        frame("P", 2, &other, 0, 0, &json!({"paused":false}), &[]),
    )
    .unwrap();
    poll(&mut group, &activity);
    assert_eq!(group.active().unwrap().reserved(), Some(other.as_str()));
    group.finish_files(&host, Waiting::FilesReady).unwrap();
    send(5, &json!({"paused":false}), &[]);
    poll(&mut group, &activity);
    answer(&setup, "S", "files_ready");
    assert_eq!(only(&activity).source, Source::Game);
    assert!(operation.cancelled());
    assert!(group.prepare(false).is_none());
    assert_eq!(group.active().unwrap().reserved(), Some(other.as_str()));
    send(6, &json!({"paused":true,"leave":true}), &[]);
    poll(&mut group, &activity);
    assert!(group.finish_files(&host, Waiting::FilesReady).is_none());
    assert_eq!(only(&activity).source, Source::Game);
}

#[test]
fn paused_pins_stop_at_files_ready_and_a_direct_load_echoes_only_ids() {
    let activity = Activity::default();
    let folder = Folder::new();
    let input = folder.0.join("to_boubou.txt");
    let mut group = DesktopGroup::new(vec![folder.0.clone()], |_| true);
    let llm = pin("llm", "");
    let setup = hello("S", "reader")
        .replace(LLM, &llm.pin)
        .replace("\"game\":", "\"prepare_only\":true,\"game\":")
        .replace("\"paused\":false", "\"paused\":true");
    fs::write(&input, setup).unwrap();
    poll(&mut group, &activity);
    let host = answer(&folder, "S", "setup");
    assert!(group.prepare(false).is_none());
    let send = |n, state: Value| {
        fs::write(&input, frame("S", n, &host, 0, 0, &state, &[])).unwrap();
    };
    send(2, json!({"paused":true}));
    poll(&mut group, &activity);
    let (pending, models, _operation) = group.prepare(false).unwrap();
    assert_eq!(pending, host);
    assert_eq!(models.fields()["llm"], llm.id);
    // A reader probe can hit pressure in either queue, even with all files cached.
    for (cause, status, local_only) in [
        (Unavailable::Capacity, "waiting_for_memory", true),
        (Unavailable::Busy, "busy", false),
    ] {
        let game = group.file_game(&host).unwrap();
        assert!(game.admission_refused(&anyhow::Error::new(cause).context("reader")));
        poll(&mut group, &activity);
        assert_eq!(answer(&folder, "S", status), host);
        assert_eq!(group.waiting_for_memory(), status == "waiting_for_memory");
        assert!(group.retries().is_empty());
        assert!(group.prepare(false).is_none() && group.prepare(true).is_none());
        let binding = group.file_game(&host).unwrap().binding.as_mut().unwrap();
        assert!(!binding.retried);
        binding.deferred.as_mut().unwrap().0 -= HEARTBEAT;
        binding
            .operation
            .as_ref()
            .unwrap()
            .set_phase(Phase::Waiting);
        let (retry, _, operation) = group.prepare(local_only).unwrap();
        assert_eq!(retry, host);
        if status == "waiting_for_memory" {
            poll(&mut group, &activity);
            assert!(group.waiting_for_memory());
            assert_eq!(answer(&folder, "S", status), host);
            operation.set_phase(Phase::Verifying);
            poll(&mut group, &activity);
            assert!(!group.waiting_for_memory());
            operation.set_phase(Phase::Waiting);
            poll(&mut group, &activity);
            assert!(!group.waiting_for_memory());
            assert_eq!(answer(&folder, "S", "busy"), host);
        }
    }
    group.finish_files(&host, Waiting::FilesReady).unwrap();
    poll(&mut group, &activity);
    assert_eq!(answer(&folder, "S", "files_ready"), host);
    send(3, json!({"paused":false}));
    poll(&mut group, &activity);
    assert!(group.active().is_none() && group.prepare(false).is_none());
    send(4, json!({"paused":false,"leave":true}));
    poll(&mut group, &activity);

    let stt = pin("stt", "");
    let voice = "A new voice 😃";
    let tts = pin("tts", voice);
    let client = Client::open(json!({
        "llm":llm.pin, "stt":stt.pin, "tts":tts.pin, "voice":voice,
        "context_budget":{"total_tokens":2048}, "max_output_tokens":128,
        "output_modalities":["text"], "instructions":"private"
    }));
    let reply = read(&client.game);
    let session = &reply["state"]["session"];
    assert_eq!(session["llm"], llm.id);
    assert_eq!(session["stt"], stt.id);
    assert_eq!(session["tts"], tts.id);
    assert_eq!(session["audio"]["output"]["voice"], voice);
    assert_eq!(session["context_budget"]["total_tokens"], 2048);
    assert_eq!(session["max_output_tokens"], 128);
    assert_eq!(session["output_modalities"], json!(["text"]));
    for hidden in ["bb1.", "test/export", "private"] {
        assert!(!reply.to_string().contains(hidden));
    }
}

#[test]
fn a_memory_wait_allows_another_game_to_prepare_and_play() {
    let activity = Activity::default();
    let folders = [Folder::new(), Folder::new()];
    let mut group = DesktopGroup::new(
        folders.iter().map(|f| f.0.clone()).collect::<Vec<_>>(),
        |_| true,
    );
    for f in &folders {
        fs::write(f.0.join("to_boubou.txt"), hello("L", "reader")).unwrap();
    }
    poll(&mut group, &activity);
    let hosts = folders.each_ref().map(|f| {
        let host = answer(f, "L", "setup");
        fs::write(
            f.0.join("to_boubou.txt"),
            frame("L", 2, &host, 0, 0, &json!({"paused":false}), &[]),
        )
        .unwrap();
        host
    });
    poll(&mut group, &activity);
    // The probe is due again by the time we get to the next caller.
    for host in &hosts {
        let game = group.active().unwrap();
        assert_eq!(game.reserved(), Some(host.as_str()));
        game.admission_refused(
            &anyhow::Error::new(Unavailable::Capacity).context(AfterVerification),
        );
        assert!(game.reserved().is_some(), "each game has its own retry");
        game.binding.as_mut().unwrap().deferred.as_mut().unwrap().0 -= HEARTBEAT;
        poll(&mut group, &activity);
        poll(&mut group, &activity);
    }
    group.active().unwrap().defer(Waiting::Memory);
    poll(&mut group, &activity);
    assert!(group.waiting_for_memory());
    poll(&mut group, &activity);
    let second = group.active().unwrap();
    assert_eq!(second.reserved(), Some(hosts[1].as_str()));
    second.request_files();
    poll(&mut group, &activity);
    let (pending, _, _) = group.prepare(false).unwrap();
    assert_eq!(pending, hosts[1]);
    let done = group.finish_files(&pending, Waiting::FilesReady).unwrap();
    assert!(done.files_ready());
    poll(&mut group, &activity);
    assert_eq!(group.active().unwrap().reserved(), Some(hosts[1].as_str()));

    // Preparing another caller's files does not need the live session.
    let first = group.file_game(&hosts[0]).unwrap();
    first.request_files();
    first.defer(Waiting::Memory);
    first.binding.as_mut().unwrap().deferred.as_mut().unwrap().0 -= HEARTBEAT;
    poll(&mut group, &activity);
    assert!(group.file_game(&hosts[0]).unwrap().waiting == Waiting::Memory);
    let (pending, _, operation) = group.prepare(false).unwrap();
    assert_eq!(pending, hosts[0]);
    poll(&mut group, &activity);
    assert!(group.waiting_for_memory());
    assert!(group.file_game(&hosts[0]).unwrap().waiting == Waiting::Memory);
    operation.set_phase(Phase::Waiting);
    assert!(!group.waiting_for_memory());
}

#[test]
fn late_refusals_share_one_automatic_retry_per_load() {
    let activity = Activity::default();
    let (mut group, folder) = confirmed(&json!({"paused":false}), &activity);
    let input = folder.0.join("to_boubou.txt");
    let late = |cause: Unavailable| anyhow::Error::new(cause).context(AfterVerification);
    poll(&mut group, &activity);
    let game = group.active().unwrap();
    let host = game.reserved().unwrap().to_owned();
    for _ in 0..2 {
        game.admission_refused(&Unavailable::Capacity.into());
        game.admission_refused(&Unavailable::Busy.into());
    }
    assert!(!game.admission_refused(&boubou_runtime::Cancelled.into()));
    assert!(game.reserved().is_some(), "preflight can wait indefinitely");

    // The session is refused just as its game pauses.
    let send = |n, paused| {
        let line = frame("L", n, &host, 0, 0, &json!({"paused":paused}), &[]);
        fs::write(&input, line).unwrap();
    };
    send(3, true);
    group
        .poll(&activity, Waiting::Loading, true, Game::wait)
        .unwrap();
    let game = group.active().unwrap();
    assert!(!game.eligible());
    game.admission_refused(&late(Unavailable::Busy));
    game.binding.as_mut().unwrap().deferred.as_mut().unwrap().0 -= HEARTBEAT;
    assert!(group.failure().is_none());
    send(4, false);
    poll(&mut group, &activity);
    poll(&mut group, &activity);

    // A file wait neither spends nor renews the allowance.
    group.active().unwrap().request_files();
    for result in [Waiting::Busy, Waiting::FilesReady] {
        let (pending, _, _) = group.prepare(false).unwrap();
        group.finish_files(&pending, result).unwrap();
    }
    poll(&mut group, &activity);
    let game = group.active().unwrap();
    assert!(game.eligible());
    game.admission_refused(&late(Unavailable::Capacity));
    assert!(group.failure() == Some(Waiting::Failed));
    poll(&mut group, &activity);
    answer(&folder, "L", "failed");

    group.retry(group.retries()[0].0);
    poll(&mut group, &activity);
    let game = group.active().unwrap();
    assert_eq!(game.reserved(), Some(host.as_str()));
    game.admission_refused(&late(Unavailable::Capacity));
    assert!(game.reserved().is_some(), "a retry renews the allowance");

    // A replaced load leaves no target for its result and starts afresh.
    fs::write(&input, hello("M", "reader")).unwrap();
    group
        .poll(&activity, Waiting::Loading, true, Game::wait)
        .unwrap();
    assert!(group.active().is_none());
    let host = answer(&folder, "M", "setup");
    let state = json!({"paused":false});
    fs::write(&input, frame("M", 2, &host, 0, 0, &state, &[])).unwrap();
    poll(&mut group, &activity);
    let game = group.active().unwrap();
    game.admission_refused(&late(Unavailable::Busy));
    assert!(game.reserved().is_some());
    game.admission_refused(&late(Unavailable::Busy));
    assert!(group.failure() == Some(Waiting::Failed));
}

#[test]
fn only_transient_initial_settings_failures_offer_a_manual_retry() {
    for (result, failure) in [
        (ResultPart::Busy, Some(Waiting::Failed)),
        (ResultPart::Capacity, Some(Waiting::Failed)),
        (ResultPart::Failed, Some(Waiting::Failed)),
        (ResultPart::MissingFiles, Some(Waiting::MissingFiles)),
        (ResultPart::InvalidInput, None),
        (ResultPart::Count(None), None),
        (ResultPart::Incompatible, None),
    ] {
        let activity = Activity::default();
        let folder = Folder::new();
        let path = folder.0.join("to_boubou.txt");
        let config = json!({"game":"reader","llm":LLM,"instructions":"Be brief."});
        let state = json!({"paused":false});
        let start = protocol::header("L", 1, "", 0, 0, &state);
        fs::write(
            &path,
            format!("{start},\"records\":[],\"config\":{config}}}\n"),
        )
        .unwrap();
        let mut group = DesktopGroup::new(vec![folder.0.clone()], |_| true);
        poll(&mut group, &activity);
        let host = answer(&folder, "L", "setup");
        fs::write(&path, frame("L", 2, &host, 0, 0, &state, &[])).unwrap();
        let open = |group: &mut DesktopGroup| {
            poll(group, &activity);
            let game = group.active().unwrap();
            let mut player = Player::new(game.selection().unwrap());
            game.activate(|_| false);
            game.tick_with(&mut player, false).unwrap();
            let (job, Work::Count(prompt)) = player.job() else {
                panic!()
            };
            assert_eq!(prompt.messages[0]["content"], "Be brief.");
            assert!(game.connected_app().is_none());
            assert_eq!(only(&activity).phase, Phase::Loading);
            (player, job)
        };
        let (mut player, job) = open(&mut group);
        job.send(result);
        group
            .poll(&activity, Waiting::Loading, true, |g| {
                g.tick_with(&mut player, false).map(|_| ())
            })
            .unwrap();
        assert!(group.active().is_none() && group.failure() == failure);
        drop(player);
        poll(&mut group, &activity);
        assert!(group.active().is_none());
        if let Some(reason) = failure {
            let status = reason.state();
            assert_eq!(
                answer(&folder, "L", status["status"].as_str().unwrap()),
                host
            );
            let [(token, _)] = &group.retries()[..] else {
                panic!()
            };
            group.retry(*token);
            let (mut player, job) = open(&mut group);
            job.send(ResultPart::Count(Some(10)));
            let game = group.active().unwrap();
            game.tick_with(&mut player, false).unwrap();
            assert_eq!(game.connected_app(), Some("reader"));
            assert_eq!(only(&activity).phase, Phase::Idle);
            assert!(group.retries().is_empty());
        } else {
            answer(&folder, "L", "failed");
            assert!(group.retries().is_empty());
        }
    }
}

#[test]
fn an_incompatible_reader_refuses_the_selection_without_retrying() {
    let activity = Activity::default();
    let (mut group, folder) = confirmed(&json!({"paused":false}), &activity);
    poll(&mut group, &activity);
    let game = group.active().unwrap();
    let error = anyhow::Error::new(boubou_runtime::models::pin::Incompatible).context("reader");
    assert!(game.admission_refused(&error));
    poll(&mut group, &activity);
    answer(&folder, "L", "failed");
    let mail: Value =
        serde_json::from_slice(&fs::read(folder.0.join("to_game.json")).unwrap()).unwrap();
    assert_eq!(mail["state"]["code"], "unsupported_model");
    assert_eq!(mail["state"]["field"], "selection");
    assert!(group.retries().is_empty() && group.prepare(false).is_none());
}

#[test]
fn a_file_setup_can_retry_a_measurement_but_not_a_known_limit() {
    // The Linux case lowers this process's memory limit.
    #[cfg(target_os = "linux")]
    if crate::test_support::passed_alone() {
        return;
    }
    let activity = Activity::default();
    let folder = Folder::new();
    let input = folder.0.join("to_boubou.txt");
    let setup = hello("S", "reader")
        .replace(LLM, &pin("llm", "").pin)
        .replace("\"game\":", "\"prepare_only\":true,\"game\":");
    fs::write(&input, &setup).unwrap();
    let mut group = DesktopGroup::new(vec![folder.0.clone()], |_| true);
    poll(&mut group, &activity);
    let host = answer(&folder, "S", "setup");
    let echo = frame("S", 2, &host, 0, 0, &json!({"paused":true}), &[]);
    fs::write(&input, echo).unwrap();
    poll(&mut group, &activity);
    group.prepare(false).unwrap();
    let game = group.finish_files(&host, Waiting::Busy).unwrap();
    game.admission_refused(&Unavailable::Measurement("memory").into());
    poll(&mut group, &activity);
    answer(&folder, "S", "failed");
    assert!(group.prepare(false).is_none());
    group.retry(group.retries()[0].0);
    poll(&mut group, &activity);

    let (_, _models, _) = group.prepare(false).unwrap();
    let game = group.finish_files(&host, Waiting::Busy).unwrap();
    #[cfg(not(target_os = "linux"))]
    game.admission_refused(&Unavailable::Limit("too large".into()).into());
    // Prove that a retry measures again, even when it only prepares files.
    #[cfg(target_os = "linux")]
    {
        game.admission_refused(&Unavailable::Measurement("memory").into());
        poll(&mut group, &activity);
        let bytes = _models.required_memory() - 1;
        let limit = libc::rlimit {
            rlim_cur: bytes,
            rlim_max: bytes,
        };
        // SAFETY: limit is initialized and applies only to this isolated process.
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_AS, &limit) }, 0);
        group.retry(group.retries()[0].0);
    }
    poll(&mut group, &activity);
    assert!(group.failure().is_none() && group.retries().is_empty());
    assert!(group.prepare(false).is_none());
    let deadline = Instant::now() + WAIT;
    while !fs::read_to_string(folder.0.join("to_game.json"))
        .is_ok_and(|mail| mail.contains("\"insufficient_capacity\""))
    {
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    #[cfg(target_os = "linux")]
    {
        fs::write(&input, setup.replace("\"S\"", "\"T\"")).unwrap();
        poll(&mut group, &activity);
        answer(&folder, "T", "failed");
    }
}

#[test]
fn a_memory_probe_keeps_the_original_wait_visible() {
    let activity = Activity::default();
    let (mut group, folder) = confirmed(&json!({"paused":false}), &activity);
    poll(&mut group, &activity);
    let game = group.active().unwrap();
    let host = game.reserved().unwrap().to_owned();
    game.defer(Waiting::Memory);
    game.binding.as_mut().unwrap().deferred.as_mut().unwrap().0 -= HEARTBEAT;
    for (publication, paused) in [(3, true), (4, false)] {
        let state = json!({"paused":paused});
        fs::write(
            folder.0.join("to_boubou.txt"),
            frame("L", publication, &host, 0, 0, &state, &[]),
        )
        .unwrap();
        group
            .poll(&activity, Waiting::Resource, false, Game::wait)
            .unwrap();
        assert_eq!(group.waiting_for_memory(), !paused);
    }
    group
        .poll(&activity, Waiting::Resource, true, Game::wait)
        .unwrap();
    assert!(group.waiting_for_memory());
    let game = group.active().unwrap();
    assert_eq!(read(game)["state"]["status"], "waiting_for_memory");
    for (phase, status) in [
        (Waiting::Verifying, "verifying"),
        (Waiting::Loading, "loading"),
        (Waiting::Resource, "waiting"),
    ] {
        group.poll(&activity, phase, true, Game::wait).unwrap();
        assert_eq!(read(group.active().unwrap())["state"]["status"], status);
        assert!(!group.waiting_for_memory());
    }
}

#[test]
fn play_can_use_an_external_publication_while_transfers_are_occupied() {
    let activity = Activity::default();
    let (mut group, folder) = confirmed(&json!({"paused":false}), &activity);
    poll(&mut group, &activity);
    group.active().unwrap().request_files();
    poll(&mut group, &activity);
    let (pending, _, _) = group.prepare(true).unwrap();
    poll(&mut group, &activity);
    answer(&folder, "L", "busy");
    let game = group.finish_files(&pending, Waiting::Busy).unwrap();
    game.binding.as_mut().unwrap().deferred.as_mut().unwrap().0 -= HEARTBEAT;
    assert_eq!(group.prepare(true).unwrap().0, pending);
    poll(&mut group, &activity);
    answer(&folder, "L", "busy");
    group.finish_files(&pending, Waiting::FilesReady).unwrap();
    poll(&mut group, &activity);
    assert!(group.active().unwrap().files_ready());
}

#[test]
fn occupied_transfers_allow_other_setups_to_verify_without_repeating_a_miss() {
    let activity = Activity::default();
    let folders = [Folder::new(), Folder::new(), Folder::new(), Folder::new()];
    let mut group = DesktopGroup::new(
        folders.iter().map(|f| f.0.clone()).collect::<Vec<_>>(),
        |_| true,
    );
    for folder in &folders {
        let setup = hello("L", "reader").replace("\"game\":", "\"prepare_only\":true,\"game\":");
        fs::write(folder.0.join("to_boubou.txt"), setup).unwrap();
    }
    poll(&mut group, &activity);
    let hosts = folders.each_ref().map(|folder| {
        let host = answer(folder, "L", "setup");
        let echo = frame("L", 2, &host, 0, 0, &json!({"paused":true}), &[]);
        fs::write(folder.0.join("to_boubou.txt"), echo).unwrap();
        host
    });
    poll(&mut group, &activity);
    for phase in [Phase::Consent(10), Phase::Downloading(1, 10)] {
        let (_, _, operation) = group.prepare(false).unwrap();
        operation.set_phase(phase);
    }
    let (miss, _, _) = group.prepare(true).unwrap();
    group.finish_files(&miss, Waiting::Busy).unwrap();
    let (complete, _, _) = group.prepare(true).unwrap();
    assert_eq!(complete, hosts[3]);
    group.finish_files(&complete, Waiting::FilesReady).unwrap();
    poll(&mut group, &activity);
    for (folder, status) in
        folders
            .iter()
            .zip(["awaiting_approval", "downloading", "busy", "files_ready"])
    {
        answer(folder, "L", status);
    }
    assert!(group.active().is_none() && group.prepare(true).is_none());
    group
        .finish_files(&hosts[0], Waiting::MissingFiles)
        .unwrap();
    assert_eq!(group.prepare(false).unwrap().0, miss);
}
