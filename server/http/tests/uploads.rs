use super::*;
use crate::http::upload::{
    MAX_SPEECH_BODY, MAX_TRANSCRIPTION_BODY, RECOGNITION, RUNNER_IDLE, UPLOAD_IDLE,
};

fn expect(stream: &mut impl Read, bytes: &[u8]) {
    let mut actual = vec![0; bytes.len()];
    stream.read_exact(&mut actual).unwrap();
    assert_eq!(actual, bytes);
}

#[test]
fn a_runner_that_stops_before_accepting_an_upload_is_reported_unavailable() {
    let cache = cache();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut api = offers(listener.local_addr().unwrap()).unwrap();
    let reservation = Arc::new(listener.into());
    api.worker.0.reservation = Arc::downgrade(&reservation);
    let _door = loopback(&cache, Some(api), true);
    fs::remove_dir_all(&cache).unwrap();
    let mut client = robot_stream(&cache, &_door.links.here, false);
    write!(
        client,
        "POST /v1/audio/speech HTTP/1.1\r\nAuthorization: Bearer {}\r\n\
         Expect: 100-continue\r\nContent-Length: 2\r\n\r\n",
        key(&_door.links.here)
    )
    .unwrap();
    // The gateway connected, but the runner never accepted the queued socket.
    expect(&mut client, b"HTTP/1.1 100 Continue\r\n\r\n");
    drop(reservation);
    let mut reply = Vec::new();
    client.read_to_end(&mut reply).unwrap();
    api_refusal(
        &String::from_utf8(reply).unwrap(),
        503,
        "runner_unavailable",
    );
}

