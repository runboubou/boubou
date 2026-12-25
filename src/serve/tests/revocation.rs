use super::*;
use Decision::{Deny, Remember, UntilExit};

// Removing an approval waits only a moment for the lock, so the tests that do it run alone.

fn disconnected(socket: &mut Page<impl Read + Write>) {
    use tungstenite::{Error, error::ProtocolError};
    match socket.read().unwrap_err() {
        Error::ConnectionClosed | Error::Protocol(ProtocolError::ResetWithoutClosingHandshake) => {}
        Error::Io(error)
            if matches!(
                error.kind(),
                ErrorKind::UnexpectedEof
                    | ErrorKind::ConnectionReset
                    | ErrorKind::ConnectionAborted
                    | ErrorKind::BrokenPipe
            ) => {}
        error => panic!("Expected a closed socket, got {error:?}"),
    }
}

#[test]
fn withdrawing_either_lifetime_closes_both_idle_sockets_and_frees_the_model() {
    if crate::test_support::passed_alone() {
        return;
    }
    for encrypted in [false, true] {
        for lifetime in [UntilExit, Remember] {
            let cache = cache();
            let runner = TcpListener::bind("127.0.0.1:0").unwrap();
            let (door, link) = lan(&cache, offers(runner.local_addr().unwrap()), false);
            let target = Robot::realtime(ROBOT, encrypted);
            let opposite = Robot::realtime(ROBOT, !encrypted);
            let visit = || robot(&cache, &link, encrypted);
            let worker = thread::spawn(move || {
                let (stream, _) = runner.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut socket = tungstenite::accept(stream).unwrap();
                let message = socket.read().unwrap();
                socket.send(message).unwrap();
                disconnected(&mut socket);
                let (stream, _) = runner.accept().unwrap();
                let mut next = tungstenite::accept(stream).unwrap();
                next.send("fresh".into()).unwrap();
            });
            let mut socket = asking(&door, || Ok(Some(lifetime)), visit).unwrap();
            for other in [opposite, OTHER] {
                door.approvals.record(other, Remember, || true).unwrap();
                door.approvals.revoke(other, Remember).unwrap();
            }
            socket.send("still speaking".into()).unwrap();
            assert_eq!(socket.read().unwrap().to_text().unwrap(), "still speaking");
            door.approvals.revoke(target, lifetime).unwrap();
            disconnected(&mut socket);
            assert_eq!(door.approvals.get(target), None);
            assert_eq!(Approvals::load(&cache).get(target), None);
            let mut next = asking(&door, || Ok(Some(UntilExit)), || once_free(visit));
            assert_eq!(next.read().unwrap().to_text().unwrap(), "fresh");
            worker.join().unwrap();
            fs::remove_dir_all(cache).unwrap();
        }
    }
}

