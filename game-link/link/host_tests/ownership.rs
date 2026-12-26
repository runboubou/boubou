use super::*;

#[test]
fn desktop_lease_tracks_same_folder_epochs_and_waits_for_retirement() {
    for version in [1, 2] {
        let a = Mailbox::new();
        let b = Mailbox::new();
        let canonical_a = a.0.canonicalize().unwrap();
        let canonical_b = b.0.canonicalize().unwrap();
        let mut group = desktop::DesktopGroup::new(vec![a.0.join("."), b.0.clone()], |_| false);
        let mut waiting = Scripted {
            loading: true,
            ..Scripted::default()
        };
        let send = |mailbox: &Mailbox, mut value: Value| {
            value["v"] = json!(version);
            mailbox.app(&[value]);
        };
        let poll = |group: &mut desktop::DesktopGroup, host: &mut Scripted| {
            group
                .poll(|game, _| {
                    game.tick_with(host, false)?;
                    Ok(None::<()>)
                })
                .unwrap();
        };

        send(&a, hello("k3h9x0qa"));
        poll(&mut group, &mut waiting);
        assert_eq!(group.selected_lease(), None);
        send(&a, status("k3h9x0qa", 2, 0));
        poll(&mut group, &mut waiting);
        assert_eq!(group.selected_lease(), Some((canonical_a.as_path(), true)));

        send(&a, hello("k3h9x0qb"));
        poll(&mut group, &mut waiting);
        assert_eq!(group.selected_lease(), Some((canonical_a.as_path(), false)));
        let mut paused = status("k3h9x0qb", 2, 0);
        paused["paused"] = json!(true);
        send(&a, paused);
        poll(&mut group, &mut waiting);
        assert_eq!(group.selected_lease(), Some((canonical_a.as_path(), false)));
        send(&a, status("k3h9x0qb", 3, 0));
        poll(&mut group, &mut waiting);
        assert_eq!(group.selected_lease(), Some((canonical_a.as_path(), true)));

        send(&b, hello("k3h9x0qc"));
        poll(&mut group, &mut waiting);
        send(&b, status("k3h9x0qc", 2, 0));
        poll(&mut group, &mut waiting);
        assert_eq!(group.selected_lease(), Some((canonical_a.as_path(), true)));
        group
            .poll(|game, selected| {
                if selected.is_some() {
                    game.link.epoch.as_mut().unwrap().heard =
                        Instant::now() - SILENT - Duration::from_secs(1);
                }
                game.tick_with(&mut waiting, false)?;
                Ok(None::<()>)
            })
            .unwrap();
        assert_eq!(group.selected_lease(), None);
        poll(&mut group, &mut waiting);
        assert_eq!(group.selected_lease(), Some((canonical_b.as_path(), true)));
    }
}

#[test]
fn desktop_lease_rejects_a_new_refused_epoch() {
    let a = Mailbox::new();
    let mut group = desktop::DesktopGroup::new(vec![a.0.clone()], |_| false);
    let mut waiting = Scripted {
        loading: true,
        ..Scripted::default()
    };
    let poll = |group: &mut desktop::DesktopGroup, host: &mut Scripted| {
        group
            .poll(|game, _| {
                game.tick_with(host, false)?;
                Ok(None::<()>)
            })
            .unwrap();
    };
    a.app(&[hello("k3h9x0qa")]);
    poll(&mut group, &mut waiting);
    a.app(&[status("k3h9x0qa", 2, 0)]);
    poll(&mut group, &mut waiting);
    assert!(group.selected_lease().is_some());
    let mut refused = hello("k3h9x0qb");
    refused["v"] = json!(VERSION + 2);
    a.app(&[refused]);
    poll(&mut group, &mut waiting);
    assert_eq!(group.selected_lease(), None);
}

