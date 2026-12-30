//! The local API of `boubou serve` without a model, through the real binary with a private
//! cache and no models: everything here is answered before any model is prepared.

use rustls::{
    ClientConfig, ClientConnection, RootCertStore, StreamOwned,
    pki_types::{CertificateDer, pem::PemObject},
};
use serde_json::{Value, json};
use std::{
    fs,
    io::{Cursor, Read, Write},
    net::{IpAddr, Ipv4Addr, TcpStream},
    path::PathBuf,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const BOUNDARY: &str = "boubou-test-boundary";
const FORM: &str = "multipart/form-data; boundary=boubou-test-boundary";
const DETECTOR: &str = "earshot:1.2";

/// A running `boubou serve --port 0 --offline`, stopped and removed with its home when dropped.
struct Server {
    child: Child,
    home: PathBuf,
    port: u16,
    key: String,
}

impl Server {
    fn start(test: &str) -> Self {
        let home =
            std::env::temp_dir().join(format!("boubou-local-api-{test}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        fs::create_dir_all(&home).unwrap();
        let log = home.join("serve.log");
        let mut command = Command::new(env!("CARGO_BIN_EXE_boubou"));
        #[cfg(unix)]
        command.env_clear();
        let child = command
            .env("HOME", &home)
            .arg("--cache-dir")
            .arg(home.join("cache"))
            .args(["serve", "--port", "0", "--offline"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(fs::File::create(&log).unwrap())
            .spawn()
            .unwrap();
        let mut server = Self {
            child,
            home,
            port: 0,
            key: String::new(),
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        server.port = loop {
            let printed = fs::read_to_string(&log).unwrap();
            if let Some(port) = printed
                .split_once("Ready. Serving local at https://127.0.0.1:")
                .and_then(|(_, rest)| rest.split_once("/v1"))
                .and_then(|(port, _)| port.parse().ok())
            {
                break port;
            }
            assert!(
                server.child.try_wait().unwrap().is_none() && Instant::now() < deadline,
                "{printed}"
            );
            thread::sleep(Duration::from_millis(20));
        };
        let folder = server.cache().join("serve");
        let key = fs::read_to_string(folder.join("key")).unwrap();
        server.key = key.trim().to_owned();
        assert!(!fs::read_to_string(log).unwrap().contains(&server.key));
        assert!(!folder.join("connection.json").exists());
        server
    }

    fn cache(&self) -> PathBuf {
        self.home.join("cache")
    }

    fn bearer(&self) -> String {
        format!("Authorization: Bearer {}\r\n", self.key)
    }

    /// One request on its own connection, which the server closes after its JSON reply.
    fn send(&self, line: &str, fields: &str, body: &[u8]) -> (u16, Value) {
        let certificate = self.cache().join("serve/127.0.0.1/certificate.pem");
        let mut trusted = RootCertStore::empty();
        trusted
            .add(CertificateDer::from_pem_file(certificate).unwrap())
            .unwrap();
        let config = ClientConfig::builder()
            .with_root_certificates(trusted)
            .with_no_client_auth();
        let local = IpAddr::from(Ipv4Addr::LOCALHOST);
        let session = ClientConnection::new(config.into(), local.into()).unwrap();
        let socket = TcpStream::connect((local, self.port)).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(60)))
            .unwrap();
        let mut stream = StreamOwned::new(session, socket);
        let mut request = format!(
            "{line} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n{fields}\r\n",
            self.port
        )
        .into_bytes();
        request.extend_from_slice(body);
        stream.write_all(&request).unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).unwrap();
        let (head, body) = reply.split_once("\r\n\r\n").unwrap();
        (
            head[9..12].parse().unwrap(),
            serde_json::from_str(body).unwrap(),
        )
    }

    fn post(&self, path: &str, fields: &str, kind: &str, body: &[u8]) -> (u16, Value) {
        let fields = format!(
            "{fields}Content-Type: {kind}\r\nContent-Length: {}\r\n",
            body.len()
        );
        self.send(&format!("POST {path}"), &fields, body)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.home);
    }
}

/// A file-first form, as common clients send it.
fn form(file: &[u8], fields: &[(&str, &str)]) -> Vec<u8> {
    let mut body = format!(
        "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.wav\"\r\n\
         Content-Type: audio/wav\r\n\r\n"
    )
    .into_bytes();
    body.extend_from_slice(file);
    for (name, value) in fields {
        body.extend(
            format!(
                "\r\n--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}"
            )
            .bytes(),
        );
    }
    body.extend(format!("\r\n--{BOUNDARY}--\r\n").bytes());
    body
}

/// One second of mono PCM16 silence at 16 kHz.
fn silence() -> Vec<u8> {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: 16000,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut wav = Vec::new();
    let mut writer = hound::WavWriter::new(Cursor::new(&mut wav), spec).unwrap();
    for _ in 0..16000 {
        writer.write_sample(0_i16).unwrap();
    }
    writer.finalize().unwrap();
    wav
}

fn refused(reply: (u16, Value), status: u16, code: &str) {
    assert_eq!(reply.0, status, "{}", reply.1);
    assert_eq!(reply.1["error"]["code"], code, "{}", reply.1);
}

#[test]
fn discovery_and_detection_need_no_model_and_unknown_models_are_refused_first() {
    let server = Server::start("discovery");
    let auth = server.bearer();

    let (status, models) = server.send("GET /v1/models", &auth, b"");
    assert_eq!(status, 200, "{models}");
    let ids: Vec<_> = models["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|model| model["id"].as_str().unwrap())
        .collect();
    for id in [
        DETECTOR,
        "whisper-large-v3-turbo",
        "whisper-base",
        "pocket-tts:english_2026-10",
        "Qwen3.5-4B-Q4_K_M",
    ] {
        assert!(ids.contains(&id), "{id}: {ids:?}");
    }
    let pocket = models["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"] == "pocket-tts:english_2026-10")
        .unwrap();
    assert_eq!(pocket["installed"]["speech"], false);
    let backend = "xn";
    let speech = &pocket["operations"]["speech"];
    assert_eq!(speech["default_backend"], backend);
    let binding = &speech["backends"][0];
    assert_eq!(binding["id"], backend);
    assert_eq!(binding["installed"], false);
    assert_eq!(binding["loaded"], false);
    assert_eq!(binding["default_voice"], "alba");
    let voices = format!(
        "GET /v1/audio/voices?model={}&backend={backend}",
        pocket["id"].as_str().unwrap()
    );
    let (status, offered) = server.send(&voices, &auth, b"");
    assert_eq!(status, 200);
    assert_eq!(offered["voices"][0]["id"], binding["default_voice"]);
    refused(
        server.send(&format!("{voices}&backend={backend}"), &auth, b""),
        400,
        "invalid_request",
    );
    assert!(pocket.get("realtime_voices").is_none());
    assert!(pocket["loaded"].get("realtime").is_none());
    assert_eq!(
        offered["voices"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| &v["id"])
            .collect::<Vec<_>>(),
        binding["voices"]
            .as_array()
            .unwrap()
            .iter()
            .collect::<Vec<_>>()
    );
    refused(
        server.send("GET /v1/audio/voices", &auth, b""),
        400,
        "invalid_request",
    );
    assert!(!ids.contains(&"boubou"));
    assert!(
        (1..ids.len()).all(|i| !ids[..i].contains(&ids[i])),
        "{ids:?}"
    );

    let wav = silence();
    let detection = form(&wav, &[("model", DETECTOR)]);
    let mut chunked = format!("{:x}\r\n", detection.len()).into_bytes();
    chunked.extend_from_slice(&detection);
    chunked.extend_from_slice(b"\r\n0\r\n\r\n");
    let framing = format!("{auth}Content-Type: {FORM}\r\nTransfer-Encoding: chunked\r\n");
    for (status, body) in [
        server.post("/v1/audio/detections", &auth, FORM, &detection),
        server.send("POST /v1/audio/detections", &framing, &chunked),
    ] {
        assert_eq!(status, 200, "{body}");
        assert_eq!(body, json!({"model": DETECTOR, "segments": []}));
    }
    let truncated = form(&wav[..wav.len() / 2], &[("model", DETECTOR)]);
    refused(
        server.post("/v1/audio/detections", &auth, FORM, &truncated),
        400,
        "invalid_audio",
    );

    let unknown = |model| form(&wav, &[("model", model)]);
    for (path, body) in [
        ("/v1/audio/detections", unknown("silero-unknown")),
        ("/v1/audio/transcriptions", unknown("whisper-1")),
    ] {
        refused(
            server.post(path, &auth, FORM, &body),
            400,
            "unsupported_model",
        );
    }
    let speech = json!({"model": "tts-1", "input": "Hello."}).to_string();
    refused(
        server.post(
            "/v1/audio/speech",
            &auth,
            "application/json",
            speech.as_bytes(),
        ),
        400,
        "unsupported_model",
    );
    let upgrade = format!(
        "{auth}Upgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n"
    );
    // A native conversation names its stages, never one model for all of them.
    for (query, code) in [
        ("model=gpt-realtime", "invalid_request"),
        ("profiles=pocket-tts", "invalid_request"),
        (
            "llm=Qwen3.5-4B-Q4_K_M&llm_backend=unknown",
            "unsupported_backend",
        ),
        ("stt=unknown", "unsupported_model"),
    ] {
        refused(
            server.send(&format!("GET /v1/realtime?{query}"), &upgrade, b""),
            400,
            code,
        );
    }

    // No model files were prepared or downloaded.
    let cache: Vec<_> = fs::read_dir(server.cache())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(cache, ["serve"]);
}

#[test]
fn speech_refuses_invalid_fields_before_preparation() {
    let server = Server::start("invalid-speech");
    for (fields, param, code) in [
        (r#""backend":"missing""#, "backend", "unsupported_backend"),
        (r#""backend":null"#, "backend", "invalid_request"),
        (
            r#""backend":"other","backend":"xn","stream":true"#,
            "backend",
            "invalid_request",
        ),
        (r#""voice":"default""#, "voice", "invalid_request"),
        (r#""voice":"other""#, "voice", "invalid_request"),
        (r#""language":"fr""#, "language", "invalid_request"),
        (r#""language":null"#, "language", "invalid_request"),
        (
            r#""response_format":"mp3""#,
            "response_format",
            "invalid_request",
        ),
        (r#""stream":1"#, "stream", "invalid_request"),
        (r#""speed":2"#, "speed", "invalid_request"),
        (r#""tts_backend":"xn""#, "tts_backend", "invalid_request"),
    ] {
        let body = format!(r#"{{"model":"pocket-tts:english_2026-10","input":"Read.",{fields}}}"#);
        let reply = server.post(
            "/v1/audio/speech",
            &server.bearer(),
            "application/json",
            body.as_bytes(),
        );
        assert_eq!(reply.1["error"]["param"], param, "{fields}");
        refused(reply, 400, code);
    }
    let valid = br#"{"model":"pocket-tts:english_2026-10","input":"Read."}"#;
    refused(
        server.post(
            "/v1/audio/speech?backend=xn",
            &server.bearer(),
            "application/json",
            valid,
        ),
        400,
        "invalid_request",
    );
    assert!(!server.cache().join("models").exists());
}

#[test]
fn speech_checks_model_kind_before_backend_and_never_registers_a_voice() {
    let server = Server::start("reference");
    let auth = server.bearer();
    refused(
        server.post(
            "/v1/audio/speech",
            &auth,
            "application/json",
            br#"{"model":"qwen3-tts:0.6b-base","backend":"other","input":"Read."}"#,
        ),
        400,
        "unsupported_model",
    );
    for (model, code) in [
        ("pocket-tts:english_2026-10", "unsupported_model"),
        ("unknown", "unsupported_model"),
        ("qwen3-tts:0.6b-base", "unsupported_backend"),
    ] {
        let data = form(
            b"RIFF",
            &[
                ("model", model),
                ("backend", "other"),
                ("input", "Read."),
                ("reference_text", "Hello."),
                ("language", "en"),
            ],
        );
        refused(
            server.post("/v1/audio/speech", &auth, FORM, &data),
            400,
            code,
        );
    }
    refused(
        server.post("/v1/audio/voices", "", FORM, b""),
        405,
        "method_not_allowed",
    );
    refused(
        server.send("DELETE /v1/audio/voices/old", "", b""),
        404,
        "not_found",
    );
    assert!(!server.cache().join("models").exists());
}

#[test]
fn loopback_requires_tls_and_the_account_key() {
    let server = Server::start("access");
    let mut socket = TcpStream::connect((Ipv4Addr::LOCALHOST, server.port)).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(
        socket,
        "GET /v1/capabilities HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n",
        server.port
    )
    .unwrap();
    let mut raw = String::new();
    socket.read_to_string(&mut raw).unwrap();
    assert!(raw.starts_with("HTTP/1.1 403 "), "{raw}");
    assert!(raw.contains("tls_required"), "{raw}");
    for auth in ["", "Authorization: Bearer unused\r\n"] {
        refused(
            server.send("GET /v1/capabilities", auth, b""),
            401,
            "invalid_api_key",
        );
    }
    let (status, details) = server.send("GET /v1/capabilities", &server.bearer(), b"");
    assert_eq!(status, 200);
    assert!(details["realtime"].is_object());
    assert_eq!(details["api_version"], 3);
}

#[cfg(windows)]
#[test]
fn windows_requires_the_listener_host_and_checks_the_origin() {
    let server = Server::start("origin");
    let auth = server.bearer();
    let models = |fields: &str| server.send("GET /v1/models", fields, b"");
    refused(models(""), 401, "invalid_api_key");
    for extra in [
        "Host: 127.0.0.1:2682\r\n",
        "Origin: null\r\n",
        "Origin: https://app.test\r\n",
    ] {
        refused(models(&format!("{auth}{extra}")), 403, "invalid_request");
    }
    let origin = format!("Origin: https://127.0.0.1:{}\r\n", server.port);
    assert_eq!(models(&format!("{auth}{origin}")).0, 200);
    refused(
        models(&format!("{auth}{origin}{origin}")),
        403,
        "invalid_request",
    );
    refused(
        models(&format!("{auth}Boubou-Runner-Key: invalid\r\n")),
        400,
        "ambiguous_credentials",
    );
}

#[test]
fn direct_detection_uses_file_or_stdin_and_leaves_a_live_service_in_place() -> std::io::Result<()> {
    let server = Server::start("direct");
    let speech = server.home.join("speech.wav");
    let wav = silence();
    fs::write(&speech, &wav)?;
    let run = || {
        let mut command = Command::new(env!("CARGO_BIN_EXE_boubou"));
        command.env("BOUBOU_HOME", server.cache()).args([
            "run",
            DETECTOR,
            "--backend",
            "earshot",
            "--offline",
        ]);
        command
    };
    for arg in [None, Some("-"), Some("speech.wav")] {
        let mut command = run();
        command.current_dir(&server.home).args(arg);
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        if arg != Some("speech.wav") {
            child.stdin.as_mut().unwrap().write_all(&wav)?;
        }
        let result = child.wait_with_output()?;
        assert!(result.status.success(), "{:?}", result);
        assert_eq!(
            serde_json::from_slice::<Value>(&result.stdout)?,
            json!({"model": DETECTOR, "segments": []})
        );
        assert!(result.stderr.is_empty());
    }

    let (reader, writer) = std::io::pipe()?;
    drop(reader);
    let broken = run().arg(&speech).stdout(writer).output()?;
    assert_eq!(broken.status.code(), Some(1));
    assert!(!String::from_utf8_lossy(&broken.stderr).contains("panic"));
    assert_eq!(server.send("GET /v1/models", &server.bearer(), b"").0, 200);
    Ok(())
}
