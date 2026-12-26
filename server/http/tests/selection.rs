use super::*;

#[test]
fn transcription_only_gateway_preserves_access_and_relays_uploads() {
    for has_voices in [false, true] {
        let runner = TcpListener::bind("127.0.0.1:0").unwrap();
        runner.set_nonblocking(true).unwrap();
        let reservation = Arc::new(socket2::Socket::from(runner.try_clone().unwrap()));
        let mut api = offers(runner.local_addr().unwrap()).unwrap();
        api.reservation = Arc::downgrade(&reservation);
        api.voices = has_voices.then(|| VOICES.to_owned());
        api.profile.id = "qwen3-tts:0.6b-customvoice-whisper";
        let cache = cache();
        let door = Door::bind(
            0,
            &cache,
            None,
            Service::Transcription(api, TranscriptionBackend::Whisper),
            None,
            true,
            true,
            Ink::default(),
        )
        .unwrap();
        let links = &door.links;
        let link = &links.here;
        let public_key = key(link);
        let host = address(link);
        let get = |path: &str| {
            request(
                link,
                &format!(
                    "GET {path} HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {public_key}\r\n\r\n"
                ),
            )
        };
        let json = |response: &str| -> serde_json::Value {
            assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
            serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap()
        };
        assert_eq!(
            json(&get("/v1/capabilities")),
            serde_json::json!({
                "object": "boubou.capabilities", "api_version": 1, "state": "idle",
                "profile": "modular", "profile_id": "qwen3-tts:0.6b-customvoice-whisper",
                "model": MODEL,
                "components": {"stt": "whisper-large-v3-turbo", "llm": null, "tts": null},
                "transcription": {
                    "ready": true, "input_formats": ["wav", "flac", "ogg", "mp3"],
                    "formats": ["json", "text", "verbose_json"], "stream": false,
                    "language_hint": true,
                    "language_codes": crate::host::LANGUAGES.map(|(code, _)| code).as_slice(),
                    "max_file_bytes": MAX_FILE_BYTES,
                    "max_body_bytes": upload::MAX_TRANSCRIPTION_BODY, "max_seconds": MAX_SECONDS
                },
                "queue": {"max_waiters": MAX_WAITING, "max_wait_seconds": QUEUE_WAIT.as_secs()},
                "speech": null, "realtime": null
            })
        );
        assert_eq!(
            json(&get("/v1/models")),
            serde_json::json!({"object": "list", "data": [
                {"id": MODEL, "object": "model", "created": 0, "owned_by": "boubou"}
            ]})
        );

        let desk = door.desk.upgrade().unwrap();
        let seat = desk.seat(true).unwrap();
        for (method, path, extra) in [
            ("GET", "/v1/audio/voices", ""),
            ("POST", "/v1/audio/speech", "Content-Length: invalid\r\n"),
            ("GET", "/v1/realtime", UPGRADE),
        ] {
            let headers = if path == "/v1/realtime" {
                extra.replace("localhost", host)
            } else {
                format!("Host: {host}\r\n{extra}")
            };
            for (credential, status, code) in [
                ("wrong", 401, "invalid_api_key"),
                (public_key, 400, "unsupported_profile"),
            ] {
                let response = request(
                    link,
                    &format!(
                        "{method} {path} HTTP/1.1\r\n{headers}Authorization: Bearer {credential}\r\n\r\n"
                    ),
                );
                api_refusal(&response, status, code);
                if status == 400 {
                    assert!(
                        response.contains("only supports file transcription"),
                        "{response}"
                    );
                }
            }
        }
        let malformed = request(
            link,
            &format!(
                "GET /v1/realtime HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer wrong\r\n\r\n"
            ),
        );
        api_refusal(&malformed, 400, "invalid_request");
        let unauthorized = request(
            link,
            &format!(
                "POST /v1/audio/transcriptions HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer wrong\r\nContent-Length: 0\r\n\r\n"
            ),
        );
        api_refusal(&unauthorized, 401, "invalid_api_key");
        assert!(request(link, "GET / HTTP/1.1\r\n\r\n").starts_with("HTTP/1.1 404 "));
        let talk = format!("GET /talk?key={public_key} HTTP/1.1\r\n{UPGRADE}\r\n");
        assert!(request(link, &talk).starts_with("HTTP/1.1 404 "));
        assert_eq!(runner.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
        drop(seat);
        drop(desk);

        let (sent, received) = mpsc::channel();
        let worker = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut stream = loop {
                match runner.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error)
                        if error.kind() == ErrorKind::WouldBlock && Instant::now() < deadline =>
                    {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("fake runner accept failed: {error}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            sent.send(fixed_post(&stream)).unwrap();
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 13\r\nConnection: close\r\n\r\n{\"text\":\"ok\"}").unwrap();
        });
        let body = "--b\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.wav\"\r\n\r\nabc\r\n--b--\r\n";
        let response = request(
            link,
            &format!(
                "POST /v1/audio/transcriptions HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {public_key}\r\nContent-Type: multipart/form-data; boundary=b\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ),
        );
        assert_eq!(json(&response), serde_json::json!({"text": "ok"}));
        let upstream =
            String::from_utf8(received.recv_timeout(Duration::from_secs(5)).unwrap()).unwrap();
        assert!(upstream.contains(&format!("Boubou-Runner-Key: {RUNNER_KEY}\r\n")));
        assert!(!upstream.contains(public_key));
        assert!(!upstream.to_ascii_lowercase().contains("authorization:"));
        assert!(upstream.ends_with(body));
        worker.join().unwrap();
        drop(door);
        drop(reservation);
        fs::remove_dir_all(cache).unwrap();
    }
}

#[test]
fn file_filters_limit_discovery_and_requests_without_loading_a_model() {
    use boubou_runtime::Runtime;
    for (speech, transcription) in [(true, false), (false, true), (true, true)] {
        let cache = cache();
        let options = Options {
            port: 0,
            local: false,
            require_key: false,
            self_signed: false,
            headless: false,
            lan: false,
            ink: Ink::default(),
            files: Some(Beside {
                speech,
                transcription,
            }),
        };
        let runtime = Arc::new(Runtime::new(&cache, true));
        let service = Service::Local(runtime, options.files);
        let door = Door::open(&options, &cache, service).unwrap();
        assert!(door.headless && !door.approvals_active);
        let link = &door.links.here;
        let ask = |line: &str| {
            request(
                link,
                &format!("{line} HTTP/1.1\r\nHost: {}\r\n\r\n", address(link)),
            )
        };
        let get = |path: &str| {
            let reply = ask(&format!("GET {path}"));
            assert!(reply.starts_with("HTTP/1.1 200 "), "{reply}");
            serde_json::from_str::<serde_json::Value>(reply.split_once("\r\n\r\n").unwrap().1)
                .unwrap()
        };
        let details = get("/v1/capabilities");
        assert_eq!(details["speech"].is_object(), speech);
        assert_eq!(details["transcription"].is_object(), transcription);
        assert!(details["realtime"].is_null() && details["detection"].is_null());
        assert_eq!(details["voice_registration"], false);
        assert!(ask("GET /").starts_with("HTTP/1.1 404 "));
        assert!(ask("POST /v1/audio/detections").starts_with("HTTP/1.1 404 "));
        assert!(ask("POST /v1/audio/voices").starts_with("HTTP/1.1 405 "));
        if speech {
            let voices = get(&format!(
                "/v1/audio/voices?model={}",
                boubou_runtime::models::POCKET_SPEECH_PROFILE
            ));
            let first = &voices["voices"][0];
            assert_eq!(first["id"], "alba");
            assert_eq!(first["languages"][0]["code"], "en");
        } else {
            api_refusal(&ask("GET /v1/audio/voices"), 400, "unsupported_profile");
        }
        for (line, offered) in [
            ("POST /v1/audio/speech", speech),
            ("POST /v1/audio/transcriptions", transcription),
        ] {
            let reply = request(
                link,
                &format!(
                    "{line} HTTP/1.1\r\nHost: {}\r\nContent-Length: invalid\r\n\r\n",
                    address(link)
                ),
            );
            api_refusal(
                &reply,
                400,
                if offered {
                    "invalid_request"
                } else {
                    "unsupported_profile"
                },
            );
        }
        assert!(!cache.join("qwen").exists());
        drop(door);
        fs::remove_dir_all(cache).unwrap();
    }
}

#[test]
fn transcription_only_open_uses_headless_lifecycle_without_flag() {
    let runner = TcpListener::bind("127.0.0.1:0").unwrap();
    let cache = cache();
    let options = Options {
        port: 0,
        local: false,
        require_key: false,
        self_signed: false,
        headless: false,
        lan: false,
        ink: Ink::default(),
        files: None,
    };
    let service = Service::Transcription(
        offers(runner.local_addr().unwrap()).unwrap(),
        TranscriptionBackend::Whisper,
    );
    let door = Door::open(&options, &cache, service).unwrap();
    assert!(door.headless);
    assert!(!door.approvals_active);
    let stopped = AtomicBool::new(false);
    let result = door.wait(&stopped, || {
        stopped.store(true, Ordering::SeqCst);
        Ok(())
    });
    result.unwrap();
    assert!(cache.join("serve/key").is_file());
    drop(door);
    fs::remove_dir_all(cache).unwrap();
}
