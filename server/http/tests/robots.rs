use super::*;

#[test]
fn concurrent_starts_merge_only_remembered_approvals_in_a_private_file() {
    let cache = cache();
    let first = Approvals::load(&cache);
    let second = Approvals::load(&cache);
    let other = Robot::realtime([10, 0, 0, 9].into(), true);
    first.record(other, Decision::UntilExit, || true).unwrap();
    second.record(other, Decision::Deny, || true).unwrap();
    thread::scope(|scope| {
        scope.spawn(|| first.record(WS, Decision::Remember, || true).unwrap());
        scope.spawn(|| second.record(WSS, Decision::Remember, || true).unwrap());
    });
    let file = cache.join("serve/grants.json");
    assert_eq!(
        fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let bytes = fs::read(&file).unwrap();
    let mut stored: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    for grant in stored["grants"].as_array_mut().unwrap() {
        let generation = grant.as_object_mut().unwrap().remove("generation").unwrap();
        assert!(generation.as_u64().unwrap() > 0);
    }
    assert_eq!(
        stored,
        serde_json::json!({"version": 2, "grants": [
            {"scope": "realtime", "peer": ROBOT, "transport": "ws"},
            {"scope": "realtime", "peer": ROBOT, "transport": "wss"}
        ]})
    );
    let later = Approvals::load(&cache);
    assert_eq!(later.get(other), None);
    for robot in [WS, WSS] {
        assert_eq!(later.get(robot), Some(Decision::Remember));
    }
    // The last caller can leave while another start holds the cache lock.
    assert!(later.record(other, Decision::Remember, || false).is_err());
    assert_eq!(later.get(other), None);
    assert_eq!(fs::read(file).unwrap(), bytes);
    assert!(!cache.join("serve/grants.partial").exists());
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn a_robot_that_leaves_while_its_retry_is_checked_gets_no_temporary_decision() {
    let (door, _) = local();
    for choice in [Decision::UntilExit, Decision::Deny] {
        let (answer, replies) = mpsc::channel();
        let join = |connected| {
            door.console.asks.join(
                WS,
                Waiter {
                    until: Instant::now() + ASKING,
                    connected,
                    answer: answer.clone(),
                },
            );
        };
        let connected = Arc::new(AtomicBool::new(true));
        let first = connected.clone();
        join(Box::new(move || first.load(Ordering::SeqCst)));
        let ask = question(&door);
        // Both connections close after the first passed its individual check.
        join(Box::new(move || {
            connected.store(false, Ordering::SeqCst);
            false
        }));
        door.settle(ask, &AtomicBool::new(false), || Ok(Some(choice)))
            .unwrap();
        assert_eq!(door.console.approvals.get(WS), None);
        assert!(replies.try_recv().unwrap().is_none());
    }
}

#[test]
fn an_expired_approval_frees_the_terminal_while_the_cache_is_locked() {
    let cache = cache();
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let (door, link) = lan(&cache, offers(server.local_addr().unwrap()), false);
    let mut client = robot_stream(&cache, &link, true);
    write!(client, "GET /v1/realtime HTTP/1.1\r\n{UPGRADE}\r\n").unwrap();
    let ask = question(&door);
    let lock = hold(&cache.join("serve")).unwrap();
    let (done, finished) = mpsc::channel();
    thread::scope(|scope| {
        let other = scope.spawn(move || {
            let result = finished.recv_timeout(ASKING + Duration::from_secs(2));
            drop(lock);
            result
        });
        door.settle(ask, &AtomicBool::new(false), || {
            Ok(Some(Decision::Remember))
        })
        .unwrap();
        let _ = done.send(());
        other
            .join()
            .unwrap()
            .expect("Still waiting on the cache lock");
    });
    api_refusal(&exchange(client, ""), 403, "device_denied");
    assert_eq!(door.console.approvals.get(WSS), None);
    assert!(!cache.join("serve/grants.json").exists());
    server.set_nonblocking(true).unwrap();
    assert_eq!(server.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn damaged_unknown_or_exposed_approval_files_are_ignored_and_preserved() {
    let cache = cache();
    fs::create_dir_all(cache.join("serve")).unwrap();
    let file = cache.join("serve/grants.json");
    let grant = r#"{"peer":"192.168.1.7","transport":"ws","scope":"realtime"}"#;
    let saved = format!(r#"{{"version":1,"grants":[{grant}]}}"#);
    let mut current = serde_json::json!({"version": 2, "grants": [WS, WS]});
    current["grants"][0]["generation"] = 1.into();
    current["grants"][1]["generation"] = 2.into();
    for body in [
        "broken".into(),
        current.to_string(),
        serde_json::json!({"version": 3, "grants": []}).to_string(),
        format!("[1,[{grant}]]"),
        saved.replace(grant, r#"["realtime","192.168.1.7","ws"]"#),
        saved.replace("version\":1", "version\":2"),
        saved.replace("\"version\"", "\"version\":2,\"version\""),
        saved.replace("realtime", "speech"),
        saved.replace("\"ws\"", "\"other\""),
        saved.replace("\"ws\"", r#"{"ws":null}"#),
        saved.replace("192.168.1.7", "127.0.0.1"),
        saved.replace(grant, &format!("{grant},{{}}")),
        saved.replace("\"scope\"", "\"unknown\":true,\"scope\""),
        saved.clone(),
    ] {
        private(&file).unwrap().write_all(body.as_bytes()).unwrap();
        if body == saved {
            fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        }
        let approvals = Approvals::load(&cache);
        assert_eq!(approvals.get(WS), None, "{body}");
        assert!(
            approvals
                .startup(true)
                .join("\n")
                .contains("approvals ignored")
        );
        assert!(approvals.record(WSS, Decision::Remember, || true).is_err());
        assert_eq!(approvals.get(WSS), None);
        assert_eq!(fs::read_to_string(&file).unwrap(), body);
    }
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn robots_waiting_for_approval_are_capped_per_address_and_in_all() {
    let server = model_server();
    let stopped = AtomicBool::new(false);
    let cache = cache();
    let (door, link) = lan(&cache, offers(server), false);
    // Refused at once, without a question, where an asked robot waits out `ASKING`.
    let refused_at_once = |encrypted| {
        let started = Instant::now();
        assert_eq!(status(robot(&cache, &link, encrypted)), 403);
        assert!(
            started.elapsed() < ASKING,
            "The robot waited for a question"
        );
    };
    // One address shares four places over WS and WSS.
    let mut held: Vec<_> = [WS, WS, WSS, WS]
        .into_iter()
        .map(|robot| hold_question(&door.console.asks, robot).unwrap())
        .collect();
    assert!(hold_question(&door.console.asks, WSS).is_none());
    refused_at_once(false);
    assert_eq!(door.console.asks.pending().len(), 2);
    // Another address still gets its own question.
    let other = hold_question(&door.console.asks, OTHER).unwrap();
    // A place left by a robot that gave up lets the next one be asked.
    held.pop().unwrap().store(false, Ordering::SeqCst);
    thread::scope(|scope| {
        let visit = scope.spawn(|| robot(&cache, &link, false));
        let until = Instant::now() + ASKING;
        while door.console.asks.pending()[0].waiting.len() != 3 {
            assert!(Instant::now() < until, "The robot was not asked");
            thread::sleep(Duration::from_millis(2));
        }
        let ask = question(&door);
        assert_eq!(ask.1, WS);
        door.settle(ask, &stopped, || Ok(Some(Decision::UntilExit)))
            .unwrap();
        let mut socket = visit.join().unwrap().unwrap();
        assert_eq!(socket.read().unwrap().to_text().unwrap(), "created");
    });
    drop((held, other));
    door.console.asks.0.lock().unwrap().clear();
    // Robots from many addresses wait in at most half of the 32 connections.
    let many: Vec<_> = (1..=16)
        .map(|n| {
            let robot = Robot::realtime(Ipv4Addr::new(192, 168, 2, n), false);
            hold_question(&door.console.asks, robot).unwrap()
        })
        .collect();
    assert!(hold_question(&door.console.asks, OTHER).is_none());
    refused_at_once(true);
    many[0].store(false, Ordering::SeqCst);
    assert!(hold_question(&door.console.asks, OTHER).is_some());
    drop(many);
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn robots_keep_their_places_while_their_approval_is_saved() {
    let cache = cache();
    let (door, _) = lan(&cache, offers(model_server()), false);
    let stopped = AtomicBool::new(false);
    let other = |n| Robot::realtime(Ipv4Addr::new(192, 168, 2, n), false);
    // Four connections share the question to answer, and eleven robots wait behind it.
    let held: Vec<_> = (0..3)
        .map(|_| hold_question(&door.console.asks, WS).unwrap())
        .collect();
    let replies = queue_robot(&door, WS);
    for n in 1..=11 {
        hold_question(&door.console.asks, other(n)).unwrap();
    }
    let ask = question(&door);
    saving(&door, &cache, ask, &stopped, |asks| {
        // The address has used its four places, over WS and WSS together.
        assert!(hold_question(asks, WSS).is_none());
        // Another address gets the sixteenth place, and then there are none.
        hold_question(asks, other(12)).unwrap();
        assert!(hold_question(asks, other(13)).is_none());
        // A robot that leaves frees its place, and so does one that times out.
        held[0].store(false, Ordering::SeqCst);
        hold_question(asks, WSS).unwrap();
        assert!(hold_question(asks, WSS).is_none());
        asks.0.lock().unwrap()[0].waiting[0].until = Instant::now();
        hold_question(asks, WSS).unwrap();
        assert!(hold_question(asks, WSS).is_none());
    });
    // The other two have their answer, so their places are free too.
    let approval = replies.try_recv().unwrap().unwrap();
    assert_eq!(approval.decision, Decision::Remember);
    for _ in 0..2 {
        hold_question(&door.console.asks, WSS).unwrap();
    }
    assert!(hold_question(&door.console.asks, WSS).is_none());
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn a_robot_that_comes_during_a_save_gets_a_question_of_its_own() {
    let stopped = AtomicBool::new(false);
    for (stays, saves) in [(true, true), (true, false), (false, true)] {
        let cache = cache();
        let (door, _) = lan(&cache, offers(model_server()), false);
        if !saves {
            fs::create_dir(cache.join("serve/grants.partial")).unwrap();
        }
        let first = hold_question(&door.console.asks, WS).unwrap();
        let ask = question(&door);
        let (late, own) = saving(&door, &cache, ask, &stopped, |asks| {
            let (answer, late) = mpsc::channel();
            let waiter = Waiter {
                until: Instant::now() + Duration::from_secs(5),
                connected: Box::new(|| true),
                answer,
            };
            assert!(asks.join(WS, waiter));
            first.store(stays, Ordering::SeqCst);
            // This also clears away the first question if its robot has left.
            (late, asks.next().unwrap())
        });
        assert!(own.1 == WS && own.0 != ask.0);
        assert!(late.try_recv().is_err(), "Shared an earlier answer");
        // Only a saved decision covers it. Otherwise the person has to answer again.
        let saved = stays && saves;
        door.settle(own, &stopped, || {
            assert!(!saved, "Asked twice");
            Ok(Some(Decision::Deny))
        })
        .unwrap();
        let approval = late.try_recv().unwrap();
        assert_eq!(
            approval.map(|a| a.decision),
            saved.then_some(Decision::Remember)
        );
        assert!(door.console.asks.is_empty());
        fs::remove_dir_all(cache).unwrap();
    }
}

#[test]
fn stopping_boubou_during_a_save_does_not_deny_the_robot() {
    let cache = cache();
    let (door, _) = lan(&cache, offers(model_server()), false);
    let replies = queue_robot(&door, WS);
    let ask = question(&door);
    let stopped = AtomicBool::new(false);
    saving(&door, &cache, ask, &stopped, |_| {
        stopped.store(true, Ordering::SeqCst)
    });
    // It hears nothing until the door has closed and can say so.
    assert_eq!(replies.try_recv().err(), Some(mpsc::TryRecvError::Empty));
    door.wait(&stopped, || panic!("Kept waiting")).unwrap();
    let gone = Some(mpsc::TryRecvError::Disconnected);
    assert_eq!(replies.try_recv().err(), gone);
    assert!(!cache.join("serve/grants.json").exists());
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn robot_prompts_and_decisions_stay_on_the_requested_transport() {
    let server = model_server();
    let stopped = AtomicBool::new(false);
    for encrypted in [false, true] {
        let cache = cache();
        let (door, link) = lan(&cache, offers(server), false);
        let visit = |tls| robot(&cache, &link, tls);
        thread::scope(|scope| {
            let first = scope.spawn(|| visit(encrypted));
            let one = question(&door);
            assert_eq!(one.1, Robot::realtime(ROBOT, encrypted));
            let second = scope.spawn(|| visit(!encrypted));
            let until = Instant::now() + ASKING;
            while door.console.asks.pending().len() != 2 {
                assert!(Instant::now() < until, "WS and WSS shared a prompt");
                thread::sleep(Duration::from_millis(2));
            }
            door.settle(one, &stopped, || Ok(Some(Decision::Deny)))
                .unwrap();
            assert_eq!(status(first.join().unwrap()), 403);
            let two = question(&door);
            assert_eq!(two.1, Robot::realtime(ROBOT, !encrypted));
            door.settle(two, &stopped, || Ok(Some(Decision::UntilExit)))
                .unwrap();
            let mut socket = second.join().unwrap().unwrap();
            assert_eq!(socket.read().unwrap().to_text().unwrap(), "created");
            assert_eq!(status(visit(encrypted)), 403);
            assert_eq!(status(visit(!encrypted)), 409);
            assert!(door.console.asks.is_empty());
        });
        assert!(!cache.join("serve/grants.json").exists());
        let (later, link) = lan(&cache, offers(server), false);
        for tls in [false, true] {
            let denied = asking(
                &later,
                || Ok(Some(Decision::Deny)),
                || robot(&cache, &link, tls),
            );
            assert_eq!(status(denied), 403);
        }
        fs::remove_dir_all(cache).unwrap();
    }
}

#[test]
fn only_remembered_robot_approvals_survive_restart_and_old_addresses_grant_nothing() {
    let server = model_server();
    for encrypted in [false, true] {
        let cache = cache();
        fs::create_dir_all(cache.join("serve")).unwrap();
        fs::write(cache.join("serve/allowed"), format!("{ROBOT}\n")).unwrap();
        let (door, link) = lan(&cache, offers(server), false);
        assert!(
            door.console
                .approvals
                .startup(true)
                .join("\n")
                .contains("address-only approvals are ignored")
        );
        let visit = |tls| robot(&cache, &link, tls);
        let temporary = asking(
            &door,
            || Ok(Some(Decision::UntilExit)),
            || visit(!encrypted),
        )
        .unwrap();
        // A second approval is independent of the model being in use.
        let remembered = asking(&door, || Ok(Some(Decision::Remember)), || visit(encrypted));
        assert_eq!(status(remembered), 409);
        drop(temporary);

        let (later, link) = lan(&cache, offers(server), false);
        let saved = Robot::realtime(ROBOT, encrypted);
        assert_eq!(later.console.approvals.get(saved), Some(Decision::Remember));
        assert_eq!(
            later
                .console
                .approvals
                .get(Robot::realtime(ROBOT, !encrypted)),
            None
        );
        let startup = later.console.approvals.startup(true).join("\n");
        let transport = if encrypted { "WSS" } else { "WS" };
        assert!(startup.contains(&format!("{ROBOT} over {transport} (Realtime only)")));
        let mut socket = robot(&cache, &link, encrypted).unwrap();
        assert_eq!(socket.read().unwrap().to_text().unwrap(), "created");
        let denied = asking(
            &later,
            || Ok(Some(Decision::Deny)),
            || robot(&cache, &link, !encrypted),
        );
        assert_eq!(status(denied), 403);
        assert!(later.console.asks.is_empty());
        fs::remove_dir_all(cache).unwrap();
    }
}

#[test]
fn a_robot_reaches_the_runner_that_serves_when_it_is_allowed() {
    let reserve = || {
        Arc::new(socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap())
    };
    let (old, new) = (reserve(), reserve());
    let (gone, server) = (
        TcpListener::bind("127.0.0.1:0").unwrap(),
        TcpListener::bind("127.0.0.1:0").unwrap(),
    );
    let api = |listener: &TcpListener, held: &Arc<socket2::Socket>| {
        let mut fixed = offers(listener.local_addr().unwrap()).unwrap();
        fixed.worker.0.reservation = Arc::downgrade(held);
        fixed
    };
    let cache = cache();
    let (door, link) = lan(&cache, Some(api(&gone, &old)), false);
    let visit = || {
        let upgrade = format!("GET /v1/realtime HTTP/1.1\r\n{UPGRADE}\r\n");
        request(&link, &upgrade)
    };
    let replace = {
        let next = api(&server, &new);
        || {
            drop(old);
            let next = Service::Modular(next);
            door.replace(next, &AtomicBool::new(false), || Ok(()))?;
            Ok(Some(Decision::UntilExit))
        }
    };
    let answer = || {
        let until = Instant::now() + Duration::from_secs(5);
        server.set_nonblocking(true).unwrap();
        while Instant::now() < until {
            if let Ok((mut runner, _)) = server.accept() {
                return runner.write_all(b"HTTP/1.1 418 New\r\n\r\n").unwrap();
            }
            thread::sleep(Duration::from_millis(2));
        }
    };
    let reply = thread::scope(|scope| {
        scope.spawn(answer);
        asking(&door, replace, visit)
    });
    assert!(reply.contains("418"), "{reply}");
    gone.set_nonblocking(true).unwrap();
    assert_eq!(gone.accept().unwrap_err().kind(), ErrorKind::WouldBlock);

    // Without a runner, nobody is asked.
    let (door, link) = lan(&cache, Some(api(&server, &new)), false);
    drop(new);
    let upgrade = format!("GET /v1/realtime HTTP/1.1\r\n{UPGRADE}\r\n");
    api_refusal(&request(&link, &upgrade), 503, "runner_unavailable");
    assert!(door.console.asks.is_empty());
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn a_failed_save_denies_the_visit_without_granting_or_stopping_the_server() {
    let cache = cache();
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let (door, link) = lan(&cache, offers(server.local_addr().unwrap()), false);
    fs::create_dir(cache.join("serve/grants.partial")).unwrap();
    let visit = || {
        request(
            &link,
            &format!("GET /v1/realtime HTTP/1.1\r\n{UPGRADE}\r\n"),
        )
    };
    let failed = asking(&door, || Ok(Some(Decision::Remember)), visit);
    api_refusal(&failed, 403, "device_denied");
    assert!(!failed.contains("grants") && !failed.contains(&ROBOT.to_string()));
    assert!(!cache.join("serve/grants.json").exists());
    assert_eq!(door.console.approvals.get(WS), None);
    let retry = asking(&door, || Ok(Some(Decision::Deny)), visit);
    api_refusal(&retry, 403, "device_denied");
    server.set_nonblocking(true).unwrap();
    assert_eq!(server.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn denied_and_expired_robot_upgrades_never_reach_the_runner() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let cache = cache();
    for encrypted in [false, true] {
        let (door, link) = lan(&cache, offers(server.local_addr().unwrap()), false);
        let visit = || {
            let head = format!("GET /v1/realtime HTTP/1.1\r\n{UPGRADE}\r\n");
            exchange(robot_stream(&cache, &link, encrypted), &head)
        };
        // The request expires even if the person is still answering someone else.
        let replies = queue_robot(&door, OTHER);
        let first = question(&door);
        let started = Instant::now();
        api_refusal(&visit(), 403, "device_denied");
        assert!(started.elapsed() >= ASKING);
        assert_eq!(door.console.asks.next(), Some(first));
        door.settle(first, &AtomicBool::new(false), || Ok(Some(Decision::Deny)))
            .unwrap();
        assert!(replies.recv().unwrap().is_none());
        assert!(door.console.asks.is_empty());

        // A key read across the deadline must not count as a decision.
        let expired = asking(
            &door,
            || {
                thread::sleep(ASKING);
                Ok(Some(Decision::Remember))
            },
            visit,
        );
        api_refusal(&expired, 403, "device_denied");
        let robot = Robot::realtime(ROBOT, encrypted);
        assert_eq!(door.console.approvals.get(robot), None);

        let denied = asking(&door, || Ok(Some(Decision::Deny)), visit);
        api_refusal(&denied, 403, "device_denied");
        assert_eq!(door.console.approvals.get(robot), Some(Decision::Deny));
        api_refusal(&visit(), 403, "device_denied");
        assert!(door.console.asks.is_empty());
    }
    assert!(!cache.join("serve/grants.json").exists());
    server.set_nonblocking(true).unwrap();
    assert_eq!(server.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    fs::remove_dir_all(cache).unwrap();
}

// A local shutdown can return before the gateway sees the FIN. Wait for the
// gateway to close its end while the owner is still deciding.
#[test]
fn a_late_answer_cannot_authorize_or_refuse_a_new_robot_upgrade() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let cache = cache();
    for encrypted in [false, true] {
        for (answer, retry) in [
            (Decision::Remember, false),
            (Decision::Remember, true),
            (Decision::UntilExit, true),
            (Decision::Deny, true),
        ] {
            let (door, link) = lan(&cache, offers(server.local_addr().unwrap()), false);
            let head = format!("GET /v1/realtime HTTP/1.1\r\n{UPGRADE}\r\n");
            let mut leave: Box<dyn FnMut() -> io::Result<()>> = if encrypted {
                let mut tls = lan_tls(&cache, &link);
                tls.sock.set_nodelay(true).unwrap();
                tls.write_all(head.as_bytes()).unwrap();
                Box::new(move || {
                    // Only the TLS session closes. The TCP connection stays open.
                    tls.conn.send_close_notify();
                    tls.flush()?;
                    // The gateway may close without a reciprocal close_notify.
                    match tls.read(&mut [0]) {
                        Ok(0) => Ok(()),
                        Err(error) if error.kind() == ErrorKind::UnexpectedEof => Ok(()),
                        other => panic!("Expected the gateway to close, got {other:?}"),
                    }
                })
            } else {
                let mut plain = TcpStream::connect(address(&link)).unwrap();
                plain.write_all(head.as_bytes()).unwrap();
                Box::new(move || leave_robot(&mut plain))
            };
            let old = question(&door);
            let mut back = retry.then(|| robot_stream(&cache, &link, encrypted));
            let stopped = AtomicBool::new(false);
            door.settle(old, &stopped, || {
                leave()?;
                if let Some(back) = &mut back {
                    back.write_all(head.as_bytes())?;
                    let until = Instant::now() + Duration::from_secs(5);
                    while door.console.asks.next().is_none_or(|q| q == old) {
                        assert!(Instant::now() < until, "Reused an abandoned prompt");
                        thread::sleep(Duration::from_millis(2));
                    }
                }
                Ok(Some(answer))
            })
            .unwrap();
            assert_eq!(door.console.approvals.get(old.1), None);
            if let Some(back) = back {
                let fresh = question(&door);
                assert_eq!(fresh.1, old.1);
                assert_ne!(fresh.0, old.0);
                door.settle(fresh, &stopped, || Ok(Some(Decision::Deny)))
                    .unwrap();
                api_refusal(&exchange(back, ""), 403, "device_denied");
            }
            assert!(door.console.asks.is_empty());
        }
    }
    assert!(!cache.join("serve/grants.json").exists());
    server.set_nonblocking(true).unwrap();
    assert_eq!(server.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn a_robot_without_the_key_talks_once_the_person_lets_it_in() {
    let cache = cache();
    let api = model_server();
    let (door, link) = lan(&cache, offers(api), false);
    // A retry starts while the original is still waiting. The original drops out
    // during the decision and must not take the seat from the retry.
    let mut original = TcpStream::connect(address(&link)).unwrap();
    write!(original, "GET /v1/realtime HTTP/1.1\r\n{UPGRADE}\r\n").unwrap();
    let initial = question(&door);
    let mut socket = asking(
        &door,
        || {
            while door.console.asks.pending().front().unwrap().waiting.len() < 2 {
                thread::sleep(Duration::from_millis(2));
            }
            assert_eq!(question(&door), initial);
            leave_robot(&mut original)?;
            Ok(Some(Decision::Remember))
        },
        || realtime(&link, "", Some("DUMMY"), None),
    )
    .unwrap();
    assert_eq!(socket.read().unwrap().to_text().unwrap(), "created");
    drop(socket);
    assert_eq!(door.console.approvals.get(WS), Some(Decision::Remember));

    // A later start lets it in without asking. The page still needs the key.
    let (door, later) = lan(&cache, offers(api), false);
    let mut socket = realtime(&later, "", Some("DUMMY"), None).unwrap();
    assert_eq!(socket.read().unwrap().to_text().unwrap(), "created");
    assert_eq!(status(realtime(&later, "", None, None)), 409);
    assert_eq!(status(realtime(&later, "", None, SITE)), 403);
    assert!(door.console.asks.is_empty());
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn robot_questions_warn_before_consent_and_ignore_split_cursor_reports() {
    let ws = WS.question(&Ink::default());
    let wss = WSS.question(&Ink::default());
    for (prompt, transport) in [(&ws, "WS"), (&wss, "WSS")] {
        assert!(prompt.contains(&format!("{ROBOT} over {transport} (Realtime only)")));
        assert!(prompt.contains("reassigned"));
        assert!(prompt.contains(approval::MANAGE));
        assert!(
            prompt.ends_with("Deny (Enter)   Allow until exit (Y)   Remember until revoked (R) ")
        );
    }
    assert!(ws.contains("Others on the network may hear") && ws.contains("Prefer WSS"));
    assert!(!wss.contains("unencrypted"));
    let mut input = approval::Input::default();
    let mut read = |keys: &[u8]| input.read(keys, |_| false).decision();
    for report in [
        b"\x1b[20;10R".as_slice(),
        b"\x9b20;10R",
        b"\x1bOR",
        b"\x8fR",
    ] {
        for split in 1..report.len() {
            assert_eq!(read(&report[..split]), None);
            assert_eq!(read(&report[split..]), None);
            assert_eq!(read(b"\r"), Some(Decision::Deny));
        }
    }
    assert_eq!(read(b"yR"), Some(Decision::UntilExit));
    assert_eq!(read(b"r"), Some(Decision::Remember));
    assert_eq!(
        input.read(b"LR1\r\x03", |_| panic!("Ctrl+C takes precedence")),
        Key::Plain(b'\x03')
    );
}

#[test]
fn thirty_two_connections_are_answered_and_the_next_is_closed_until_one_ends() {
    // Each connection waits for one byte, and answers a "G" with "ok".
    let accept = |mut stream: TcpStream, _: &Arc<Desk>| {
        let mut first = [0];
        if stream.read(&mut first)? == 1 && first[0] == b'G' {
            stream.write_all(b"ok")?;
        }
        Ok(())
    };
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let cache = cache();
    let key = "k".repeat(32);
    let links = plain_links(format!("http://{address}/#{key}"));
    let door = Door::listen(
        listener,
        &cache,
        key,
        false,
        None,
        echo(),
        accept,
        false,
        links,
        Ink::default(),
    )
    .unwrap();
    // Listening writes nothing to the cache.
    let _ = fs::remove_dir_all(cache);
    let desk = door.desk.upgrade().unwrap();
    let counted = |n: usize| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while desk.connections.load(Ordering::SeqCst) != n {
            assert!(Instant::now() < deadline, "Never {n} connections");
            thread::sleep(Duration::from_millis(2));
        }
    };
    let connect = || {
        let stream = TcpStream::connect(address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
    };
    let answered = |mut stream: TcpStream| {
        stream.write_all(b"G").unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        answer == "ok"
    };
    let mut held: Vec<_> = (0..MAX_REQUESTS - 1).map(|_| connect()).collect();
    counted(MAX_REQUESTS - 1);
    held.push(connect());
    counted(MAX_REQUESTS);
    // One over the limit is closed before anything is read from it.
    let mut over = connect();
    let mut nothing = Vec::new();
    assert_eq!(over.read_to_end(&mut nothing).ok(), Some(0));
    assert_eq!(desk.connections.load(Ordering::SeqCst), MAX_REQUESTS);
    // The last one admitted is answered, and its end makes room for the next.
    assert!(answered(held.pop().unwrap()));
    counted(MAX_REQUESTS - 1);
    assert!(answered(connect()));
    drop(held);
    counted(0);
}

#[test]
fn stopping_boubou_discards_pending_approvals_without_waiting_for_a_key() {
    if crate::test_support::passed_alone() {
        return;
    }
    let cache = cache();
    let (door, link) = lan(&cache, offers(model_server()), false);
    let mut robot = TcpStream::connect(address(&link)).unwrap();
    robot
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(robot, "GET /v1/realtime HTTP/1.1\r\n{UPGRADE}\r\n").unwrap();
    question(&door);
    let stopped = AtomicBool::new(true);
    door.wait(&stopped, || panic!("Kept waiting")).unwrap();
    // Stopping is not a denial, and admits no one new.
    api_refusal(&exchange(robot, ""), 503, "shutting_down");
    assert_eq!(door.console.approvals.get(WS), None);
    let refused = TcpStream::connect(address(&link)).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::ConnectionRefused);
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn stopping_while_the_runner_is_replaced_discards_pending_approvals() {
    let cache = cache();
    let (door, link) = lan(&cache, offers(model_server()), false);
    let began = Instant::now();
    let mut robot = TcpStream::connect(address(&link)).unwrap();
    write!(robot, "GET /v1/realtime HTTP/1.1\r\n{UPGRADE}\r\n").unwrap();
    question(&door);
    let reply = door.close_on_stop(&AtomicBool::new(true), || exchange(robot, ""));
    api_refusal(&reply, 503, "shutting_down");
    assert!(began.elapsed() < ASKING, "The question stayed open");
    assert_eq!(door.console.approvals.get(WS), None);
    fs::remove_dir_all(cache).unwrap();
}