/// Setup must leave such a game alone, although no runner has started for it.
#[test]
fn a_game_that_pauses_before_it_gets_the_runner_holds_the_desktop() {
    let mailbox = Mailbox::new();
    let mut group = desktop::DesktopGroup::new(vec![mailbox.0.clone()], |_| false);
    let mut host = Scripted::default();
    mailbox.app(&[hello("k3h9x0qa")]);
    group_tick(&mut group, &mut host, false).unwrap();
    assert!(!group.holds());
    let mut paused = status("k3h9x0qa", 2, 0);
    paused["paused"] = json!(true);
    mailbox.app(&[paused]);
    group_tick(&mut group, &mut host, false).unwrap();
    assert_eq!(group.selected_lease(), None);
    assert!(group.holds());
    group
        .poll(|game, _| {
            game.link.epoch.as_mut().unwrap().heard = Instant::now() - SILENT * 2;
            Ok(None::<()>)
        })
        .unwrap();
    group_tick(&mut group, &mut host, false).unwrap();
    assert!(!group.holds());
}

/// Going through the main menu to load a save takes longer than `SILENT`.
#[test]
fn a_quiet_game_that_still_runs_keeps_the_runner_for_its_next_save() {
    for version in [1, 2] {
        let mailbox = Mailbox::new();
        let folder = mailbox.0.canonicalize().unwrap();
        let mut group =
            desktop::DesktopGroup::new(vec![mailbox.0.clone()], |app| app == App::Named("example"));
        let mut host = Scripted::default();
        app(&mailbox, version, [hello("k3h9x0qa")]);
        group_tick(&mut group, &mut host, false).unwrap();
        app(&mailbox, version, [status("k3h9x0qa", 2, 0)]);
        for _ in 0..2 {
            group_tick(&mut group, &mut host, false).unwrap();
        }
        assert_eq!(host.restarts, [true]);

        let mut tick = |group: &mut desktop::DesktopGroup, expire| {
            group_tick(group, &mut host, expire).unwrap();
            let (kept, eligible) = group.selected_lease().expect("the runner stays");
            assert_eq!(kept, folder);
            eligible
        };
        assert!(!tick(&mut group, true), "its session ends");
        assert!(!tick(&mut group, false));
        // The save starts with a long pause.
        let mut paused = status("k3h9x0qb", 2, 0);
        paused["paused"] = json!(true);
        for line in [hello("k3h9x0qb"), paused] {
            app(&mailbox, version, [line]);
            assert!(!tick(&mut group, false));
            group.kept.as_mut().unwrap().1 = Instant::now();
        }
        assert!(!tick(&mut group, false));
        app(&mailbox, version, [status("k3h9x0qb", 3, 0)]);
        assert!(tick(&mut group, false));
        tick(&mut group, false);
        assert_eq!(host.restarts, [true, false, true]);
    }
}

#[test]
fn a_kept_runner_is_released_when_nobody_can_come_back_for_it() {
    for reason in ["ended", "late", "other", "refused", "stuck"] {
        let (a, b) = (Mailbox::new(), Mailbox::new());
        let runs = Arc::new(AtomicBool::new(true));
        let still = Arc::clone(&runs);
        let folders = vec![a.0.clone(), b.0.clone()];
        let mut group = desktop::DesktopGroup::new(folders, move |_| still.load(Ordering::Relaxed));
        let mut host = Scripted::default();
        let mut look = |group: &mut _, expire| group_tick(group, &mut host, expire).unwrap();
        a.app(&[hello("k3h9x0qa")]);
        look(&mut group, false);
        a.app(&[status("k3h9x0qa", 2, 0)]);
        look(&mut group, false);
        if reason == "stuck" {
            // The game is there, but the runner no longer answers. The next one may.
            group
                .poll(|game, _| {
                    game.link.close("the runner did not acknowledge a request");
                    Ok(None::<()>)
                })
                .unwrap();
            assert_eq!(group.selected_lease(), None, "{reason}");
            continue;
        }
        look(&mut group, true);
        assert!(group.selected_lease().is_some(), "{reason}");
        let mut next = None;
        match reason {
            "ended" => runs.store(false, Ordering::Relaxed),
            "late" => group.kept.as_mut().unwrap().1 = Instant::now(),
            "refused" => {
                let mut refused = hello("k3h9x0qb");
                refused["v"] = json!(VERSION + 2);
                a.app(&[refused]);
            }
            _ => {
                b.app(&[hello("k3h9x0qc")]);
                look(&mut group, false);
                b.app(&[status("k3h9x0qc", 2, 0)]);
                next = Some(b.0.canonicalize().unwrap());
            }
        }
        look(&mut group, false);
        let lease = group.selected_lease().map(|(folder, _)| folder);
        assert_eq!(lease, next.as_deref(), "{reason}");
    }
}

