use super::*;

#[test]
fn nobody_is_admitted_to_a_stuck_runner_before_it_is_replaced() {
    let socket =
        Arc::new(socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap());
    let mut api = runner_that_confirms(Arc::default()).unwrap();
    api.worker.0.reservation = Arc::downgrade(&socket);
    let stuck = api.worker.0.stuck.clone();
    let cache = cache();
    let door = loopback(&cache, Some(api), true);
    fs::remove_dir_all(cache).unwrap();
    let desk = door.desk.upgrade().unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    drop(desk.seat(false).unwrap());
    while !stuck.load(Ordering::SeqCst) {
        assert!(Instant::now() < until, "It was never called stuck");
        thread::sleep(Duration::from_millis(2));
    }
    // Longer than the pause between two looks at the runner.
    thread::sleep(WAITING * 3);
    assert!(desk.seat(false).is_none());
    // Replacing a runner starts by releasing its port.
    drop(socket);
    while desk.seat(false).is_none() {
        assert!(Instant::now() < until, "The seat was never freed");
        thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn the_runner_is_busy_until_it_confirms_that_the_last_owner_is_gone() {
    let idle = Arc::new(AtomicBool::new(false));
    let cache = cache();
    let door = loopback(&cache, runner_that_confirms(Arc::clone(&idle)), true);
    fs::remove_dir_all(cache).unwrap();
    let link = door.links.here.clone();
    let auth = format!("Authorization: Bearer {}\r\n", key(&link));
    let state = || {
        let reply = request(
            &link,
            &format!("GET /v1/capabilities HTTP/1.1\r\n{auth}\r\n"),
        );
        let (_, body) = reply.split_once("\r\n\r\n").unwrap();
        let body: serde_json::Value = serde_json::from_str(body).unwrap();
        body["state"].as_str().unwrap().to_owned()
    };
    let becomes = |expected: &str| {
        let until = Instant::now() + Duration::from_secs(5);
        while state() != expected {
            assert!(Instant::now() < until, "never {expected}");
            thread::sleep(Duration::from_millis(5));
        }
    };
    // The relay takes a moment to notice that its visitor left.
    let settles = || {
        let desk = door.desk.upgrade().unwrap();
        let until = Instant::now() + Duration::from_secs(5);
        while !desk.queue.settling.load(Ordering::SeqCst) {
            assert!(Instant::now() < until, "The visit never ended");
            thread::sleep(Duration::from_millis(2));
        }
    };
    let visit = || {
        let mut visitor = TcpStream::connect(address(&link)).unwrap();
        visitor
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        write!(
            visitor,
            "GET /v1/realtime?model=boubou HTTP/1.1\r\n{UPGRADE}{auth}\r\n"
        )
        .unwrap();
        let mut status = [0; 12];
        visitor.read_exact(&mut status).unwrap();
        (visitor, str::from_utf8(&status[9..]).unwrap().to_owned())
    };
    let read_aloud = || {
        request(
            &link,
            &format!(
                "POST /v1/audio/speech HTTP/1.1\r\n{auth}Content-Type: application/json\r\nContent-Length: 2\r\n\r\n{{}}"
            ),
        )
    };
    assert_eq!(state(), "idle");
    let (visitor, status) = visit();
    assert_eq!((status.as_str(), state().as_str()), ("101", "busy"));
    drop(visitor);
    settles();
    // The runner is still busy with the visit, so nobody gets in.
    let started = Instant::now();
    assert_eq!(visit().1, "409");
    assert!(started.elapsed() >= HANDOFF);
    assert_eq!(state(), "busy");
    thread::scope(|scope| {
        // A text waits for it. A conversation that comes later does not go first.
        let text = scope.spawn(read_aloud);
        uploads::line_holds(&door, 1);
        let started = Instant::now();
        assert_eq!(visit().1, "409");
        assert!(started.elapsed() < HANDOFF && !text.is_finished());
        idle.store(true, Ordering::SeqCst);
        assert!(text.join().unwrap().ends_with("read"));
    });
    becomes("idle");
    // One after another, as a program sends the sentences of a reply.
    for _ in 0..5 {
        assert!(read_aloud().ends_with("read"));
    }
    let (visitor, status) = visit();
    assert_eq!(status, "101");
    idle.store(false, Ordering::SeqCst);
    drop(visitor);
    settles();
    // With no text in line, a conversation waits for a moment.
    thread::scope(|scope| {
        let next = scope.spawn(visit);
        thread::sleep(HANDOFF / 5);
        idle.store(true, Ordering::SeqCst);
        assert_eq!(next.join().unwrap().1, "101");
    });
    becomes("idle");
    // A text that has not sat down yet still goes first.
    let desk = door.desk.upgrade().unwrap();
    desk.queue
        .line
        .lock()
        .unwrap()
        .push_back(thread::current().id());
    assert!(desk.seat(true).is_none());
    drop(desk.seat(false).unwrap());
    desk.queue.line.lock().unwrap().clear();
    drop(desk);
    becomes("idle");
    // Stopping does not wait for a runner that never confirms.
    idle.store(false, Ordering::SeqCst);
    drop(visit());
    settles();
    let started = Instant::now();
    drop(door);
    assert!(started.elapsed() < LEAVING);
}

#[test]
fn a_text_is_read_aloud_by_the_model_server_while_its_program_holds_the_seat() {
    // A stand-in for the model server's voice. Keep the private request out of the reply.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let api = listener.local_addr().unwrap();
    let (received, arrived) = mpsc::channel();
    let (finish, finished) = mpsc::channel();
    thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let sent = fixed_post(&stream);
            received.send(sent).unwrap();
            // The program, or the test, may have left.
            let _ = finished.recv();
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nRIFF");
        }
    });
    let cache = cache();
    let door = loopback(&cache, offers(api), false);
    fs::remove_dir_all(cache).unwrap();
    let (link, key) = (door.links.here.as_str(), key(&door.links.here));
    // More text than the door reads before it decides.
    let body = format!(r#"{{"input":"{}"}}"#, "word ".repeat(1000));
    let post = |key: &str, body: &str| {
        let length = body.len();
        format!(
            "POST /v1/audio/speech?client=app HTTP/1.1\r\nAuthorization: Bearer {key}\r\nContent-Length: {length}\r\n\r\n{body}"
        )
    };
    let send = |request: &str| {
        let mut program = TcpStream::connect(address(link)).unwrap();
        program.write_all(request.as_bytes()).unwrap();
        program
    };
    let ask = || {
        let program = send(&post(key, &body));
        let asked = arrived.recv_timeout(Duration::from_secs(5));
        let sent = asked.expect("The seat was taken, or the model server never asked");
        let visit = realtime(link, "", Some(key), None);
        assert_eq!(status(visit), 409, "The voice is busy");
        (program, sent)
    };

    // The voices a text can name are listed under the same key. A program here needs none.
    let list =
        |key: &str| format!("GET /v1/audio/voices HTTP/1.1\r\nAuthorization: Bearer {key}\r\n\r\n");
    let page = |asked: String| asked.replacen("\r\n", "\r\nOrigin: https://page.test\r\n", 1);
    for wrong in [post("wrong", ""), list("wrong")] {
        api_error(&request(link, &page(wrong)), 401, "invalid_api_key");
    }
    assert!(door.console.asks.is_empty());
    let own = request(
        link,
        &format!(
            "GET /v1/audio/voices HTTP/1.1\r\nHost: {}\r\n\r\n",
            address(link)
        ),
    );
    assert!(
        own.starts_with("HTTP/1.1 200 OK\r\n") && own.ends_with(VOICES),
        "{own}"
    );
    let got = format!("GET /v1/audio/speech?key={key} HTTP/1.1\r\n\r\n");
    let wrong = request(link, &got);
    assert!(wrong.starts_with("HTTP/1.1 405 ") && !wrong.contains(ANY_SITE));
    let (program, sent) = ask();
    // A refusal never joins the line behind the active reading.
    api_error(
        &request(link, &page(post("wrong", ""))),
        401,
        "invalid_api_key",
    );
    let invalid = post(key, "").replace("Content-Length: 0", "Content-Length: -1");
    api_error(&request(link, &page(invalid)), 400, "invalid_request");
    // The list needs no seat, so it is there while the voice reads.
    let listed = request(link, &list(key));
    let json = "HTTP/1.1 200 OK\r\nContent-Type: application/json; charset=utf-8\r\n";
    assert!(
        listed.starts_with(json) && listed.ends_with(VOICES),
        "{listed}"
    );
    let read = |mut program: TcpStream| {
        finish.send(()).unwrap();
        let mut answer = String::new();
        program.read_to_string(&mut answer).unwrap();
        answer
    };
    let answer = read(program);
    // The model server was asked to answer once, and its answer came back whole.
    assert_eq!(answer, "HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nRIFF");
    let expected = |route: &str, media: &str, body: &str| {
        format!(
            "POST /v1/audio/{route} HTTP/1.1\r\nHost: {api}\r\nConnection: close\r\nBoubou-Runner-Key: {RUNNER_KEY}\r\n{media}Content-Length: {}\r\n\r\n{body}",
            body.len()
        )
    };
    assert_eq!(sent, expected("speech", "", &body).as_bytes());

    // A reading or a recording waits behind the active text. A program that
    // leaves with most of its text still unread loses its place.
    let second = r#"{"input":"Bearer unused ?key=example"}"#;
    let media = "Content-Type: multipart/form-data; boundary=b\r\n";
    let form = format!(
        "--b\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.wav\"\r\n\
         \r\n{}\r\n--b--\r\n",
        "\0\x01".repeat(3000)
    );
    let upload = format!(
        "POST /v1/audio/transcriptions?client=app HTTP/1.1\r\nAuthorization: Bearer {key}\r\n\
         X-Boubou-Key: private\r\nBoubou-Runner-Key: forged\r\n{media}Content-Length: {}\r\n\r\n{form}",
        form.len()
    );
    let quiet = || arrived.recv_timeout(Duration::from_millis(300)).is_err();
    for (request, wanted) in [
        (post(key, second), expected("speech", "", second)),
        (upload, expected("transcriptions", media, &form)),
    ] {
        let ((reading, _), mut waiting) = (ask(), send(&request));
        waiting.write_all(b"extra bytes outside the body").unwrap();
        drop(send(&post(key, &body)));
        assert!(quiet(), "The second request did not wait for the first");
        assert_eq!(read(reading), answer);
        assert_eq!(
            arrived.recv_timeout(Duration::from_secs(5)).unwrap(),
            wanted.as_bytes()
        );
        assert_eq!(read(waiting), answer);
        assert!(quiet(), "A text nobody waits for was read");
    }

    // The answer freed the seat for the next program, which frees it by leaving early.
    drop(ask());
    freed(&door);
}

