use super::*;
use Decision::{Deny, Remember, UntilExit};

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
                socket.try_clone().unwrap(),
                &socket,
                address,
                UPGRADE.as_bytes().to_vec(),
                false,
                Some((&old, &door.approvals))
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
    assert_eq!(crate::serve::key(&cache).unwrap(), key(&link));
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn a_failed_removal_withdraws_local_access_and_preserves_the_file_for_retry() {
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
fn shared_cache_removals_reach_running_relays_and_preserve_concurrent_grants() {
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