#[test]
fn a_quiet_game_is_let_go_sooner_once_its_program_has_ended() {
    // Whether its program was seen and still runs, for how long it was quiet, and if the link closes.
    for (seen, runs, quiet, closes) in [
        (true, false, 2_500, true),
        (true, false, 1_000, false),
        (true, true, 2_500, false),
        (true, true, 5_500, true),
        // BouBou cannot recognize this program.
        (false, false, 2_500, false),
        (false, false, 5_500, true),
    ] {
        let mailbox = Mailbox::new();
        let running = Arc::new(AtomicBool::new(seen));
        let still = Arc::clone(&running);
        let mut group = desktop::DesktopGroup::new(vec![mailbox.0.clone()], move |_| {
            still.load(Ordering::Relaxed)
        });
        let mut host = Scripted::default();
        for line in [hello("k3h9x0qa"), status("k3h9x0qa", 2, 0)] {
            mailbox.app(&[line]);
            group_tick(&mut group, &mut host, false).unwrap();
        }
        group_tick(&mut group, &mut host, false).unwrap();
        running.store(runs, Ordering::Relaxed);
        group
            .poll(|game, _| {
                game.link.epoch.as_mut().unwrap().heard -= Duration::from_millis(quiet);
                Ok(None::<()>)
            })
            .unwrap();
        group_tick(&mut group, &mut host, false).unwrap();
        let mut open = None;
        group
            .poll(|game, _| {
                open = Some(game.link.epoch.is_some());
                Ok(None::<()>)
            })
            .unwrap();
        assert_eq!(open, Some(!closes), "{seen} {runs} {quiet}");
        // Only a game that still runs keeps the runner for its next save.
        assert_eq!(
            group.selected_lease().is_some(),
            !closes || runs,
            "{seen} {runs} {quiet}"
        );
    }
}

#[test]
fn a_waiting_game_that_went_quiet_during_the_handoff_does_not_start_the_runner() {
    for version in [1, 2] {
        // In milliseconds: how long BouBou does not look, and the time on the status that B
        // writes meanwhile.
        for (gap, unread, starts) in [
            (5_400, Some(-5_300), false),
            (2_600, Some(-2_500), false),
            (2_600, None, false),
            (5_400, Some(0), true),
            // The clock was set back. Nothing shows how old the status is.
            (5_400, Some(3_600_000), false),
        ] {
            let (a, b) = (Mailbox::new(), Mailbox::new());
            let mut group = desktop::DesktopGroup::new(vec![a.0.clone(), b.0.clone()], |_| false);
            let mut host = Scripted::default();
            let mut look = |group: &mut _, expire| group_tick(group, &mut host, expire).unwrap();
            for (mailbox, epoch) in [(&a, "k3h9x0qa"), (&b, "k3h9x0qb")] {
                app(mailbox, version, [hello(epoch)]);
                look(&mut group, false);
                app(mailbox, version, [status(epoch, 2, 0)]);
                look(&mut group, false);
            }
            // A leaves. BouBou stops its runner and looks at no mailbox meanwhile.
            look(&mut group, true);
            assert_eq!(group.selected_lease(), None);
            group
                .poll(|game, _| {
                    away(game, gap);
                    Ok(None::<()>)
                })
                .unwrap();
            if let Some(ms) = unread {
                app(&b, version, [status("k3h9x0qb", 3, 0)]);
                b.date(ms);
            }

            look(&mut group, false);
            let folder = b.0.canonicalize().unwrap();
            let lease = Some((folder.as_path(), true));
            let case = format!("v{version}, unread {unread:?}");
            assert_eq!(group.selected_lease(), lease.filter(|_| starts), "{case}");
            if starts {
                continue;
            }
            // B was only slow.
            for (s, paused) in [(4, true), (5, false)] {
                let mut fresh = status("k3h9x0qb", s, 0);
                fresh["paused"] = json!(paused);
                app(&b, version, [fresh]);
                look(&mut group, false);
                assert_eq!(group.selected_lease(), lease.filter(|_| !paused), "{case}");
            }
        }
    }
}

