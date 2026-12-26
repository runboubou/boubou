use super::*;

/// Quits the desktop app while `attempt` still has to write an action and the final reply. Its
/// first argument is whether the player has quit. The game must have the reply by the time the
/// runner may stop, and never the action, even if BouBou has `dropped` it since the last write.
fn quit_with_a_reply(
    version: u64,
    dropped: bool,
    patience: Duration,
    mut attempt: impl FnMut(bool, &Path, &str, &dyn Fn() -> bool) -> std::io::Result<bool>
    + Send
    + 'static,
) {
    let mailbox = Mailbox::new();
    let (mut game, mut host, stage) = staged(&mailbox, version);
    assert!(stage.replace());
    stage.record();
    let quit = Arc::new(AtomicBool::new(false));
    let quitting = quit.clone();
    game.writer = Writer::start(move |folder, contents, current| {
        attempt(quitting.load(Ordering::Acquire), folder, contents, current)
    })
    .unwrap();
    game.writer.select(&mailbox.0);
    let ack = ready(&mailbox).unwrap();
    app(&mailbox, version, [status("k3h9x0qa", 3, ack), turn(4)]);
    let deadline = Instant::now() + Duration::from_secs(5);
    let act = Act {
        call: "c1".into(),
        turn: "g1".into(),
        r#gen: 1,
        name: "wait".into(),
        args: serde_json::Map::new(),
    };
    let epoch = game.link.epoch.as_mut().unwrap();
    epoch.queue(Body::Act(act));
    let number = |game: &Game, wanted: fn(&Body) -> bool| {
        let sent = &game.link.epoch.as_ref().unwrap().sent;
        Some(sent.iter().find(|message| wanted(&message.body))?.s)
    };
    while number(&game, terminal).is_none() {
        assert!(Instant::now() < deadline);
        game.tick_with(&mut host, false).unwrap();
        std::thread::sleep(Duration::from_millis(5));
    }
    let reply = number(&game, terminal).unwrap();
    assert!(number(&game, |body| matches!(body, Body::Act(_))).unwrap() < reply);
    assert!(mailbox.host().iter().all(|m| m["t"] != "act"));
    if dropped {
        let sent = &mut game.link.epoch.as_mut().unwrap().sent;
        sent.retain(|message| !matches!(message.body, Body::Act(_)));
    }
    // The second folder has no game, so there is nothing to wait for.
    let folders = vec![mailbox.0.clone(), mailbox.0.join("unused")];
    let mut group = desktop::DesktopGroup::new(folders, |_| false);
    let mut game = Some(game);
    group
        .poll(|slot, _| {
            if let Some(game) = game.take() {
                *slot = game;
            }
            Ok(None::<()>)
        })
        .unwrap();

    let (done, finished) = channel();
    quit.store(true, Ordering::Release);
    std::thread::spawn(move || {
        group.finish(patience);
        done.send(()).unwrap();
    });
    finished.recv_timeout(Duration::from_secs(5)).unwrap();
    let mail = mailbox.host();
    assert!(
        mail.iter()
            .any(|m| m["final"] == true && m["text"] == "Hello." && m["s"] == reply),
        "version {version}: {mail:?}"
    );
    assert!(
        mail.iter().all(|m| m["t"] != "act"),
        "version {version}: {mail:?}"
    );
}

#[test]
fn quitting_waits_until_a_blocked_file_takes_the_reply() {
    for (version, dropped) in [(1, false), (2, false), (1, true), (2, true)] {
        let mut tries = 0;
        let patience = Duration::from_secs(60);
        quit_with_a_reply(
            version,
            dropped,
            patience,
            move |quit, folder, contents, current| {
                // A folder in the staging file's place blocks every try until the third after Quit.
                tries += usize::from(quit);
                let block = folder.join("to_game.json.tmp");
                let _ = if tries < 3 {
                    fs::create_dir(block)
                } else {
                    fs::remove_dir(block)
                };
                writer::attempt(folder, contents, current)
            },
        );
    }
}

#[test]
fn quitting_ends_a_try_that_never_finishes_and_writes_the_reply() {
    for version in [1, 2] {
        let patience = Duration::from_millis(50);
        quit_with_a_reply(version, false, patience, |_, folder, contents, current| {
            writer::attempt(folder, contents, &|| {
                while current() {
                    std::thread::sleep(Duration::from_millis(1));
                }
                false
            })
        });
    }
}

