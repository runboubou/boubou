use super::*;

#[test]
fn realtime_checks_key_offers_before_capacity() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    for require_key in [false, true] {
        let cache = cache();
        let door = loopback(&cache, offers(server.local_addr().unwrap()), require_key);
        fs::remove_dir_all(cache).unwrap();
        let link = &door.links.here;
        let key = key(link);
        let upgrade = UPGRADE.replace("localhost", address(link));
        let offer = format!("openai-insecure-api-key.{key}");
        let send = |query: &str, headers: &str, protocols: &str| {
            let head = format!(
                "GET /v1/realtime{query} HTTP/1.1\r\n{upgrade}{headers}\
                     Sec-WebSocket-Protocol: {protocols}\r\n\r\n"
            );
            let reply = request(link, &head);
            assert!(!reply.contains(key) && !reply.contains("openai-insecure-api-key"));
            assert!(!reply.contains("Sec-WebSocket-Protocol:"));
            reply
        };
        let site = "Origin: null\r\n";
        let valid = format!("realtime, {offer}");
        let talk =
            format!("GET /talk HTTP/1.1\r\n{upgrade}{site}Sec-WebSocket-Protocol: {valid}\r\n\r\n");
        assert!(request(link, &talk).starts_with("HTTP/1.1 404 "));
        for bad in ["", "wrong", "unused", "DUMMY"] {
            let offered = format!("realtime, openai-insecure-api-key.{bad}");
            api_refusal(&send("", "", &offered), 401, "invalid_api_key");
        }
        let _seat = seated(&door);
        for query in [
            "?key",
            "?key=",
            "?model=boubou&%6B%65%79=wrong",
            &format!("?key={key}"),
        ] {
            api_error(&send(query, site, "realtime"), 400, "key_in_url");
        }
        for invalid in [
            &offer,
            "realtime, openai-insecure-api-key",
            "realtime, OpenAI-Insecure-API-Key.wrong",
            "realtime, two words",
        ] {
            api_error(&send("", site, invalid), 400, "invalid_request");
        }
        let auth = format!("{site}Authorization: Bearer {key}\r\n");
        let wrong = "openai-insecure-api-key.wrong";
        let repeated = format!("{valid}\r\nSec-WebSocket-Protocol: {wrong}");
        for reply in [
            send("", &auth, &valid),
            send(&format!("?k%65y={key}"), site, &valid),
            send("", site, &format!("{valid}, {offer}")),
            send("", site, &repeated),
        ] {
            api_error(&reply, 400, "ambiguous_credentials");
        }
        let invalid = send("", site, &format!("realtime, {wrong}"));
        api_error(&invalid, 401, "invalid_api_key");
        api_error(&send("", site, "realtime"), 401, "invalid_api_key");
        api_error(&send("", site, &valid), 409, "busy");
        assert!(door.console.asks.is_empty());
    }
    server.set_nonblocking(true).unwrap();
    assert_eq!(server.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
}