/// The clock of a network folder can be wrong.
#[test]
fn a_waiting_game_whose_file_time_is_always_wrong_still_gets_the_runner() {
    for version in [1, 2] {
        for ms in [-3_600_000, 3_600_000] {
            let mailbox = Mailbox::new();
            let (mut game, mut host) = waiting(&mailbox);
            app(&mailbox, version, [hello("k3h9x0qa")]);
            game.tick_with(&mut host, false).unwrap();
            app(&mailbox, version, [status("k3h9x0qa", 2, 0)]);
            mailbox.date(ms);
            game.tick_with(&mut host, false).unwrap();
            assert!(game.eligible(), "v{version}, {ms}");

            // Reading the file again does not make an old status fresh.
            away(&mut game, 3_000);
            game.tick_with(&mut host, false).unwrap();
            mailbox.date(ms / 2);
            game.tick_with(&mut host, false).unwrap();
            assert!(!game.eligible(), "v{version}, {ms}");
        }
    }
}

#[test]
fn a_linked_game_is_answered_after_a_gap_even_if_its_file_looks_old() {
    for version in [1, 2] {
        let mailbox = Mailbox::new();
        let mut host = Scripted::default();
        let mut game = Game::new(vec![mailbox.0.clone()], Ready::windows(false)).unwrap();
        app(&mailbox, version, [hello("k3h9x0qa")]);
        let welcome = until(&mut game, &mut host, &mailbox, |m| m["text"] == true);
        let ack = welcome["s"].as_u64().unwrap();
        // BouBou does not look for ten seconds, as when the computer sleeps.
        app(&mailbox, version, [status("k3h9x0qa", 2, ack), turn(3)]);
        mailbox.date(-3_600_000);
        away(&mut game, 10_000);
        answered_once(&mut game, &mut host, &mailbox, 3);
        assert_eq!(host.restarts, [true]);
    }
}

#[test]
fn desktop_group_keeps_owner_and_hands_over_after_it_leaves() {
    for version in [1, 2] {
        let a = Mailbox::new();
        let b = Mailbox::new();
        let mut group =
            desktop::DesktopGroup::new(vec![a.0.clone(), a.0.join("."), b.0.clone()], |_| false);
        let mut host = Scripted::default();
        let send = |mailbox: &Mailbox, mut value: Value| {
            value["v"] = json!(version);
            mailbox.app(&[value]);
        };
        let wait_for = |group: &mut desktop::DesktopGroup,
                        host: &mut Scripted,
                        mailbox: &Mailbox,
                        wanted: &dyn Fn(&Value) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                group_tick(group, host, false).unwrap();
                if let Some(found) = mailbox.host().into_iter().find(|m| wanted(m)) {
                    break found;
                }
                assert!(Instant::now() < deadline, "{:?}", mailbox.host());
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        send(&a, hello("k3h9x0qa"));
        let pending = wait_for(&mut group, &mut host, &a, &|m| m["t"] == "welcome");
        assert_eq!(pending["error"]["code"], "not_ready");
        for _ in 0..5 {
            group_tick(&mut group, &mut host, false).unwrap();
        }
        assert!(host.restarts.is_empty());
        let mut paused = status("k3h9x0qa", 2, 1);
        paused["paused"] = json!(true);
        send(&a, paused);
        wait_for(&mut group, &mut host, &a, &|m| {
            m["t"] == "status" && m["ack"] == 2
        });
        assert!(host.restarts.is_empty());
        send(&a, status("k3h9x0qa", 3, 1));
        let welcome = wait_for(&mut group, &mut host, &a, &|m| {
            m["t"] == "welcome" && m["text"] == true
        });
        assert!(welcome["s"].as_u64() > pending["s"].as_u64());
        assert_eq!(host.restarts, [true]);

        fs::write(b.0.join("to_boubou.txt"), "{").unwrap();
        group_tick(&mut group, &mut host, false).unwrap();
        assert_eq!(host.restarts, [true]);
        fs::write(b.0.join("to_boubou.txt"), "").unwrap();
        send(&b, hello("k3h9x0qa"));
        let busy = wait_for(&mut group, &mut host, &b, &|m| {
            m["t"] == "welcome" && m["error"]["fix"] == "BouBou is in use."
        });
        assert_eq!(busy["error"]["code"], "not_ready");
        send(&b, status("k3h9x0qa", 2, 1));
        wait_for(&mut group, &mut host, &b, &|m| {
            m["t"] == "status" && m["ack"] == 2
        });
        send(
            &a,
            json!({"e":"k3h9x0qa","s":4,"t":"turn","id":"g1","gen":1,"input":"Hi.","state":{},"offered":[]}),
        );
        let reply = wait_for(&mut group, &mut host, &a, &|m| {
            m["t"] == "say" && m["final"] == true
        });
        assert_eq!(
            (&reply["turn"], &reply["text"]),
            (&json!("g1"), &json!("Hello."))
        );
        assert!(!b.host().iter().any(|message| message["t"] == "say"));
        assert_eq!(host.restarts, [true]);
        group_tick(&mut group, &mut host, true).unwrap();
        assert_eq!(host.restarts, [true, false]);
        host.events.push_back(json!({
            "type": "response.output_audio_transcript.delta", "response_id": "reply",
            "item_id": "said", "output_index": 0, "content_index": 0, "delta": "Old reply."
        }));
        let next = wait_for(&mut group, &mut host, &b, &|m| {
            m["t"] == "welcome" && m["text"] == true
        });
        assert_eq!(next["e"], "k3h9x0qa");
        assert_eq!(host.restarts, [true, false, true]);
        assert!(!b.host().iter().any(|message| message["t"] == "say"));
        assert!(!host.shown.concat().contains("Old reply."));
    }
}

