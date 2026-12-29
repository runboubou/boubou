//! `server/http/openapi.json` describes the API this gateway serves. These tests fail when a route,
//! refusal, error code or discovery field changes without it.

use super::*;
use serde_json::{Value, json};

const SPEC: &str = include_str!("../openapi.json");
fn spec() -> Value {
    serde_json::from_str(SPEC).expect("server/http/openapi.json is JSON")
}

/// An operation as the description keys it: the lowercase method and the path after `/v1`.
type Operation = (&'static str, &'static str);
const CAPABILITIES: Operation = ("get", "/capabilities");
const PREPARE: Operation = ("post", "/models/prepare");
const MODELS: Operation = ("get", "/models");
const VOICES: Operation = ("get", "/audio/voices");
const DETECTIONS: Operation = ("post", "/audio/detections");
const SPEECH: Operation = ("post", "/audio/speech");
const TRANSCRIPTIONS: Operation = ("post", "/audio/transcriptions");
const REALTIME: Operation = ("get", "/realtime");

const SELECTABLE: &[Operation] = &[
    VOICES,
    DETECTIONS,
    SPEECH,
    TRANSCRIPTIONS,
    REALTIME,
    PREPARE,
];

/// What `requests` sends besides refusals when each request selects its models.
const LOCAL: &[(u16, &str, &[Operation])] = &[
    (400, "unsupported_model", SELECTABLE),
    (400, "unsupported_backend", SELECTABLE),
    (400, "invalid_audio", &[SPEECH, TRANSCRIPTIONS, DETECTIONS]),
    (
        503,
        "insufficient_capacity",
        &[SPEECH, TRANSCRIPTIONS, DETECTIONS, REALTIME],
    ),
    (503, "missing_files", &[SPEECH, TRANSCRIPTIONS, DETECTIONS]),
    (413, "file_too_large", &[SPEECH, TRANSCRIPTIONS]),
    (
        500,
        "inference_failed",
        &[SPEECH, TRANSCRIPTIONS, DETECTIONS],
    ),
    (504, "runner_timeout", &[SPEECH, TRANSCRIPTIONS, DETECTIONS]),
];

/// The operations that can send a refusal. The gateway checks the head, method, upgrade,
/// access and shutdown on every route.
fn operations(refusal: &Refusal) -> &'static [Operation] {
    const ALL: &[Operation] = &[
        CAPABILITIES,
        MODELS,
        PREPARE,
        VOICES,
        DETECTIONS,
        SPEECH,
        TRANSCRIPTIONS,
        REALTIME,
    ];
    match refusal {
        // A path without `/v1` belongs to no operation.
        Refusal::NoPrefix => &[],
        Refusal::LongHead
        | Refusal::Method(_)
        | Refusal::Upgrade
        | Refusal::LocalOnly
        | Refusal::TlsRequired
        | Refusal::KeyInUrl
        | Refusal::InvalidKey
        | Refusal::AmbiguousCredentials
        | Refusal::ShuttingDown => ALL,
        Refusal::NotFound => &[DETECTIONS, PREPARE],
        Refusal::NotSelected => &[VOICES, SPEECH, TRANSCRIPTIONS, REALTIME, PREPARE],
        Refusal::Framing
        | Refusal::ContentType
        | Refusal::BodyTooLarge
        | Refusal::UploadTimeout => &[DETECTIONS, SPEECH, TRANSCRIPTIONS, PREPARE],
        Refusal::Busy => &[SPEECH, TRANSCRIPTIONS, DETECTIONS, PREPARE],
        Refusal::RunnerUnavailable => &[SPEECH, TRANSCRIPTIONS, DETECTIONS, PREPARE],
    }
}

fn refusals() -> [Refusal; 18] {
    [
        Refusal::NotFound,
        Refusal::NoPrefix,
        Refusal::Method("GET"),
        Refusal::Upgrade,
        Refusal::Framing,
        Refusal::ContentType,
        Refusal::LongHead,
        Refusal::TlsRequired,
        Refusal::LocalOnly,
        Refusal::KeyInUrl,
        Refusal::InvalidKey,
        Refusal::AmbiguousCredentials,
        Refusal::NotSelected,
        Refusal::Busy,
        Refusal::BodyTooLarge,
        Refusal::UploadTimeout,
        Refusal::RunnerUnavailable,
        Refusal::ShuttingDown,
    ]
}

