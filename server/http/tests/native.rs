//! Validate the public HTTP and WebSocket contract on an empty, offline cache.
use super::*;
use boubou_runtime::models::catalog::DETECTOR;
use serde_json::{Value, json};

mod generation;
mod prepare;
mod speech;

const POCKET: &str = "pocket-tts:english_2026-10";
const RECOGNIZER: &str = "whisper-base";

fn upload(link: &str, path: &str, fields: &[(&str, &str)], file: &[u8]) -> String {
    String::from_utf8(upload_bytes(link, path, fields, file)).unwrap()
}

fn upload_bytes(link: &str, path: &str, fields: &[(&str, &str)], file: &[u8]) -> Vec<u8> {
    let body = multipart("file", fields, file);
    let mut stream = local_tls(link);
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
    let mut response = Vec::new();
    stream.read_to_end(&mut response).unwrap();
    response
}

fn body(response: &str) -> Value {
    serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap()
}

fn records(reply: impl std::io::BufRead) -> impl Iterator<Item = Value> {
    reply
        .lines()
        .map(|line| line.unwrap())
        .filter(|line| line.starts_with('{'))
        .map(|line| serde_json::from_str(&line).unwrap())
}

fn eventually(ready: impl Fn() -> bool) {
    let until = Instant::now() + Duration::from_secs(5);
    while !ready() {
        assert!(Instant::now() < until, "Never happened");
        thread::sleep(Duration::from_millis(5));
    }
}

fn refused(response: &str, param: &str, code: &str) {
    assert!(response.starts_with("HTTP/1.1 400 "), "{response}");
    let error = &body(response)["error"];
    assert_eq!(error["param"], param, "{response}");
    assert_eq!(error["code"], code, "{response}");
}

