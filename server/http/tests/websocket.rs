use super::*;

#[test]
fn realtime_negotiates_with_the_client_and_keeps_credentials_out_of_the_runner() {
    use std::io::BufRead;
    const FRAME: &[u8] = b"\x81\x82\x01\x02\x03\x04ik"; // Masked "hi".
    const EXT: &str = "Sec-WebSocket-Extensions: permessage-deflate";
    let cache = cache();
    let key = crate::http::key(&cache, false).unwrap();
    let offer = format!("openai-insecure-api-key.{key}");
    let standard = format!("Sec-WebSocket-Protocol: realtime, {offer}\r\n");
    let split = format!(
        "Sec-WebSocket-Protocol: {offer}\r\nsec-websocket-protocol: realtime, openai-insecure-api-keyboard\r\n"
    );
    let bearer = format!("Authorization: Bearer {key}\r\n");
    let other = "sec-websocket-protocol: example\r\n";
    let wait = Some(Duration::from_secs(5));
    for (encrypted, require_key, query, fields, browser, selected) in [
        (false, false, "", standard.clone(), true, ""),
        (false, true, "", split, true, other),
        (false, true, "", bearer, false, other),
        (true, false, "", standard, true, other),
        (true, false, "", String::new(), false, ""),
        (
            true,
            true,
            &format!("&k%65y={key}"),
            String::new(),
            false,
            "",
        ),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let api = offers(listener.local_addr().unwrap());
        let (door, link) = if encrypted {
            lan(&cache, api, require_key)
        } else {
            let door = loopback(&cache, api, require_key);
            let link = door.links.here.clone();
            (door, link)
        };
        let runner = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(wait).unwrap();
            let mut reader = io::BufReader::new(&stream);
            let mut sent = String::new();
            while !sent.ends_with("\r\n\r\n") {
                assert_ne!(reader.read_line(&mut sent).unwrap(), 0);
            }
            let mut frame = [0; FRAME.len()];
            reader.read_exact(&mut frame).unwrap();
            assert_eq!(frame, FRAME);
            let reply = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
                 Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n{selected}\r\n"
            );
            stream
                .write_all(&[reply.as_bytes(), b"\x81\x02hi"].concat())
                .unwrap();
            sent
        });
        let mut client: Box<dyn Stream> = if encrypted {
            Box::new(lan_tls(&cache, &link))
        } else {
            let stream = TcpStream::connect(address(&link)).unwrap();
            stream.set_read_timeout(wait).unwrap();
            Box::new(stream)
        };
        let origin = if browser { "Origin: null\r\n" } else { "" };
        let head = format!(
            "GET /v1/realtime?model=boubou{query} HTTP/1.1\r\n{UPGRADE}{origin}{fields}\
             Cookie: private\r\nBoubou-Runner-Key: client\r\nboubou-runner-key: forged\r\n\
             {EXT}; client_max_window_bits\r\n\r\n"
        );
        if fields.is_empty() && query.is_empty() {
            // A robot may send its first frame while the approval prompt is open.
            client.write_all(head.as_bytes()).unwrap();
            let ask = question(&door);
            client.write_all(FRAME).unwrap();
            door.settle(ask, &AtomicBool::new(false), || {
                Ok(Some(Decision::UntilExit))
            })
            .unwrap();
        } else {
            client
                .write_all(&[head.as_bytes(), FRAME].concat())
                .unwrap();
        }
        let mut reply = Vec::new();
        if let Err(error) = client.read_to_end(&mut reply) {
            // The relay closes the underlying socket without a TLS close_notify.
            assert!(encrypted && error.kind() == ErrorKind::UnexpectedEof);
        }
        assert!(reply.starts_with(b"HTTP/1.1 101 "));
        let head = str::from_utf8(reply.strip_suffix(b"\r\n\r\n\x81\x02hi").unwrap()).unwrap();
        assert!(!head.contains(&key) && !head.contains("example"));
        assert!(!head.contains(RUNNER_KEY));
        let count = head
            .to_ascii_lowercase()
            .matches("sec-websocket-protocol:")
            .count();
        assert_eq!(count, usize::from(browser));
        assert_eq!(head.contains("Sec-WebSocket-Protocol: realtime"), browser);
        assert_eq!(head.contains(ANY_SITE), browser);
        assert!(head.contains("Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo="));
        assert!(
            !head
                .to_ascii_lowercase()
                .contains("sec-websocket-extensions")
        );
        let sent = runner.join().unwrap();
        assert!(sent.starts_with("GET /v1/realtime?model=boubou HTTP/1.1\r\n"));
        // Compressed frames would hide the message size from the gateway.
        assert!(
            !sent
                .to_ascii_lowercase()
                .contains("sec-websocket-extensions")
        );
        assert!(sent.contains(&format!("\r\nBoubou-Runner-Key: {RUNNER_KEY}\r\n")));
        assert_eq!(
            sent.to_ascii_lowercase()
                .matches("boubou-runner-key:")
                .count(),
            1
        );
        assert!(!sent.contains(&key));
        for name in ["authorization:", "sec-websocket-protocol:", "cookie:"] {
            assert!(!sent.to_ascii_lowercase().contains(name));
        }
        assert!(door.console.asks.is_empty());
    }
    fs::remove_dir_all(cache).unwrap();
}

