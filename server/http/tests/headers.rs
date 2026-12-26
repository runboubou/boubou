use super::*;

#[test]
fn a_request_head_up_to_the_limits_is_answered_and_a_longer_one_refused() {
    let cache = cache();
    let runtime = Arc::new(boubou_runtime::Runtime::new(&cache, true));
    let files = Beside {
        speech: false,
        transcription: true,
    };
    let (_door, link) = Door::here(&cache, Service::Local(runtime, Some(files)), true);
    fs::remove_dir_all(cache).unwrap();
    let key = key(&link);
    // A head of exactly `len` bytes, padded in its last field, then `body`. A body goes with
    // a speech POST, which a service without speech refuses only after reading the head.
    let head = |len: usize, fields: usize, body: &str| {
        let mut text = if body.is_empty() {
            format!("GET /v1/models HTTP/1.1\r\nAuthorization: Bearer {key}\r\n")
        } else {
            format!(
                "POST /v1/audio/speech HTTP/1.1\r\nAuthorization: Bearer {key}\r\nContent-Length: {}\r\n",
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
        let mut stream = TcpStream::connect(address(&link)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream.write_all(&text.as_bytes()[..100]).unwrap();
        thread::sleep(Duration::from_millis(50));
        exchange(stream, &text[100..])
    };
    let ok = |text: &str| {
        request(&link, text).starts_with("HTTP/1.1 200 ")
            && split(text).starts_with("HTTP/1.1 200 ")
    };
    assert!(ok(&head(MAX_HTTP_HEAD - 1, 2, "")));
    assert!(ok(&head(MAX_HTTP_HEAD, 2, "")));
    // Body bytes read with the head do not count toward it: the head is answered.
    let posted = head(MAX_HTTP_HEAD - 10, 3, &"b".repeat(3000));
    for answer in [request(&link, &posted), split(&posted)] {
        api_refusal(&answer, 400, "unsupported_profile");
    }
    assert!(ok(&head(1024, MAX_HEADERS, "")));
    for text in [
        head(MAX_HTTP_HEAD + 1, 2, ""),
        head(1024, MAX_HEADERS + 1, ""),
    ] {
        for refused in [request(&link, &text), split(&text)] {
            api_error(&refused, 400, "invalid_request");
            assert!(refused.contains("at most 8 KiB"), "{refused}");
        }
    }
    let quiet = head(1024, MAX_HEADERS + 1, "").replacen("GET", "HEAD", 1);
    let (_, body) = request(&link, &quiet)
        .split_once("\r\n\r\n")
        .map(|(h, b)| (h.to_string(), b.to_string()))
        .unwrap();
    assert!(body.is_empty(), "{body}");
    // A head that never ends is refused once it is too long to be one.
    let endless = format!(
        "GET /v1/models HTTP/1.1\r\nX-Pad: {}",
        "x".repeat(MAX_HTTP_HEAD)
    );
    api_refusal(&request(&link, &endless), 400, "invalid_request");
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
#[test]
fn realtime_limits_the_reply_header_independently_of_frames_and_read_boundaries() {
    let header = |len: usize| {
        let line = "HTTP/1.1 101 Switching Protocols\r\nX-Note: ";
        format!("{line}{}\r\n\r\n", "x".repeat(len - line.len() - 4))
    };
    let limit = MAX_HTTP_HEAD;
    let mut reply = header(limit).into_bytes();
    reply.extend_from_slice(b"\x81\x02hi");
    let mut client = Stamped::new(Vec::new(), None, Some(false));
    client.write_all(&reply).unwrap();
    assert_eq!(client.stream, reply);

    let large = header(limit + 1);
    for split in [0, limit / 2, limit] {
        let mut client = Stamped::new(Vec::new(), None, Some(true));
        let (start, end) = large.as_bytes().split_at(split);
        let error = client
            .write_all(start)
            .and_then(|_| client.write_all(end))
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
        assert!(client.stream.is_empty());
    }
}

#[test]
fn the_header_follows_the_status_line_however_the_answer_arrives() {
    let expected = format!(
        "HTTP/1.1 429 Too Many Requests\r\n{API_CORS}Retry-After: 1\r\nContent-Length: 2\r\n\r\n{{}}"
    );
    for realtime in [None, Some(true)] {
        let mut visitor = Stamped::new(Vec::new(), Some(API_CORS.as_bytes()), realtime);
        for part in [
            "HTTP/1.1 4",
            "29 Too Many Requests\r",
            "\nRetry-After: 1\r\nContent-",
            "Length: 2\r\n\r\n",
            "{}",
        ] {
            visitor.write_all(part.as_bytes()).unwrap();
        }
        assert_eq!(visitor.stream, expected.as_bytes());
    }
    // An answer cut off inside its status line still reaches the visitor.
    let mut cut = Vec::new();
    let mut visitor = Stamped::new(&mut cut, Some(API_CORS.as_bytes()), None);
    visitor.write_all(b"HTTP/1.1 5").unwrap();
    drop(visitor);
    assert_eq!(cut, b"HTTP/1.1 5");
}

#[test]
fn the_network_reaches_the_page_only_encrypted_and_only_from_private_addresses() {
    let trusted = |peer: &str, encrypted| trusted(peer.parse().unwrap(), encrypted);
    assert_eq!(trusted("127.0.0.1", false), Some(true));
    for private in ["192.168.1.7", "10.0.0.9", "172.16.3.4"] {
        assert_eq!(trusted(private, true), Some(true), "{private}");
        // Only a direct robot may request approval in the clear.
        assert_eq!(trusted(private, false), Some(false), "{private}");
    }
    for elsewhere in ["8.8.8.8", "100.100.1.1", "198.18.0.1", "2001:db8::1"] {
        assert_eq!(trusted(elsewhere, true), None, "{elsewhere}");
    }
    if let Some(address) = network_address() {
        assert!(address.is_private());
    }
}