#[test]
fn reject_the_wrong_media_before_inviting_an_upload() {
    let cache = cache();
    let door = offline(&cache);
    let link = &door.links.here;
    for (path, kind) in [
        ("/v1/audio/transcriptions", "application/json"),
        ("/v1/audio/detections", "application/json"),
        (CHECK, "multipart/form-data; boundary=x"),
    ] {
        let reply = request(
            link,
            &format!(
                "POST {path} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\n\
             Content-Type: {kind}\r\nContent-Length: 2\r\nExpect: 100-continue\r\n\r\n",
                address(link),
                key(link)
            ),
        );
        refused(&reply, "Content-Type", "invalid_request");
        assert_eq!(
            reply.contains("\r\nx-should-retry: false\r\n"),
            path != CHECK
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

#[test]
fn plaintext_gets_no_http_response_or_upgrade() -> Result<()> {
    let cache = cache();
    for door in [
        offline(&cache),
        #[cfg(unix)]
        at_lan(&cache),
    ] {
        let link = &door.links.here;
        let host = address(link);
        let headers = format!("Authorization: Bearer {}\r\n\r\n", key(link));
        let upgrade = UPGRADE.replace("localhost", host);
        let get = format!("GET /v1/capabilities HTTP/1.1\r\nHost: {host}\r\n{headers}");
        let conversation =
            format!("GET /v1/realtime?tts={POCKET}&voice=marius HTTP/1.1\r\n{upgrade}{headers}");
        for request in [&get, &conversation] {
            let mut socket = connect(host);
            socket.write_all(request.as_bytes())?;
            let mut bytes = Vec::new();
            // A TLS alert, EOF or a reset can all end a bad handshake.
            if let Err(e) = socket.read_to_end(&mut bytes) {
                assert!(!matches!(
                    e.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ));
            }
            assert!(!bytes.windows(5).any(|s| s == b"HTTP/"));
        }
        let desk = door.desk.upgrade().unwrap();
        assert!(desk.runtime.activity.snapshot().entries.is_empty());
        // The very same requests still succeed inside TLS on this listener.
        let secure = || {
            #[cfg(unix)]
            if desk.network.is_some() {
                return lan_tls(&cache, link);
            }
            local_tls(link)
        };
        assert!(exchange(secure(), &get).starts_with("HTTP/1.1 200 "));
        let mut socket = secure();
        socket.write_all(conversation.as_bytes())?;
        let mut status = [0; 12];
        socket.read_exact(&mut status)?;
        assert_eq!(&status, b"HTTP/1.1 101");
    }
    fs::remove_dir_all(cache)?;
    Ok(())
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
        api_refusal(&secure(&visit(auth)), 401, "invalid_api_key");
    }
    let auth = format!("Authorization: Bearer {}\r\n", key(link));

    refused(&secure(&visit(&auth)), "selection", "invalid_request");
    let models = secure(&format!(
        "GET /v1/models HTTP/1.1\r\nOrigin: https://page.test\r\n{auth}\r\n"
    ));
    assert!(models.starts_with("HTTP/1.1 200 "), "{models}");
    assert!(models.contains(API_CORS), "{models}");
    let query = format!("GET /v1/models?key={} HTTP/1.1\r\n\r\n", key(link));
    assert!(secure(&query).starts_with("HTTP/1.1 200 "));
    drop(door);
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn a_visitor_already_connected_is_told_that_boubou_is_stopping() {
    let cache = cache();
    let door = offline(&cache);
    let host = address(&door.links.here);
    let mut client = local_tls(&door.links.here);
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
fn upgrade_keeps_the_first_frame_buffered_with_the_headers() -> Result<()> {
    use tungstenite::{Message, protocol::WebSocketConfig};

    let cache = cache();
    let door = offline(&cache);
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let _client = TcpStream::connect(listener.local_addr()?)?;
    let socket = listener.accept()?.0;
    let head = format!("GET /v1/realtime HTTP/1.1\r\n{UPGRADE}\r\n");
    let mut headers = [httparse::EMPTY_HEADER; 8];
    let mut parsed = httparse::Request::new(&mut headers);
    parsed.parse(head.as_bytes())?.unwrap();
    let desk = door.desk.upgrade().unwrap();
    let request = Request {
        desk: &desk,
        socket: &socket,
        parsed: &parsed,
        // A masked client text frame, already consumed by the HTTP read.
        early: b"\x81\x82\x00\x00\x00\x00hi",
        query: "",
        cors: "",
    };
    let mut page = request.upgrade(&socket, WebSocketConfig::default())?;
    assert_eq!(page.read()?, Message::Text("hi".into()));
    drop(desk);
    drop(door);
    fs::remove_dir_all(cache)?;
    Ok(())
}

#[test]
fn startup_failure_reports_the_failed_stage_after_upgrade_without_a_session() -> Result<()> {
    use tungstenite::{Message, client::IntoClientRequest, protocol::frame::coding::CloseCode};
    let cache = cache();
    let door = offline(&cache);
    let link = &door.links.here;
    let addr = address(link);
    let mut request = format!("wss://{addr}/v1/realtime?tts={POCKET}&voice=marius&app_name=Reader")
        .into_client_request()?;
    request
        .headers_mut()
        .insert("Authorization", format!("Bearer {}", key(link)).parse()?);
    let (mut page, response) = tungstenite::client(request, local_tls(link))?;
    assert_eq!(response.status(), 101);
    let event: Value = serde_json::from_str(page.read()?.to_text()?)?;
    assert_eq!(event["type"], "error");
    assert_eq!(event["error"]["type"], "server_error");
    assert_eq!(event["error"]["param"], "tts");
    assert!(matches!(
        event["error"]["code"].as_str(),
        Some("missing_files" | "runner_unavailable")
    ));
    let activity = door.desk.upgrade().unwrap().runtime.activity.clone();
    assert!(activity.snapshot().entries.is_empty());
    assert!(matches!(page.read()?, Message::Close(Some(frame)) if frame.code == CloseCode::Error));
    // A WebSocket close is followed by a clean TLS end, not a truncated stream.
    assert_eq!(page.get_mut().read(&mut [0])?, 0);
    drop((page, door));
    fs::remove_dir_all(cache)?;
    Ok(())
}

#[test]
fn an_upload_and_maintenance_exclude_each_other() {
    use boubou_runtime::activity::{Busy, Source};
    let cache = cache();
    let runtime = local_service(&cache);
    let door = Door::open(&Options::loopback(0), &cache, runtime.clone()).unwrap();
    let activity = &runtime.activity;
    let link = &door.links.here;
    let body = multipart("file", &[("model", DETECTOR)], &silence(16_000, 1));
    let head = format!(
        "POST /v1/audio/detections?app_name=Dictation HTTP/1.1\r\nHost: {0}\r\nOrigin: https://{0}\r\n\
         Authorization: Bearer {1}\r\nContent-Type: multipart/form-data; boundary=x\r\n\
         Content-Length: {2}\r\nExpect: 100-continue\r\n\r\n",
        address(link),
        key(link),
        body.len()
    );

    let unauthorized = request(link, &head.replace(key(link), "wrong"));
    api_error(&unauthorized, 401, "invalid_api_key");
    assert!(unauthorized.contains("\r\nx-should-retry: false\r\n"));

    // Maintenance wins: the body is refused before it is invited.
    let claim = activity.maintenance().ok().unwrap();
    let refusal = request(link, &head);
    api_error(&refusal, 503, "shutting_down");
    assert!(refusal.contains("\r\nx-should-retry: false\r\n"));
    drop(claim);

    // The upload wins: it is protected but inactive until its body arrives.
    let mut client = local_tls(link);
    client.write_all(head.as_bytes()).unwrap();
    let mut invitation = [0; 25];
    client.read_exact(&mut invitation).unwrap();
    assert_eq!(&invitation, b"HTTP/1.1 100 Continue\r\n\r\n");
    let entries = activity.snapshot().entries;
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].source, Source::Http);
    assert_eq!(entries[0].name.as_deref(), Some("Dictation"));
    assert!(!entries[0].active);
    assert!(matches!(activity.maintenance(), Err(Busy::Other)));
    client.write_all(&body).unwrap();
    let reply = exchange(client, "");
    assert!(reply.starts_with("HTTP/1.1 200 "), "{reply}");
    assert!(!reply.contains("\r\nx-should-retry:"));
    assert!(activity.snapshot().entries.is_empty());
    assert!(activity.maintenance().is_ok());
    drop(door);
    fs::remove_dir_all(cache).unwrap();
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
    assert!(reply.contains("\r\nx-should-retry: false\r\n"));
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
        ("zipformer2:en", "transcription", "onnxruntime"),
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
            assert_eq!(binding["incremental"], id == "zipformer2:en");
            assert!(automatic.as_array().unwrap().contains(&json!("en")));
            if id == RECOGNIZER {
                assert_eq!(binding["language_codes"], *automatic);
            } else {
                assert_eq!(binding["language_codes"], json!([]));
            }
        }
        if operation == "generation" {
            let native = &offer["backends"][0];
            assert_eq!(native["tools"], true);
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