/// A masked WebSocket frame with `first` as its first byte and `size` payload bytes.
fn masked_frame(first: u8, size: usize) -> Vec<u8> {
    let mut frame = vec![first];
    if size < 126 {
        frame.push(0x80 | size as u8);
    } else if let Ok(size) = u16::try_from(size) {
        frame.push(0x80 | 126);
        frame.extend_from_slice(&size.to_be_bytes());
    } else {
        frame.push(0x80 | 127);
        frame.extend_from_slice(&(size as u64).to_be_bytes());
    }
    frame.extend_from_slice(&[1, 2, 3, 4]);
    frame.resize(frame.len() + size, b'a');
    frame
}

/// What reaches the runner when `stream` arrives `step` bytes at a time, and whether
/// the connection stays open.
fn feed_inbound(stream: &[u8], step: usize) -> (Vec<u8>, bool) {
    let mut inbound = Inbound::default();
    let mut out = Vec::new();
    let open = stream
        .chunks(step)
        .all(|chunk| inbound.pass(chunk, &mut out));
    (out, open)
}

#[test]
fn realtime_messages_up_to_the_limit_pass_whole() {
    let close = masked_frame(0x88, 2);
    for stream in [
        masked_frame(0x81, 5),
        masked_frame(0x81, 200),
        masked_frame(0x82, MAX_MESSAGE),
        // A control frame between fragments counts toward no message.
        [
            masked_frame(0x01, MAX_MESSAGE - 1),
            close,
            masked_frame(0x80, 1),
        ]
        .concat(),
        // Each final frame ends a message, and the next one counts from zero.
        [
            masked_frame(0x81, MAX_MESSAGE),
            masked_frame(0x81, MAX_MESSAGE),
        ]
        .concat(),
    ] {
        for step in [1, 7, 4096, stream.len()] {
            assert_eq!(feed_inbound(&stream, step), (stream.clone(), true));
        }
    }
}

#[test]
fn realtime_message_over_the_limit_stops_before_its_frame() {
    let first = masked_frame(0x01, MAX_MESSAGE);
    let ping = masked_frame(0x89, 3);
    let stream = [first.clone(), ping.clone(), masked_frame(0x80, 1)].concat();
    let kept = [first, ping].concat();
    for step in [1, 7, 4096, stream.len()] {
        assert_eq!(feed_inbound(&stream, step), (kept.clone(), false));
    }
    let whole = masked_frame(0x81, MAX_MESSAGE + 1);
    for step in [1, whole.len()] {
        assert_eq!(feed_inbound(&whole, step), (Vec::new(), false));
    }
}

