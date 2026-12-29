use super::*;

#[test]
fn a_request_head_up_to_the_limits_is_answered_and_a_longer_one_refused() {
    let cache = cache();
    let runtime = Arc::new(boubou_runtime::Runtime::new(&cache, true));
    let options = Options {
        apis: Some(Apis {
            transcription: true,
            ..Apis::default()
        }),
        ..Options::loopback(0)
    };
    let door = Door::open(&options, &cache, runtime).unwrap();
    let link = &door.links.here;
    fs::remove_dir_all(cache).unwrap();
    let key = key(link);
    let host = address(link);
    // A head of exactly `len` bytes, padded in its last field, then `body`. A body goes with
    // a speech POST, which a service without speech refuses only after reading the head.
    let head = |len: usize, fields: usize, body: &str| {
        let mut text = if body.is_empty() {
            format!("GET /v1/models HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {key}\r\n")
        } else {
            format!(
                "POST /v1/audio/speech HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {key}\r\nContent-Length: {}\r\n",
                body.len()
            )
        };
        for n in text.matches("\r\n").count()..fields {
            text.push_str(&format!("X-{n}: 1\r\n"));
        }
        let pad = len - text.len() - "X-Pad: \r\n\r\n".len();
        format!("{text}X-Pad: {}\r\n\r\n{body}", "x".repeat(pad))
    };
    // Sent in two parts, so that a read ends past 8 KiB inside a head that fits.
    let split = |text: &str| {
        let mut stream = TcpStream::connect(address(link)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream.write_all(&text.as_bytes()[..100]).unwrap();
        thread::sleep(Duration::from_millis(50));
        exchange(stream, &text[100..])
    };
    let ok = |text: &str| {
        request(link, text).starts_with("HTTP/1.1 200 ") && split(text).starts_with("HTTP/1.1 200 ")
    };
    assert!(ok(&head(MAX_HTTP_HEAD - 1, 2, "")));
    assert!(ok(&head(MAX_HTTP_HEAD, 2, "")));
    // Body bytes read with the head do not count toward it: the head is answered.
    let posted = head(MAX_HTTP_HEAD - 10, 3, &"b".repeat(3000));
    for answer in [request(link, &posted), split(&posted)] {
        api_refusal(&answer, 400, "invalid_request");
    }
    assert!(ok(&head(1024, MAX_HEADERS, "")));
    for text in [
        head(MAX_HTTP_HEAD + 1, 2, ""),
        head(1024, MAX_HEADERS + 1, ""),
    ] {
        for refused in [request(link, &text), split(&text)] {
            api_error(&refused, 400, "invalid_request");
            assert!(refused.contains("at most 8 KiB"), "{refused}");
        }
    }
    let quiet = head(1024, MAX_HEADERS + 1, "").replacen("GET", "HEAD", 1);
    let (_, body) = request(link, &quiet)
        .split_once("\r\n\r\n")
        .map(|(h, b)| (h.to_string(), b.to_string()))
        .unwrap();
    assert!(body.is_empty(), "{body}");
    // A head that never ends is refused once it is too long to be one.
    let endless = format!(
        "GET /v1/models HTTP/1.1\r\nX-Pad: {}",
        "x".repeat(MAX_HTTP_HEAD)
    );
    api_refusal(&request(link, &endless), 400, "invalid_request");
}

#[test]
fn an_audio_upload_without_v1_receives_the_complete_refusal_and_is_not_retried() {
    let cache = cache();
    let door = offline(&cache);
    fs::remove_dir_all(cache).unwrap();
    let host = address(&door.links.here);
    let upload = |path: &str| {
        let mut stream = TcpStream::connect(host).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let head = format!(
            "POST {path} HTTP/1.1\r\nHost: {host}\r\nOrigin: null\r\nContent-Length: 16384\r\n\r\n"
        );
        stream.write_all(head.as_bytes()).unwrap();
        // Keep sending after the refusal, as SDKs that read the reply last do.
        for _ in 0..8 {
            stream.write_all(&[b'x'; 2048]).unwrap();
            thread::sleep(Duration::from_millis(40));
        }
        let mut reply = String::new();
        stream.read_to_string(&mut reply).unwrap();
        assert!(reply.contains("\r\nx-should-retry: false\r\n"), "{reply}");
        reply
    };
    for path in [
        "/audio/speech?app_name=Reader",
        "/audio/transcriptions",
        "/audio/detections",
    ] {
        let reply = upload(path);
        api_error(&reply, 404, "not_found");
        assert!(reply.contains("Start API paths with /v1"), "{reply}");
    }
    let page = |line: &str| {
        request(
            &door.links.here,
            &format!("{line} HTTP/1.1\r\nHost: {host}\r\nOrigin: null\r\n\r\n"),
        )
    };
    // Other paths outside /v1 expose no API headers to a page.
    for reply in [
        upload("/audio/unknown"),
        page("POST /unknown"),
        page("GET /models"),
        page("OPTIONS /audio/speech"),
    ] {
        api_refusal(&reply, 404, "not_found");
        assert!(reply.contains("\r\nAccess-Control-Allow-Origin: *\r\n"));
        assert!(!reply.contains("Access-Control-Expose-Headers"), "{reply}");
    }
}

#[test]
fn only_loopback_and_private_network_peers_reach_the_gateway() {
    let here = |peer: &str| trusted(peer.parse().unwrap());
    for allowed in ["127.0.0.1", "192.168.1.7", "10.0.0.9", "172.16.3.4"] {
        assert!(here(allowed), "{allowed}");
    }
    for elsewhere in ["8.8.8.8", "100.100.1.1", "198.18.0.1", "2001:db8::1"] {
        assert!(!here(elsewhere), "{elsewhere}");
    }
}
