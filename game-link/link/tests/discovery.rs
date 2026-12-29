use super::*;
use desktop::DesktopGroup;

fn poll(group: &mut DesktopGroup) {
    group
        .poll(&Activity::default(), Waiting::Loading, false, Game::wait)
        .unwrap();
}

fn new_game(folder: &Folder) -> Game {
    Game::at(folder.0.clone(), MailboxKind::Shared("reader".into())).unwrap()
}

#[test]
fn two_mod_folders_and_a_generic_app_bind_independently_even_with_the_same_load() {
    let home = Folder::new();
    let paths = [
        ("Zomboid/mod_storage/First Mod", GAME),
        ("Zomboid/mod_storage/第二", GAME),
        (".boubou/apps/reader", "reader"),
    ];
    let mut discovery = Mailboxes::configured(
        include_str!("../mailboxes.json"),
        Some(home.0.clone()),
        vec![],
    );
    assert!(discovery.look(Instant::now()).is_empty());
    for (relative, game) in paths {
        let folder = home.0.join(relative);
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("to_boubou.txt"), hello("L", game)).unwrap();
    }
    discovery.expire();
    let mut group = DesktopGroup::new(discovery, |_| false);
    poll(&mut group);
    assert!(group.active().is_none());
    let read_challenge = |path: &str| {
        let deadline = Instant::now() + WAIT;
        loop {
            let file = home.0.join(path).join("to_game.json");
            if let Ok(bytes) = fs::read(file) {
                let value: Value = serde_json::from_slice(&bytes).unwrap();
                return value["host"].as_str().unwrap().to_owned();
            }
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
    };
    let hosts: Vec<_> = paths.iter().map(|(path, _)| read_challenge(path)).collect();
    assert_eq!(hosts.iter().collect::<HashSet<_>>().len(), 3);
    let confirm = |index: usize, host: &str| {
        let line = frame("L", 2, host, 0, 0, &json!({"paused":false}), &[]);
        fs::write(home.0.join(paths[index].0).join("to_boubou.txt"), line).unwrap();
    };
    confirm(0, &hosts[1]);
    poll(&mut group);
    assert!(group.active().is_none());
    for i in 0..3 {
        confirm(i, &hosts[i]);
        poll(&mut group);
        if i == 0 {
            // A paused mod can finish a load, but must yield the slot if setup hasn't started.
            let publish = |n, paused| {
                let line = frame("L", n, &hosts[i], 0, 0, &json!({"paused":paused}), &[]);
                fs::write(home.0.join(paths[i].0).join("to_boubou.txt"), line).unwrap();
            };
            publish(3, true);
            let activity = Activity::default();
            group
                .poll(&activity, Waiting::Loading, true, Game::wait)
                .unwrap();
            assert!(group.active().is_some());
            poll(&mut group);
            assert!(group.active().is_none());
            publish(4, false);
            poll(&mut group);
        }
        let game = group.active().unwrap();
        assert_eq!(game.folder, home.0.join(paths[i].0));
        assert_eq!(game.reserved(), Some(hosts[i].as_str()));
        let mut player = Player::new(game.selection().unwrap());
        game.activate(|_| false);
        game.tick_with(&mut player, false).unwrap();
        assert_eq!(
            group.connected(),
            Some(if i == 2 {
                App::Shared("reader")
            } else {
                App::Named(GAME)
            })
        );
        assert!(group.asks_to_talk().is_none());
        group.look_again();
        group.active().unwrap().reset();
        poll(&mut group);
        assert!(group.active().is_none());
    }
    group.finish(WAIT);
}

#[test]
fn continued_discovery_finds_a_writing_mod_among_pages_of_old_mailboxes() {
    let home = Folder::new();
    let storage = home.0.join("saves/mod_storage");
    let old = SystemTime::now() - Duration::from_secs(3600);
    for i in 0..=finder::LISTED {
        let folder = storage.join(i.to_string());
        fs::create_dir_all(&folder).unwrap();
        fs::File::create(folder.join("to_boubou.txt"))
            .unwrap()
            .set_modified(old)
            .unwrap();
    }
    let mut discovery = Mailboxes::configured(
        include_str!("../mailboxes.json"),
        Some(home.0.clone()),
        vec![home.0.join("saves")],
    );
    let live = storage.join("0");
    for i in 1..=6 {
        let path = live.join("to_boubou.txt");
        fs::write(&path, hello("L", GAME)).unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(old + Duration::from_secs(i))
            .unwrap();
        discovery.expire();
        discovery.look(Instant::now());
        if discovery.found().any(|(folder, origin)| {
            folder == live && matches!(origin,MailboxKind::Mod{id,..} if id==GAME)
        }) {
            assert_eq!(discovery.found().count(), 2);
            return;
        }
    }
    panic!("active mod was never discovered");
}