#[test]
fn speech_reaches_the_program_before_completion_and_skipping_closes_the_upstream() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let api = listener.local_addr().unwrap();
    let cache = cache();
    let _door = loopback(&cache, offers(api), false);
    fs::remove_dir_all(cache).unwrap();
    let link = &_door.links.here;
    let body = r#"{"input":"Hello.","response_format":"pcm","stream":true}"#;
    let post = format!(
        "POST /v1/audio/speech HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        address(link),
        body.len()
    );
    let first = b"HTTP/1.1 200 OK\r\nContent-Type: audio/pcm\r\nTransfer-Encoding: chunked\r\n\r\n4\r\n\x01\x00\x02\x00\r\n";
    let wait = Some(Duration::from_secs(5));
    let model = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let sent = fixed_post(&stream);
        assert!(sent.ends_with(body.as_bytes()));
        stream.write_all(first).unwrap();
        // No more audio or final chunk. Only the program leaving can end the reading.
        assert_eq!(stream.read(&mut [0]).unwrap(), 0);
    });
    let mut program = TcpStream::connect(address(link)).unwrap();
    program.set_read_timeout(wait).unwrap();
    program.write_all(post.as_bytes()).unwrap();
    let mut heard = vec![0; first.len()];
    program.read_exact(&mut heard).unwrap();
    assert_eq!(heard, first);
    drop(program);
    model.join().unwrap();
    freed(&_door);
}