/// Two mailboxes in one `Game`, with an app in the first that has the conversation, or was told to
/// wait for the runner.
fn owned(loading: bool) -> (Mailbox, Mailbox, Game, Scripted) {
    let (a, b) = (Mailbox::new(), Mailbox::new());
    let ready = if loading {
        Ready::waiting()
    } else {
        Ready::windows(false)
    };
    let mut game = Game::new(vec![a.0.clone(), b.0.clone()], ready).unwrap();
    let mut host = Scripted {
        loading,
        ..Scripted::default()
    };
    a.app(&[hello("k3h9x0qa")]);
    let welcome = until(&mut game, &mut host, &a, |m| m["t"] == "welcome");
    a.app(&[status("k3h9x0qa", 2, welcome["s"].as_u64().unwrap())]);
    game.tick_with(&mut host, false).unwrap();
    assert_eq!(game.reserved(), Some("k3h9x0qa"));
    (a, b, game, host)
}

/// Writes B's hello again, so that its file is the newest.
fn knock(b: &Mailbox) {
    b.app(&[hello("m4j0y1rb")]);
    b.date(1_000);
}

#[test]
fn a_live_game_keeps_the_conversation_while_another_says_hello() {
    for loading in [false, true] {
        let (a, b, mut game, mut host) = owned(loading);
        let restarts = host.restarts.clone();
        let mut look = |game: &mut Game, ms| {
            away(game, ms);
            knock(&b);
            game.tick_with(&mut host, false).unwrap();
            assert_eq!(game.reserved(), Some("k3h9x0qa"), "loading: {loading}");
            assert_eq!(host.restarts, restarts);
            assert!(!a.host().is_empty() && b.host().is_empty());
        };
        // Both write every second, and the game is paused for a minute.
        for s in 3..63 {
            let mut paused = status("k3h9x0qa", s, 1);
            paused["paused"] = json!(true);
            a.app(&[paused]);
            look(&mut game, 1_000);
        }
        // It stalls, and its file is missing for a moment.
        look(&mut game, 3_000);
        let file = a.0.join("to_boubou.txt");
        fs::rename(&file, a.0.join("moved")).unwrap();
        look(&mut game, 0);
        fs::rename(a.0.join("moved"), &file).unwrap();
        a.app(&[status("k3h9x0qa", 63, 1)]);
        look(&mut game, 0);
        assert!(game.eligible());
    }
}