/// A retry in the desktop app drops the failed group and starts another on the same files.
#[test]
fn a_desktop_retry_repeats_nothing_from_before_the_failure() {
    let mailbox = Mailbox::new();
    let turn = |epoch: &str, s: u64, input: &str| {
        json!({"v": 1, "e": epoch, "s": s, "t": "turn", "id": format!("g{s}"), "gen": s,
            "input": input, "state": {}, "offered": []})
    };
    let boot = |mail: &[Value]| mail.iter().find_map(|m| m["b"].as_str().map(str::to_owned));
    let tick_until = |group: &mut desktop::DesktopGroup,
                      host: &mut Scripted,
                      done: &dyn Fn(&Scripted, &[Value]) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done(host, &mailbox.host()) {
            assert!(Instant::now() < deadline, "{:?}", mailbox.host());
            group_tick(group, host, false).unwrap();
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let link = |group: &mut desktop::DesktopGroup, host: &mut Scripted, epoch: &str| {
        for (line, key) in [(hello(epoch), "error"), (status(epoch, 2, 0), "text")] {
            mailbox.app(&[line]);
            tick_until(group, host, &|_, mail| {
                mail.iter()
                    .any(|m| m["t"] == "welcome" && m["e"] == epoch && !m[key].is_null())
            });
        }
    };

    // The runner stops in the middle of a reply.
    let mut group = desktop::DesktopGroup::new(vec![mailbox.0.clone()], |_| false);
    let mut host = Scripted {
        hangs: true,
        ..Scripted::default()
    };
    link(&mut group, &mut host, "k3h9x0qa");
    mailbox.app(&[turn("k3h9x0qa", 3, "Before.")]);
    tick_until(&mut group, &mut host, &|host, _| {
        host.sent.iter().any(|m| m["type"] == "response.create")
    });
    group
        .poll(|game, _| {
            game.runner_failed(Instant::now());
            Ok(None::<()>)
        })
        .unwrap();
    drop(group);
    let old = boot(&mailbox.host());
    assert!(old.is_some());
    // The game cannot know yet, so it keeps going.
    mailbox.app(&[status("k3h9x0qa", 4, 1), turn("k3h9x0qa", 5, "Between.")]);

    // All that the next attempt does with that epoch is to show the game a new boot.
    let mut group = desktop::DesktopGroup::new(vec![mailbox.0.clone()], |_| false);
    let mut host = Scripted::default();
    tick_until(&mut group, &mut host, &|_, mail| boot(mail) != old);
    mailbox.app(&[status("k3h9x0qa", 6, 1), turn("k3h9x0qa", 7, "Between.")]);
    for _ in 0..5 {
        group_tick(&mut group, &mut host, false).unwrap();
    }
    assert!(
        mailbox
            .host()
            .iter()
            .all(|m| m["t"] == "welcome" || m["t"] == "status")
    );
    assert_eq!(group.selected_lease(), None);
    assert!(host.restarts.is_empty() && host.sent.is_empty());

    // So the game starts over, and only its new turn is answered.
    fs::write(mailbox.0.join("to_boubou.txt"), "").unwrap();
    link(&mut group, &mut host, "m4j0y1rb");
    mailbox.app(&[turn("m4j0y1rb", 3, "After.")]);
    tick_until(&mut group, &mut host, &|_, mail| {
        mail.iter().any(|m| m["final"] == true)
    });
    assert_eq!(host.restarts, [true]);
    let sent = json!(host.sent).to_string();
    assert!(sent.contains("After.") && !sent.contains("Before.") && !sent.contains("Between."));
    assert_eq!(sent.matches("response.create").count(), 1);
}

#[test]
fn a_game_that_waited_for_the_runner_talks_on_the_same_epoch() {
    for (version, request, confirmed) in [
        (1, Some("enabled"), None),
        (2, None, Some("disabled")),
        (2, Some("enabled"), Some("unavailable")),
    ] {
        let mailbox = Mailbox::new();
        let (mut game, mut host) = waiting(&mailbox);
        let app = |mut line: Value| {
            line["v"] = json!(version);
            mailbox.app(&[line]);
        };
        let turn = |s: u64, id: &str, input: &str| {
            json!({"e": "k3h9x0qa", "s": s, "t": "turn", "id": id, "gen": 1, "input": input,
                "state": {}, "offered": []})
        };
        let mut first = hello("k3h9x0qa");
        if let Some(request) = request {
            first["decision_model"] = json!(request);
        }
        app(first);
        let wait = until(&mut game, &mut host, &mailbox, |m| m["t"] == "welcome");
        assert_eq!(wait["error"]["code"], "not_ready");
        let notes = host.shown.concat();
        assert!(notes.contains("is waiting.") && !notes.contains("Cannot link"));
        app(turn(2, "g1", "Too early."));
        let mut paused = status("k3h9x0qa", 3, 1);
        paused["paused"] = json!(true);
        app(paused);
        // Heartbeats go on.
        until(&mut game, &mut host, &mailbox, |m| {
            m["t"] == "status" && m["ack"] == 3
        });
        assert!(host.restarts.is_empty() && host.sent.is_empty() && !game.linked());

        host.loading = false;
        game.activate(Ready::windows(false));
        // The session opens, but a paused game is welcomed only once it resumes.
        for _ in 0..5 {
            game.tick_with(&mut host, false).unwrap();
        }
        assert!(game.linked() && game.configuring());
        app(status("k3h9x0qa", 4, 1));
        let ready = until(&mut game, &mut host, &mailbox, |m| {
            m["t"] == "welcome" && m["text"] == true
        });
        assert_eq!((&ready["e"], &ready["b"]), (&wait["e"], &wait["b"]));
        assert!(ready["s"].as_u64() > wait["s"].as_u64());
        assert_eq!(ready["voice"], false);
        assert_eq!(ready["decision_model"], json!(confirmed));

        app(turn(5, "g2", "Hi."));
        let say = until(&mut game, &mut host, &mailbox, |m| {
            m["t"] == "say" && m["final"] == true
        });
        assert_eq!(say["turn"], "g2");
        assert_eq!(host.restarts, [true]);
        assert!(!json!(host.sent).to_string().contains("Too early."));
        assert_eq!(host.shown.concat().matches("Linked with").count(), 1);
    }
}

/// The Mac app keeps the epoch while it waits for the person.
#[test]
fn a_waiting_app_hears_what_the_person_can_do_until_a_retry() {
    use desktop::Waiting;
    for (why, fix) in [
        (
            Waiting::Paused,
            "Open BouBou and choose Resume to finish the setup.",
        ),
        (
            Waiting::Failed,
            "Open BouBou to see what went wrong, then choose Retry.",
        ),
    ] {
        let mailbox = Mailbox::new();
        let (mut game, mut host) = waiting(&mailbox);
        let told = |fix: &'static str| {
            move |m: &Value| m["error"]["code"] == "not_ready" && m["error"]["fix"] == fix
        };
        app(&mailbox, 2, [hello("k3h9x0qa")]);
        let first = until(&mut game, &mut host, &mailbox, told(GETTING_READY));
        app(&mailbox, 2, [status("k3h9x0qa", 2, 1)]);
        game.waits(why);
        let halted = until(&mut game, &mut host, &mailbox, told(fix));
        // Saying it again brings no new message.
        game.waits(why);
        let same = until(&mut game, &mut host, &mailbox, told(fix));
        assert_eq!(same["s"], halted["s"]);
        game.waits(Waiting::Loading);
        let retried = until(&mut game, &mut host, &mailbox, told(GETTING_READY));
        app(&mailbox, 2, [status("k3h9x0qa", 3, 1)]);
        game.tick_with(&mut host, false).unwrap();
        host.loading = false;
        game.activate(Ready::windows(false));
        let ready = until(&mut game, &mut host, &mailbox, |m| m["text"] == true);
        for (old, new) in [(&first, &halted), (&halted, &retried), (&retried, &ready)] {
            assert_eq!((&old["e"], &old["b"]), (&new["e"], &new["b"]));
            assert!(old["s"].as_u64() < new["s"].as_u64());
        }

        // An app that comes later hears it at once.
        let mailbox = Mailbox::new();
        let (mut game, mut host) = waiting(&mailbox);
        game.waits(why);
        app(&mailbox, 2, [hello("k3h9x0qa")]);
        let first = until(&mut game, &mut host, &mailbox, |m| m["t"] == "welcome");
        assert!(told(fix)(&first) && first["s"] == 1);
    }
}

