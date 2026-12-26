//! Requests that Runtime answers on Apple silicon without a worker's HTTP API.
use super::*;
use boubou_runtime::{
    Runtime,
    models::catalog::{self, DETECTOR, Model},
};
use serde_json::{Value, json};

const POCKET: &str = "pocket-tts:english_2026-10";
const RECOGNIZER: &str = "whisper-base";

/// A service with no model files, which may not download any.
fn offline(cache: &Path) -> Door {
    let service = local_service(cache);
    Door::bind(0, cache, None, service, None, false, true, Ink::default()).unwrap()
}

fn upload(link: &str, path: &str, fields: &[(&str, &str)], file: &[u8]) -> String {
    let mut body = Vec::new();
    for (name, value) in fields {
        write!(
            body,
            "--x\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
        )
        .unwrap();
    }
    body.extend_from_slice(
        b"--x\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.wav\"\r\n\r\n",
    );
    body.extend_from_slice(file);
    body.extend_from_slice(b"\r\n--x--\r\n");
    let mut stream = TcpStream::connect(address(link)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(
        stream,
        "POST /v1/audio/{path} HTTP/1.1\r\nHost: {}\r\n\
         Content-Type: multipart/form-data; boundary=x\r\nContent-Length: {}\r\n\r\n",
        address(link),
        body.len()
    )
    .unwrap();
    stream.write_all(&body).unwrap();
    exchange(stream, "")
}

/// One second of mono PCM16 at 16 kHz.
fn silence() -> Vec<u8> {
    const BYTES: u32 = 32_000;
    let mut file = b"RIFF".to_vec();
    file.extend((36 + BYTES).to_le_bytes());
    file.extend_from_slice(b"WAVEfmt \x10\0\0\0\x01\0\x01\0\x80\x3e\0\0\0\x7d\0\0\x02\0\x10\0data");
    file.extend(BYTES.to_le_bytes());
    file.resize(44 + BYTES as usize, 0);
    file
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
fn the_network_needs_both_tls_and_the_key() {
    let cache = cache();
    let (door, link) = at_lan(&cache, local_service(&cache), false, true);
    let secure = |text: &str| exchange(lan_tls(&cache, &link), text);
    let visit = |auth: &str| format!("GET /v1/realtime HTTP/1.1\r\n{UPGRADE}{auth}\r\n");
    // Nobody can approve a robot here, so its placeholder key is only a wrong one.
    for auth in ["", "Authorization: Bearer DUMMY\r\n"] {
        api_refusal(&request(&link, &visit(auth)), 403, "tls_required");
        api_refusal(&secure(&visit(auth)), 401, "invalid_api_key");
    }
    let auth = format!("Authorization: Bearer {}\r\n", key(&link));
    api_refusal(&request(&link, &visit(&auth)), 403, "tls_required");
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
    let rest = format!("{}\r\n", UPGRADE.replace("localhost", host));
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
    let headers = UPGRADE.replace("localhost", address(link));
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
        (format!("?llm={RECOGNIZER}"), "llm", "unsupported_model"),
        // The valid stage is not prepared either. That would fail with 503 here.
        (
            format!("?tts={POCKET}&stt=unknown"),
            "stt",
            "unsupported_model",
        ),
        (
            format!("?tts={POCKET}&tts_backend=torch"),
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
fn a_transcription_refuses_what_it_cannot_honor() {
    let cache = cache();
    let door = offline(&cache);
    let link = &door.links.here;
    let transcribe =
        |fields: &[(&str, &str)], file: &[u8]| upload(link, "transcriptions", fields, file);
    refused(&transcribe(&[], b"RIFF"), "model", "invalid_request");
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
    let reply = transcribe(&accepted, &silence());
    assert!(reply.starts_with("HTTP/1.1 503 "), "{reply}");
    drop(door);
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn detection_and_discovery_name_their_backends() {
    let cache = cache();
    let door = offline(&cache);
    let link = &door.links.here;
    let detect = |fields: &[(&str, &str)]| upload(link, "detections", fields, &silence());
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

    for path in ["detections?backend=other", "transcriptions?backend=other"] {
        refused(
            &upload(link, path, &[("model", DETECTOR)], &silence()),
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
        reply.starts_with("HTTP/1.1 405 ") && reply.contains("Allow: GET, POST"),
        "{reply}"
    );

    let get = |path: &str| {
        let host = address(link);
        body(&request(
            link,
            &format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n\r\n"),
        ))
    };
    let models = get("/v1/models");
    for (id, operation, backend) in [
        (DETECTOR, "detection", "earshot"),
        (POCKET, "speech", "xn"),
        (RECOGNIZER, "transcription", "whisper.cpp"),
        ("Qwen3.5-4B-Q4_K_M", "generation", "llama.cpp"),
    ] {
        let listed = models["data"].as_array().unwrap();
        let model = listed.iter().find(|model| model["id"] == id).unwrap();
        assert_eq!(model["capabilities"], json!([operation]), "{id}");
        let offer = &model["operations"][operation];
        assert_eq!(offer["default_backend"], backend, "{id}");
        assert_eq!(offer["backends"][0]["id"], backend, "{id}");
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
    assert_eq!(realtime["selection"], json!(["stt", "llm", "tts"]));
    drop(door);
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn native_audio_commits_after_pcm_and_finishes_only_after_reset() -> Result<()> {
    use crate::test_support::{loaded_reader, passed_alone, responding_to_speech};
    use boubou_runtime::Cancelled;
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
        let service = Service::Local(runtime.clone(), None);
        let door = Door::bind(0, &root, None, service, None, false, true, Ink::default())?;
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
        // A legacy HTTP caller cannot take the idle native worker.
        assert!(runtime.run(model, None, &AtomicBool::new(false)).is_err());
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