#[test]
fn a_runner_that_is_gone_or_closes_without_a_status_gets_runner_unavailable() {
    // Closing without a reply or partway through the status line. Never pass the fragment on.
    for (case, reply) in [("empty", ""), ("partial", "HTTP/1.1 20")] {
        let cache = cache();
        let runner = TcpListener::bind("127.0.0.1:0").unwrap();
        let api = runner.local_addr().unwrap();
        let door = loopback(&cache, offers(api), false);
        let desk = door.desk.clone();
        let link = &door.links.here;
        let body = format!(r#"{{"input":"{case}"}}"#);
        let mut client = TcpStream::connect(address(link)).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let framing = format!("Content-Length: {}", body.len());
        write!(client, "{}{body}", speech_head(link, &framing)).unwrap();

        let held = runner_connection(&runner);
        let sent = fixed_post(&held);
        let end = sent
            .windows(4)
            .position(|bytes| bytes == b"\r\n\r\n")
            .unwrap();
        let line = sent[..end].split(|byte| *byte == b'\n').next().unwrap();
        let mut words = line.split(|byte| byte.is_ascii_whitespace());
        assert_eq!(words.next(), Some(b"POST".as_slice()), "{case}");
        assert_eq!(words.next(), Some(b"/v1/audio/speech".as_slice()), "{case}");
        assert_eq!(&sent[end + 4..], body.as_bytes(), "{case}");
        (&held).write_all(reply.as_bytes()).unwrap();
        drop(held);
        let refused = read_all(&mut client);
        api_error(&refused, 503, "runner_unavailable");
        assert!(!refused.contains("HTTP/1.1 20\r\n"), "{case}: {refused}");
        drop(client);

        // Drop waits for admitted requests; do not inspect the listener if that wait expired.
        drop(door);
        assert_eq!(
            desk.strong_count(),
            0,
            "{case}: gateway workers still active"
        );
        assert_eq!(
            runner.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock,
            "{case}: another runner connection"
        );
        fs::remove_dir_all(cache).unwrap();
    }
    // gateway_workers_never_send_a_key_after_the_runner_releases_its_port covers a runner that is gone.
}

#[test]
fn a_runner_reply_sent_before_it_stopped_reading_still_reaches_the_client() {
    use socket2::{Domain, Socket, Type};
    use std::sync::atomic::{AtomicUsize, Ordering};
    // Small buffers make the gateway block while writing the body to the runner.
    let small = |send: bool| {
        let socket = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        if send {
            socket.set_send_buffer_size(16 * 1024).unwrap();
        } else {
            socket.set_recv_buffer_size(16 * 1024).unwrap();
        }
        socket
    };
    let listener = small(false);
    let any: SocketAddr = "127.0.0.1:0".parse().unwrap();
    listener.bind(&any.into()).unwrap();
    listener.listen(8).unwrap();
    let runner: TcpListener = listener.into();
    let cache = cache();
    let _door = loopback(&cache, offers(runner.local_addr().unwrap()), false);
    let link = &_door.links.here;
    let size = 24 << 20;
    let gateway: SocketAddr = address(link).parse().unwrap();
    let client = small(true);
    client.connect(&gateway.into()).unwrap();
    let mut client: TcpStream = client.into();
    client
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let head = format!(
        "POST /v1/audio/transcriptions HTTP/1.1\r\nOrigin: null\r\nAuthorization: Bearer {}\r\n\
         Content-Type: text/plain\r\nContent-Length: {size}\r\n\r\n",
        key(link)
    );
    client.write_all(head.as_bytes()).unwrap();
    let written = Arc::new(AtomicUsize::new(0));
    let mut writer = client.try_clone().unwrap();
    let progress = Arc::clone(&written);
    let upload = thread::spawn(move || {
        let block = [0; 4 * 1024];
        for _ in 0..size / block.len() {
            if writer.write_all(&block).is_err() {
                break;
            }
            progress.fetch_add(block.len(), Ordering::Relaxed);
        }
    });
    // Read only the head, the way the voice runner answers 415, then wait until the upload
    // stops moving because the gateway is blocked writing to the runner.
    let mut held = runner_connection(&runner);
    let mut sent = Vec::new();
    while !sent.ends_with(b"\r\n\r\n") {
        let mut byte = [0];
        held.read_exact(&mut byte).unwrap();
        sent.push(byte[0]);
    }
    let mut last = usize::MAX;
    while written.load(Ordering::Relaxed) != last {
        last = written.load(Ordering::Relaxed);
        thread::sleep(Duration::from_millis(300));
    }
    assert!(last < size, "The upload never filled the buffers");
    // Closing with unread input resets the connection under the gateway's blocked write.
    let refusal = "HTTP/1.1 415 Unsupported Media Type\r\nContent-Length: 4\r\n\r\nstop";
    held.write_all(refusal.as_bytes()).unwrap();
    drop(held);
    let reply =
        format!("HTTP/1.1 415 Unsupported Media Type\r\n{API_CORS}Content-Length: 4\r\n\r\nstop");
    expect(&mut client, reply.as_bytes());
    upload.join().unwrap();
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn an_informational_reply_keeps_the_upload_open_until_the_final_response() {
    let cache = cache();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let api = listener.local_addr().unwrap();
    let _door = loopback(&cache, offers(api), false);
    let link = &_door.links.here;
    for (origin, cors) in [("", ""), ("Origin: null\r\n", API_CORS)] {
        let mut client = robot_stream(&cache, link, false);
        write!(
            client,
            "POST /v1/audio/speech HTTP/1.1\r\nAuthorization: Bearer {}\r\n\
             {origin}Expect: 100-continue\r\nContent-Length: 2\r\n\r\n",
            key(link)
        )
        .unwrap();
        expect(&mut client, b"HTTP/1.1 100 Continue\r\n\r\n");
        client.write_all(b"{").unwrap();
        let (mut runner, _) = listener.accept().unwrap();
        runner
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let sent = format!(
            "POST /v1/audio/speech HTTP/1.1\r\nHost: {api}\r\nConnection: close\r\nBoubou-Runner-Key: {RUNNER_KEY}\r\nContent-Length: 2\r\n\r\n{{"
        );
        expect(&mut runner, sent.as_bytes());
        let hints = b"HTTP/1.1 103 Early Hints\r\nX-Note: test\r\n\r\n";
        runner.write_all(hints).unwrap();
        expect(&mut client, hints);
        client.write_all(b"}").unwrap();
        expect(&mut runner, b"}");
        let done = "Content-Length: 2\r\n\r\nOK";
        write!(
            runner,
            "HTTP/1.1 102 Processing\r\n\r\nHTTP/1.1 200 OK\r\n{done}"
        )
        .unwrap();
        runner.shutdown(Shutdown::Write).unwrap();
        let reply = format!("HTTP/1.1 102 Processing\r\n\r\nHTTP/1.1 200 OK\r\n{cors}{done}");
        expect(&mut client, reply.as_bytes());
        assert_eq!(runner.read(&mut [0]).unwrap(), 0);
    }
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn a_failed_reading_preserves_the_error_or_the_incomplete_audio_stream() {
    let cache = cache();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let _door = loopback(&cache, offers(listener.local_addr().unwrap()), true);
    let link = &_door.links.here;
    let error = r#"{"error":{"code":"inference_failed","type":"server_error","param":null,"message":"Check the model."}}"#;
    let failure = format!(
        "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nCache-Control: no-store\r\nContent-Length: {}\r\n\r\n{error}",
        error.len()
    );
    let audio = "HTTP/1.1 200 OK\r\nContent-Type: audio/pcm\r\nBoubou-Voice: default\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n\x01\x00\r\n";
    for reply in [failure, audio.into(), format!("{audio}0\r\n\r\n")] {
        let mut client = robot_stream(&cache, link, false);
        let body = r#"{"input":"Hello.","stream":true,"response_format":"pcm"}"#;
        write!(
            client,
            "POST /v1/audio/speech HTTP/1.1\r\nOrigin: null\r\nAuthorization: Bearer {}\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            key(link),
            body.len()
        )
        .unwrap();
        let (mut runner, _) = listener.accept().unwrap();
        assert!(fixed_post(&runner).ends_with(body.as_bytes()));
        runner.write_all(reply.as_bytes()).unwrap();
        drop(runner);
        let expected = reply.replacen("\r\n", &format!("\r\n{API_CORS}"), 1);
        expect(&mut client, expected.as_bytes());
        assert_eq!(client.read(&mut [0]).unwrap(), 0);
    }
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn a_refused_post_can_finish_writing_without_blocking_another_post() {
    let cache = cache();
    let runner = TcpListener::bind("127.0.0.1:0").unwrap();
    let door = loopback(&cache, offers(runner.local_addr().unwrap()), true);
    let restricted = loopback(
        &cache,
        Some(private_default(runner.local_addr().unwrap())),
        true,
    );
    let mut api = offers(runner.local_addr().unwrap()).unwrap();
    api.profile.beside.speech = false;
    let unselected = loopback(&cache, Some(api), true);
    fs::remove_dir_all(cache).unwrap();
    let link = &door.links.here;
    let _seat = seated(&door);
    let upgrade = "Upgrade: websocket\r\n";
    let probe = format!(
        "POST /v1/audio/speech HTTP/1.1\r\nOrigin: null\r\nAuthorization: Bearer {}\r\n\
         Expect: 100-continue\r\nContent-Length: 2\r\n\r\n",
        key(link)
    );
    for (target, path, extra, status, code) in [
        (link, "audio/transcriptions", "", 409, "busy"),
        (
            &restricted.links.here,
            "audio/speech",
            "",
            403,
            "voice_access_denied",
        ),
        (
            &unselected.links.here,
            "audio/speech",
            "",
            400,
            "unsupported_profile",
        ),
        (link, "missing", "", 404, "not_found"),
        (link, "models", "", 405, "method_not_allowed"),
        (link, "audio/speech", upgrade, 400, "invalid_request"),
    ] {
        for (framing, start, end) in [
            ("Content-Length: 4096", "", ""),
            ("Transfer-Encoding: chunked", "1000\r\n", "\r\n0\r\n\r\n"),
        ] {
            let mut client = TcpStream::connect(address(target)).unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            write!(
                client,
                "POST /v1/{path} HTTP/1.1\r\nOrigin: null\r\nAuthorization: Bearer {}\r\n\
                 {extra}{framing}\r\n\r\n{start}",
                key(target)
            )
            .unwrap();
            // The refusal has started. Leave it unread while another POST gets its turn.
            assert_eq!(client.peek(&mut [0]).unwrap(), 1);
            api_error(&request(link, &probe), 409, "busy");
            for _ in 0..4 {
                client.write_all(&[0; 1024]).unwrap();
            }
            client.write_all(end.as_bytes()).unwrap();
            let mut reply = String::new();
            client.read_to_string(&mut reply).unwrap();
            api_error(&reply, status, code);
        }
    }
    runner.set_nonblocking(true).unwrap();
    assert_eq!(runner.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
}

#[test]
fn a_long_recording_does_not_wait_for_the_runner_between_reads() {
    let cache = cache();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let api = listener.local_addr().unwrap();
    let _local = loopback(&cache, offers(api), false);
    let (_lan, network) = lan(&cache, offers(api), false);
    const LENGTH: usize = 20 << 20;
    for (encrypted, link) in [(false, &_local.links.here), (true, &network)] {
        let mut client = robot_stream(&cache, link, encrypted);
        let head = format!(
            "POST /v1/audio/transcriptions HTTP/1.1\r\nAuthorization: Bearer {}\r\n\
             Content-Length: {LENGTH}\r\n\r\n",
            key(link)
        );
        let started = Instant::now();
        let received = thread::scope(|scope| {
            let runner = scope.spawn(|| {
                let (mut runner, _) = listener.accept().unwrap();
                runner
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut buffer = vec![0; 1 << 16];
                let mut request = Vec::new();
                let whole = loop {
                    let read = runner.read(&mut buffer).unwrap();
                    assert_ne!(read, 0, "the upload was cut short");
                    request.extend_from_slice(&buffer[..read]);
                    if let Some(end) = request.windows(4).take(4096).position(|w| w == b"\r\n\r\n")
                        && request.len() >= end + 4 + LENGTH
                    {
                        break request.split_off(end + 4);
                    }
                };
                runner
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK")
                    .unwrap();
                whole
            });
            client.write_all(head.as_bytes()).unwrap();
            for block in 0..LENGTH / 65536 {
                client.write_all(&[block as u8; 65536]).unwrap();
            }
            client.flush().unwrap();
            let mut reply = String::new();
            let _ = client.read_to_string(&mut reply);
            assert!(reply.ends_with("\r\n\r\nOK"), "{reply}");
            runner.join().unwrap()
        });
        let took = started.elapsed();
        assert_eq!(received.len(), LENGTH);
        assert!(
            received
                .chunks(65536)
                .enumerate()
                .all(|(i, b)| b.iter().all(|&x| x == i as u8))
        );
        // 1,280 reads of 16 KB would wait at least 5 ms each.
        assert!(took < Duration::from_secs(5), "{took:?}");
    }
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn an_early_runner_refusal_releases_the_seat_and_survives_the_rest_of_the_upload() {
    let cache = cache();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let api = listener.local_addr().unwrap();
    let here = loopback(&cache, offers(api), false);
    let (there, network) = lan(&cache, offers(api), false);
    for (encrypted, door, link) in [(false, &here, &here.links.here), (true, &there, &network)] {
        let mut client = robot_stream(&cache, link, encrypted);
        write!(
            client,
            "POST /v1/audio/transcriptions HTTP/1.1\r\nAuthorization: Bearer {}\r\n\
             Origin: null\r\nExpect: 100-continue\r\nContent-Length: 65536\r\n\r\n",
            key(link)
        )
        .unwrap();
        expect(&mut client, b"HTTP/1.1 100 Continue\r\n\r\n");
        let (mut runner, _) = listener.accept().unwrap();
        runner
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let sent = format!(
            "POST /v1/audio/transcriptions HTTP/1.1\r\nHost: {api}\r\nConnection: close\r\nBoubou-Runner-Key: {RUNNER_KEY}\r\n\
             Content-Length: 65536\r\n\r\n"
        );
        expect(&mut runner, sent.as_bytes());
        let status = "HTTP/1.1 413 Too Large\r\n";
        let body = "Content-Length: 4\r\n\r\nstop";
        let block = [0; 8192];
        let blocks_sent = if encrypted {
            // Closing with unread input can reset the connection after the reply.
            client.write_all(&block).unwrap();
            assert_eq!(runner.peek(&mut [0]).unwrap(), 1);
            runner
                .write_all(format!("{status}{body}").as_bytes())
                .unwrap();
            drop(runner);
            1
        } else {
            // Another runner drains its input before finishing the response.
            runner.write_all(status.as_bytes()).unwrap();
            assert_eq!(runner.read(&mut [0]).unwrap(), 0);
            runner.write_all(body.as_bytes()).unwrap();
            runner.shutdown(Shutdown::Write).unwrap();
            0
        };
        freed(door);

        // A client that received Continue can finish sending before it reads again.
        for _ in blocks_sent..8 {
            client.write_all(&block).unwrap();
            client.flush().unwrap();
        }
        let reply = format!("{status}{API_CORS}{body}");
        expect(&mut client, reply.as_bytes());
    }
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn chunked_posts_stream_one_body_and_keep_client_metadata_at_the_gateway() {
    let cache = cache();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let api = listener.local_addr().unwrap();
    let _local = loopback(&cache, offers(api), true);
    let (_network, network) = lan(&cache, offers(api), true);
    let key = key(&_local.links.here);
    let text = br#"{"input":"Authorization: Bearer unused"}"#;
    let form = b"--b\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.wav\"\r\n\
                 \r\n\xff\x00\r\n0\r\n\r\n\x80\r\n--b--\r\n";
    for (encrypted, link) in [(false, &_local.links.here), (true, &network)] {
        let (query, auth) = if encrypted {
            (format!("?app=test&k%65y={key}"), String::new())
        } else {
            (
                "?app=test".into(),
                format!("Authorization: Bearer {key}\r\n"),
            )
        };
        for (route, media, body) in [
            ("speech", "application/json; charset=utf-8", text.as_slice()),
            (
                "transcriptions",
                "multipart/form-data; boundary=\"b\"",
                form.as_slice(),
            ),
        ] {
            let mut client = robot_stream(&cache, link, encrypted);
            let head = format!(
                "POST /v1/audio/{route}{query} HTTP/1.1\r\nHost: app.test\r\n{auth}Origin: null\r\n\
                 Cookie: private\r\nProxy-Authorization: private\r\nX-Boubou-Internal-Key: private\r\n\
                 boubou-runner-key: forged\r\nBoubou-Runner-Key: client\r\n\
                 Connection: keep-alive\r\nExpect: 100-Continue\r\ncontent-type: {media}\r\n\
                 Transfer-Encoding: Chunked\r\nTrailer: X-Note\r\n\r\n"
            );
            client.write_all(head.as_bytes()).unwrap();
            expect(&mut client, b"HTTP/1.1 100 Continue\r\n\r\n");
            let (mut runner, _) = listener.accept().unwrap();
            runner
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let (first, last) = body.split_at(body.len() / 2);
            let size = body.len();
            write!(client, "00{size:X};note=\"client only\"\r\n").unwrap();
            client.write_all(first).unwrap();
            // The runner can start reading even before the end of the first chunk.
            let expected = format!(
                "POST /v1/audio/{route} HTTP/1.1\r\nHost: {api}\r\nConnection: close\r\nBoubou-Runner-Key: {RUNNER_KEY}\r\n\
                 Content-Type: {media}\r\nTransfer-Encoding: chunked\r\n\r\n{size:x}\r\n"
            );
            expect(&mut runner, expected.as_bytes());
            expect(&mut runner, first);
            client.write_all(last).unwrap();
            client
                .write_all(b"\r\n0;done\r\nX-Note: private\r\n\r\nextra")
                .unwrap();
            expect(&mut runner, last);
            expect(&mut runner, b"\r\n0\r\n\r\n");
            client.write_all(b"more outside the body").unwrap();
            runner
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK")
                .unwrap();
            runner.shutdown(Shutdown::Write).unwrap();
            let reply = format!("HTTP/1.1 200 OK\r\n{API_CORS}Content-Length: 2\r\n\r\nOK");
            expect(&mut client, reply.as_bytes());
            assert_eq!(runner.read(&mut [0]).unwrap(), 0);
        }
    }
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn audio_framing_follows_access_and_profile_checks_but_precedes_capacity() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let cache = cache();
    let _door = loopback(&cache, offers(listener.local_addr().unwrap()), false);
    let link = &_door.links.here;
    let _seat = seated(&_door);
    let ask = |link: &str, credential: &str, framing: &str| {
        request(
            link,
            &format!(
                "POST /v1/audio/transcriptions HTTP/1.1\r\nOrigin: null\r\nAuthorization: Bearer {credential}\r\n\
                 Expect: 100-continue\r\n{framing}\r\n\r\n"
            ),
        )
    };
    let both = "Content-Length: 3\r\nTransfer-Encoding: chunked";
    api_error(&ask(link, "wrong", both), 401, "invalid_api_key");
    let mut api = offers(listener.local_addr().unwrap()).unwrap();
    api.profile.beside.transcription = false;
    let unselected = loopback(&cache, Some(api), false);
    let other = &unselected.links.here;
    api_error(&ask(other, key(other), both), 400, "unsupported_profile");
    for framing in [
        both,
        "Content-Length: 3\r\ncontent-length: 4",
        "Content-Length: 3, 3",
        "Content-Length: +3",
        "Content-Length:",
        "Transfer-Encoding: gzip, chunked",
        "Transfer-Encoding: chunked\r\ntransfer-encoding: chunked",
        "Content-Type: application/json\r\nContent-Type: text/plain",
    ] {
        api_error(&ask(link, key(link), framing), 400, "invalid_request");
    }
    // A length too large to count is oversized, not malformed, and also precedes capacity.
    let huge = "Content-Length: 18446744073709551616";
    api_error(&ask(link, key(link), huge), 413, "body_too_large");
    api_error(
        &ask(
            link,
            key(link),
            "Transfer-Encoding: chunked\r\n\r\nbad size",
        ),
        409,
        "busy",
    );
    listener.set_nonblocking(true).unwrap();
    assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn an_incomplete_upload_ends_with_one_readable_error() {
    let cache = cache();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let api = listener.local_addr().unwrap();
    let _door = loopback(&cache, offers(api), false);
    let link = &_door.links.here;
    let wait = Some(Duration::from_secs(5));
    for (framing, prefix, end) in [
        ("Content-Length: 3", "{}", ""),
        (
            "Transfer-Encoding: chunked",
            "2\r\n{}\r\n",
            "0\r\nbad trailer\r\n\r\n",
        ),
    ] {
        let mut client = TcpStream::connect(address(link)).unwrap();
        client.set_read_timeout(wait).unwrap();
        write!(
            client,
            "POST /v1/audio/speech HTTP/1.1\r\nOrigin: null\r\nAuthorization: Bearer {}\r\n\
             Expect: 100-continue\r\n{framing}\r\n\r\n",
            key(link)
        )
        .unwrap();
        expect(&mut client, b"HTTP/1.1 100 Continue\r\n\r\n");
        let (mut runner, _) = listener.accept().unwrap();
        runner.set_read_timeout(wait).unwrap();
        client.write_all(prefix.as_bytes()).unwrap();
        let expected = format!(
            "POST /v1/audio/speech HTTP/1.1\r\nHost: {api}\r\nConnection: close\r\nBoubou-Runner-Key: {RUNNER_KEY}\r\n{framing}\r\n\r\n{prefix}"
        );
        expect(&mut runner, expected.as_bytes());
        if end.is_empty() {
            client.shutdown(Shutdown::Write).unwrap();
        }
        api_error(&exchange(client, end), 400, "invalid_request");
        assert_eq!(runner.read(&mut [0]).unwrap(), 0);
    }
    freed(&_door);
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn an_upload_left_behind_in_the_line_never_completes_at_the_runner() {
    let cache = cache();
    let runner = TcpListener::bind("127.0.0.1:0").unwrap();
    let api = runner.local_addr().unwrap();
    let _door = loopback(&cache, offers(api), false);
    fs::remove_dir_all(cache).unwrap();
    let link = &_door.links.here;
    // Fail rather than hang if the gateway never contacts the runner.
    runner.set_nonblocking(true).unwrap();
    let accept = || {
        let deadline = Instant::now() + Duration::from_secs(5);
        let stream = loop {
            match runner.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "The runner was never contacted");
                    thread::sleep(Duration::from_millis(2));
                }
                Err(error) => panic!("{error}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
    };
    let connect = |request: &str| {
        let mut client = TcpStream::connect(address(link)).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        client.write_all(request.as_bytes()).unwrap();
        client
    };
    let answer = |mut runner: TcpStream, mut client: TcpStream| {
        runner
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK")
            .unwrap();
        drop(runner);
        let mut reply = String::new();
        client.read_to_string(&mut reply).unwrap();
        assert_eq!(reply, "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK");
    };
    let post = |framing: &str| {
        format!(
            "POST /v1/audio/transcriptions HTTP/1.1\r\nAuthorization: Bearer {}\r\n{framing}\r\n",
            key(link)
        )
    };
    let forwarded = |framing: &str| {
        format!(
            "POST /v1/audio/transcriptions HTTP/1.1\r\nHost: {api}\r\nConnection: close\r\n\
             Boubou-Runner-Key: {RUNNER_KEY}\r\n{framing}\r\n"
        )
    };
    // More than the gateway keeps for a waiting upload, yet within the socket buffers,
    // so the whole body is already sent when its program leaves.
    let body = "x".repeat(MAX_MESSAGE + MAX_MESSAGE / 2);
    let size = body.len();
    let fixed = format!("Content-Length: {size}\r\n");
    let chunked = "Transfer-Encoding: chunked\r\n";
    let chunks = format!("{size:x}\r\n{body}\r\n0\r\n\r\n");
    for (sent, expected) in [
        (post(&fixed) + &body, forwarded(&fixed) + &body),
        (post(chunked) + &chunks, forwarded(chunked) + &chunks),
        // Bytes after the body are dropped and cannot hide that the program left.
        (
            post(&fixed) + &body + &"\r\n".repeat(MAX_MESSAGE / 8),
            forwarded(&fixed) + &body,
        ),
    ] {
        // An empty reading holds the seat.
        let reading = connect(&post("Content-Length: 0\r\n"));
        let mut first = accept();
        expect(&mut first, forwarded("Content-Length: 0\r\n").as_bytes());
        drop(connect(&sent));
        // Let the gateway take what it keeps for a waiting upload.
        thread::sleep(Duration::from_millis(300));
        answer(first, reading);

        // The runner hears all but the last byte, then the gateway goes.
        let mut abandoned = Vec::new();
        accept().read_to_end(&mut abandoned).unwrap();
        assert_eq!(abandoned, &expected.as_bytes()[..expected.len() - 1]);

        // A program that stays sends the same request to the end.
        let staying = connect(&sent);
        let mut next = accept();
        expect(&mut next, expected.as_bytes());
        answer(next, staying);
    }
}

/// A runner stand-in that records each forwarded request and answers when told. It stops
/// once dropped.
struct QueuedRunner {
    address: SocketAddr,
    arrived: Receiver<String>,
    answers: Option<Sender<()>>,
}

impl QueuedRunner {
    fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (received, arrived) = mpsc::channel();
        let (answer, answers) = mpsc::channel::<()>();
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                if let Err(mpsc::TryRecvError::Disconnected) = answers.try_recv() {
                    return;
                }
                let sent = String::from_utf8(fixed_post(&stream)).unwrap();
                if received.send(sent).is_err() || answers.recv().is_err() {
                    return;
                }
                let _ = (&stream).write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK");
            }
        });
        Self {
            address,
            arrived,
            answers: Some(answer),
        }
    }

    fn received(&self) -> String {
        self.arrived.recv_timeout(Duration::from_secs(5)).unwrap()
    }

    fn answer(&self) {
        self.answers.as_ref().unwrap().send(()).unwrap();
    }
}

impl Drop for QueuedRunner {
    fn drop(&mut self) {
        self.answers = None;
        let _ = TcpStream::connect(self.address);
    }
}

/// Waits until `count` audio POSTs hold or wait for a turn.
pub(super) fn line_holds(door: &Door, count: usize) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while door
        .desk
        .upgrade()
        .unwrap()
        .queue
        .line
        .lock()
        .unwrap()
        .len()
        != count
    {
        assert!(Instant::now() < deadline, "The line never held {count}");
        thread::sleep(Duration::from_millis(2));
    }
}

fn read_reply(client: &TcpStream) -> String {
    let mut reply = String::new();
    let mut client = client;
    client.read_to_string(&mut reply).unwrap();
    reply
}

#[test]
fn eight_posts_wait_their_turn_and_a_ninth_is_told_to_retry() {
    let cache = cache();
    let runner = QueuedRunner::new();
    let door = loopback(&cache, offers(runner.address), false);
    fs::remove_dir_all(cache).unwrap();
    let link = &door.links.here;
    let post = |n: usize, extra: &str| {
        let body = format!(r#"{{"input":"Reading {n}."}}"#);
        format!(
            "POST /v1/audio/speech HTTP/1.1\r\nOrigin: null\r\nAuthorization: Bearer {}\r\n\
             {extra}Content-Length: {}\r\n\r\n{body}",
            key(link),
            body.len()
        )
    };
    let connect = |n| {
        let mut client = TcpStream::connect(address(link)).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        client.write_all(post(n, "").as_bytes()).unwrap();
        client
    };
    let served = |n: usize, client: TcpStream| {
        let sent = runner.received();
        assert!(sent.ends_with(&format!(r#""Reading {n}."}}"#)), "{sent}");
        runner.answer();
        let reply = read_reply(&client);
        assert!(reply.starts_with("HTTP/1.1 200 OK\r\n") && reply.ends_with("OK"));
    };

    let active = connect(0);
    assert!(runner.received().ends_with(r#""Reading 0."}"#));
    line_holds(&door, 1);
    let waiting: Vec<_> = (1..=MAX_WAITING)
        .map(|n| {
            let client = connect(n);
            line_holds(&door, n + 1);
            client
        })
        .collect();
    for extra in ["", "Expect: 100-continue\r\n"] {
        let full = request(link, &post(99, extra));
        api_error(&full, 429, "queue_full");
        assert!(full.contains("\r\nRetry-After: 1\r\n"), "{full}");
        assert!(!full.contains("100 Continue"), "{full}");
    }
    line_holds(&door, MAX_WAITING + 1);
    // Reads need no place in the line.
    let models = format!(
        "GET /v1/models HTTP/1.1\r\nAuthorization: Bearer {}\r\n\r\n",
        key(link)
    );
    assert!(request(link, &models).starts_with("HTTP/1.1 200 "));
    runner.answer();
    assert!(read_reply(&active).ends_with("OK"));
    // The refused requests never reached the runner, and the rest keep their order.
    for (n, client) in (1..).zip(waiting) {
        served(n, client);
    }
    served(MAX_WAITING + 1, connect(MAX_WAITING + 1));
}

#[test]
fn a_post_waits_only_behind_posts_and_not_too_long() {
    let cache = cache();
    let runner = QueuedRunner::new();
    let door = loopback(&cache, offers(runner.address), false);
    fs::remove_dir_all(cache).unwrap();
    let link = &door.links.here;
    // The gateway keeps no time for speech, so the active POST outlasts the queue.
    let post = format!(
        "POST /v1/audio/speech HTTP/1.1\r\nOrigin: null\r\nAuthorization: Bearer {}\r\n\
         Content-Length: 2\r\n\r\nab",
        key(link)
    );

    // Behind a conversation, every POST is busy at once, however many arrive together.
    let seat = seated(&door);
    {
        let desk = door.desk.upgrade().unwrap();
        let turn = desk.turn(&mut io::empty(), &mut Vec::new()).unwrap();
        assert!(matches!(turn, Err(Refusal::Busy)));
    }
    let burst: Vec<_> = (0..MAX_WAITING + 4)
        .map(|_| {
            let post = post.clone();
            let link = link.clone();
            thread::spawn(move || request(&link, &post))
        })
        .collect();
    for reply in burst {
        api_error(&reply.join().unwrap(), 409, "busy");
    }
    drop(seat);
    line_holds(&door, 0);
    let deadline = Instant::now() + Duration::from_secs(5);
    while door
        .desk
        .upgrade()
        .unwrap()
        .queue
        .seated
        .load(Ordering::SeqCst)
    {
        assert!(Instant::now() < deadline, "The visit never left");
        thread::sleep(Duration::from_millis(2));
    }

    // Behind another POST, a waiter gives up after the queue deadline.
    let active = TcpStream::connect(address(link)).unwrap();
    (&active).write_all(post.as_bytes()).unwrap();
    runner.received();
    let started = Instant::now();
    let timeout = request(link, &post);
    assert!(started.elapsed() >= QUEUE_WAIT, "{:?}", started.elapsed());
    api_error(&timeout, 503, "queue_timeout");
    assert!(!timeout.contains("\r\nRetry-After:"));
    // The active request was unaffected, and the line is free again.
    line_holds(&door, 1);
    runner.answer();
    assert!(read_reply(&active).ends_with("OK"));
    let next = thread::spawn({
        let (link, post) = (link.clone(), post.clone());
        move || request(&link, &post)
    });
    runner.received();
    runner.answer();
    assert!(next.join().unwrap().ends_with("OK"));
}

/// The runner's next connection, or a failure if the gateway never makes one.
fn runner_connection(runner: &TcpListener) -> TcpStream {
    runner.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let stream = loop {
        match runner.accept() {
            Ok((stream, _)) => break stream,
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline, "The runner was never contacted");
                thread::sleep(Duration::from_millis(2));
            }
            Err(error) => panic!("{error}"),
        }
    };
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream
}

#[test]
fn announced_lengths_over_the_route_limit_never_reach_the_runner() {
    let cache = cache();
    let runner = TcpListener::bind("127.0.0.1:0").unwrap();
    let _door = loopback(&cache, offers(runner.local_addr().unwrap()), false);
    fs::remove_dir_all(cache).unwrap();
    let link = &_door.links.here;
    let head = |path: &str, length: &str| {
        format!(
            "POST /v1/audio/{path} HTTP/1.1\r\nOrigin: null\r\nAuthorization: Bearer {}\r\n\
             Expect: 100-continue\r\nContent-Length: {length}\r\n\r\n",
            key(link)
        )
    };
    for (path, limit) in [
        ("speech", MAX_SPEECH_BODY),
        ("transcriptions", MAX_TRANSCRIPTION_BODY),
    ] {
        for length in [
            (limit + 1).to_string(),
            u64::MAX.to_string(),
            "9".repeat(40),
        ] {
            let reply = request(link, &head(path, &length));
            api_error(&reply, 413, "body_too_large");
            assert!(!reply.contains("100 Continue"), "{reply}");
        }
        runner.set_nonblocking(true).unwrap();
        assert_eq!(runner.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
        // At the limit the upload gets its turn.
        let mut client = TcpStream::connect(address(link)).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        client
            .write_all(head(path, &limit.to_string()).as_bytes())
            .unwrap();
        expect(&mut client, b"HTTP/1.1 100 Continue\r\n\r\n");
        let upstream = runner_connection(&runner);
        // The size is refused ahead of capacity, while that upload holds the seat.
        let over = head(path, &(limit + 1).to_string());
        api_error(&request(link, &over), 413, "body_too_large");
        // A sender that ignores the error and writes its body still reads it whole.
        let body = "x".repeat(MAX_SPEECH_BODY as usize + 1);
        let unasked = over.replace("Expect: 100-continue\r\n", "") + &body;
        api_error(&request(link, &unasked), 413, "body_too_large");
        drop((upstream, client));
    }
}

#[test]
fn chunked_payload_over_the_route_limit_stops_before_the_runner_has_a_request() {
    let cache = cache();
    let runner = TcpListener::bind("127.0.0.1:0").unwrap();
    let _door = loopback(&cache, offers(runner.local_addr().unwrap()), false);
    fs::remove_dir_all(cache).unwrap();
    let link = &_door.links.here;
    let limit = MAX_SPEECH_BODY as usize;
    let post = |chunks: &str| {
        format!(
            "POST /v1/audio/speech HTTP/1.1\r\nOrigin: null\r\nAuthorization: Bearer {}\r\n\
             Transfer-Encoding: chunked\r\n\r\n{chunks}",
            key(link)
        )
    };
    let chunk = |size: usize| {
        format!(
            "{size:x};padding={}\r\n{}\r\n",
            "0".repeat(64),
            "x".repeat(size)
        )
    };
    let send = |text: String| {
        let link = link.clone();
        thread::spawn(move || request(&link, &text))
    };

    // Exactly the limit, with chunk metadata on top, is relayed whole.
    let whole = chunk(limit / 2).repeat(2) + "0\r\n\r\n";
    let client = send(post(&whole));
    let mut upstream = runner_connection(&runner);
    let mut sent = Vec::new();
    let mut buffer = [0; 16 * 1024];
    while !sent.ends_with(b"\r\n0\r\n\r\n") {
        let read = upstream.read(&mut buffer).unwrap();
        assert_ne!(read, 0);
        sent.extend_from_slice(&buffer[..read]);
    }
    upstream
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK")
        .unwrap();
    drop(upstream);
    assert!(client.join().unwrap().ends_with("OK"));

    // One byte more is refused. The runner never sees the final chunk.
    let over = chunk(limit - 1) + &chunk(2) + "0\r\n\r\n";
    let client = send(post(&over));
    let mut partial = Vec::new();
    runner_connection(&runner)
        .read_to_end(&mut partial)
        .unwrap();
    let refused = format!("\r\n{:x}\r\n", 2);
    assert!(
        !partial
            .windows(refused.len())
            .any(|w| w == refused.as_bytes())
    );
    assert!(!partial.ends_with(b"0\r\n\r\n"));
    api_error(&client.join().unwrap(), 413, "body_too_large");

    // A chunk announcing too much with the head is refused before the runner hears of it,
    // even when its size is too large to count.
    for size in [format!("{:x}", limit + 1), "1".repeat(20)] {
        let reply = request(link, &post(&format!("{size}\r\nx")));
        api_error(&reply, 413, "body_too_large");
    }
    runner.set_nonblocking(true).unwrap();
    assert_eq!(runner.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
}

fn speech_head(link: &str, framing: &str) -> String {
    format!(
        "POST /v1/audio/speech HTTP/1.1\r\nOrigin: null\r\nAuthorization: Bearer {}\r\n{framing}\r\n\r\n",
        key(link)
    )
}

fn read_all(client: &mut TcpStream) -> String {
    let mut reply = Vec::new();
    client.read_to_end(&mut reply).unwrap();
    String::from_utf8_lossy(&reply).into()
}

fn ok(reply: &str) {
    assert!(
        reply.starts_with("HTTP/1.1 200 OK\r\n") && reply.ends_with("\r\n\r\nOK"),
        "{reply}"
    );
}

#[test]
fn a_stalled_upload_times_out_and_a_slow_one_finishes() {
    let cache = cache();
    let runner = TcpListener::bind("127.0.0.1:0").unwrap();
    let _door = loopback(&cache, offers(runner.local_addr().unwrap()), false);
    let link = &_door.links.here;
    for (framing, part, forwarded) in [
        ("Content-Length: 4", "{}", "{}"),
        ("Transfer-Encoding: chunked", "4\r\n{}", "4\r\n{}"),
        (
            "Transfer-Encoding: chunked",
            "4\r\n{}{}\r\n",
            "4\r\n{}{}\r\n",
        ),
    ] {
        let mut client = TcpStream::connect(address(link)).unwrap();
        client.set_read_timeout(Some(UPLOAD_IDLE * 4)).unwrap();
        // The gateway's clock starts after this write, so the measured wait is never shorter.
        let started = Instant::now();
        write!(client, "{}{part}", speech_head(link, framing)).unwrap();
        let mut held = runner_connection(&runner);
        let reply = read_all(&mut client);
        let waited = started.elapsed();
        assert!(
            waited > UPLOAD_IDLE && waited < UPLOAD_IDLE * 3,
            "{waited:?}"
        );
        api_error(&reply, 408, "upload_timeout");
        // The runner gets the head and the partial body, never a whole request.
        let mut sent = Vec::new();
        held.read_to_end(&mut sent).unwrap();
        let sent = String::from_utf8(sent).unwrap();
        assert!(
            sent.ends_with(&format!("{framing}\r\n\r\n{forwarded}")),
            "{sent:?}"
        );
    }
    // Each byte resets the clock, so a slow upload that keeps moving finishes.
    let body = "{\"input\":1}";
    let mut client = TcpStream::connect(address(link)).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let framing = format!("Content-Length: {}", body.len());
    client
        .write_all(speech_head(link, &framing).as_bytes())
        .unwrap();
    let held = runner_connection(&runner);
    let started = Instant::now();
    for bytes in body.as_bytes().chunks(3) {
        client.write_all(bytes).unwrap();
        thread::sleep(UPLOAD_IDLE.mul_f32(0.6));
    }
    assert!(started.elapsed() > UPLOAD_IDLE * 2);
    assert!(fixed_post(&held).ends_with(body.as_bytes()));
    (&held)
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK")
        .unwrap();
    drop(held);
    ok(&read_all(&mut client));
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn time_in_line_does_not_count_toward_an_upload_timeout() {
    let cache = cache();
    let runner = TcpListener::bind("127.0.0.1:0").unwrap();
    let door = loopback(&cache, offers(runner.local_addr().unwrap()), false);
    let link = &door.links.here;
    let mut first = TcpStream::connect(address(link)).unwrap();
    first
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(first, "{}{{}}", speech_head(link, "Content-Length: 2")).unwrap();
    let held = runner_connection(&runner);
    assert!(fixed_post(&held).ends_with(b"{}"));
    // The second POST sends half its body, then waits in line well past the upload limit.
    let mut second = TcpStream::connect(address(link)).unwrap();
    second
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(second, "{}{{", speech_head(link, "Content-Length: 2")).unwrap();
    line_holds(&door, 2);
    thread::sleep(UPLOAD_IDLE * 2);
    (&held)
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK")
        .unwrap();
    drop(held);
    ok(&read_all(&mut first));
    let held = runner_connection(&runner);
    second.write_all(b"}").unwrap();
    assert!(fixed_post(&held).ends_with(b"{}"));
    (&held)
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK")
        .unwrap();
    drop(held);
    ok(&read_all(&mut second));
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn a_started_reply_that_stalls_is_cut_short_but_a_slow_runner_is_waited_for() {
    let cache = cache();
    let runner = TcpListener::bind("127.0.0.1:0").unwrap();
    let _door = loopback(&cache, offers(runner.local_addr().unwrap()), false);
    let link = &_door.links.here;
    let audio = "HTTP/1.1 200 OK\r\nContent-Type: audio/pcm\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n\x01\x00\r\n";
    let mut client = TcpStream::connect(address(link)).unwrap();
    client.set_read_timeout(Some(RUNNER_IDLE * 4)).unwrap();
    write!(client, "{}{{}}", speech_head(link, "Content-Length: 2")).unwrap();
    let mut held = runner_connection(&runner);
    assert!(fixed_post(&held).ends_with(b"{}"));
    let started = Instant::now();
    held.write_all(audio.as_bytes()).unwrap();
    let reply = read_all(&mut client);
    let waited = started.elapsed();
    assert!(
        waited > RUNNER_IDLE && waited < RUNNER_IDLE * 3,
        "{waited:?}"
    );
    // The client sees the stream end without its last chunk.
    assert_eq!(reply, audio.replacen("\r\n", &format!("\r\n{API_CORS}"), 1));
    assert_eq!(held.read(&mut [0]).unwrap(), 0);

    // Work that is not streamed sends nothing until it is done, so silence before a reply
    // starts is not a stall. Once it starts, each byte resets the clock.
    let mut client = TcpStream::connect(address(link)).unwrap();
    client.set_read_timeout(Some(RUNNER_IDLE * 6)).unwrap();
    write!(client, "{}{{}}", speech_head(link, "Content-Length: 2")).unwrap();
    let mut held = runner_connection(&runner);
    assert!(fixed_post(&held).ends_with(b"{}"));
    thread::sleep(RUNNER_IDLE.mul_f32(1.5));
    for part in ["HTTP/1.1 200 OK\r\n", "Content-Length: 2\r\n\r\n", "OK"] {
        held.write_all(part.as_bytes()).unwrap();
        thread::sleep(RUNNER_IDLE.mul_f32(0.6));
    }
    drop(held);
    ok(&read_all(&mut client));
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn a_transcription_without_a_result_in_time_ends_once() {
    let cache = cache();
    let runner = TcpListener::bind("127.0.0.1:0").unwrap();
    let _door = loopback(&cache, offers(runner.local_addr().unwrap()), false);
    let link = &_door.links.here;
    let post = || {
        let mut client = TcpStream::connect(address(link)).unwrap();
        client.set_read_timeout(Some(RECOGNITION * 4)).unwrap();
        write!(
            client,
            "POST /v1/audio/transcriptions HTTP/1.1\r\nAuthorization: Bearer {}\r\n\
             Content-Length: 2\r\n\r\n{{}}",
            key(link)
        )
        .unwrap();
        let held = runner_connection(&runner);
        assert!(fixed_post(&held).ends_with(b"{}"));
        (client, held)
    };

    // A result that starts just in time still arrives, however long its rest takes.
    let (mut client, mut held) = post();
    thread::sleep(RECOGNITION.mul_f32(0.8));
    for part in ["HTTP/1.1 200 OK\r\n", "Content-Length: 2\r\n\r\n", "OK"] {
        held.write_all(part.as_bytes()).unwrap();
        thread::sleep(RECOGNITION.mul_f32(0.4));
    }
    drop(held);
    ok(&read_all(&mut client));

    // Nothing of an unfinished status line comes before the refusal, nor does a late result
    // follow it.
    for start in ["", "HTTP/1.1 200"] {
        let (mut client, mut held) = post();
        let sent = Instant::now();
        held.write_all(start.as_bytes()).unwrap();
        let reply = read_all(&mut client);
        let waited = sent.elapsed();
        assert!(
            waited > RECOGNITION.mul_f32(0.9) && waited < RECOGNITION * 2,
            "{waited:?}"
        );
        api_refusal(&reply, 504, "runner_timeout");
        // The runner learns that nobody waits any more.
        assert_eq!(held.read(&mut [0]).unwrap(), 0);
        let _ = held.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK");
    }
    let (mut client, mut held) = post();
    held.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK")
        .unwrap();
    drop(held);
    ok(&read_all(&mut client));
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn stopping_admits_no_one_new_and_tells_waiting_requests_but_lets_the_runner_finish() {
    if crate::test_support::passed_alone() {
        return;
    }
    let cache = cache();
    let runner = QueuedRunner::new();
    let door = loopback(&cache, offers(runner.address), false);
    fs::remove_dir_all(cache).unwrap();
    let link = door.links.here.clone();
    let post = |n: usize| {
        let body = format!(r#"{{"input":"Reading {n}."}}"#);
        let text = format!(
            "POST /v1/audio/speech HTTP/1.1\r\nAuthorization: Bearer {}\r\n\
             Content-Length: {}\r\n\r\n{body}",
            key(&link),
            body.len()
        );
        let mut client = TcpStream::connect(address(&link)).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        client.write_all(text.as_bytes()).unwrap();
        client
    };
    let active = post(0);
    assert!(runner.received().ends_with(r#""Reading 0."}"#));
    line_holds(&door, 1);
    let waiting = post(1);
    line_holds(&door, 2);
    // Admitted before the stop, but not yet asking for anything.
    let holders = Arc::strong_count(&door.desk.upgrade().unwrap());
    let early = TcpStream::connect(address(&link)).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Arc::strong_count(&door.desk.upgrade().unwrap()) <= holders {
        assert!(
            Instant::now() < deadline,
            "The connection was never admitted"
        );
        thread::sleep(Duration::from_millis(2));
    }

    let began = Instant::now();
    let answer = runner.answers.clone().unwrap();
    thread::scope(|scope| {
        // The runner answers while stopping waits for it.
        scope.spawn(move || {
            thread::sleep(Duration::from_millis(100));
            answer.send(()).unwrap();
        });
        drop(door);
    });
    // Stopping waited for the runner's answer, then up to a second for the early connection.
    let took = began.elapsed();
    assert!(
        took >= LEAVING && took < DRAIN + LEAVING + Duration::from_millis(300),
        "{took:?}"
    );
    assert!(read_reply(&active).ends_with("OK"));
    api_refusal(&read_reply(&waiting), 503, "shutting_down");
    let refused = TcpStream::connect(address(&link)).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::ConnectionRefused);
    // The port is free for the next start.
    drop(TcpListener::bind(address(&link)).unwrap());
    let models = format!(
        "GET /v1/models HTTP/1.1\r\nAuthorization: Bearer {}\r\n\r\n",
        key(&link)
    );
    api_refusal(&exchange(early, &models), 503, "shutting_down");
    // Nothing else reached the runner.
    assert!(
        runner
            .arrived
            .recv_timeout(Duration::from_millis(200))
            .is_err()
    );
}

/// A runner that takes one request, sends `reply`, and then says nothing more.
fn silent_runner(reply: &'static [u8]) -> (SocketAddr, Receiver<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let (arrived, arrivals) = mpsc::channel();
    thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        fixed_post(&stream);
        (&stream).write_all(reply).unwrap();
        arrived.send(()).unwrap();
        // Hold the connection open until the test ends.
        thread::sleep(Duration::from_secs(10));
        drop(stream);
    });
    (address, arrivals)
}

#[test]
fn stopping_cancels_an_upload_the_runner_has_not_answered_after_a_short_wait() {
    for (reply, expected) in [
        (&b""[..], None),
        (
            &b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nOK"[..],
            Some("OK"),
        ),
    ] {
        let cache = cache();
        let (address_of_runner, arrivals) = silent_runner(reply);
        let door = loopback(&cache, offers(address_of_runner), false);
        fs::remove_dir_all(cache).unwrap();
        let link = &door.links.here;
        let body = r#"{"input":"Hello."}"#;
        let mut client = TcpStream::connect(address(link)).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        write!(
            client,
            "POST /v1/audio/speech HTTP/1.1\r\nAuthorization: Bearer {}\r\n\
             Content-Length: {}\r\n\r\n{body}",
            key(link),
            body.len()
        )
        .unwrap();
        arrivals.recv_timeout(Duration::from_secs(5)).unwrap();
        let began = Instant::now();
        drop(door);
        // A refused upload keeps reading what its program still sends, within `LEAVING`.
        let took = began.elapsed();
        let most = DRAIN + LEAVING + Duration::from_millis(800);
        assert!(took >= DRAIN && took < most, "{took:?} {expected:?}");
        let reply = read_reply(&client);
        match expected {
            // Nothing had reached the client, so it learns why.
            None => api_refusal(&reply, 503, "shutting_down"),
            // A reply already under way is cut short, never followed by a second status.
            Some(start) => {
                assert!(reply.starts_with("HTTP/1.1 200 OK\r\n"), "{reply}");
                assert!(reply.ends_with(start) && !reply.contains("503"), "{reply}");
            }
        }
    }
}