#[test]
fn another_game_links_once_the_epoch_of_the_first_ends() {
    for folder_gone in [false, true] {
        let (a, b, mut game, mut host) = owned(false);
        if folder_gone {
            // The writer may still be busy in it, so it is moved and not removed.
            move_folder(&a.0, &b.0.join("gone"));
        }
        knock(&b);
        game.tick_with(&mut host, false).unwrap();
        assert_eq!(game.link.session(), Some("k3h9x0qa"));
        away(&mut game, SILENT.as_millis() as u64);
        until(&mut game, &mut host, &b, |m| {
            m["t"] == "welcome" && m["e"] == "m4j0y1rb"
        });
        assert_eq!(game.link.session(), Some("m4j0y1rb"));
        assert_eq!(host.restarts, [true, false, true]);
    }
}

#[test]
fn a_new_epoch_of_the_live_game_restarts_at_once_while_another_says_hello() {
    let (a, b, mut game, mut host) = owned(false);
    knock(&b);
    a.app(&[hello("p8d2w6mf")]);
    game.tick_with(&mut host, false).unwrap();
    assert_eq!(game.link.session(), Some("p8d2w6mf"));
    assert_eq!(host.restarts, [true, true]);
}

#[test]
fn a_refused_game_does_not_keep_another_waiting() {
    let (a, b) = (Mailbox::new(), Mailbox::new());
    let mut host = Scripted::default();
    let mut game = Game::new(vec![a.0.clone(), b.0.clone()], Ready::windows(false)).unwrap();
    app(&a, VERSION + 2, [hello("k3h9x0qa")]);
    let welcome = until(&mut game, &mut host, &a, |m| m["t"] == "welcome");
    assert_eq!(welcome["error"]["code"], "update_boubou");
    app(&a, VERSION, [status("k3h9x0qa", 2, 1)]);
    game.tick_with(&mut host, false).unwrap();
    assert!(game.link.epoch.as_ref().unwrap().game.is_some());
    knock(&b);
    until(&mut game, &mut host, &b, |m| m["text"] == true);
    assert_eq!(game.link.session(), Some("m4j0y1rb"));
}

#[test]
fn a_welcomed_game_that_sends_no_status_soon_yields_to_another() {
    for loading in [false, true] {
        let (a, b) = (Mailbox::new(), Mailbox::new());
        let ready = if loading {
            Ready::waiting()
        } else {
            Ready::windows(false)
        };
        let mut host = Scripted {
            loading,
            ..Scripted::default()
        };
        let mut game = Game::new(vec![a.0.clone(), b.0.clone()], ready).unwrap();
        a.app(&[hello("k3h9x0qa")]);
        until(&mut game, &mut host, &a, |m| m["t"] == "welcome");
        // Even a game that polls once a second has had time to answer by then.
        for (ms, epoch) in [(1_000, "k3h9x0qa"), (1_000, "m4j0y1rb")] {
            away(&mut game, ms);
            knock(&b);
            game.tick_with(&mut host, false).unwrap();
            assert_eq!(game.link.epoch.as_ref().unwrap().e, epoch, "{loading}");
        }
        until(&mut game, &mut host, &b, |m| m["t"] == "welcome");
    }
}

/// Both talked with an earlier BouBou, so each first sees the new boot and starts over.
#[test]
fn one_of_two_games_live_at_startup_becomes_the_lasting_owner() {
    let (a, b) = (Mailbox::new(), Mailbox::new());
    let mut host = Scripted::default();
    let mut game = Game::new(vec![a.0.clone(), b.0.clone()], Ready::windows(false)).unwrap();
    for (n, (mailbox, epoch)) in [(&a, "k3h9x0qa"), (&b, "k3h9x0qb")].into_iter().enumerate() {
        mailbox.app(&[hello(epoch), status(epoch, 7, 5)]);
        mailbox.date(1_000 * n as i64);
        until(&mut game, &mut host, mailbox, |m| m["b"].is_string());
        assert_eq!(game.reserved(), None);
    }
    a.app(&[hello("p8d2w6mf")]);
    a.date(2_000);
    until(&mut game, &mut host, &a, |m| m["text"] == true);
    // B writes before A has read its welcome.
    b.app(&[status("k3h9x0qb", 8, 5)]);
    b.date(3_000);
    game.tick_with(&mut host, false).unwrap();
    a.app(&[status("p8d2w6mf", 2, 1)]);
    a.date(2_000);
    game.tick_with(&mut host, false).unwrap();
    assert_eq!(game.reserved(), Some("p8d2w6mf"));
    for s in 4..9 {
        b.app(&[status("k3h9x0qb", 5 + s, 5), hello("m4j0y1rb")]);
        b.date(3_000);
        game.tick_with(&mut host, false).unwrap();
        a.app(&[status("p8d2w6mf", s, 1)]);
        game.tick_with(&mut host, false).unwrap();
        assert_eq!(game.reserved(), Some("p8d2w6mf"));
    }
    assert_eq!(host.restarts, [true]);
}