#[test]
fn malformed_upgrades_never_reach_the_model_server() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let cache = cache();
    let door = loopback(&cache, offers(server.local_addr().unwrap()), false);
    fs::remove_dir_all(cache).unwrap();
    let link = &door.links.here;
    let auth = format!(
        "Origin: https://app.test\r\nAuthorization: Bearer {}\r\n",
        key(link)
    );
    let upgrade = format!("GET /v1/realtime HTTP/1.1\r\n{auth}{UPGRADE}\r\n");
    for (from, to) in [
        ("HTTP/1.1", "HTTP/1.0"),
        ("Host: localhost\r\n", ""),
        ("Host: localhost", "Host: two hosts"),
        ("Host: localhost", "Host: :2682"),
        ("Host: localhost", "Host: localhost:bad"),
        ("Host: localhost", "Host: guest@localhost"),
        ("Upgrade: WebSocket\r\n", ""),
        ("WebSocket\r\n", "something-else\r\n"),
        (", Upgrade", ", not-upgrade"),
        ("Sec-WebSocket-Version: 13\r\n", ""),
        ("Version: 13", "Version: 12"),
        ("Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n", ""),
        ("dGhlIHNhbXBsZSBub25jZQ==", "dGhlIHNhbXBsZSBub25jZQ!?"),
        ("dGhlIHNhbXBsZSBub25jZQ==", "AAAAAAAAAAAAAAAAAAAAAAAA"),
        ("ZQ==", "ZQ==\r\nSec-WebSocket-Key: extra"),
        (
            "ZQ==",
            "ZQ==\r\nSec-WebSocket-Protocol: realtime, two words",
        ),
        ("ZQ==", "ZQ==\r\nSec-WebSocket-Protocol: realtime, realtime"),
        (
            "ZQ==",
            "ZQ==\r\nSec-WebSocket-Extensions: permessage-deflate; =",
        ),
        (
            "ZQ==",
            "ZQ==\r\nSec-WebSocket-Extensions: ext; p=\"two words\"",
        ),
    ] {
        api_error(
            &request(link, &upgrade.replace(from, to)),
            400,
            "invalid_request",
        );
    }
    let speech = format!("POST /v1/audio/speech HTTP/1.1\r\n{auth}");
    let invalid = request(link, &format!("{speech}{UPGRADE}\r\n"));
    api_error(&invalid, 400, "invalid_request");
    let _seat = seated(&door);
    api_error(&request(link, &upgrade), 409, "busy");
    let offered = format!(
        "Sec-WebSocket-Protocol: realtime, example\r\n\
        Sec-WebSocket-Extensions: permessage-deflate; client_max_window_bits, ext; p=\"x\"\r\n{UPGRADE}"
    );
    api_error(
        &request(link, &upgrade.replace(UPGRADE, &offered)),
        409,
        "busy",
    );
    let http2 = format!(
        "GET /v1/models HTTP/1.1\r\n{auth}Host: localhost\r\n\
        Connection: Upgrade, HTTP2-Settings\r\nUpgrade: h2c\r\nHTTP2-Settings: AAMAAABk\r\n\r\n"
    );
    assert!(request(link, &http2).starts_with("HTTP/1.1 200 "));
    api_error(&request(link, &format!("{speech}\r\n")), 409, "busy");
    server.set_nonblocking(true).unwrap();
    assert_eq!(server.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    assert!(door.console.asks.is_empty());
}

#[test]
fn a_bad_credential_never_falls_back_to_loopback_access() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let cache = cache();
    // A previous release could remember the local browser's address.
    fs::create_dir_all(cache.join("serve")).unwrap();
    fs::write(cache.join("serve/allowed"), "127.0.0.1\n").unwrap();
    let door = loopback(&cache, offers(server.local_addr().unwrap()), false);
    fs::remove_dir_all(cache).unwrap();
    let link = &door.links.here;
    let host = format!("Host: {}\r\n", address(link));
    let read = |fields: &str| request(link, &format!("GET /v1/models HTTP/1.1\r\n{fields}\r\n"));
    for fields in [
        "",
        "Host: localhost\r\n",
        &host.repeat(2),
        "Host: app.test:2682\r\n",
    ] {
        api_refusal(&read(fields), 401, "invalid_api_key");
    }
    let post = |query: &str, headers: &str| {
        let line = format!("POST /v1/audio/transcriptions{query} HTTP/1.1");
        let reply = request(link, &format!("{line}\r\n{host}{headers}\r\n"));
        assert!(!reply.contains(key(link)) && !reply.contains("redacted-test-value"));
        reply
    };
    for auth in [
        "",
        "Basic unused",
        "Bearer",
        "bearer unused",
        "Bearer  unused",
        "Bearer Unused",
        "Bearer DUMMY",
        "Bearer redacted-test-value",
    ] {
        let headers = format!("Authorization: {auth}\r\n");
        api_refusal(&post("", &headers), 401, "invalid_api_key");
    }
    for query in ["?key", "?key=", "?key=unused", "?key=DUMMY", "?k%65y=wrong"] {
        api_refusal(&post(query, ""), 400, "key_in_url");
    }
    let key = key(link);
    for scheme in ["bearer", "BeArEr", "Bearer  "] {
        let fields = format!("{host}Origin: null\r\nAuthorization: {scheme} {key}\r\n");
        assert!(read(&fields).starts_with("HTTP/1.1 200 OK"));
    }
    let url = format!("?key={key}");
    let auth = format!("Authorization: Bearer {key}\r\n");
    for reply in [
        post(&url, &auth),
        post("?key=wrong", &auth),
        post(&url, "Authorization: Basic wrong\r\n"),
        post(&format!("{url}&key={key}"), ""),
        post(&format!("{url}&k%65y=wrong"), ""),
        post("", &auth.repeat(2)),
        post("", &format!("{auth}AUTHORIZATION: Bearer unused\r\n")),
        post("", "Authorization: Bearer unused, Bearer wrong\r\n"),
    ] {
        api_refusal(&reply, 400, "ambiguous_credentials");
    }
    let _seat = seated(&door);
    let web = "Origin: null\r\nSec-Fetch-Mode: cors\r\nForwarded: for=unknown\r\n";
    api_error(&post("", web), 401, "invalid_api_key");
    api_error(
        &post(&url, &format!("{web}{auth}")),
        400,
        "ambiguous_credentials",
    );
    api_error(&post(&url, web), 400, "key_in_url");
    api_error(&post("", &format!("{web}{auth}")), 409, "busy");
    api_refusal(&post("", "Authorization: Bearer unused\r\n"), 409, "busy");
    assert!(door.console.asks.is_empty());
    server.set_nonblocking(true).unwrap();
    assert_eq!(server.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
}