#[test]
fn a_missing_input_file_keeps_the_session_but_a_recreated_folder_does_not() {
    let mut c = Client::open(json!({"stt":STT}));
    c.arm();
    let dir = c.game.folder.clone();
    fs::remove_file(dir.join("to_boubou.txt")).unwrap();
    c.step();
    assert!(c.game.linked());
    let moved = Folder::new();
    fs::rename(&dir, moved.0.join("old")).unwrap();
    assert!(c.game.tick_with(&mut c.player, false).unwrap());
    assert!(!c.game.takes_speech());
    fs::create_dir(&dir).unwrap();
    c.write(&[c.report(1, 10, 80)]);
    c.game.wait().unwrap();
    assert!(c.game.reserved().is_none());
    fs::write(dir.join("to_boubou.txt"), hello("fresh", GAME)).unwrap();
    c.game.wait().unwrap();
    assert_ne!(read(&c.game)["host"], c.host);
}

#[test]
fn a_blocked_write_retries_only_the_replacement_load_without_a_heartbeat() {
    let mut c = Client::open(json!({"stt":STT}));
    c.arm();
    let target = c.game.folder.join("to_game.json");
    fs::remove_file(&target).unwrap();
    fs::create_dir(&target).unwrap();
    c.write(&[json!({"seq":1,"type":"unknown"})]);
    c.game.tick_with(&mut c.player, false).unwrap();
    assert!(c.game.writer.pending());
    fs::write(c.game.folder.join("to_boubou.txt"), hello("next", GAME)).unwrap();
    assert!(c.game.tick_with(&mut c.player, false).unwrap());
    fs::remove_dir(&target).unwrap();
    let mail = read(&c.game);
    assert_eq!(mail["load"], "next");
    assert_ne!(mail["host"], c.host);
    assert_eq!(mail["records"], json!([]));
    assert!(mail["state"].get("grant").is_none());
}

#[test]
fn setup_requires_a_fresh_echo_and_retries_cannot_replace_the_selection() {
    let folder = Folder::new();
    let mut game = new_game(&folder);
    let app = folder.0.join("to_boubou.txt");
    fs::write(&app, hello("L", "reader")).unwrap();
    game.wait().unwrap();
    let first = read(&game);
    assert_eq!(first["state"]["ready"], false);
    let host = first["host"].as_str().unwrap();
    let retry = hello("L", "reader")
        .replace("\"pub\":1", "\"pub\":2")
        .replace(LLM, "different");
    fs::write(&app, retry).unwrap();
    game.wait().unwrap();
    assert!(game.reserved().is_none());
    fs::write(
        &app,
        frame("L", 3, host, 0, 0, &json!({"paused":true}), &[]),
    )
    .unwrap();
    game.wait().unwrap();
    assert!(game.reserved().is_some());
    assert!(!game.eligible());
    assert_eq!(game.selection().unwrap().llm.as_ref().unwrap().id(), LLM);
    for (waiting, status) in [
        (Waiting::Busy, "busy"),
        (Waiting::MissingFiles, "missing_files"),
        (Waiting::Memory, "waiting_for_memory"),
        (Waiting::Download(170, 200), "downloading"),
        (Waiting::Consent, "awaiting_approval"),
        (Waiting::Verifying, "verifying"),
        (Waiting::Resource, "waiting"),
        (Waiting::Paused, "paused"),
        (Waiting::Failed, "failed"),
    ] {
        game.waiting = waiting;
        game.wait().unwrap();
        let output = read(&game);
        assert_eq!(output["host"], host);
        assert_eq!(output["state"]["status"], status);
        if matches!(waiting, Waiting::Download(..)) {
            assert_eq!(output["state"]["downloaded"], 170);
            assert_eq!(output["state"]["total"], 200);
        }
    }
    // Preparation already underway may finish while paused.
    let mut player = Player::new(game.selection().unwrap());
    game.activate(|_| false);
    game.tick_with(&mut player, false).unwrap();
    assert_eq!(read(&game)["state"]["ready"], true);
    assert!(game.talk_until().is_none());
    fs::write(&app, hello("M", "reader")).unwrap();
    assert!(game.tick_with(&mut player, false).unwrap());
    assert!(!game.linked());
    let next = read(&game);
    assert_eq!(next["state"]["ready"], false);
    assert_ne!(next["host"], host);
    fs::write(
        &app,
        frame("L", MAX, host, 0, 0, &json!({"paused":false}), &[]),
    )
    .unwrap();
    game.wait().unwrap();
    assert_eq!(read(&game), next);
}