/// The status and `error.code` a refusal sends.
fn sent(refusal: Refusal) -> (u16, String) {
    let mut reply = Vec::new();
    refusal
        .send(&mut reply, "", &httparse::Request::new(&mut []))
        .unwrap();
    let reply = String::from_utf8(reply).unwrap();
    let status = reply[9..12].parse().unwrap();
    let (_, body) = reply.split_once("\r\n\r\n").unwrap();
    let body: Value = serde_json::from_str(body).unwrap();
    (status, body["error"]["code"].as_str().unwrap().to_owned())
}

fn resolve<'a>(spec: &'a Value, value: &'a Value) -> &'a Value {
    match value.get("$ref") {
        Some(target) => spec
            .pointer(target.as_str().unwrap().trim_start_matches('#'))
            .unwrap(),
        None => value,
    }
}

/// Each method, path, status and code advertised in the response schemas.
fn documented(spec: &Value) -> Vec<(String, String, u16, String)> {
    let mut documented = Vec::new();
    for (path, item) in spec["paths"].as_object().unwrap() {
        for (method, operation) in item.as_object().unwrap() {
            let Some(responses) = operation["responses"].as_object() else {
                continue;
            };
            for (status, response) in responses {
                let response = resolve(spec, response);
                if method == "post" && path.starts_with("/audio/") && !status.starts_with('2') {
                    let retry = resolve(spec, &response["headers"]["x-should-retry"]);
                    assert_eq!(retry["schema"]["const"], "false", "{path} {status}");
                }
                let schema = &response["content"]["application/json"]["schema"];
                let codes = &schema["properties"]["error"]["properties"]["code"]["enum"];
                for code in codes.as_array().into_iter().flatten() {
                    let code = code.as_str().unwrap().to_owned();
                    let status = status.parse().unwrap();
                    documented.push((method.clone(), path.clone(), status, code));
                }
            }
        }
    }
    documented
}