#[test]
fn a_queued_answer_cannot_attach_after_local_or_shared_withdrawal() {
    if crate::test_support::passed_alone() {
        return;
    }
    let cache = cache();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let (door, _) = lan(&cache, offers(address), false);
    for (lifetime, elsewhere) in [(Remember, false), (UntilExit, false), (Remember, true)] {
        let answer = queue_robot(&door, WS);
        door.settle(question(&door), &AtomicBool::new(false), || {
            Ok(Some(lifetime))
        })
        .unwrap();
        let old = answer.recv().unwrap().unwrap();
        if elsewhere {
            Approvals::load(&cache).revoke(WS, lifetime).unwrap();
            assert!(old.allows()); // The runner connection must check the file again.
        } else {
            door.approvals.revoke(WS, lifetime).unwrap();
            let fresh = door.approvals.record(WS, lifetime, || true).unwrap();
            assert!(!old.allows() && fresh.allows());
        }
        // Even after the last pre-seat check, a stale answer must never send
        // the cached upgrade or any early frames across the runner connection.
        let client = TcpStream::connect(address).unwrap();
        let socket = listener.accept().unwrap().0;
        client.shutdown(Shutdown::Write).unwrap();
        assert!(
            relay(
                Stamped::new(socket.try_clone().unwrap(), None, None),
                &socket,
                TcpStream::connect(address).unwrap(),
                UPGRADE.as_bytes().to_vec(),
                Vec::new(),
                Some((&old, &door.approvals)),
                &door.closing
            )
            .is_err()
        );
        let (mut runner, _) = listener.accept().unwrap();
        assert_eq!(runner.read(&mut [0]).unwrap(), 0);
        assert!(!old.allows());
        door.approvals.revoke(WS, lifetime).unwrap();
    }
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn revoking_a_robot_does_not_interrupt_a_key_holder_or_phone_at_the_same_address() {
    if crate::test_support::passed_alone() {
        return;
    }
    let cache = cache();
    let (door, link) = lan(&cache, offers(model_server()), false);
    remember_both(&door.approvals);
    let url = format!("wss://{}/v1/realtime?key={}", address(&link), key(&link));
    let mut keyed = handshake(url, lan_tls(&cache, &link)).unwrap();
    assert_eq!(keyed.read().unwrap().to_text().unwrap(), "created");
    door.approvals.revoke(WSS, Remember).unwrap();
    keyed.send("hello".into()).unwrap();
    assert_eq!(keyed.read().unwrap().to_text().unwrap(), "hello");
    drop(keyed);

    let mut page = once_free(|| talk(&link, key(&link), lan_tls(&cache, &link)));
    let mut remote = wait(&door);
    door.approvals.revoke(WS, Remember).unwrap();
    remote.enqueue(&[42]).unwrap();
    assert_eq!(page.read().unwrap().into_data().as_ref(), [42, 0]);
    assert_eq!(crate::serve::key(&cache, false).unwrap(), key(&link));
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn a_failed_removal_withdraws_local_access_and_preserves_the_file_for_retry() {
    if crate::test_support::passed_alone() {
        return;
    }
    let cache = cache();
    let (door, link) = lan(&cache, offers(model_server()), false);
    remember_both(&door.approvals);
    let file = cache.join("serve/grants.json");
    let before = fs::read(&file).unwrap();
    let visit = || robot(&cache, &link, true);
    let mut socket = visit().unwrap();
    assert_eq!(socket.read().unwrap().to_text().unwrap(), "created");
    let partial = cache.join("serve/grants.partial");
    fs::create_dir(&partial).unwrap();
    assert!(door.approvals.revoke(WSS, Remember).is_err());
    disconnected(&mut socket);
    assert_eq!(status(asking(&door, || Ok(Some(Deny)), visit)), 403);
    assert_eq!(fs::read(&file).unwrap(), before);
    fs::remove_dir(partial).unwrap();

    let lock = hold(&cache.join("serve")).unwrap();
    assert!(door.approvals.revoke(WSS, Remember).is_err());
    drop(lock);
    door.approvals.revoke(WSS, Remember).unwrap();
    let later = Approvals::load(&cache);
    assert_eq!(later.get(WSS), None);
    assert_eq!(later.get(WS), Some(Remember));
    assert_eq!(door.approvals.get(WSS), Some(Deny));
    assert_eq!(
        fs::metadata(file).unwrap().permissions().mode() & 0o777,
        0o600
    );
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn removing_an_approval_never_overwrites_a_file_in_place_of_the_lock() {
    let cache = cache();
    let (door, link) = lan(&cache, offers(model_server()), false);
    remember_both(&door.approvals);
    let folder = cache.join("serve");
    let grants = fs::read(folder.join("grants.json")).unwrap();
    fs::remove_file(folder.join("lock")).unwrap();
    std::os::unix::fs::symlink("key", folder.join("lock")).unwrap();
    let message = manage(&door, b"L1\r");
    assert!(fs::read_to_string(folder.join("key")).unwrap() == key(&link));
    assert!(message.contains("Could not remove"));
    assert_eq!(fs::read(folder.join("grants.json")).unwrap(), grants);
    assert_eq!(door.approvals.get(WS), None);
    assert_eq!(door.approvals.get(WSS), Some(Remember));
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn shared_cache_revocation_interrupts_a_blocked_relay() {
    if crate::test_support::passed_alone() {
        return;
    }
    let cache = cache();
    let approvals = Approvals::load(&cache);
    let grant = approvals.record(WSS, Remember, || true).unwrap();
    let other = Approvals::load(&cache);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let mut client = TcpStream::connect(address).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let (socket, _) = listener.accept().unwrap();
    let visitor = socket.try_clone().unwrap();
    thread::scope(|scope| {
        scope.spawn(|| {
            let _ = relay(
                Stamped::new(visitor, None, None),
                &socket,
                TcpStream::connect(address).unwrap(),
                vec![1],
                Vec::new(),
                Some((&grant, &approvals)),
                &AtomicBool::new(false),
            );
        });
        let (mut runner, _) = listener.accept().unwrap();
        runner
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut byte = [0];
        runner.read_exact(&mut byte).unwrap();
        runner.write_all(&[1]).unwrap();
        client.read_exact(&mut byte).unwrap();
        // Model a stream waiting inside a read instead of returning to the
        // relay loop. One exchange ensures the next read uses the long timeout.
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        // The gateway passes the visitor's frames on once each header is whole,
        // so send a whole masked frame with one byte of payload.
        let frame = b"\x82\x81\0\0\0\0\x02";
        client.write_all(frame).unwrap();
        let mut sent = [0; 7];
        runner.read_exact(&mut sent).unwrap();
        assert_eq!(&sent, frame);
        other.revoke(WSS, Remember).unwrap();
        assert_eq!(runner.read(&mut byte).unwrap(), 0);
        assert_eq!(client.read(&mut byte).unwrap(), 0);
        assert!(!grant.allows());
    });
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn shared_cache_removals_reach_running_relays_and_preserve_concurrent_grants() {
    if crate::test_support::passed_alone() {
        return;
    }
    let cache = cache();
    let first = Approvals::load(&cache);
    remember_both(&first);
    let (door, link) = lan(&cache, offers(model_server()), false);
    let mut socket = robot(&cache, &link, false).unwrap();
    assert_eq!(socket.read().unwrap().to_text().unwrap(), "created");
    door.approvals.record(OTHER, Remember, || true).unwrap();
    first.revoke(WS, Remember).unwrap();
    disconnected(&mut socket);
    assert_eq!(door.approvals.get(WS), None);
    first.revoke(WSS, Remember).unwrap();
    let retry = asking(&door, || Ok(Some(Deny)), || robot(&cache, &link, true));
    assert_eq!(status(retry), 403);
    let later = Approvals::load(&cache);
    assert_eq!(later.get(WS), None);
    assert_eq!(later.get(WSS), None);
    assert_eq!(later.get(OTHER), Some(Remember));
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn replacing_a_saved_approval_retires_the_previous_session_and_menu_selection() {
    if crate::test_support::passed_alone() {
        return;
    }
    for version_one in [false, true] {
        let cache = cache();
        if version_one {
            fs::create_dir_all(cache.join("serve")).unwrap();
            let saved = serde_json::json!({"version": 1, "grants": [WS, WSS]});
            private(&cache.join("serve/grants.json"))
                .unwrap()
                .write_all(saved.to_string().as_bytes())
                .unwrap();
        }
        let first = Approvals::load(&cache);
        if !version_one {
            remember_both(&first);
        }
        let (door, _) = lan(&cache, offers(model_server()), false);
        let old = door.approvals.lookup(WS).unwrap();
        manage(&door, b"L");
        // Both edits finish between two reads of the second server's cache.
        first.revoke(WS, Remember).unwrap();
        first.record(WS, Remember, || true).unwrap();
        assert_eq!(door.approvals.get(WS), None);
        assert!(!old.allows());
        assert_eq!(door.approvals.get(WSS), Some(Remember));
        assert!(manage(&door, b"1\r").contains("approval has changed"));
        assert_eq!(first.get(WS), Some(Remember));
        assert_eq!(Approvals::load(&cache).get(WS), Some(Remember));
        fs::remove_dir_all(cache).unwrap();
    }
}

fn manage(door: &Door, keys: &[u8]) -> String {
    let mut lines = Vec::new();
    for &key in keys {
        assert!(
            door.menu
                .borrow_mut()
                .key(key, &door.approvals, door.approvals_active, |line| lines
                    .push(line.to_owned()))
        );
    }
    lines.join("\n")
}

#[test]
fn list_numbers_keep_the_displayed_address_transport_and_lifetime() {
    if crate::test_support::passed_alone() {
        return;
    }
    let cache = cache();
    let (door, _) = lan(&cache, offers(model_server()), false);
    door.approvals.record(WS, UntilExit, || true).unwrap();
    door.approvals.record(WSS, Deny, || true).unwrap();
    let other = Approvals::load(&cache);
    other.record(WS, Remember, || true).unwrap();
    other.record(OTHER, Remember, || true).unwrap();
    let list = manage(&door, b"L");
    assert!(list.contains(&format!("1. {WS} · temporary until exit")));
    assert!(list.contains(&format!(
        "2. {WS} · remembered until revoked, inactive this run"
    )));
    assert!(list.contains(&format!(
        "3. {OTHER} · remembered until revoked, inactive this run"
    )));
    assert!(!list.contains("WSS"));
    // The second row vanishes elsewhere. The same number must never revoke row three.
    other.revoke(WS, Remember).unwrap();
    manage(&door, b"2\r");
    assert_eq!(other.get(OTHER), Some(Remember));
    assert_eq!(door.approvals.get(WS), Some(UntilExit));
    other.record(WS, Remember, || true).unwrap();
    assert!(manage(&door, b"L0\r").contains("Unknown number"));
    assert!(manage(&door, b"L\r").contains("No approval changed"));
    assert!(manage(&door, b"L1\r").contains("Revoked the temporary approval"));
    assert_eq!(door.approvals.get(WS), None);
    assert_eq!(other.get(WS), Some(Remember));
    assert_eq!(door.approvals.get(WSS), Some(Deny));

    let (strict, _) = lan(&cache, offers(model_server()), true);
    let list = manage(&strict, b"L");
    assert_eq!(list.matches("inactive this run").count(), 2);
    let lock = hold(&cache.join("serve")).unwrap();
    let failure = manage(&strict, b"1\r");
    assert!(failure.contains("Could not remove") && failure.contains("after restart"));
    assert!(failure.contains("cache is busy"));
    assert!(!failure.contains("Revoked"));
    drop(lock);
    assert!(manage(&strict, b"L2\x7f1\r").contains("Revoked the remembered approval"));
    assert_eq!(other.get(WS), None);
    assert_eq!(other.get(OTHER), Some(Remember));
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn a_damaged_file_cannot_be_overwritten_to_revoke_a_live_approval() {
    if crate::test_support::passed_alone() {
        return;
    }
    let cache = cache();
    let (door, link) = lan(&cache, offers(model_server()), false);
    remember_both(&door.approvals);
    let mut socket = robot(&cache, &link, false).unwrap();
    assert_eq!(socket.read().unwrap().to_text().unwrap(), "created");
    let file = cache.join("serve/grants.json");
    let valid = fs::read(&file).unwrap();
    fs::write(&file, "broken").unwrap();
    let warning = manage(&door, b"L1\r");
    assert!(warning.contains("Could not read") && warning.contains("Could not remove"));
    assert!(!warning.contains("Revoked"));
    disconnected(&mut socket);
    assert_eq!(fs::read(&file).unwrap(), b"broken");
    fs::write(&file, valid).unwrap();
    assert_eq!(door.approvals.get(WS), None);
    assert_eq!(door.approvals.get(WSS), Some(Remember));
    let retry = manage(&door, b"L1\r");
    assert!(retry.contains("inactive this run") && retry.contains("Revoked"));
    assert_eq!(Approvals::load(&cache).get(WS), None);
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn the_terminal_can_revoke_an_idle_session_and_manage_another_during_its_retry() {
    crate::tests::hang_up_with_input(
        "serve::tests::revocation::the_terminal_can_revoke_an_idle_session_and_manage_another_during_its_retry",
        b"",
        &[
            ("robot is idle", b"L"),
            (
                "1. 192.168.1.7 over WS (Realtime only) · temporary until exit",
                b"1\rYR\x9b20;10",
            ),
            ("requests access without the key", b"R"),
            ("cursor report consumed", b"L"),
            (
                "1. 192.168.1.7 over WSS (Realtime only) · remembered until revoked",
                b"1\rRy",
            ),
            ("waiting for fresh consent", b"\r"),
            ("retry denied", b""),
        ],
        || {
            let cache = cache();
            let (door, link) = lan(&cache, offers(model_server()), false);
            door.approvals.record(WS, UntilExit, || true)?;
            door.approvals.record(WSS, Remember, || true)?;
            let mut socket = robot(&cache, &link, false)?;
            assert_eq!(socket.read()?.to_text()?, "created");
            let mut retry = None;
            let result = door.wait(&AtomicBool::new(false), || {
                match (door.approvals.get(WS), door.approvals.get(WSS)) {
                    (Some(UntilExit), _) => eprintln!("robot is idle"),
                    (None, Some(Remember)) if retry.is_none() => {
                        disconnected(&mut socket);
                        let mut back = TcpStream::connect(address(&link))?;
                        write!(back, "GET /v1/realtime HTTP/1.1\r\n{UPGRADE}\r\n")?;
                        assert_eq!(question(&door).1, WS);
                        retry = Some(back);
                    }
                    (None, Some(Remember))
                        if matches!(*door.input.borrow(), approval::Input::Plain) =>
                    {
                        eprintln!("cursor report consumed");
                    }
                    (None, Some(Remember)) => {}
                    (None, None) => {
                        assert_eq!(door.asks.next().unwrap().1, WS);
                        eprintln!("waiting for fresh consent");
                    }
                    (Some(Deny), None) => {
                        if let Some(back) = retry.take() {
                            api_refusal(&exchange(back, ""), 403, "device_denied");
                        }
                        eprintln!("retry denied");
                    }
                    _ => panic!("A list command or cursor report answered the question"),
                }
                Ok(())
            });
            assert_eq!(door.approvals.get(WS), Some(Deny));
            let later = Approvals::load(&cache);
            assert_eq!(later.get(WS), None);
            assert_eq!(later.get(WSS), None);
            fs::remove_dir_all(cache)?;
            result.map(drop)
        },
    );
}

#[test]
fn terminal_reports_and_bracketed_pastes_never_select_a_robot_or_answer() {
    for data in [
        b"\x1b]l1\x1b\\".as_slice(), // The window title is "1".
        b"\x1b]lW\x07",
        b"\x1b]52;c;R\x07",
        b"\x1b[200~L1\rWYR\x1b[201~",
        b"\x9b200~1\r\x9b201~",
    ] {
        for size in 1..=data.len() {
            let mut input = approval::Input::default();
            for chunk in data.chunks(size) {
                let key = input.read(chunk, true, |_| panic!("Menu received terminal data"));
                assert_eq!(key.decision(), None);
            }
            assert_eq!(
                input.read(b"Y", true, |_| false).decision(),
                Some(UntilExit)
            );
        }
    }
}

#[test]
fn a_second_key_cannot_turn_an_answer_into_a_revocation() {
    crate::tests::hang_up_with_input(
        "serve::tests::revocation::a_second_key_cannot_turn_an_answer_into_a_revocation",
        b"",
        &[
            ("requests access without the key", b"YL1\r"),
            ("answer received", b""),
        ],
        || {
            let cache = cache();
            let (door, _) = lan(&cache, offers(model_server()), false);
            door.approvals.record(WS, Remember, || true)?;
            let answer = queue_robot(&door, WSS);
            let result = door.wait(&AtomicBool::new(false), || {
                assert_eq!(door.approvals.get(WS), Some(Remember));
                if let Ok(reply) = answer.try_recv() {
                    assert_eq!(reply.unwrap().decision, UntilExit);
                    eprintln!("answer received");
                }
                Ok(())
            });
            fs::remove_dir_all(cache)?;
            result.map(drop)
        },
    );
}

#[test]
fn an_abandoned_question_and_menu_typeahead_cannot_answer_a_new_caller() {
    crate::tests::hang_up_with_input(
        "serve::tests::revocation::an_abandoned_question_and_menu_typeahead_cannot_answer_a_new_caller",
        b"L",
        &[
            ("replacement is waiting", b"\rRy"),
            ("requests access without the key", b"Y"),
            ("fresh answer received", b""),
        ],
        || {
            let cache = cache();
            let (door, link) = lan(&cache, offers(model_server()), false);
            let mut original = TcpStream::connect(address(&link))?;
            write!(original, "GET /v1/realtime HTTP/1.1\r\n{UPGRADE}\r\n")?;
            let abandoned = question(&door);
            let mut reply = None;
            let result = door.wait(&AtomicBool::new(false), || {
                if reply.is_none() {
                    assert!(door.menu.borrow().open());
                    leave_robot(&mut original)?;
                    reply = Some(queue_robot(&door, WS));
                    assert_ne!(question(&door), abandoned);
                    eprintln!("replacement is waiting");
                } else if let Some(decision) = door.approvals.get(WS) {
                    assert_eq!(decision, UntilExit);
                    eprintln!("fresh answer received");
                }
                Ok(())
            });
            assert!(reply.unwrap().try_recv()?.is_some());
            assert!(!cache.join("serve/grants.json").exists());
            fs::remove_dir_all(cache)?;
            result.map(drop)
        },
    );
}

#[test]
fn enter_cannot_submit_a_selection_left_over_from_another_screen() {
    let cache = cache();
    let (door, link) = lan(&cache, offers(model_server()), false);
    remember_both(&door.approvals);
    manage(&door, b"L1");
    let page = talk(&link, key(&link), lan_tls(&cache, &link)).unwrap();
    let remote = wait(&door);
    // The phone panel now assigns Enter to resuming the conversation.
    assert!(!door.menu.borrow().open());
    manage(&door, b"L2");
    drop((page, remote));
    let stopped = AtomicBool::new(false);
    door.next_guest(&stopped, || {
        assert!(!door.menu.borrow().open());
        stopped.store(true, Ordering::SeqCst);
        Ok(())
    })
    .unwrap();
    for robot in [WS, WSS] {
        assert_eq!(door.approvals.get(robot), Some(Remember));
    }
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn phone_controls_can_revoke_a_robot_without_ending_the_call() {
    crate::tests::hang_up_with_input(
        "serve::tests::revocation::phone_controls_can_revoke_a_robot_without_ending_the_call",
        b"",
        &[
            ("Ctrl+C exits", b"\x1b"),
            ("Paused", b"\r"),
            ("Listening…", b"L"),
            ("Type a number", b"1\r"),
            ("Revoked the remembered approval", b""),
        ],
        || {
            let cache = cache();
            let (door, link) = lan(&cache, offers(model_server()), false);
            remember_both(&door.approvals);
            let mut page = talk(&link, key(&link), lan_tls(&cache, &link))?;
            let stopped = AtomicBool::new(false);
            let (mut audio, captured) = door.wait(&stopped, || Ok(()))?.unwrap().start();
            let result = crate::live::converse(
                crate::live::Model::liquid(&mut crate::tests::ScriptedChat::default()),
                &mut audio,
                &captured,
                &stopped,
                false,
                None,
                Some(&door),
            );
            assert_eq!(door.approvals.get(WS), None);
            assert_eq!(door.approvals.get(WSS), Some(Remember));
            // The pause, then the end of the conversation.
            for _ in 0..2 {
                assert!(page.read()?.to_text()?.contains("clear"));
            }
            audio.enqueue(&[17])?;
            assert_eq!(page.read()?.into_data().as_ref(), [17, 0]);
            fs::remove_dir_all(cache)?;
            result
        },
    );
}