#[test]
fn a_sender_already_uploading_receives_the_complete_access_error() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let cache = cache();
    let door = loopback(&cache, offers(server.local_addr().unwrap()), false);
    let (network, link) = lan(&cache, offers(server.local_addr().unwrap()), false);
    fs::remove_dir_all(cache).unwrap();
    let here = address(&door.links.here);
    let data = [b'x'; 16 * 1024];
    let auth = "Authorization: Bearer wrong\r\n";
    for (host, query, header, status, code) in [
        (here, "", auth, 401, "invalid_api_key"),
        (here, "?key=wrong", auth, 400, "ambiguous_credentials"),
        (here, "?k%65y=", "", 400, "key_in_url"),
        (address(&link), "", auth, 403, "tls_required"),
    ] {
        let mut upload = TcpStream::connect(host).unwrap();
        upload
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let request = format!(
            "POST /v1/audio/transcriptions{query} HTTP/1.1\r\nHost: {host}\r\n\
             Origin: null\r\n{header}Content-Length: {}\r\n\r\n",
            data.len()
        );
        upload.write_all(request.as_bytes()).unwrap();
        // Some SDKs finish the whole upload before checking for an early refusal.
        for chunk in data.chunks(2048) {
            upload.write_all(chunk).unwrap();
            thread::sleep(Duration::from_millis(40));
        }
        // Read through EOF so a reset cannot masquerade as a complete HTTP response.
        let mut reply = String::new();
        upload.read_to_string(&mut reply).unwrap();
        api_error(&reply, status, code);
    }
    assert!(door.console.asks.is_empty());
    assert!(network.console.asks.is_empty());
    server.set_nonblocking(true).unwrap();
    assert_eq!(server.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
}