#[test]
fn a_web_app_from_another_site_asks_first_then_reads_what_it_is_answered() {
    // A stand-in for the model server: it answers every text with the same sound, and every
    // recording with the same words.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let api = listener.local_addr().unwrap();
    let (received, requests) = mpsc::channel();
    thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let sent = fixed_post(&stream);
            let answer = match sent.starts_with(b"POST /v1/audio/transcriptions ") {
                true => {
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 14\r\n\r\n{\"text\":\"Hi.\"}"
                }
                false => {
                    "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nBoubou-Voice: default\r\nContent-Length: 4\r\n\r\nRIFF"
                }
            };
            received.send(sent).unwrap();
            stream.write_all(answer.as_bytes()).unwrap();
        }
    });
    let cache = cache();
    let door = loopback(&cache, offers(api), false);
    let strict = loopback(&cache, offers(api), true);
    let keyed = &strict.links;
    let (network, lan_link) = lan(&cache, offers(api), true);
    let (link, key) = (door.links.here.as_str(), key(&door.links.here));
    let site = "Origin: https://app.test\r\n";

    // A preflight permits SDK headers without echoing or repairing unrecognized names.
    let preflight = format!(
        "OPTIONS /v1/audio/speech HTTP/1.1\r\n{site}Access-Control-Request-Method: POST\r\nAccess-Control-Request-Headers: authorization, content-type, X-Stainless-Lang, openai-beta, x-a:b, x-unknown\r\n\r\n"
    );
    let answer = request(link, &preflight);
    assert!(
        answer.starts_with("HTTP/1.1 204 No Content\r\n"),
        "{answer}"
    );
    assert!(answer.contains(ANY_SITE));
    let headers = answer.to_ascii_lowercase();
    let allowed = headers
        .lines()
        .find_map(|s| s.strip_prefix("access-control-allow-headers: "))
        .unwrap();
    for name in [
        "authorization",
        "content-type",
        "x-stainless-lang",
        "openai-beta",
    ] {
        assert!(allowed.split(", ").any(|h| h == name), "{answer}");
    }
    assert!(
        !allowed.contains("x-a:b") && !allowed.contains("x-ab") && !allowed.contains("x-unknown")
    );
    assert!(answer.contains("Access-Control-Allow-Private-Network: true\r\n"));
    assert!(door.console.asks.is_empty(), "The person was asked");

    // With the key, the page reads the model it may name, and the sound read for its text.
    let models = format!("GET /v1/models HTTP/1.1\r\n{site}Authorization: Bearer {key}\r\n\r\n");
    let listed = request(link, &models);
    assert!(listed.starts_with("HTTP/1.1 200 OK\r\n"), "{listed}");
    assert!(listed.contains(API_CORS));
    let body = listed.split("\r\n\r\n").nth(1).unwrap();
    let body: serde_json::Value = serde_json::from_str(body).unwrap();
    assert_eq!(body["data"][0]["id"], MODEL);
    let text = r#"{"model":"tts-1","voice":"alloy","input":"Hello"}"#;
    let check = |route: &str, media: &str, body: &str| {
        let expected = format!(
            "POST /v1/audio/{route} HTTP/1.1\r\nHost: {api}\r\nConnection: close\r\nBoubou-Runner-Key: {RUNNER_KEY}\r\n\
             Content-Type: {media}\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        assert!(
            requests.try_recv().unwrap() == expected.as_bytes(),
            "Unexpected {route} request"
        );
    };
    let speech = || check("speech", "application/json", text);
    let post = |extra: &str| {
        let length = text.len();
        format!(
            "POST /v1/audio/speech HTTP/1.1\r\n{extra}Authorization: Bearer {key}\r\nContent-Type: application/json\r\nContent-Length: {length}\r\n\r\n{text}"
        )
    };
    let read = request(link, &post(site));
    speech();
    assert!(read.contains("Boubou-Voice: default\r\n"));
    let stamped = format!("HTTP/1.1 200 OK\r\n{API_CORS}Content-Type: audio/wav\r\n");
    assert!(
        read.starts_with(&stamped) && read.ends_with("RIFF"),
        "{read}"
    );

    // A recording is written down the same way, however much of it there is.
    let recording = "x".repeat(200_000);
    let form = format!(
        "--b\r\nContent-Disposition: form-data; name=\"file\"; filename=\"recording.wav\"\r\n\r\n{recording}\r\n--b--\r\n"
    );
    let length = form.len();
    let transcription = || check("transcriptions", "multipart/form-data; boundary=b", &form);
    let upload = format!(
        "POST /v1/audio/transcriptions HTTP/1.1\r\n{site}Authorization: Bearer {key}\r\nContent-Type: multipart/form-data; boundary=b\r\nContent-Length: {length}\r\n\r\n{form}"
    );
    let transcript = r#"{"text":"Hi."}"#;
    let written = format!(
        "HTTP/1.1 200 OK\r\n{API_CORS}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{transcript}",
        transcript.len()
    );
    assert_eq!(request(link, &upload), written);
    transcription();

    // A native SDK can use the loopback address and its placeholder for both POSTs.
    let host = format!("Host: {}\r\n", address(link));
    let sdk = |head: &str| request(link, &head.replace(site, &host).replace(key, "unused"));
    assert!(sdk(&post(site)).ends_with("RIFF"));
    speech();
    assert!(sdk(&upload).ends_with(r#"{"text":"Hi."}"#));
    transcription();

    // The printed key still admits both requests when the owner requires it.
    assert!(request(&keyed.here, &post(site)).ends_with("RIFF"));
    speech();
    assert!(request(&keyed.here, &upload).ends_with(r#"{"text":"Hi."}"#));
    transcription();
    assert!(strict.console.asks.is_empty());

    // During the HTTPS transition a query key still admits a reading.
    let legacy = post(site)
        .replace(&format!("Authorization: Bearer {key}\r\n"), "")
        .replace("/speech ", &format!("/speech?app=web&k%65y={key} "));
    assert!(exchange(lan_tls(&cache, &lan_link), &legacy).ends_with("RIFF"));
    speech();
    assert_eq!(exchange(lan_tls(&cache, &lan_link), &upload), written);
    transcription();
    assert!(network.console.asks.is_empty());
    fs::remove_dir_all(cache).unwrap();

    // A program is answered as before, and so is a page whose key is wrong, readably.
    let own = request(link, &post(""));
    speech();
    assert!(
        own.starts_with("HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\n"),
        "{own}"
    );
    let own = request(link, &format!("GET /v1/models HTTP/1.1\r\n{host}\r\n"));
    assert!(own.starts_with("HTTP/1.1 200 OK\r\n") && !own.contains(ANY_SITE));
    let wrong = models.replace(key, "wrong");
    api_error(&request(link, &wrong), 401, "invalid_api_key");
    assert!(door.console.asks.is_empty());
}