#[test]
fn realtime_closes_an_oversized_message_before_it_reaches_the_runner() {
    use std::io::BufRead;
    let first = masked_frame(0x01, MAX_MESSAGE);
    let last = masked_frame(0x80, 1);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let cache = cache();
    let _door = loopback(&cache, offers(listener.local_addr().unwrap()), true);
    fs::remove_dir_all(cache).unwrap();
    let link = &_door.links.here;
    let key = key(link);
    let wait = Some(Duration::from_secs(5));
    let expected = [first.as_slice(), TOO_BIG].concat();
    let runner = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(wait).unwrap();
        let mut reader = io::BufReader::new(&stream);
        let mut sent = String::new();
        while !sent.ends_with("\r\n\r\n") {
            assert_ne!(reader.read_line(&mut sent).unwrap(), 0);
        }
        let mut frames = vec![0; expected.len()];
        reader.read_exact(&mut frames).unwrap();
        assert!(frames == expected && reader.buffer().is_empty());
        stream
            .write_all(
                b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
                  Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n\r\n\x88\x02\x03\xf1",
            )
            .unwrap();
        // The frame that broke the limit, and all after it, stays with the gateway.
        stream
            .set_read_timeout(Some(Duration::from_millis(300)))
            .unwrap();
        assert!(matches!(
            stream.read(&mut [0; 1]),
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)
        ));
        sent
    });
    let mut client = TcpStream::connect(address(link)).unwrap();
    client.set_read_timeout(wait).unwrap();
    let head = format!(
        "GET /v1/realtime?model=boubou HTTP/1.1\r\n{UPGRADE}Authorization: Bearer {key}\r\n\r\n"
    );
    client
        .write_all(&[head.as_bytes(), &first, &last].concat())
        .unwrap();
    let mut reply = Vec::new();
    client.read_to_end(&mut reply).unwrap();
    assert!(reply.starts_with(b"HTTP/1.1 101 "));
    assert!(reply.ends_with(b"\r\n\r\n\x88\x02\x03\xf1"));
    let sent = runner.join().unwrap();
    assert!(sent.starts_with("GET /v1/realtime?model=boubou HTTP/1.1\r\n"));
}

/// A Realtime visitor and the runner's side of its conversation, which the runner has not
/// accepted yet.
fn realtime_visit() -> (Door, TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let cache = cache();
    let door = loopback(&cache, offers(listener.local_addr().unwrap()), true);
    fs::remove_dir_all(cache).unwrap();
    let link = &door.links.here;
    let wait = Some(Duration::from_secs(5));
    let mut client = TcpStream::connect(address(link)).unwrap();
    client.set_read_timeout(wait).unwrap();
    let head = format!(
        "GET /v1/realtime?model=boubou HTTP/1.1\r\n{UPGRADE}Authorization: Bearer {}\r\n\r\n",
        key(link)
    );
    client.write_all(head.as_bytes()).unwrap();
    let (mut runner, _) = listener.accept().unwrap();
    runner.set_read_timeout(wait).unwrap();
    let mut sent = Vec::new();
    while !sent.ends_with(b"\r\n\r\n") {
        let mut byte = [0];
        runner.read_exact(&mut byte).unwrap();
        sent.push(byte[0]);
    }
    (door, client, runner)
}

/// What a visitor reads when Boubou stops after the runner has sent `before`. The runner
/// sends `after` once it has stopped, and its conversation ends in any case.
fn read_while_stopping(before: &'static [u8], after: &'static [u8]) -> Vec<u8> {
    let (door, mut client, mut runner) = realtime_visit();
    runner.write_all(before).unwrap();
    let mut reply = vec![0; before.len()];
    if before.windows(4).any(|end| end == b"\r\n\r\n") {
        client.read_exact(&mut reply).unwrap();
    } else {
        reply.clear();
    }
    let closing = Arc::clone(&door.closing);
    let stopping = thread::spawn(move || {
        let started = Instant::now();
        drop(door);
        started.elapsed()
    });
    while !closing.load(Ordering::SeqCst) {
        thread::yield_now();
    }
    // Sent by a visitor that has not read the close yet.
    client.write_all(&masked_frame(0x81, 100)).unwrap();
    runner.write_all(after).unwrap();
    client.read_to_end(&mut reply).unwrap();
    drop(client);
    let mut rest = Vec::new();
    let _ = runner.read_to_end(&mut rest);
    // Nobody waited for the visitor after it left.
    assert!(stopping.join().unwrap() < LEAVING);
    reply
}

#[test]
fn realtime_says_that_boubou_is_going_away() {
    const ACCEPTED: &[u8] =
        b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n";
    const IDLE: &[u8] = b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n\x81\x02hi";
    // The first half of a frame, as while a reply is speaking.
    const SPEAKING: &[u8] = b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n\x81\x04so";
    for (before, after) in [(ACCEPTED, &b""[..]), (IDLE, b""), (SPEAKING, b"me")] {
        let expected = [before, after, GOING_AWAY].concat();
        assert_eq!(read_while_stopping(before, after), expected);
    }
    // A conversation that the runner had not accepted has not begun.
    for before in [&b""[..], b"HTTP/1.1 101 Swi"] {
        let reply = read_while_stopping(before, b"");
        api_refusal(str::from_utf8(&reply).unwrap(), 503, "shutting_down");
    }
}