#[test]
fn require_key_covers_every_api_route_but_leaves_the_phone_page_alone() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let cache = cache();
    let door = loopback(&cache, offers(server.local_addr().unwrap()), true);
    fs::remove_dir_all(cache).unwrap();
    let link = &door.links.here;
    let host = address(link);
    assert!(request(link, "GET / HTTP/1.1\r\n\r\n").ends_with(PAGE));
    let _seat = seated(&door);

    let host_header = format!("Host: {host}\r\n");
    let upgrade = UPGRADE.replace("localhost", host);
    let auth = format!("Authorization: Bearer {}\r\n", key(link));
    for (route, fields) in [
        ("GET /v1/capabilities", &host_header),
        ("GET /v1/models", &host_header),
        ("GET /v1/audio/voices", &host_header),
        ("POST /v1/audio/speech", &host_header),
        ("POST /v1/audio/transcriptions", &host_header),
        ("GET /v1/realtime", &upgrade),
    ] {
        let send =
            |headers: &str| request(link, &format!("{route} HTTP/1.1\r\n{fields}{headers}\r\n"));
        for headers in [
            "",
            "Authorization: Bearer unused\r\n",
            "Authorization: Bearer wrong\r\n",
            &format!("Boubou-Runner-Key: {RUNNER_KEY}\r\n"),
        ] {
            api_refusal(&send(headers), 401, "invalid_api_key");
        }
        api_refusal(&send(&auth.repeat(2)), 400, "ambiguous_credentials");
        let reply = send(&auth);
        match route {
            "GET /v1/capabilities" | "GET /v1/models" => {
                assert!(reply.starts_with("HTTP/1.1 200 "))
            }
            "GET /v1/audio/voices" => assert!(reply.ends_with(VOICES)),
            _ => api_refusal(&reply, 409, "busy"),
        }
    }
    assert!(door.console.asks.is_empty());
    server.set_nonblocking(true).unwrap();
    assert_eq!(server.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
}