/// One left by a game that quit stays closed. One that only stood still goes on.
#[test]
fn an_old_file_opens_nothing_until_a_game_writes_to_it() {
    for (left, next) in [
        (
            vec![hello("k3h9x0qa"), status("k3h9x0qa", 2, 1)],
            "m4j0y1rb",
        ),
        // BouBou never answered this hello, so the game repeats it.
        (vec![hello("k3h9x0qa")], "k3h9x0qa"),
    ] {
        let mailbox = Mailbox::new();
        mailbox.app(&left);
        fs::OpenOptions::new()
            .append(true)
            .open(mailbox.0.join("to_boubou.txt"))
            .and_then(|file| file.set_modified(SystemTime::now() - 2 * SILENT))
            .unwrap();
        let left_for_game = mailbox.0.join("to_game.json");
        fs::write(&left_for_game, "[{}]\n").unwrap();
        let (mut game, mut host) = waiting(&mailbox);
        for _ in 0..3 {
            game.tick_with(&mut host, false).unwrap();
            assert!(game.link.epoch.is_none());
        }
        // What an earlier BouBou left for the game is cleared.
        let deadline = Instant::now() + Duration::from_secs(5);
        while fs::read(&left_for_game).unwrap() != b"[]\n" {
            assert!(Instant::now() < deadline);
            game.tick_with(&mut host, false).unwrap();
            assert!(game.link.epoch.is_none());
            std::thread::sleep(Duration::from_millis(5));
        }
        mailbox.app(&[hello(next)]);
        until(&mut game, &mut host, &mailbox, |m| {
            m["t"] == "welcome" && m["e"] == next
        });
    }
}

/// A game linked by an earlier BouBou stood still, and now writes on in its old epoch.
#[test]
fn a_game_that_stood_still_and_writes_on_sees_only_a_new_boot() {
    let mailbox = Mailbox::new();
    let turn = |s: u64| {
        json!({"v": 1, "e": "k3h9x0qa", "s": s, "t": "turn", "id": format!("g{s}"), "gen": s,
            "input": "Old.", "state": {}, "offered": []})
    };
    mailbox.app(&[hello("k3h9x0qa"), status("k3h9x0qa", 2, 1), turn(3)]);
    mailbox.date(-2 * SILENT.as_millis() as i64);
    let (mut game, mut host) = waiting(&mailbox);
    for _ in 0..3 {
        game.tick_with(&mut host, false).unwrap();
    }
    assert!(mailbox.host().iter().all(|m| m["b"].is_null()));
    mailbox.app(&[status("k3h9x0qa", 4, 1), turn(5)]);
    until(&mut game, &mut host, &mailbox, |m| m["b"].is_string());
    for _ in 0..5 {
        game.tick_with(&mut host, false).unwrap();
    }
    assert!(game.link.session().is_none());
    assert!(mailbox.host().iter().all(|m| m["t"] != "say"));
    assert!(host.sent.is_empty() && host.played.is_empty());
    // Only a new epoch opens a session.
    mailbox.app(&[hello("m4j0y1rb")]);
    until(&mut game, &mut host, &mailbox, |m| {
        m["t"] == "welcome" && m["e"] == "m4j0y1rb"
    });
}

