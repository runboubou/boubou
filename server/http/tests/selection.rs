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
fn speech_only_gateway_preserves_access_and_relays_speech() {
    let runner = TcpListener::bind("127.0.0.1:0").unwrap();
    runner.set_nonblocking(true).unwrap();
    let reservation = Arc::new(socket2::Socket::from(runner.try_clone().unwrap()));
    let catalog = r#"{"voices":[{"id":"default","name":"Alba","languages":[{"code":"en","title":"English"}]}]}"#;
    let mut api = offers(runner.local_addr().unwrap()).unwrap();
    api.reservation = Arc::downgrade(&reservation);
    api.voices = Some(catalog.into());
    api.profile.id = crate::host::POCKET_SPEECH_PROFILE;
    let cache = cache();
    let door = Door::bind(
        0,
        &cache,
        None,
        Service::Speech(api),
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
    let capabilities = json(&get("/v1/capabilities"));
    assert_eq!(
        capabilities["components"],
        serde_json::json!({"stt": null, "llm": null, "tts": crate::host::POCKET_SPEECH_PROFILE})
    );
    assert_eq!(capabilities["transcription"], serde_json::Value::Null);
    assert_eq!(capabilities["realtime"], serde_json::Value::Null);
    assert_eq!(
        capabilities["speech"],
        serde_json::json!({
            "ready": true, "formats": ["wav", "pcm"], "sample_rate_hz": 24000,
            "stream": true, "strict_voice": true, "voice_selection": false,
            "default_voice": "default", "max_input_chars": MAX_INPUT_CHARS,
            "max_body_bytes": upload::MAX_SPEECH_BODY
        })
    );
    assert_eq!(
        capabilities["queue"],
        serde_json::json!({"max_waiters": MAX_WAITING, "max_wait_seconds": QUEUE_WAIT.as_secs()})
    );
    assert_eq!(
        json(&get("/v1/audio/voices")),
        serde_json::from_str::<serde_json::Value>(catalog).unwrap()
    );
    assert_eq!(json(&get("/v1/models"))["data"][0]["id"], MODEL);
    for (method, path, extra) in [
        (
            "POST",
            "/v1/audio/transcriptions",
            "Content-Length: invalid\r\n",
        ),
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
        }
    }
    let unauthorized = request(
        link,
        &format!(
            "POST /v1/audio/speech HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer wrong\r\nContent-Length: 0\r\n\r\n"
        ),
    );
    api_refusal(&unauthorized, 401, "invalid_api_key");
    assert!(request(link, "GET / HTTP/1.1\r\n\r\n").starts_with("HTTP/1.1 404 "));
    assert_eq!(runner.accept().unwrap_err().kind(), ErrorKind::WouldBlock);

    let (sent, received) = mpsc::channel();
    let worker = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut stream = loop {
            match runner.accept() {
                Ok((stream, _)) => break stream,
                Err(error)
                    if error.kind() == ErrorKind::WouldBlock && Instant::now() < deadline =>
                {
                    thread::sleep(Duration::from_millis(10))
                }
                Err(error) => panic!("fake runner accept failed: {error}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        sent.send(fixed_post(&stream)).unwrap();
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\npcm")
            .unwrap();
    });
    let body = r#"{"input":"Hello.","voice":"default"}"#;
    let response = request(
        link,
        &format!(
            "POST /v1/audio/speech HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {public_key}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        ),
    );
    assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
    assert!(response.ends_with("pcm"));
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

#[test]
fn linux_combined_public_discovery_advertises_parakeet() {
    let speech_runner = TcpListener::bind("127.0.0.1:0").unwrap();
    let stt_runner = TcpListener::bind("127.0.0.1:0").unwrap();
    let speech_reservation = Arc::new(socket2::Socket::from(speech_runner.try_clone().unwrap()));
    let stt_reservation = Arc::new(socket2::Socket::from(stt_runner.try_clone().unwrap()));
    let mut speech = offers(speech_runner.local_addr().unwrap()).unwrap();
    speech.reservation = Arc::downgrade(&speech_reservation);
    speech.profile.id = crate::host::POCKET_SPEECH_PROFILE;
    speech.voices = Some(crate::host::voices(speech.profile.id, None));
    let mut transcription = offers(stt_runner.local_addr().unwrap()).unwrap();
    transcription.reservation = Arc::downgrade(&stt_reservation);
    transcription.profile.id = crate::host::POCKET_SPEECH_PROFILE;
    let cache = cache();
    let door = Door::bind(
        0,
        &cache,
        None,
        Service::SpeechTranscription {
            speech,
            transcription,
            backend: TranscriptionBackend::Parakeet,
        },
        None,
        true,
        true,
        Ink::default(),
    )
    .unwrap();
    let links = &door.links;
    let link = &links.here;
    let public_key = key(link);
    let response = request(
        link,
        &format!("GET /v1/capabilities HTTP/1.1\r\nAuthorization: Bearer {public_key}\r\n\r\n"),
    );
    assert!(response.starts_with("HTTP/1.1 200 "));
    let result: serde_json::Value =
        serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(result["components"]["stt"], "parakeet-tdt-0.6b-v3");
    assert_eq!(
        result["components"]["tts"],
        crate::host::POCKET_SPEECH_PROFILE
    );
    assert!(result["components"]["llm"].is_null());
    assert_eq!(result["speech"]["ready"], true);
    assert_eq!(result["transcription"]["ready"], true);
    assert!(result["realtime"].is_null());
    drop(door);
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn speech_transcription_gateway_routes_to_distinct_private_runners() {
    let speech_runner = TcpListener::bind("127.0.0.1:0").unwrap();
    let transcription_runner = TcpListener::bind("127.0.0.1:0").unwrap();
    let headless_cache = cache();
    let options = Options {
        port: 0,
        local: false,
        require_key: false,
        self_signed: false,
        headless: false,
        lan: false,
        ink: Ink::default(),
        beside: Beside::ALL,
    };
    let headless_door = Door::open(
        &options,
        &headless_cache,
        Service::SpeechTranscription {
            speech: offers(speech_runner.local_addr().unwrap()).unwrap(),
            transcription: offers(transcription_runner.local_addr().unwrap()).unwrap(),
            backend: TranscriptionBackend::Whisper,
        },
    )
    .unwrap();
    assert!(headless_door.headless);
    assert!(!headless_door.approvals_active);
    drop(headless_door);
    fs::remove_dir_all(headless_cache).unwrap();
    speech_runner.set_nonblocking(true).unwrap();
    transcription_runner.set_nonblocking(true).unwrap();
    let speech_reservation = Arc::new(socket2::Socket::from(speech_runner.try_clone().unwrap()));
    let transcription_reservation = Arc::new(socket2::Socket::from(
        transcription_runner.try_clone().unwrap(),
    ));
    let mut speech = offers(speech_runner.local_addr().unwrap()).unwrap();
    speech.reservation = Arc::downgrade(&speech_reservation);
    speech.runner_key = "speech-private".into();
    speech.profile.id = crate::host::POCKET_SPEECH_PROFILE;
    speech.voices = Some(crate::host::voices(speech.profile.id, None));
    let mut transcription = offers(transcription_runner.local_addr().unwrap()).unwrap();
    transcription.reservation = Arc::downgrade(&transcription_reservation);
    transcription.runner_key = "transcription-private".into();
    transcription.profile.id = crate::host::WHISPER_PROFILE;
    let cache = cache();
    let door = Door::bind(
        0,
        &cache,
        None,
        Service::SpeechTranscription {
            speech,
            transcription,
            backend: TranscriptionBackend::Whisper,
        },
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
    let discovery = request(
        link,
        &format!(
            "GET /v1/capabilities HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {public_key}\r\n\r\n"
        ),
    );
    assert!(discovery.starts_with("HTTP/1.1 200 "));
    let capabilities: serde_json::Value =
        serde_json::from_str(discovery.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(capabilities["state"], "idle");
    assert_eq!(capabilities["speech"]["ready"], true);
    assert_eq!(capabilities["transcription"]["ready"], true);
    assert_eq!(capabilities["components"]["stt"], "whisper-large-v3-turbo");
    assert_eq!(
        capabilities["components"]["tts"],
        crate::host::POCKET_SPEECH_PROFILE
    );
    assert!(capabilities["components"]["llm"].is_null());
    assert!(capabilities["realtime"].is_null());
    let voices = request(
        link,
        &format!(
            "GET /v1/audio/voices HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {public_key}\r\n\r\n"
        ),
    );
    assert!(voices.starts_with("HTTP/1.1 200 "));
    let catalog: serde_json::Value =
        serde_json::from_str(voices.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(catalog["voices"][0]["id"], "default");
    let models = request(
        link,
        &format!(
            "GET /v1/models HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {public_key}\r\n\r\n"
        ),
    );
    let models: serde_json::Value =
        serde_json::from_str(models.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(models["data"][0]["id"], MODEL);
    for path in ["/v1/audio/speech", "/v1/audio/transcriptions"] {
        let response = request(
            link,
            &format!(
                "POST {path} HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer wrong\r\nContent-Length: 0\r\n\r\n"
            ),
        );
        api_refusal(&response, 401, "invalid_api_key");
    }
    let response = request(
        link,
        &format!(
            "GET /v1/realtime HTTP/1.1\r\n{}Authorization: Bearer wrong\r\n\r\n",
            UPGRADE.replace("localhost", host)
        ),
    );
    api_refusal(&response, 401, "invalid_api_key");
    let response = request(
        link,
        &format!(
            "GET /v1/realtime HTTP/1.1\r\n{}Authorization: Bearer {public_key}\r\n\r\n",
            UPGRADE.replace("localhost", host)
        ),
    );
    assert!(request(link, "GET / HTTP/1.1\r\n\r\n").starts_with("HTTP/1.1 404 "));
    let talk = format!("GET /talk?key={public_key} HTTP/1.1\r\n{UPGRADE}\r\n");
    assert!(request(link, &talk).starts_with("HTTP/1.1 404 "));
    api_refusal(&response, 400, "unsupported_profile");
    assert_eq!(
        speech_runner.accept().unwrap_err().kind(),
        ErrorKind::WouldBlock
    );
    assert_eq!(
        transcription_runner.accept().unwrap_err().kind(),
        ErrorKind::WouldBlock
    );

    for (runner, path, body, content_type, private_key) in [
        (
            speech_runner,
            "/v1/audio/speech",
            r#"{"input":"Hello."}"#,
            "application/json",
            "speech-private",
        ),
        (
            transcription_runner,
            "/v1/audio/transcriptions",
            "--b\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.wav\"\r\n\r\nabc\r\n--b--\r\n",
            "multipart/form-data; boundary=b",
            "transcription-private",
        ),
    ] {
        let (sent, received) = mpsc::channel();
        let worker = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut stream = loop {
                match runner.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error)
                        if error.kind() == ErrorKind::WouldBlock && Instant::now() < deadline =>
                    {
                        thread::sleep(Duration::from_millis(10))
                    }
                    Err(error) => panic!("fake runner accept failed: {error}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            sent.send(fixed_post(&stream)).unwrap();
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .unwrap();
        });
        let response = request(
            link,
            &format!(
                "POST {path} HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {public_key}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ),
        );
        assert!(response.starts_with("HTTP/1.1 200 "));
        let upstream =
            String::from_utf8(received.recv_timeout(Duration::from_secs(5)).unwrap()).unwrap();
        assert!(upstream.starts_with(&format!("POST {path} ")));
        assert!(upstream.contains(&format!("Boubou-Runner-Key: {private_key}\r\n")));
        assert!(!upstream.contains(public_key));
        assert!(!upstream.to_ascii_lowercase().contains("authorization:"));
        assert!(upstream.ends_with(body));
        worker.join().unwrap();
    }
    drop(door);
    drop(speech_reservation);
    drop(transcription_reservation);
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn speech_only_open_uses_headless_lifecycle_without_flag() {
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
        beside: Beside::ALL,
    };
    let service = Service::Speech(offers(runner.local_addr().unwrap()).unwrap());
    let door = Door::open(&options, &cache, service).unwrap();
    assert!(door.headless);
    assert!(!door.approvals_active);
    drop(door);
    fs::remove_dir_all(cache).unwrap();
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
        beside: Beside::ALL,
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