#[test]
fn the_description_lists_each_route_with_the_method_the_gateway_takes() {
    let spec = spec();
    assert_eq!(spec["info"]["version"], "3");
    assert_eq!(spec["openapi"], "3.1.0");
    assert_eq!(spec["servers"][0]["url"], "http://127.0.0.1:2682/v1");
    let paths = spec["paths"].as_object().unwrap();
    let cache = cache();
    let door = Door::open(
        &Options::loopback(0),
        &cache,
        Arc::new(Runtime::desktop(&cache)),
    )
    .unwrap();
    let link = &door.links.here;
    for (path, item) in paths {
        let ask = |method: &str| {
            request(
                link,
                &format!(
                    "{method} /v1{path} HTTP/1.1\r\nHost: {}\r\n\r\n",
                    address(link)
                ),
            )
        };
        let reply = ask("PUT");
        let allow = reply
            .lines()
            .find_map(|line| line.strip_prefix("Allow: "))
            .unwrap();
        let headers = &spec["components"]["headers"];
        conforms(&spec, &headers["Allow"]["schema"], &allow.into());
        let preflight = resolve(&spec, &item["options"]["responses"]["204"]);
        let methods = &preflight["headers"]["Access-Control-Allow-Methods"]["schema"];
        conforms(&spec, methods, &allow.into());
        let options = ask("OPTIONS");
        assert!(options.contains(&format!("\r\nAccess-Control-Allow-Methods: {allow}\r\n")));
        for name in [
            "Access-Control-Allow-Headers",
            "Access-Control-Expose-Headers",
        ] {
            let value = preflight["headers"][name]["schema"]["const"]
                .as_str()
                .unwrap();
            assert!(!value.contains("Boubou-Voice-Key"));
            assert!(options.contains(&format!("\r\n{name}: {value}\r\n")));
        }
        let mut operations: Vec<_> = item
            .as_object()
            .unwrap()
            .keys()
            .filter(|name| *name != "parameters")
            .cloned()
            .collect();
        operations.sort();
        let mut expected: Vec<_> = allow.split(", ").map(str::to_ascii_lowercase).collect();
        expected.push("options".to_owned());
        expected.sort();
        assert_eq!(operations, expected, "{path}");
    }
    drop(door);
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn every_refusal_and_error_code_is_described_and_none_is_invented() {
    let spec = spec();
    let codes: Vec<&str> = spec["components"]["schemas"]["ErrorCode"]["enum"]
        .as_array()
        .unwrap()
        .iter()
        .map(|code| code.as_str().unwrap())
        .collect();
    let documented = documented(&spec);
    // Each operation documents what it can send, not what another operation sends.
    let documents = |(method, path): Operation, status: u16, code: &str| {
        documented
            .iter()
            .any(|(m, p, s, c)| m == method && p == path && *s == status && c == code)
    };
    let mut sendable = Vec::new();
    for refusal in refusals() {
        let operations = operations(&refusal);
        let (status, code) = sent(refusal);
        assert!(codes.contains(&code.as_str()), "ErrorCode lacks {code}");
        for &operation in operations {
            assert!(
                documents(operation, status, &code),
                "{operation:?} does not document {status} {code}"
            );
            sendable.push((operation, status, code.clone()));
        }
    }
    for (status, code, operations) in LOCAL {
        for &operation in *operations {
            assert!(
                documents(operation, *status, code),
                "{operation:?} does not document {status} {code}"
            );
            sendable.push((operation, *status, (*code).to_owned()));
        }
    }
    for (method, path, status, code) in &documented {
        assert!(
            sendable
                .iter()
                .any(|((m, p), s, c)| m == method && p == path && s == status && c == code),
            "{method} {path} {status} lists {code}, which it never sends"
        );
    }
    let mut sent_codes: Vec<String> = refusals().into_iter().map(|r| sent(r).1).collect();
    sent_codes.extend(sendable.into_iter().map(|(_, _, code)| code));
    // The enum names exactly what the gateway can send.
    sent_codes.sort();
    sent_codes.dedup();
    let mut codes: Vec<String> = codes.into_iter().map(str::to_owned).collect();
    codes.sort();
    assert_eq!(codes, sent_codes);
}

fn validator(spec: &Value, schema: &Value) -> jsonschema::Validator {
    let mut schema = schema.clone();
    schema["components"] = spec["components"].clone();
    jsonschema::validator_for(&schema).unwrap()
}

fn conforms(spec: &Value, schema: &Value, value: &Value) {
    validator(spec, schema).validate(value).unwrap();
}

#[test]
fn only_the_negotiated_schema_allows_an_approval_wait() {
    let spec = spec();
    let content = &spec["paths"]["/models/prepare"]["post"]["responses"]["200"]["content"];
    for (media, approval) in [
        ("application/x-ndjson", false),
        ("application/x-ndjson;approval=1", true),
    ] {
        let events = validator(&spec, &content[media]["schema"]);
        assert_eq!(
            events.is_valid(&json!({"state":"awaiting_approval"})),
            approval
        );
        assert!(events.is_valid(&json!({"state":"waiting"})));
        assert!(events.is_valid(&json!({"state":"failed", "code":"shutting_down"})));
        assert!(!events.is_valid(&json!({"state":"failed"})));
        assert!(!events.is_valid(&json!({"state":"awaiting_approval", "code":"cancelled"})));
    }
}

#[test]
fn discovery_models_and_voices_match_their_schemas() {
    let spec = spec();
    let cache = cache();
    for apis in [
        None,
        Some(Apis {
            speech: true,
            transcription: true,
            ..Apis::default()
        }),
        Some(Apis {
            realtime: true,
            ..Apis::default()
        }),
    ] {
        let options = Options {
            apis,
            ..Options::loopback(0)
        };
        let runtime = if apis.is_none() {
            Arc::new(Runtime::desktop(&cache))
        } else {
            local_service(&cache)
        };
        let door = Door::open(&options, &cache, runtime).unwrap();
        let link = &door.links.here;
        for (path, query) in [
            ("/capabilities", ""),
            ("/models", ""),
            ("/audio/voices", "?model=pocket-tts:english_2026-10"),
        ] {
            let response = request(
                link,
                &format!(
                    "GET /v1{path}{query} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\n\r\n",
                    address(link),
                    key(link)
                ),
            );
            assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
            let body = serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap();
            let content = &spec["paths"][path]["get"]["responses"]["200"]["content"];
            conforms(&spec, &content["application/json"]["schema"], &body);
        }
    }
    fs::remove_dir_all(cache).unwrap();
}
