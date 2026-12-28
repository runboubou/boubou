//! Validate the public HTTP and WebSocket contract on an empty, offline cache.
use super::*;
use boubou_runtime::models::catalog::DETECTOR;
use serde_json::{Value, json};

const POCKET: &str = "pocket-tts:english_2026-10";
const RECOGNIZER: &str = "whisper-base";

fn upload(link: &str, path: &str, fields: &[(&str, &str)], file: &[u8]) -> String {
    let body = multipart("file", fields, file);
    let mut stream = TcpStream::connect(address(link)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(
        stream,
        "POST /v1/audio/{path} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\n\
         Content-Type: multipart/form-data; boundary=x\r\nContent-Length: {}\r\n\r\n",
        address(link),
        key(link),
        body.len()
    )
    .unwrap();
    stream.write_all(&body).unwrap();
    exchange(stream, "")
}

fn body(response: &str) -> Value {
    serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap()
}

fn refused(response: &str, param: &str, code: &str) {
    assert!(response.starts_with("HTTP/1.1 400 "), "{response}");
    let error = &body(response)["error"];
    assert_eq!(error["param"], param, "{response}");
    assert_eq!(error["code"], code, "{response}");
}

#[test]
fn reference_speech_checks_fields_and_the_complete_wav_before_preparation() {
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
    let append = |chunk: &[u8]| {
        let mut bytes = wav.clone();
        bytes.extend_from_slice(chunk);
        let size = (bytes.len() - 8) as u32;
        bytes[4..8].copy_from_slice(&size.to_le_bytes());
        bytes
    };
    invalid(&append(b"LIST\x04\x00\x00\x00IN"));
    invalid(&append(&wav[36..]));
    // Two channels at half the rate still give three seconds, but need four bytes per frame.
    let mut wrong = wav.clone();
    wrong[22..24].copy_from_slice(&2_u16.to_le_bytes());
    wrong[24..28].copy_from_slice(&8000_u32.to_le_bytes());
    wrong[28..32].copy_from_slice(&40000_u32.to_le_bytes());
    wrong[32..34].copy_from_slice(&5_u16.to_le_bytes());
    invalid(&wrong);
    assert!(!cache.join("qwen").exists());

    // Only a valid request reaches the empty offline cache.
    for (model, code, wav) in [
        (
            "qwen3-tts:0.6b-base",
            "en",
            append(b"LIST\x04\x00\x00\x00INFO"),
        ),
        ("voxcpm2:2b", "th", silence(192_000, 3)),
        ("omnivoice:clone", "yue", silence(1, 30)),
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
    drop(door);
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn there_is_no_phone_page() {
    let cache = cache();
    let door = offline(&cache);
    for path in ["/", "/character.webp", "/icon.png"] {
        let reply = request(&door.links.here, &format!("GET {path} HTTP/1.1\r\n\r\n"));
        api_refusal(&reply, 404, "not_found");
    }
    drop(door);
    fs::remove_dir_all(cache).unwrap();
}

#[cfg(unix)]
#[test]
fn the_network_needs_both_tls_and_the_key() {
    let cache = cache();
    let door = at_lan(&cache);
    let link = &door.links.here;
    let secure = |text: &str| exchange(lan_tls(&cache, link), text);
    let visit = |auth: &str| format!("GET /v1/realtime HTTP/1.1\r\n{UPGRADE}{auth}\r\n");
    // Nobody can approve a robot here, so its placeholder key is only a wrong one.
    for auth in ["", "Authorization: Bearer DUMMY\r\n"] {
        api_refusal(&request(link, &visit(auth)), 403, "tls_required");
        api_refusal(&secure(&visit(auth)), 401, "invalid_api_key");
    }
    let auth = format!("Authorization: Bearer {}\r\n", key(link));
    api_refusal(&request(link, &visit(&auth)), 403, "tls_required");
    refused(&secure(&visit(&auth)), "selection", "invalid_request");
    let models = secure(&format!(
        "GET /v1/models HTTP/1.1\r\nOrigin: https://page.test\r\n{auth}\r\n"
    ));
    assert!(models.starts_with("HTTP/1.1 200 "), "{models}");
    assert!(models.contains(API_CORS), "{models}");
    drop(door);
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn a_visitor_already_connected_is_told_that_boubou_is_stopping() {
    let cache = cache();
    let door = offline(&cache);
    let host = address(&door.links.here);
    let mut client = TcpStream::connect(host).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    client.write_all(b"GET /v1/realtime HTTP/1.1\r\n").unwrap();
    let desk = door.desk.upgrade().unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    while desk.connections.load(Ordering::SeqCst) != 1 {
        assert!(Instant::now() < until, "Never connected");
        thread::sleep(Duration::from_millis(2));
    }
    drop(desk);
    door.stop_admission();
    let rest = format!(
        "{}Authorization: Bearer {}\r\n\r\n",
        UPGRADE.replace("localhost", host),
        key(&door.links.here)
    );
    api_refusal(&exchange(client, &rest), 503, "shutting_down");
    let refused = TcpStream::connect(host).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::ConnectionRefused);
    drop(door);
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn a_conversation_selects_its_stages_before_the_upgrade() {
    let cache = cache();
    let door = offline(&cache);
    let link = &door.links.here;
    let headers = format!(
        "{}Authorization: Bearer {}\r\n",
        UPGRADE.replace("localhost", address(link)),
        key(link)
    );
    for (query, param, code) in [
        (String::new(), "selection", "invalid_request"),
        (format!("?model={POCKET}"), "selection", "invalid_request"),
        ("?stt=".into(), "stt", "invalid_request"),
        (
            format!("?stt={RECOGNIZER}&stt={RECOGNIZER}"),
            "stt",
            "invalid_request",
        ),
        ("?tts_backend=xn".into(), "tts_backend", "invalid_request"),
        ("?tts=omnivoice:clone".into(), "tts", "unsupported_model"),
        ("?voice=marius".into(), "voice", "invalid_request"),
        (format!("?tts={POCKET}&voice="), "voice", "invalid_request"),
        (
            format!("?tts={POCKET}&voice=alba&voice=marius"),
            "voice",
            "invalid_request",
        ),
        (
            format!("?tts={POCKET}&voice=af_heart"),
            "voice",
            "invalid_request",
        ),
        (format!("?llm={RECOGNIZER}"), "llm", "unsupported_model"),
        (format!("?vad={DETECTOR}"), "vad", "invalid_request"),
        ("?turn=smart-turn:3.2".into(), "turn", "invalid_request"),
        (
            format!("?stt={RECOGNIZER}&turn_backend=xn"),
            "turn_backend",
            "invalid_request",
        ),
        (
            format!("?stt={RECOGNIZER}&vad={DETECTOR}&vad={DETECTOR}"),
            "vad",
            "invalid_request",
        ),
        (
            format!("?stt={RECOGNIZER}&vad=smart-turn:3.2"),
            "vad",
            "unsupported_model",
        ),
        (
            format!("?stt={RECOGNIZER}&turn=silero-vad:5"),
            "turn",
            "unsupported_model",
        ),
        (
            format!("?stt={RECOGNIZER}&vad={DETECTOR}&vad_backend=onnxruntime"),
            "vad_backend",
            "unsupported_backend",
        ),
        (
            format!("?stt={RECOGNIZER}&turn=smart-turn:3.2&turn_backend=earshot"),
            "turn_backend",
            "unsupported_backend",
        ),
        // The valid stage is not prepared either. That would fail with 503 here.
        (
            format!("?tts={POCKET}&stt=unknown"),
            "stt",
            "unsupported_model",
        ),
        (
            format!("?tts={POCKET}&voice=marius&tts_backend=torch"),
            "tts_backend",
            "unsupported_backend",
        ),
    ] {
        let visit = format!("GET /v1/realtime{query} HTTP/1.1\r\n{headers}\r\n");
        refused(&request(link, &visit), param, code);
    }
    drop(door);
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn startup_failure_reports_the_failed_stage_after_upgrade_without_a_session() -> Result<()> {
    use tungstenite::{Message, client::IntoClientRequest, protocol::frame::coding::CloseCode};
    let cache = cache();
    let door = offline(&cache);
    let link = &door.links.here;
    let addr = address(link);
    let mut request =
        format!("ws://{addr}/v1/realtime?tts={POCKET}&voice=marius").into_client_request()?;
    request
        .headers_mut()
        .insert("Authorization", format!("Bearer {}", key(link)).parse()?);
    let socket = TcpStream::connect(addr)?;
    socket.set_read_timeout(Some(Duration::from_secs(5)))?;
    let (mut page, response) = tungstenite::client(request, socket)?;
    assert_eq!(response.status(), 101);
    let event: Value = serde_json::from_str(page.read()?.to_text()?)?;
    assert_eq!(event["type"], "error");
    assert_eq!(event["error"]["type"], "server_error");
    assert_eq!(event["error"]["param"], "tts");
    assert!(matches!(
        event["error"]["code"].as_str(),
        Some("missing_files" | "runner_unavailable")
    ));
    assert!(matches!(page.read()?, Message::Close(Some(frame)) if frame.code == CloseCode::Error));
    drop((page, door));
    fs::remove_dir_all(cache)?;
    Ok(())
}

#[test]
fn a_transcription_refuses_what_it_cannot_honor() {
    let cache = cache();
    let door = offline(&cache);
    let link = &door.links.here;
    let transcribe =
        |fields: &[(&str, &str)], file: &[u8]| upload(link, "transcriptions", fields, file);
    refused(&transcribe(&[], b"RIFF"), "model", "invalid_request");
    refused(
        &transcribe(
            &[("model", "parakeet-tdt-0.6b-v3"), ("language", "en")],
            b"RIFF",
        ),
        "language",
        "invalid_request",
    );
    for (model, param, code) in [
        (" ", "model", "invalid_request"),
        (POCKET, "model", "unsupported_model"),
    ] {
        refused(&transcribe(&[("model", model)], b"RIFF"), param, code);
    }
    for (name, value, code) in [
        ("backend", "", "invalid_request"),
        ("backend", "xn", "unsupported_backend"),
        ("response_format", "srt", "invalid_request"),
        ("language", "klingon", "invalid_request"),
        // Only the larger model knows Cantonese.
        ("language", "yue", "invalid_request"),
        ("prompt", "Names", "invalid_request"),
        ("temperature", "0.5", "invalid_request"),
        ("stream", "true", "invalid_request"),
        ("diarize", "true", "invalid_request"),
    ] {
        let fields = [("model", RECOGNIZER), (name, value)];
        refused(&transcribe(&fields, b"RIFF"), name, code);
    }
    let accepted = [
        ("model", RECOGNIZER),
        ("backend", "whisper.cpp"),
        ("response_format", "verbose_json"),
        ("language", " EN "),
        ("prompt", ""),
        ("temperature", "0.0"),
        ("stream", "false"),
    ];
    refused(&transcribe(&accepted, b"RIFF"), "file", "invalid_audio");
    // Everything is valid here, but the model cannot be prepared.
    let reply = transcribe(&accepted, &silence(16_000, 1));
    assert!(reply.starts_with("HTTP/1.1 503 "), "{reply}");
    drop(door);
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn detection_and_discovery_name_their_backends() {
    let cache = cache();
    let door = offline(&cache);
    let link = &door.links.here;
    let detect = |fields: &[(&str, &str)]| upload(link, "detections", fields, &silence(16_000, 1));
    for fields in [
        &[("model", DETECTOR)][..],
        &[("model", DETECTOR), ("backend", "earshot")],
    ] {
        let reply = detect(fields);
        assert!(reply.starts_with("HTTP/1.1 200 "), "{reply}");
        assert!(reply.contains("\r\nBoubou-Backend: earshot\r\n"), "{reply}");
        assert_eq!(body(&reply)["segments"], json!([]));
    }
    for (name, value, code) in [
        ("backend", "xn", "unsupported_backend"),
        ("language", "en", "invalid_request"),
    ] {
        refused(&detect(&[("model", DETECTOR), (name, value)]), name, code);
    }
    for id in ["silero-vad:5", "smart-turn:3.2"] {
        refused(
            &detect(&[("model", id), ("backend", "earshot")]),
            "backend",
            "unsupported_backend",
        );
        let unavailable = detect(&[("model", id)]);
        assert!(unavailable.starts_with("HTTP/1.1 503 "), "{unavailable}");
    }

    for path in ["detections?backend=other", "transcriptions?backend=other"] {
        refused(
            &upload(link, path, &[("model", DETECTOR)], &silence(16_000, 1)),
            "backend",
            "invalid_request",
        );
    }
    let reply = request(
        link,
        &format!(
            "PUT /v1/audio/voices HTTP/1.1\r\nHost: {}\r\n\r\n",
            address(link)
        ),
    );
    assert!(
        reply.starts_with("HTTP/1.1 405 ") && reply.contains("Allow: GET\r\n"),
        "{reply}"
    );

    let get = |path: &str| {
        let host = address(link);
        body(&request(
            link,
            &format!(
                "GET {path} HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {}\r\n\r\n",
                key(link)
            ),
        ))
    };
    refused(
        &request(
            link,
            &format!(
                "GET /v1/audio/voices?model=omnivoice:clone&backend=other HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\n\r\n",
                address(link),
                key(link)
            ),
        ),
        "model",
        "unsupported_model",
    );
    let models = get("/v1/models");
    for path in ["/v1/models?backend=other", "/v1/capabilities?backend=other"] {
        let response = get(path);
        assert_eq!(response["error"]["param"], "backend");
        assert_eq!(response["error"]["code"], "invalid_request");
    }
    for (id, operation, backend) in [
        (DETECTOR, "detection", "earshot"),
        ("silero-vad:5", "detection", "onnxruntime"),
        ("smart-turn:3.2", "detection", "onnxruntime"),
        (POCKET, "speech", "xn"),
        (RECOGNIZER, "transcription", "whisper.cpp"),
        ("parakeet-tdt-0.6b-v3", "transcription", "onnxruntime"),
        ("Qwen3.5-4B-Q4_K_M", "generation", "llama.cpp"),
    ] {
        let listed = models["data"].as_array().unwrap();
        let model = listed.iter().find(|model| model["id"] == id).unwrap();
        assert_eq!(model["capabilities"], json!([operation]), "{id}");
        let offer = &model["operations"][operation];
        assert_eq!(offer["default_backend"], backend, "{id}");
        assert_eq!(offer["backends"][0]["id"], backend, "{id}");
        if operation == "detection" {
            let binding = &offer["backends"][0];
            assert_eq!(binding["turn_completion"], id == "smart-turn:3.2");
            assert_eq!(binding["installed"], id == DETECTOR);
            assert_eq!(binding["loaded"], id == DETECTOR);
        }
        if id == POCKET {
            assert_eq!(offer["backends"][0]["language_codes"], json!(["en"]));
        }
        if operation == "transcription" {
            let binding = &offer["backends"][0];
            let automatic = &binding["automatic_language_codes"];
            assert!(automatic.as_array().unwrap().contains(&json!("en")));
            if id == RECOGNIZER {
                assert_eq!(binding["language_codes"], *automatic);
            } else {
                assert_eq!(binding["language_codes"], json!([]));
            }
        }
        if operation == "generation" {
            let native = &offer["backends"][0];
            assert_eq!(native["default_context_tokens"], 8192);
            assert_eq!(native["context_tokens"], 262144);
            assert_eq!(native["default_max_output_tokens"], 1024);
            assert_eq!(native["default_temperature"], 0.);
            assert_eq!(native["default_top_p"], 1.);
        }
        assert_eq!(
            offer["backends"][0]["installed"], model["installed"][operation],
            "{id}"
        );
    }
    let capabilities = get("/v1/capabilities");
    assert!(capabilities["transcription"].get("model").is_none());
    assert_eq!(
        capabilities["transcription"]["input_formats"],
        json!(["wav", "flac", "mp3", "ogg"])
    );
    let realtime = &capabilities["realtime"];
    assert_eq!(
        realtime["selection"],
        json!(["stt", "llm", "tts", "vad", "turn"])
    );
    drop(door);
    fs::remove_dir_all(cache).unwrap();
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
    let model = Model::Speech(binding);
    for failure in ["dirty", "no audio", "cancel"] {
        let root = cache();
        let runtime = Arc::new(Runtime::with_workers(
            &root,
            vec![(model, loaded_reader()?)],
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
            "no audio" => api_error(&read(failure, true), 500, "inference_failed"),
            _ => {
                // Queue the entire request and EOF before the gateway reads anything.
                // Dispatching "no audio" would retire this healthy worker.
                let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
                let mut client = TcpStream::connect(listener.local_addr()?)?;
                client.write_all((post("no audio", false) + &"\r\n".repeat(2048)).as_bytes())?;
                client.shutdown(Shutdown::Write)?;
                accept(listener.accept()?.0, &door.desk.upgrade().unwrap())?;
                assert!(runtime.state(model).1);

                let left = std::cell::Cell::new(false);
                let reading = runtime.speak(binding, "clean", &|| {
                    ensure!(!left.replace(true), Cancelled);
                    Ok(())
                });
                assert!(reading.err().unwrap().is::<Cancelled>());
                assert!(read("clean", false).ends_with("\x01\x02"));
            }
        }
        assert_eq!(runtime.state(model).1, failure == "cancel");
        drop(door);
        fs::remove_dir_all(root)?;
    }
    Ok(())
}

// A Windows connect probe may time out even when nobody owns the port.
#[cfg(windows)]
#[test]
fn a_specific_free_port_is_claimed_exclusively() -> Result<()> {
    use socket2::{Domain, Socket, Type};
    let cache = cache();
    let runtime = Arc::new(Runtime::new(&cache, true));
    let port = address(&offline(&cache).links.here)
        .parse::<SocketAddr>()?
        .port();
    let door = Door::open(&Options::loopback(port), &cache, runtime)?;
    let takeover = Socket::new(Domain::IPV4, Type::STREAM, None)?;
    takeover.set_reuse_address(true)?;
    assert!(
        takeover
            .bind(&std::net::SocketAddr::from((Ipv4Addr::LOCALHOST, port)).into())
            .is_err()
    );
    drop(door);
    std::fs::remove_dir_all(cache)?;
    Ok(())
}