#[test]
fn only_the_latest_epoch_of_this_boot_stops_waiting() {
    let welcomed = |epoch: &'static str| {
        move |m: &Value| m["t"] == "welcome" && m["e"] == epoch && m["text"] == true
    };
    // The game loads another save while the runner loads.
    let mailbox = Mailbox::new();
    let (mut game, mut host) = waiting(&mailbox);
    for epoch in ["k3h9x0qa", "m4j0y1rb"] {
        mailbox.app(&[hello(epoch)]);
        until(&mut game, &mut host, &mailbox, |m| {
            m["t"] == "welcome" && m["e"] == epoch
        });
    }
    host.loading = false;
    game.activate(Ready::windows(false));
    until(&mut game, &mut host, &mailbox, welcomed("m4j0y1rb"));
    assert_eq!(host.restarts, [true]);

    // An epoch that talked with an earlier BouBou, and one refused for another reason.
    let mut newer = hello("k3h9x0qa");
    newer["v"] = json!(VERSION + 2);
    for lines in [
        vec![hello("k3h9x0qa"), status("k3h9x0qa", 7, 3)],
        vec![newer],
    ] {
        let mailbox = Mailbox::new();
        let (mut game, mut host) = waiting(&mailbox);
        mailbox.app(&lines);
        until(&mut game, &mut host, &mailbox, |m| m["t"] == "welcome");
        host.loading = false;
        game.activate(Ready::windows(false));
        game.tick_with(&mut host, false).unwrap();
        assert!(!game.linked() && host.restarts.is_empty());
        // Its next epoch needs no wait.
        mailbox.app(&[hello("m4j0y1rb")]);
        until(&mut game, &mut host, &mailbox, welcomed("m4j0y1rb"));
    }
}

/// The desktop's menu shows this.
#[test]
fn a_desktop_game_is_connected_from_its_answer_until_its_conversation_ends() {
    for version in [1, 2] {
        let mailbox = Mailbox::new();
        let mut group = desktop::DesktopGroup::new(vec![mailbox.0.clone()], |_| false);
        let mut host = Scripted::default();
        let mut until = |group: &mut desktop::DesktopGroup,
                         done: &dyn Fn(&desktop::DesktopGroup) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !done(group) {
                assert!(Instant::now() < deadline, "{:?}", mailbox.host());
                group_tick(group, &mut host, false).unwrap();
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let welcomed = |epoch: &str, ready: bool, after: u64| {
            mailbox.host().iter().any(|m| {
                m["e"] == epoch && m["s"].as_u64() > Some(after) && m["text"].is_null() != ready
            })
        };
        let pause = |mut status: Value| {
            status["paused"] = json!(true);
            status
        };
        let paused =
            |group: &desktop::DesktopGroup| matches!(group.selected_lease(), Some((_, false)));
        // The second save takes over from the first.
        for epoch in ["k3h9x0qa", "m4j0y1rb"] {
            app(&mailbox, version, [hello(epoch)]);
            until(&mut group, &|_| welcomed(epoch, false, 0));
            assert_eq!(group.connected(), None, "told to wait");
            app(&mailbox, version, [status(epoch, 2, 1)]);
            until(&mut group, &|_| welcomed(epoch, true, 0));
            assert_eq!(group.connected(), None, "ready, but no answer yet");
            let s = ready(&mailbox).unwrap();
            app(&mailbox, version, [pause(status(epoch, 3, s))]);
            until(&mut group, &paused);
            assert_eq!(group.connected(), None, "paused in its answer");
            app(&mailbox, version, [status(epoch, 4, s)]);
            until(&mut group, &|group| group.connected().is_some());
            assert_eq!(group.connected(), Some(App::Named("example")));

            // Neither a pause nor a newer welcome undoes the answer, nor three silent seconds.
            app(&mailbox, version, [pause(status(epoch, 5, s))]);
            until(&mut group, &paused);
            assert_eq!(group.connected(), Some(App::Named("example")));
            group
                .poll(|game, _| {
                    let epoch = game.link.epoch.as_mut().unwrap();
                    epoch.queue(Body::Welcome(epoch.welcome.clone()));
                    away(game, 3_000);
                    Ok(None::<()>)
                })
                .unwrap();
            until(&mut group, &|_| welcomed(epoch, true, s));
            assert_eq!(group.connected(), Some(App::Named("example")));
        }
        group_tick(&mut group, &mut host, true).unwrap();
        assert_eq!(group.connected(), None, "silent for more than five seconds");
    }
}