#[test]
fn setup_refuses_wrong_identity_unsupported_stages_voices_or_limits_before_loading() {
    let origin = MailboxKind::Shared("reader".into());
    let host = "0".repeat(32);
    let mut budget = json!({"game":"reader","llm":LLM,"context_budget":{"total_tokens":512},
        "max_output_tokens":64,"prepare_only":true});
    let prepared = Setup::parse("L", &host, budget.clone(), &origin).unwrap();
    budget["prepare_only"] = false.into();
    assert_eq!(
        prepared.models,
        Setup::parse("L", &host, budget, &origin).unwrap().models
    );
    for (config, field) in [
        (json!({"game":GAME,"llm":LLM}), "game"),
        (
            json!({"game":"reader","llm":LLM,"prepare_only":"yes"}),
            "prepare_only",
        ),
        (
            json!({"game":"reader","llm":LLM,"prepare_only":true,"instructions":"private"}),
            "instructions",
        ),
        (json!({"game":"reader"}), "selection"),
        (json!({"game":"reader","llm":"not-a-model"}), "llm"),
        (json!({"game":"reader","stt":"bb1.bad"}), "stt"),
        (json!({"game":"reader","tts":"bb1.bad"}), "tts"),
        (json!({"game":"reader","stt":pin("llm", "").pin}), "stt"),
        (
            json!({"game":"reader","tts":pin("tts", "Marlowe").pin,"voice":"unknown"}),
            "voice",
        ),
        (
            json!({"game":"reader","llm":LLM,"llm_backend":"elsewhere"}),
            "llm_backend",
        ),
        (
            json!({"game":"reader","tts":TTS,"voice":"unknown"}),
            "voice",
        ),
        (
            json!({"game":"reader","tts":TTS,"language":"en"}),
            "language",
        ),
        (
            json!({"game":"reader","stt":STT,"language":7,"instructions":false}),
            "audio.input.transcription.language",
        ),
        (
            json!({"game":"reader","stt":STT,"language":"zz","max_output_tokens":1}),
            "language",
        ),
        (
            json!({"game":"reader","stt":STT,"max_output_tokens":1}),
            "llm",
        ),
        (json!({"game":"reader","llm":LLM,"vad":"silero"}), "config"),
        (
            json!({"game":"reader","llm":LLM,"interrupt_response":1}),
            "interrupt_response",
        ),
        (
            json!({"game":"reader","llm":LLM,"context_budget":{"total_tokens":1}}),
            "context_budget.total_tokens",
        ),
        (
            json!({"game":"reader","llm":LLM,"allow_downloads":true}),
            "config",
        ),
    ] {
        let result = Setup::parse("L", &host, config, &origin).err().unwrap();
        assert_eq!(result["field"], field);
    }
}

#[test]
fn escaped_voice_must_fit_the_ready_reply_before_file_preparation() {
    // Four UTF-8 bytes in the pin become twelve ASCII bytes in the mailbox.
    let tts = pin("tts", &"😃".repeat(HOST_BYTES / 12 + 1));
    for prepare_only in [false, true] {
        let config = json!({"game":"reader","tts":tts.pin,"prepare_only":prepare_only});
        let failure = Setup::parse("L", "H", config, &MailboxKind::Shared("reader".into()))
            .err()
            .unwrap();
        assert_eq!(failure, json!({"code":"invalid_request","field":"config"}));
    }
}

#[test]
fn malformed_pins_keep_the_challenge_and_do_not_echo_the_request() {
    let folder = Folder::new();
    let path = folder.0.join("to_boubou.txt");
    let open = hello("L", "reader");
    let exact = open.replace(
        LLM,
        &format!("bb1.{}", "a".repeat(APP_BYTES - open.len() + LLM.len() - 4)),
    );
    assert_eq!(exact.len(), APP_BYTES);
    fs::write(&path, exact.replace("bb1.", "bb1.x")).unwrap();
    let mut game = new_game(&folder);
    game.wait().unwrap();
    assert!(game.binding.is_none());
    fs::write(&path, exact).unwrap();
    game.wait().unwrap();
    let failed = read(&game);
    assert_eq!(failed["state"]["status"], "failed");
    assert_eq!(failed["state"]["field"], "llm");
    assert!(!failed.to_string().contains("bb1."));
    fs::write(path, open.replace("\"pub\":1", "\"pub\":2")).unwrap();
    game.wait().unwrap();
    let retry = read(&game);
    assert_eq!(retry["host"], failed["host"]);
    assert_eq!(retry["state"]["status"], "failed");
}

#[test]
fn rejecting_a_large_unknown_setup_field_fits_the_host_frame() {
    let folder = Folder::new();
    let mut game = new_game(&folder);
    let request = hello("L", "reader").replace(
        "\"game\":",
        &format!(
            "\"prepare_only\":true,\"{}\":0,\"game\":",
            "x".repeat(HOST_BYTES)
        ),
    );
    fs::write(folder.0.join("to_boubou.txt"), request).unwrap();
    game.wait().unwrap();
    let mail = read(&game);
    assert_eq!(mail["state"]["status"], "failed");
    assert_eq!(mail["state"]["field"], "config");
}

