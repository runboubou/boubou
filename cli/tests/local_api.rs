//! The local API of `boubou serve` without a model, through the real binary with a private
//! cache and no models: everything here is answered before any model is prepared.
#![cfg(unix)]

use serde_json::{Value, json};
use std::{
    fs,
    io::{Cursor, Read, Write},
    net::TcpStream,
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
        // Enrolled voices live in the service's temporary folder, so keep them in this home.
        fs::create_dir_all(home.join("tmp")).unwrap();
        let log = home.join("serve.log");
        let child = Command::new(env!("CARGO_BIN_EXE_boubou"))
            .env_clear()
            .env("HOME", &home)
            .env("TMPDIR", home.join("tmp"))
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
                .split_once("at http://127.0.0.1:")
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
        let key = fs::read_to_string(server.cache().join("serve/key")).unwrap();
        server.key = key.trim().to_owned();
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
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(60)))
            .unwrap();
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
    let recognizer = if cfg!(target_os = "macos") {
        "whisper-large-v3-turbo"
    } else {
        "parakeet-tdt-0.6b-v3"
    };
    for id in [DETECTOR, recognizer, "pocket-tts:english_2026-10"] {
        assert!(ids.contains(&id), "{id}: {ids:?}");
    }
    let pocket = models["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"] == "pocket-tts:english_2026-10")
        .unwrap();
    assert_eq!(pocket["installed"]["speech"], false);
    let backend = if cfg!(target_os = "macos") {
        "xn"
    } else {
        "torch"
    };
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
    // Apple silicon selects each stage of a conversation. Elsewhere one model holds all of it.
    let native = cfg!(all(target_os = "macos", target_arch = "aarch64"));
    assert_eq!(
        pocket["loaded"]["realtime"],
        if native { Value::Null } else { json!(false) }
    );
    assert_eq!(
        pocket["realtime_voices"][0],
        if native { Value::Null } else { json!("alba") }
    );
    for id in ["whisper-base", "Qwen3.5-4B-Q4_K_M", "qwen3-tts:0.6b-base"] {
        assert_eq!(ids.contains(&id), native, "{id}: {ids:?}");
    }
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
        ("/v1/audio/detections", unknown("silero")),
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
    let whole = if native {
        "invalid_request"
    } else {
        "unsupported_model"
    };
    for (query, code) in [
        ("model=gpt-realtime", whole),
        ("stt=unknown", "unsupported_model"),
    ] {
        refused(
            server.send(&format!("GET /v1/realtime?{query}"), &upgrade, b""),
            400,
            code,
        );
    }

    // Nothing was prepared or downloaded: the cache holds only the service's own key folder.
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
    assert!(!server.cache().join("qwen").exists());
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn an_enrolled_voice_opens_only_with_its_own_key_until_it_is_revoked() {
    const CLONER: &str = "qwen3-tts:0.6b-base";
    let server = Server::start("voices");
    let auth = server.bearer();
    let fields = [
        ("text", "Hello."),
        ("language", "en"),
        ("model", CLONER),
        ("consent", "true"),
    ];
    // Refused before the body is read, so keep it small enough to arrive with the head.
    refused(
        server.post("/v1/audio/voices", "", FORM, &form(b"", &fields)),
        403,
        "voice_access_denied",
    );
    let recordings = server.home.join("recordings");
    let enroll = |name: &str| {
        boubou_runtime::voices::keep(&recordings, name, "en");
        let wav = fs::read(recordings.join(format!("{name}.wav"))).unwrap();
        let (status, body) = server.post("/v1/audio/voices", &auth, FORM, &form(&wav, &fields));
        assert_eq!(status, 201, "{body}");
        let field = |name: &str| body[name].as_str().unwrap().to_owned();
        (field("id"), field("voice_key"))
    };
    let (_, my_key) = enroll("mine");
    let (theirs, their_key) = enroll("theirs");
    assert_ne!(my_key, their_key);

    let speech = json!({"model": CLONER, "input": "Hello.", "voice": theirs}).to_string();
    let speak = |fields: &str| {
        server.post(
            "/v1/audio/speech",
            fields,
            "application/json",
            speech.as_bytes(),
        )
    };
    let voice = |key: &str| format!("Boubou-Voice-Key: {key}\r\n");
    let delete =
        |fields: &str| server.send(&format!("DELETE /v1/audio/voices/{theirs}"), fields, b"");
    for fields in [
        auth.clone(),
        auth.clone() + &voice(&my_key),
        voice(&their_key),
    ] {
        refused(speak(&fields), 403, "voice_access_denied");
        refused(delete(&fields), 403, "voice_access_denied");
    }
    // With its own key the request gets past access, then finds no model offline.
    let owner = auth.clone() + &voice(&their_key);
    let (status, body) = speak(&owner);
    refused((status, body), 503, "runner_unavailable");

    let (status, body) = delete(&owner);
    assert_eq!(status, 200, "{body}");
    assert_eq!(body, json!({"id": theirs, "deleted": true}));
    refused(speak(&owner), 403, "voice_access_denied");
    refused(delete(&owner), 403, "voice_access_denied");
}