#[test]
fn lan_requests_check_the_route_then_tls_before_keys_or_capacity() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let cache = cache();
    for require_key in [false, true] {
        let (door, link) = lan(&cache, offers(server.local_addr().unwrap()), require_key);
        remember_both(&door.console.approvals);
        let key = key(&link);
        let tls = || lan_tls(&cache, &link);
        let _seat = seated(&door);
        let web = "Origin: null\r\n";
        let auth = format!("Authorization: Bearer {key}\r\n");
        let ask = |line: &str, headers: &str| {
            let head = format!("{line} HTTP/1.1\r\n{web}X-Forwarded-Proto: https\r\n{headers}\r\n");
            let reply = request(&link, &head);
            assert!(!reply.contains(key) && !reply.contains("kokoro"));
            reply
        };
        api_error(&ask("GET /v1/missing", &auth), 404, "not_found");
        api_error(
            &ask("GET /v1/audio/speech", &auth),
            405,
            "method_not_allowed",
        );
        api_error(&ask("GET /v1/realtime", &auth), 400, "invalid_request");
        let preflight = ask("OPTIONS /v1/realtime?key=wrong", &auth);
        assert!(preflight.starts_with("HTTP/1.1 204 "));
        assert!(preflight.contains("Access-Control-Allow-Methods: GET\r\n"));
        assert!(preflight.contains("Access-Control-Allow-Private-Network: true\r\n"));

        for (line, fields) in [
            ("GET /v1/capabilities", ""),
            ("GET /v1/models", ""),
            ("GET /v1/audio/voices", ""),
            ("POST /v1/audio/speech", ""),
            ("POST /v1/audio/transcriptions", ""),
            ("GET /v1/realtime", UPGRADE),
        ] {
            let headers = format!("{fields}{auth}");
            let with_key = format!("{line}?key={key}");
            for reply in [
                ask(line, &headers),
                ask(&with_key, fields),
                ask(&with_key, &headers),
            ] {
                api_error(&reply, 403, "tls_required");
            }
            let encrypted = |route: &str, fields: &str| {
                exchange(
                    tls(),
                    &format!("{route} HTTP/1.1\r\n{web}X-Forwarded-Proto: http\r\n{fields}\r\n"),
                )
            };
            api_error(
                &encrypted(&with_key, &headers),
                400,
                "ambiguous_credentials",
            );
            let reply = encrypted(line, &headers);
            assert_eq!(encrypted(&with_key, fields), reply);
            match line {
                "GET /v1/capabilities" | "GET /v1/models" => {
                    assert!(reply.starts_with("HTTP/1.1 200 "))
                }
                "GET /v1/audio/voices" => assert!(reply.ends_with(VOICES)),
                _ => api_error(&reply, 409, "busy"),
            }
        }
        let offer = format!("{UPGRADE}Sec-WebSocket-Protocol: realtime, {KEY_PROTOCOL}{key}\r\n");
        api_error(&ask("GET /v1/realtime", &offer), 403, "tls_required");
        assert!(door.console.asks.is_empty());
    }
    server.set_nonblocking(true).unwrap();
    assert_eq!(server.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn require_key_skips_the_robot_prompt_and_preserves_saved_approvals() {
    let cache = cache();
    let server = model_server();
    for saved in [false, true] {
        if saved {
            remember_both(&Approvals::load(&cache));
        }
        let (door, link) = lan(&cache, offers(server), true);
        let notices = door.console.approvals.startup(false);
        assert_eq!(notices.len(), if saved { 2 } else { 0 });
        assert!(notices.iter().all(|line| line.contains("inactive")));
        for credential in [None, Some("DUMMY"), Some("unused"), Some("wrong")] {
            assert_eq!(status(realtime(&link, "", credential, None)), 403);
            let auth =
                credential.map_or(String::new(), |v| format!("Authorization: Bearer {v}\r\n"));
            let head = format!("GET /v1/realtime HTTP/1.1\r\n{UPGRADE}{auth}\r\n");
            api_refusal(
                &exchange(lan_tls(&cache, &link), &head),
                401,
                "invalid_api_key",
            );
        }
        let query = format!("?key={}", key(&link));
        assert_eq!(status(realtime(&link, &query, Some(key(&link)), None)), 403);
        let url = format!("wss://{}/v1/realtime{query}", address(&link));
        let mut keyed = handshake(url, lan_tls(&cache, &link)).unwrap();
        assert_eq!(keyed.read().unwrap().to_text().unwrap(), "created");
        assert!(door.console.asks.is_empty());
    }
    let (door, link) = lan(&cache, offers(server), false);
    let _robot = realtime(&link, "", Some("DUMMY"), None).unwrap();
    assert_eq!(status(robot(&cache, &link, true)), 409);
    assert!(door.console.asks.is_empty());
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn a_service_on_the_lan_takes_only_the_key_over_tls_and_ignores_saved_approvals() {
    let cache = cache();
    let server = model_server();
    remember_both(&Approvals::load(&cache));
    let (door, link) = lan_door(&cache, offers(server), false, true);
    assert!(!door.console.approvals_active);
    for credential in [None, Some("DUMMY"), Some("unused")] {
        let auth = credential.map_or(String::new(), |v| format!("Authorization: Bearer {v}\r\n"));
        let head = format!("GET /v1/realtime HTTP/1.1\r\n{UPGRADE}{auth}\r\n");
        api_refusal(&request(&link, &head), 403, "tls_required");
        api_refusal(
            &exchange(lan_tls(&cache, &link), &head),
            401,
            "invalid_api_key",
        );
    }
    let keyed = Some(key(&link));
    assert_eq!(status(realtime(&link, "", keyed, None)), 403);
    let models = format!(
        "GET /v1/models HTTP/1.1\r\nAuthorization: Bearer {}\r\n\r\n",
        key(&link)
    );
    assert!(exchange(lan_tls(&cache, &link), &models).starts_with("HTTP/1.1 200 "));
    let url = format!("wss://{}/v1/realtime?key={}", address(&link), key(&link));
    let mut keyed = handshake(url, lan_tls(&cache, &link)).unwrap();
    assert_eq!(keyed.read().unwrap().to_text().unwrap(), "created");
    assert!(door.console.asks.is_empty());
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn only_a_direct_realtime_robot_can_use_device_approval() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let cache = cache();
    let (door, link) = lan(&cache, offers(server.local_addr().unwrap()), false);
    for saved in [false, true] {
        if saved {
            remember_both(&door.console.approvals);
        }
        for route in [
            "GET /v1/capabilities",
            "GET /v1/models",
            "GET /v1/audio/voices",
            "POST /v1/audio/speech",
            "POST /v1/audio/transcriptions",
        ] {
            for auth in ["", "Authorization: Bearer DUMMY\r\n"] {
                let head = format!("{route} HTTP/1.1\r\nHost: device\r\n{auth}\r\n");
                api_refusal(&request(&link, &head), 403, "tls_required");
                api_refusal(
                    &exchange(lan_tls(&cache, &link), &head),
                    401,
                    "invalid_api_key",
                );
            }
        }
        for (query, extra) in [
            ("?key", ""),
            ("?k%65y=", ""),
            ("?key=DUMMY", ""),
            ("?key=wrong", ""),
            ("", "Authorization: Bearer unused\r\n"),
            ("", "Authorization: Bearer dummy\r\n"),
            ("", "Authorization: Bearer wrong\r\n"),
            ("", "Origin: null\r\n"),
            ("", "X-Forwarded-Proto: https\r\n"),
            (
                "",
                "Sec-WebSocket-Protocol: realtime, openai-insecure-api-key.DUMMY\r\n",
            ),
            ("", "Sec-Fetch-Site: same-origin\r\n"),
            (
                "",
                "X-Forwarded-For: 127.0.0.1\r\nAuthorization: Bearer DUMMY\r\n",
            ),
        ] {
            let head = format!("GET /v1/realtime{query} HTTP/1.1\r\n{UPGRADE}{extra}\r\n");
            api_refusal(&request(&link, &head), 403, "tls_required");
            api_refusal(
                &exchange(lan_tls(&cache, &link), &head),
                401,
                "invalid_api_key",
            );
        }
        assert_eq!(status(realtime(&link, "", Some("DUMMY"), SITE)), 403);
        assert_eq!(
            status(realtime(&link, "?key=wrong", Some("DUMMY"), None)),
            403
        );
        assert!(door.console.asks.is_empty());
    }
    server.set_nonblocking(true).unwrap();
    assert_eq!(server.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn robots_and_programs_are_carried_to_the_realtime_api() {
    let cache = cache();
    let door = loopback(&cache, offers(model_server()), false);
    fs::remove_dir_all(cache).unwrap();
    let guide = door.links.guide(&Ink::default(), 80, &[]).join("\n");
    assert!(door.links.guide.bare.is_none());
    assert!(!guide.contains("DUMMY") && !guide.contains(approval::CHOICES));
    let link = door.links.here.clone();
    let key = key(&link);
    assert!(guide.contains(&format!("ws://{}/v1/realtime", address(&link))));
    assert!(!guide.contains("?key="));
    // Without a LAN address the web and native apps use the same URL.
    let here = format!("http://{}/v1", address(&link));
    assert_eq!(door.links.api_here, here);
    assert_eq!(door.links.api_elsewhere, here);
    assert!(door.links.guide.key == key);
    assert_eq!(door.links.guide.voice.as_deref(), Some("default"));
    for credential in [None, Some("wrong"), Some("unused"), Some("DUMMY")] {
        assert_eq!(status(realtime(&link, "", credential, SITE)), 401);
    }
    assert_eq!(status(realtime(&link, "?key=wrong", Some(key), SITE)), 400);
    assert_eq!(status(realtime(&link, "", Some("DUMMY"), None)), 401);
    assert!(door.console.asks.is_empty());

    // A program on this computer needs neither the key nor a question.
    let mut own = realtime(&link, "", None, None).unwrap();
    assert_eq!(own.read().unwrap().to_text().unwrap(), "created");
    own.close(None).unwrap();
    drop(own);

    let mut sdk = once_free(|| realtime(&link, "", Some("unused"), None));
    assert_eq!(sdk.read().unwrap().to_text().unwrap(), "created");
    drop(sdk);

    let mut robot = once_free(|| realtime(&link, "?model=any", Some(key), None));
    assert_eq!(robot.read().unwrap().to_text().unwrap(), "created");
    robot.send("hello".into()).unwrap();
    assert_eq!(robot.read().unwrap().to_text().unwrap(), "hello");
    let other = realtime(&link, "", Some(key), None);
    assert_eq!(status(other), 409, "One visitor at a time");
    assert_eq!(status(realtime(&link, "", Some(key), SITE)), 409);
    robot.close(None).unwrap();
    drop(robot);

    // Once it has left, a program that sends the key as its API key takes the seat.
    let mut program = once_free(|| realtime(&link, "", Some(key), None));
    assert_eq!(program.read().unwrap().to_text().unwrap(), "created");
}