#[test]
fn restarting_on_a_bound_file_demands_a_new_load_without_replaying_any_request() {
    let folder = Folder::new();
    let input = folder.0.join("to_boubou.txt");
    fs::write(
        &input,
        frame(
            "old",
            22,
            "prior",
            20,
            0,
            &json!({"paused":false}),
            &[json!({"seq":9,"type":"reply","response":{"user_text":"Unknown outcome."}})],
        ),
    )
    .unwrap();
    let mut game = new_game(&folder);
    game.wait().unwrap();
    let reset = read(&game);
    assert_eq!(reset["load"], "old");
    assert_ne!(reset["host"], "prior");
    assert_eq!(reset["state"]["status"], "reset");
    assert_eq!(reset["through"], 0);
    assert_eq!(reset["records"], json!([]));
    assert!(game.selection().is_none());
    fs::write(&input, hello("fresh", "reader")).unwrap();
    game.wait().unwrap();
    let setup = read(&game);
    assert_eq!(setup["load"], "fresh");
    assert_ne!(setup["host"], reset["host"]);
    assert_eq!(setup["state"]["status"], "setup");
}

#[cfg(unix)]
#[test]
fn a_storage_redirect_cannot_capture_a_direct_mod_or_its_pending_writer() {
    use std::os::unix::fs::symlink;
    let home = Folder::new();
    let storage = home.0.join("Zomboid/mod_storage");
    let outside = home.0.join("outside");
    fs::create_dir_all(&storage).unwrap();
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("to_boubou.txt"), hello("L", GAME)).unwrap();
    symlink(&outside, storage.join("mod")).unwrap();
    let discovery = Mailboxes::configured(
        include_str!("../mailboxes.json"),
        Some(home.0.clone()),
        vec![],
    );
    let mut group = DesktopGroup::new(discovery, |_| true);
    poll(&mut group);
    assert!(group.active().is_none());
    assert!(!outside.join("to_game.json").exists());

    let folder = storage.join("direct");
    fs::create_dir(&folder).unwrap();
    fs::write(folder.join("to_boubou.txt"), hello("M", GAME)).unwrap();
    let mut game = Game::at(
        folder.clone(),
        MailboxKind::Mod {
            id: GAME.into(),
            log: None,
        },
    )
    .unwrap();
    game.wait().unwrap();
    assert_eq!(read(&game)["load"], "M");
    fs::rename(&folder, storage.join("old")).unwrap();
    symlink(&outside, &folder).unwrap();
    game.wait().unwrap();
    assert!(game.binding.is_none());
    assert!(!outside.join("to_game.json").exists());
}

#[test]
fn a_foreign_bound_file_is_rechecked_after_the_previous_binding_expires() {
    let mut c = Client::open(json!({"llm":LLM}));
    let stale = frame("M", 55, "foreign-host", 0, 0, &c.state, &[]);
    fs::write(c.game.folder.join("to_boubou.txt"), stale).unwrap();
    assert_eq!(c.step()["load"], "L");
    c.game.binding.as_mut().unwrap().heard = Instant::now() - SILENT;
    assert_eq!(c.step()["state"]["status"], "reset");
    c.game.wait().unwrap();
    let next = read(&c.game);
    assert_eq!(next["load"], "M");
    assert_ne!(next["host"], "foreign-host");
    assert_eq!(next["state"]["status"], "reset");
    assert!(c.game.binding.is_none());
}

#[test]
fn a_waiting_challenge_after_a_polling_gap_requires_a_fresh_echo_before_loading() {
    for (gap, file_age, eligible) in [
        (0, 3600, true),
        (0, -3600, true),
        (3, 3, false),
        (3, 0, true),
        (6, 6, false),
        (6, -3600, false),
        (6, 0, true),
    ] {
        let folder = Folder::new();
        let mut game = new_game(&folder);
        let path = folder.0.join("to_boubou.txt");
        fs::write(&path, hello("L", "reader")).unwrap();
        game.wait().unwrap();
        let challenge = read(&game);
        let host = challenge["host"].as_str().unwrap();
        game.binding.as_mut().unwrap().heard = Instant::now() - Duration::from_secs(gap);
        let echo = |publication| frame("L", publication, host, 0, 0, &json!({"paused":false}), &[]);
        fs::write(&path, echo(2)).unwrap();
        let time = SystemTime::now() + Duration::from_secs(3600)
            - Duration::from_secs((3600 + file_age) as u64);
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(time)
            .unwrap();
        game.wait().unwrap();
        assert_eq!(game.eligible(), eligible, "gap={gap}, file_age={file_age}");
        if gap == 3 && !eligible {
            fs::write(&path, echo(3)).unwrap();
            game.wait().unwrap();
            assert!(game.eligible());
        }
    }
}
