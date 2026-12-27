use super::*;

#[test]
fn realtime_checks_key_offers_before_selection() {
    for require_key in [false, true] {
        let cache = cache();
        let options = Options {
            require_key,
            ..Options::loopback(0)
        };
        let door = Door::open(&options, &cache, local_service(&cache)).unwrap();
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
        let valid = send("?stt=unknown", site, &valid);
        assert!(valid.starts_with("HTTP/1.1 400 ") && valid.contains("unsupported_model"));
    }
}

#[test]
fn malformed_upgrades_never_reach_the_session() {
    let cache = cache();
    let door = offline(&cache);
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
    let admitted = |reply: String| assert!(reply.contains("selection"), "{reply}");
    admitted(request(link, &upgrade));
    let offered = format!(
        "Sec-WebSocket-Protocol: realtime, example\r\n\
        Sec-WebSocket-Extensions: permessage-deflate; client_max_window_bits, ext; p=\"x\"\r\n{UPGRADE}"
    );
    admitted(request(link, &upgrade.replace(UPGRADE, &offered)));
    let http2 = format!(
        "GET /v1/models HTTP/1.1\r\n{auth}Host: localhost\r\n\
        Connection: Upgrade, HTTP2-Settings\r\nUpgrade: h2c\r\nHTTP2-Settings: AAMAAABk\r\n\r\n"
    );
    assert!(request(link, &http2).starts_with("HTTP/1.1 200 "));
    assert!(request(link, &format!("{speech}\r\n")).contains("Content-Type"));
}

#[test]
fn a_bad_credential_never_falls_back_to_loopback_access() {
    let cache = cache();
    // A previous release could remember the local browser's address.
    fs::create_dir_all(cache.join("serve")).unwrap();
    fs::write(cache.join("serve/allowed"), "127.0.0.1\n").unwrap();
    let door = offline(&cache);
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
    let web = "Origin: null\r\nSec-Fetch-Mode: cors\r\nForwarded: for=unknown\r\n";
    api_error(&post("", web), 401, "invalid_api_key");
    api_error(
        &post(&url, &format!("{web}{auth}")),
        400,
        "ambiguous_credentials",
    );
    api_error(&post(&url, web), 400, "key_in_url");
    assert!(post("", &format!("{web}{auth}")).contains("multipart"));
    assert!(post("", "Authorization: Bearer unused\r\n").contains("multipart"));
}

#[test]
fn a_sender_already_uploading_receives_the_complete_access_error() {
    let cache = cache();
    let door = offline(&cache);
    let network = at_lan(&cache);
    let link = &network.links.here;
    fs::remove_dir_all(cache).unwrap();
    let here = address(&door.links.here);
    let data = [b'x'; 16 * 1024];
    let auth = "Authorization: Bearer wrong\r\n";
    for (host, query, header, status, code) in [
        (here, "", auth, 401, "invalid_api_key"),
        (here, "?key=wrong", auth, 400, "ambiguous_credentials"),
        (here, "?k%65y=", "", 400, "key_in_url"),
        (address(link), "", auth, 403, "tls_required"),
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
}
