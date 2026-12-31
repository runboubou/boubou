use super::*;

#[test]
fn reference_speech_checks_fields_and_recording_before_preparation() {
    let cache = cache();
    let door = offline(&cache);
    let send =
        |fields: &[(&str, &str)], wav: &[u8]| upload(&door.links.here, "speech", fields, wav);
    let full = "語".repeat(4096);
    let words = format!(" {} ", "語".repeat(500));
    let fields = [
        ("input", full.as_str()),
        ("model", "qwen3-tts:0.6b-base"),
        ("language", "en"),
        ("reference_text", words.as_str()),
    ];
    let wav = silence(16_000, 3);
    for i in 0..fields.len() {
        let mut missing = fields.to_vec();
        let field = missing.remove(i);
        refused(&send(&missing, &wav), field.0, "invalid_request");
        let mut repeated = fields.to_vec();
        repeated.push(field);
        refused(&send(&repeated, &wav), field.0, "invalid_request");
    }
    for (name, value) in [
        ("voice", "alba"),
        ("consent", "true"),
        ("text", "Hello."),
        ("language", "EN"),
        ("language", "th"),
        ("input", " "),
        ("input", &(full.clone() + " ")),
        ("reference_text", "  "),
        ("reference_text", &(words.clone() + "x")),
        ("stream", "1"),
        ("speed", "1.2"),
        ("instructions", "fast"),
        ("stream_format", "sse"),
        ("response_format", "mp3"),
    ] {
        let mut invalid = fields.to_vec();
        invalid.retain(|(key, _)| *key != name);
        invalid.push((name, value));
        refused(&send(&invalid, &wav), name, "invalid_request");
    }
    let invalid = |wav: &[u8]| refused(&send(&fields, wav), "file", "invalid_audio");
    for (rate, seconds) in [(192_001, 3), (16_000, 2), (1, 31)] {
        invalid(&silence(rate, seconds));
    }
    invalid(&wav[..wav.len() - 2]);
    let too_large = send(
        &fields,
        &vec![0; boubou_runtime::audio::MAX_INPUT_BYTES + 1],
    );
    assert!(too_large.starts_with("HTTP/1.1 413 "));
    let error = &body(&too_large)["error"];
    assert_eq!(error["param"], "file");
    assert_eq!(error["code"], "file_too_large");
    let insert = |at, chunk: &[u8]| {
        let mut bytes = wav.clone();
        bytes.splice(at..at, chunk.iter().copied());
        let size = (bytes.len() - 8) as u32;
        bytes[4..8].copy_from_slice(&size.to_le_bytes());
        bytes
    };
    invalid(&insert(wav.len(), b"LIST\x04\x00\x00\x00IN"));
    invalid(&insert(wav.len(), &wav[36..]));
    invalid(&insert(36, b"JUNK\x03\0\0\0ABC"));
    invalid(&insert(36, b"fact\0\0\0\0"));
    // Two channels at half the rate still give three seconds, but need four bytes per frame.
    let mut wrong = wav.clone();
    wrong[22..24].copy_from_slice(&2_u16.to_le_bytes());
    wrong[24..28].copy_from_slice(&8000_u32.to_le_bytes());
    wrong[28..32].copy_from_slice(&40000_u32.to_le_bytes());
    wrong[32..34].copy_from_slice(&5_u16.to_le_bytes());
    invalid(&wrong);
    // 125 MPEG-1 Layer III frames at 48 kHz make exactly three seconds.
    let mut frame = [0; 384];
    frame[..4].copy_from_slice(&[0xff, 0xfb, 0x94, 0xc0]);
    let mp3 = frame.repeat(125);
    invalid(&mp3[..mp3.len() - 1]);
    invalid(&frame.repeat(126)[..mp3.len() + 30]);
    let mut broken = frame.repeat(126);
    broken[60 * frame.len()] = 0;
    invalid(&broken);
    assert!(!cache.join("models").exists());

    // Only a valid request reaches the empty offline cache.
    for (model, code, wav) in [
        (
            "qwen3-tts:0.6b-base",
            "en",
            insert(36, b"JUNK\x03\0\0\0ABC\0"),
        ),
        (
            "qwen3-tts:1.7b-base",
            "en",
            insert(wav.len(), b"LIST\x04\x00\x00\x00INFO"),
        ),
        ("voxcpm2:2b", "th", silence(192_000, 3)),
        ("omnivoice:clone", "yue", silence(1, 30)),
        ("qwen3-tts:0.6b-base", "en", mp3),
    ] {
        let mut valid = fields.to_vec();
        valid[1].1 = model;
        valid[2].1 = code;
        valid.extend([
            ("stream", "false"),
            ("speed", "1.0"),
            ("instructions", " "),
            ("stream_format", "audio"),
            ("response_format", "pcm"),
        ]);
        let reply = send(&valid, &wav);
        assert!(reply.starts_with("HTTP/1.1 503 "), "{reply}");
    }
    drop(door);
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn speech_checks_framing_then_content_type_then_size_before_continue() {
    let cache = cache();
    let door = offline(&cache);
    let link = &door.links.here;
    let check = |kind: &str, length: &str| {
        request(
            link,
            &format!(
                "POST /v1/audio/speech HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\n\
             Expect: 100-continue\r\n{kind}Content-Length: {length}\r\n\r\n",
                address(link),
                key(link)
            ),
        )
    };
    for kind in [
        "",
        "Content-Type: text/plain\r\n",
        "Content-Type: multipart/form-data\r\n",
        "Content-Type: application/json\r\nContent-Type: application/json\r\n",
        "Content-Type: multipart/form-data; boundary=\"bad \"\r\n",
        "Content-Type: multipart/form-data; boundary=x@y\r\n",
    ] {
        refused(&check(kind, "99999999"), "Content-Type", "invalid_request");
    }
    assert_eq!(body(&check("", "bad"))["error"]["param"], Value::Null);
    for (kind, n) in [
        ("application/json", 65537),
        ("multipart/form-data; boundary=x", 26 * 1024 * 1024 + 1),
    ] {
        api_refusal(
            &check(&format!("Content-Type: {kind}\r\n"), &n.to_string()),
            413,
            "body_too_large",
        );
    }
    let stalled = check("Content-Type: application/json\r\n", "1");
    let failure = stalled
        .strip_prefix("HTTP/1.1 100 Continue\r\n\r\n")
        .unwrap();
    api_refusal(failure, 408, "upload_timeout");
    assert!(failure.contains("\r\nx-should-retry: false\r\n"));
    drop(door);
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn a_single_reference_request_selects_its_worker_and_never_returns_a_voice_id() -> Result<()> {
    use boubou_runtime::{
        models::catalog::{self, Model},
        test_support::{loaded_reader, passed_alone, responding_to_speech},
    };
    if responding_to_speech()? || passed_alone() {
        return Ok(());
    }
    let binding = catalog::reference("qwen3-tts:0.6b-base", None).unwrap();
    let model = Model::Reference(binding);
    for (format, stream, input) in [
        ("wav", false, "clean"),
        ("wav", true, "clean"),
        ("pcm", false, "clean"),
        ("pcm", true, "clean"),
        ("pcm", true, "dirty"),
        ("pcm", false, "dirty"),
        ("wav", true, "no audio"),
    ] {
        let root = cache();
        let runtime = Arc::new(Runtime::with_workers(
            &root,
            vec![(model.clone(), loaded_reader()?)],
        ));
        let door = Door::open(&Options::loopback(0), &root, runtime.clone())?;
        let link = &door.links.here;
        let response = upload_bytes(
            link,
            "speech",
            &[
                ("input", input),
                ("model", binding.model),
                ("reference_text", "  Hello. "),
                ("language", "en"),
                ("response_format", format),
                ("stream", if stream { "true" } else { "false" }),
            ],
            &silence(16_000, 3),
        );
        assert!(!runtime.state(&model).1);
        drop(door);
        fs::remove_dir_all(root)?;
        if input == "no audio" {
            api_refusal(str::from_utf8(&response)?, 500, "inference_failed");
            continue;
        }
        if input == "dirty" && !stream {
            api_refusal(str::from_utf8(&response)?, 503, "runner_unavailable");
            continue;
        }
        let end = response.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        let head = str::from_utf8(&response[..end])?;
        assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
        assert!(head.contains("Boubou-Backend: candle\r\n") && !head.contains("Boubou-Voice"));
        assert!(head.contains(&format!("Content-Type: audio/{format}\r\n")));
        let bytes = &response[end..];
        if stream {
            assert!(head.contains("Transfer-Encoding: chunked"));
            if input == "clean" {
                assert!(bytes.ends_with(b"2\r\n\x01\x02\r\n0\r\n\r\n"));
            } else {
                assert!(bytes.ends_with(b"2\r\n\x01\x02\r\n"));
            }
        } else {
            assert_eq!(bytes.len(), if format == "wav" { 46 } else { 2 });
            assert!(head.contains(&format!("Content-Length: {}\r\n", bytes.len())));
            assert!(bytes.ends_with(&[1, 2]));
        }
        assert_eq!(bytes.windows(4).any(|w| w == b"RIFF"), format == "wav");
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn native_audio_commits_after_pcm_and_finishes_only_after_reset() -> Result<()> {
    use boubou_runtime::Cancelled;
    use boubou_runtime::{
        models::catalog::{self, Model},
        test_support::{loaded_reader, passed_alone, responding_to_speech},
    };
    if responding_to_speech()? || passed_alone() {
        return Ok(());
    }
    let binding = catalog::speech(POCKET, None).unwrap();
    let model = Model::Speech(binding.clone());
    for failure in ["dirty", "no audio", "cancel"] {
        let root = cache();
        let runtime = Arc::new(Runtime::with_workers(
            &root,
            vec![(model.clone(), loaded_reader()?)],
        ));
        let door = Door::open(&Options::loopback(0), &root, runtime.clone())?;
        let link = &door.links.here;
        let post = |text, stream| {
            let body =
                json!({"model": POCKET, "input": text, "response_format": "pcm", "stream": stream})
                    .to_string();
            format!(
                "POST /v1/audio/speech HTTP/1.1\r\nHost: {}\r\nOrigin: null\r\nAuthorization: Bearer {}\r\n\
                 Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                address(link),
                key(link),
                body.len()
            )
        };
        let read = |text, stream| request(link, &post(text, stream));
        let first = read("clean", true);
        assert!(first.contains("Boubou-Backend: xn\r\n"));
        assert!(first.ends_with("2\r\n\x01\x02\r\n0\r\n\r\n"));
        assert!(read("clean", false).ends_with("Content-Length: 2\r\n\r\n\x01\x02"));
        match failure {
            "dirty" => {
                let cut = read(failure, true);
                assert!(cut.starts_with("HTTP/1.1 200 ") && cut.ends_with("2\r\n\x01\x02\r\n"));
            }
            "no audio" => {
                let reply = read(failure, true);
                api_error(&reply, 500, "inference_failed");
                assert!(reply.contains("\r\nx-should-retry: false\r\n"));
            }
            _ => {
                let active = runtime.speak(&binding, "cooperate", &|| Ok(()))?;
                let busy = read("clean", false);
                api_error(&busy, 409, "busy");
                assert!(busy.contains("\r\nx-should-retry: false\r\n"));
                drop(active);

                // Queue the request and close_notify before reading the HTTP head. Keep TCP
                // open so only TLS reports that the client has left. Dispatching "no audio"
                // would retire this healthy worker.
                let desk = door.desk.upgrade().unwrap();
                let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
                let local = listener.local_addr()?;
                let mut client = local_tls(&link.replace(address(link), &local.to_string()));
                let socket = listener.accept()?.0;
                let mut session = ServerConnection::new(desk.local.clone())?;
                let text = post("no audio", false) + &"\r\n".repeat(2048);
                thread::scope(|scope| -> io::Result<()> {
                    let sent = scope.spawn(|| {
                        client.write_all(text.as_bytes())?;
                        client.conn.send_close_notify();
                        client.flush()
                    });
                    session.complete_io(&mut &socket)?;
                    sent.join().unwrap()
                })?;
                // Wait for the alert to reach the server. Leave the request
                // buffered for answer() and the TCP connection open.
                socket.set_read_timeout(Some(Duration::from_secs(5)))?;
                while !session.process_new_packets()?.peer_has_closed() {
                    assert_ne!(
                        session.read_tls(&mut &socket)?,
                        0,
                        "TCP closed before close_notify"
                    );
                }
                let transport = Transport {
                    peer: socket.peer_addr()?.ip(),
                    local,
                };
                let mut stream = StreamOwned::new(session, socket.try_clone()?);
                answer(&mut stream, &socket, transport, &desk)?;
                drop(desk);
                assert!(runtime.state(&model).1);

                let left = std::cell::Cell::new(false);
                let reading = runtime.speak(&binding, "clean", &|| {
                    ensure!(!left.replace(true), Cancelled);
                    Ok(())
                });
                assert!(reading.err().unwrap().is::<Cancelled>());
                assert!(read("clean", false).ends_with("\x01\x02"));
            }
        }
        assert_eq!(runtime.state(&model).1, failure == "cancel");
        drop(door);
        fs::remove_dir_all(root)?;
    }
    Ok(())
}