#[test]
fn stopping_finishes_only_the_frame_that_has_begun() {
    // The runner has already sent more: the end of the message and part of another.
    const MORE: &[u8] = b"\x80\x02no\x81\x04mo";
    for (begun, rest, end) in [
        (&b"\x81\x04so"[..], &b"me"[..], GOING_AWAY),
        (b"\x81", b"\x02hi", GOING_AWAY),
        (b"\x01\x04so", b"me", GOING_AWAY),
        // No frame follows the runner's own close.
        (b"\x88\x02\x03", b"\xf4", b""),
    ] {
        let pair = || {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let near = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            (near, listener.accept().unwrap().0)
        };
        let ((mut client, socket), (server, mut runner)) = (pair(), pair());
        let mut visitor = Stamped::new(socket.try_clone().unwrap(), None, Some(false));
        let accepted = b"HTTP/1.1 101 Switching Protocols\r\n\r\n";
        visitor.write_all(&[accepted, begun].concat()).unwrap();
        runner.write_all(rest).unwrap();
        if !end.is_empty() {
            runner.write_all(MORE).unwrap();
        }
        runner.shutdown(Shutdown::Write).unwrap();
        let stopping = thread::spawn(move || {
            forward(
                visitor,
                &socket,
                server,
                b"",
                b"",
                &AtomicBool::new(true),
                &Ink::default(),
            )
        });
        let mut reply = Vec::new();
        client.read_to_end(&mut reply).unwrap();
        drop(client);
        stopping.join().unwrap().unwrap();
        assert_eq!(reply, [accepted, begun, rest, end].concat());
    }
}

#[test]
fn realtime_says_that_boubou_is_going_away_during_a_fast_reply() {
    let (door, mut client, mut runner) = realtime_visit();
    runner
        .write_all(b"HTTP/1.1 101 Switching Protocols\r\n\r\n")
        .unwrap();
    // A sound event of a 24 kHz reply. The runner has more of them than Boubou passes on.
    let size: u16 = 8397;
    let mut frame = vec![0x81, 126];
    frame.extend_from_slice(&size.to_be_bytes());
    frame.resize(frame.len() + usize::from(size), b'a');
    let sound = frame.clone();
    let speaking = thread::spawn(move || while runner.write_all(&sound).is_ok() {});
    let mut reply = Vec::new();
    while !reply.ends_with(b"\r\n\r\n") {
        let mut byte = [0];
        client.read_exact(&mut byte).unwrap();
        reply.push(byte[0]);
    }
    client.read_exact(&mut vec![0; 20 * frame.len()]).unwrap();
    let stopping = thread::spawn(move || {
        let started = Instant::now();
        drop(door);
        started.elapsed()
    });
    reply.clear();
    client.read_to_end(&mut reply).unwrap();
    drop(client);
    let sounds = reply.chunks_exact(frame.len());
    assert!(sounds.remainder() == GOING_AWAY, "cut off inside a frame");
    assert!(sounds.into_iter().all(|sound| sound == frame));
    assert!(stopping.join().unwrap() < LEAVING);
    speaking.join().unwrap();
}

#[test]
fn realtime_close_goes_only_between_frames_and_before_any_other_close() {
    let fragments = [&b"\x01\x02so\x89\x00\x80\x7e\x01\x00"[..], &[7; 256]].concat();
    let places = |bytes: &[u8]| {
        let mut frames = Outbound::default();
        let mut places = Vec::new();
        for (at, byte) in bytes.iter().enumerate() {
            frames.pass(&[*byte]);
            if frames.between_frames() && !frames.closed {
                places.push(at + 1);
            }
        }
        places
    };
    assert_eq!(places(&fragments), [4, 6, 266]);
    let mut whole = Outbound::default();
    whole.pass(&fragments);
    assert!(whole.between_frames());
    assert!(places(b"\x88\x02\x03\xf4").is_empty());
}