/// The Mac app goes on with the epoch when its runner stops.
#[test]
fn a_lost_runner_ends_the_turn_and_another_one_continues_on_the_same_epoch() {
    for (case, version) in [
        ("reply", 1),
        ("reply", 2),
        ("decision", 2),
        ("action", 2),
        ("ask", 2),
        // The runner has not even confirmed the input.
        ("queued", 2),
        ("event", 2),
        ("line", 2),
        ("idle", 2),
    ] {
        let mailbox = Mailbox::new();
        let mut host = Scripted {
            hangs: true,
            ..Scripted::default()
        };
        let mut game = Game::new(vec![mailbox.0.clone()], Ready::windows(false)).unwrap();
        let mut greeting = hello("k3h9x0qa");
        greeting["tools"] = json!([{"name": "follow", "description": "Follow the user.",
            "parameters": {"type": "object", "properties": {}}}]);
        if case == "decision" {
            greeting.as_object_mut().unwrap().remove("fallback");
            greeting["decision_turns"] = json!(true);
        }
        if case == "line" {
            greeting["app_reply"] = json!(true);
        }
        app(&mailbox, version, [greeting]);
        let first = until(&mut game, &mut host, &mailbox, |m| m["text"] == true);
        let ack = first["s"].as_u64().unwrap();
        app(&mailbox, version, [status("k3h9x0qa", 2, ack)]);
        let mut asked = turn(3);
        host.withheld = matches!(case, "queued" | "event" | "line");
        if case == "line" {
            asked["reply"] = json!("Exactly this.");
        } else {
            asked["offered"] = json!(["follow"]);
        }
        match case {
            "ask" => app(
                &mailbox,
                version,
                [
                    json!({"e": "k3h9x0qa", "s": 3, "t": "ask", "id": "a", "instructions": "Count.",
                    "input": "Two."}),
                ],
            ),
            "event" => app(
                &mailbox,
                version,
                [
                    json!({"e": "k3h9x0qa", "s": 3, "t": "event", "id": "g1", "gen": 0,
                    "kind": "bell", "facts": {}}),
                ],
            ),
            "idle" => {}
            _ => app(&mailbox, version, [asked]),
        }
        if case != "idle" {
            let wanted = if host.withheld {
                "conversation.item.create"
            } else {
                "response.create"
            };
            let deadline = Instant::now() + Duration::from_secs(5);
            while host.sent.last().unwrap()["type"] != wanted {
                assert!(Instant::now() < deadline);
                game.tick_with(&mut host, false).unwrap();
            }
        }
        if case == "action" {
            let request = &host.sent.last().unwrap()["response"]["metadata"];
            let response = |status| json!({"id": "r", "status": status, "metadata": request});
            host.events.extend([
                json!({"type": "response.created", "response": response("in_progress")}),
                json!({"type": "response.function_call_arguments.done", "response_id": "r",
                    "call_id": "c", "name": "follow", "arguments": "{}"}),
                json!({"type": "response.done", "response": response("completed")}),
            ]);
            until(&mut game, &mut host, &mailbox, |m| m["t"] == "act");
        }

        game.runner_lost(Instant::now());
        let mut gone = Scripted {
            loading: true,
            ..Scripted::default()
        };
        let lost = until(&mut game, &mut gone, &mailbox, |m| {
            m["error"]["code"] == "not_ready"
        });
        assert_eq!(
            lost["error"]["fix"],
            "Open BouBou to see what went wrong, then choose Retry."
        );
        assert_eq!((&lost["e"], &lost["b"]), (&first["e"], &first["b"]));
        let mail = mailbox.host();
        let find = |kind: &str| mail.iter().find(|m| m["t"] == kind);
        assert!(find("act").is_none(), "{mail:?}");
        let end = match case {
            "ask" => {
                let answer = find("answer").unwrap();
                assert_eq!(
                    (&answer["id"], &answer["reason"]),
                    (&json!("a"), &json!("error"))
                );
                Some(answer)
            }
            "idle" => None,
            _ => {
                let say = find("say").unwrap();
                assert_eq!((&say["turn"], &say["final"]), (&json!("g1"), &json!(true)));
                // Only a plain reply asks the player again.
                let line = match case {
                    "reply" | "queued" => "What?",
                    "line" => "Exactly this.",
                    _ => "",
                };
                assert_eq!(say["text"], line);
                Some(say)
            }
        };
        assert_eq!(
            mail.iter().filter(|m| m["t"] == "say").count(),
            usize::from(find("say").is_some())
        );
        assert!(end.is_none_or(|end| end["s"].as_u64() < lost["s"].as_u64()));
        assert_eq!(find("delivery").is_some(), case == "decision");
        if let Some(delivery) = find("delivery") {
            assert_eq!(
                (&delivery["say"], &delivery["status"]),
                (&end.unwrap()["s"], &json!("failed"))
            );
        }

        // BouBou keeps answering, and drops work that no runner can do.
        let ack = mail.iter().filter_map(|m| m["s"].as_u64()).max().unwrap();
        let mut early = turn(5);
        (early["gen"], early["input"]) = (json!(2), json!("Too early."));
        app(&mailbox, version, [status("k3h9x0qa", 4, ack), early]);
        until(&mut game, &mut gone, &mailbox, |m| {
            m["t"] == "status" && m["ack"] == 5
        });
        assert!(!game.linked() && game.eligible());

        // Another runner starts without the old conversation.
        let mut host = Scripted::default();
        game.activate(Ready::windows(false));
        let ready = until(&mut game, &mut host, &mailbox, |m| m["text"] == true);
        assert_eq!((&ready["e"], &ready["b"]), (&first["e"], &first["b"]));
        let ack = ready["s"].as_u64().unwrap();
        assert!(ack > lost["s"].as_u64().unwrap());
        let mut next = turn(7);
        (next["id"], next["gen"], next["input"]) = (json!("g3"), json!(3), json!("Later."));
        app(&mailbox, version, [status("k3h9x0qa", 6, ack), next]);
        let say = until(&mut game, &mut host, &mailbox, |m| {
            m["t"] == "say" && m["turn"] == "g3" && m["final"] == true
        });
        assert_eq!(say["text"], "Hello.");
        assert_eq!(host.restarts, [true]);
        let sent = json!(host.sent).to_string();
        assert!(!sent.contains("Hi.") && !sent.contains("Too early."));
    }
}

/// The models have already loaded, so only the v2 session is left to set up. The welcome that ends
/// this setup does not wait for a game that is paused or late with its status.
#[test]
fn session_setup_ends_during_a_pause_and_resuming_repeats_nothing() {
    for paused in [true, false] {
        let mailbox = Mailbox::new();
        let mut host = Scripted {
            withheld: true,
            ..Scripted::default()
        };
        let mut game = Game::new(vec![mailbox.0.clone()], Ready::windows(false)).unwrap();
        app(&mailbox, 2, [hello("k3h9x0qa")]);
        let wait = until(&mut game, &mut host, &mailbox, |m| m["t"] == "welcome");
        assert_eq!(wait["error"]["code"], "not_ready");
        // No heartbeat from here on, so any status from BouBou is its immediate one.
        game.beat += Duration::from_secs(60);

        let mut latest = status("k3h9x0qa", 2, 1);
        latest["paused"] = json!(paused);
        app(&mailbox, 2, [latest]);
        game.tick_with(&mut host, false).unwrap();
        if !paused {
            // The next status is overdue, but the link is still open.
            let epoch = game.link.epoch.as_mut().unwrap();
            epoch.game.as_mut().unwrap().at = Instant::now() - STALE - Duration::from_millis(1);
        }
        assert!(game.configuring() && game.reserved().is_some() && !game.eligible());
        // The runner confirms the session only now.
        host.withheld = false;
        let ready = until(&mut game, &mut host, &mailbox, |m| m["text"] == true);
        assert_eq!((&ready["e"], &ready["b"]), (&wait["e"], &wait["b"]));
        assert!(ready["s"].as_u64() > wait["s"].as_u64());
        assert_eq!(ready["decision_model"], "disabled");

        // The game, now paused in both cases, acknowledges it and sends its first turn.
        let ack = ready["s"].as_u64().unwrap();
        let mut seen = status("k3h9x0qa", 3, ack);
        seen["paused"] = json!(true);
        app(&mailbox, 2, [seen, turn(4)]);
        for _ in 0..3 {
            game.tick_with(&mut host, false).unwrap();
        }
        assert!(game.link.epoch.as_ref().unwrap().sent.is_empty());

        // BouBou's immediate status and the reply wait until it resumes.
        let mut resumed = status("k3h9x0qa", 5, ack);
        resumed["gen"] = json!(1);
        app(&mailbox, 2, [resumed]);
        game.tick_with(&mut host, false).unwrap();
        // Keep it fresh, so that a slow machine does not hold the reply back.
        game.link.epoch.as_mut().unwrap().game.as_mut().unwrap().at += SILENT;
        answered_once(&mut game, &mut host, &mailbox, 5);
        assert_eq!(host.restarts, [true]);
        let updates = host.sent.iter().filter(|e| e["type"] == "session.update");
        assert_eq!(updates.count(), 1);
    }
}
