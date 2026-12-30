//! `server/openapi.json` describes the API this gateway serves. These tests fail when a route,
//! refusal, error code or discovery field changes without it.

use super::*;
use serde_json::{Value, json};

const SPEC: &str = include_str!("../../openapi.json");
fn spec() -> Value {
    serde_json::from_str(SPEC).expect("server/openapi.json is JSON")
}

/// An operation as the description keys it: the lowercase method and its OpenAPI path key.
type Operation = (&'static str, &'static str);
const CAPABILITIES: Operation = ("get", "/capabilities");
const PREPARE: Operation = ("post", "/models/prepare");
const CHECK: Operation = ("post", "/models/check");
const GENERATE: Operation = ("post", "/api/generate");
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
    CHECK,
    GENERATE,
];

/// What the server sends besides refusals when each request selects its models.
const LOCAL: &[(u16, &str, &[Operation])] = &[
    (400, "unsupported_model", SELECTABLE),
    (400, "unsupported_backend", SELECTABLE),
    (400, "invalid_audio", &[SPEECH, TRANSCRIPTIONS, DETECTIONS]),
    (
        503,
        "insufficient_capacity",
        &[SPEECH, TRANSCRIPTIONS, DETECTIONS, REALTIME, GENERATE],
    ),
    (
        503,
        "missing_files",
        &[
            SPEECH,
            TRANSCRIPTIONS,
            DETECTIONS,
            CHECK,
            GENERATE,
            VOICES,
            REALTIME,
        ],
    ),
    (413, "file_too_large", &[SPEECH, TRANSCRIPTIONS]),
    (
        500,
        "inference_failed",
        &[SPEECH, TRANSCRIPTIONS, DETECTIONS, GENERATE],
    ),
    (
        504,
        "runner_timeout",
        &[SPEECH, TRANSCRIPTIONS, DETECTIONS, GENERATE],
    ),
];

/// The operations that can send a refusal. The gateway checks the head, method, upgrade,
/// access and shutdown on every route.
fn operations(refusal: &Refusal) -> &'static [Operation] {
    const ALL: &[Operation] = &[
        CAPABILITIES,
        MODELS,
        PREPARE,
        CHECK,
        GENERATE,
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
        Refusal::NotFound => &[DETECTIONS, PREPARE, CHECK],
        Refusal::NotSelected => &[
            VOICES,
            SPEECH,
            TRANSCRIPTIONS,
            REALTIME,
            PREPARE,
            CHECK,
            GENERATE,
        ],
        Refusal::Framing
        | Refusal::ContentType
        | Refusal::BodyTooLarge
        | Refusal::UploadTimeout => &[DETECTIONS, SPEECH, TRANSCRIPTIONS, PREPARE, CHECK, GENERATE],
        Refusal::Busy => &[SPEECH, TRANSCRIPTIONS, DETECTIONS, PREPARE, CHECK, GENERATE],
        Refusal::RunnerUnavailable => &[
            SPEECH,
            TRANSCRIPTIONS,
            DETECTIONS,
            PREPARE,
            CHECK,
            GENERATE,
            REALTIME,
        ],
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
                if method == "post"
                    && (path.starts_with("/audio/") || path == GENERATE.1)
                    && !status.starts_with('2')
                {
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

/// Full request target for an OpenAPI path item, honoring a path-level `servers` override.
fn request_target(spec: &Value, path: &str, item: &Value) -> String {
    let server = item
        .get("servers")
        .and_then(|servers| servers.get(0))
        .unwrap_or(&spec["servers"][0])["url"]
        .as_str()
        .unwrap();
    let base = server
        .split_once("://")
        .and_then(|(_, rest)| rest.find('/').map(|i| &rest[i..]))
        .unwrap_or("")
        .trim_end_matches('/');
    format!("{base}{path}")
}

#[test]
fn the_description_lists_each_route_with_the_method_the_gateway_takes() {
    let spec = spec();
    assert_eq!(spec["info"]["version"], "3");
    assert_eq!(spec["openapi"], "3.1.0");
    assert_eq!(spec["servers"][0]["url"], "https://127.0.0.1:2682/v1");
    assert_eq!(spec["security"], json!([{"bearer": []}]));
    assert!(spec.get("x-boubou-keyless").is_none());
    let paths = spec["paths"].as_object().unwrap();
    let desktop_cache = cache();
    let desktop = Door::open(
        &Options::loopback(0),
        &desktop_cache,
        Arc::new(Runtime::desktop(&desktop_cache)),
    )
    .unwrap();
    let standalone_cache = cache();
    let standalone = Door::open(
        &Options::loopback(0),
        &standalone_cache,
        local_service(&standalone_cache),
    )
    .unwrap();
    let mut unmounted = Vec::new();
    for (path, item) in paths {
        let link = if path == "/models/check" {
            &standalone.links.here
        } else {
            &desktop.links.here
        };
        let target = request_target(&spec, path, item);
        let ask = |method: &str| {
            request(
                link,
                &format!(
                    "{method} {target} HTTP/1.1\r\nHost: {}\r\n\r\n",
                    address(link)
                ),
            )
        };
        let reply = ask("PUT");
        let Some(allow) = reply.lines().find_map(|line| line.strip_prefix("Allow: ")) else {
            unmounted.push(target);
            continue;
        };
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
            .filter(|name| !matches!(name.as_str(), "parameters" | "servers"))
            .cloned()
            .collect();
        operations.sort();
        let mut expected: Vec<_> = allow.split(", ").map(str::to_ascii_lowercase).collect();
        expected.push("options".to_owned());
        expected.sort();
        assert_eq!(operations, expected, "{path}");
    }
    drop((desktop, standalone));
    fs::remove_dir_all(desktop_cache).unwrap();
    fs::remove_dir_all(standalone_cache).unwrap();
    assert!(
        unmounted.is_empty(),
        "described routes missing Allow header on gateway: {unmounted:?}"
    );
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
        assert!(events.is_valid(&json!({"state":"cancelled", "code":"cancelled"})));
        assert!(events.is_valid(&json!({"state":"failed", "code":"shutting_down"})));
        for code in [
            "unsupported_model",
            "insufficient_capacity",
            "busy",
            "runner_unavailable",
        ] {
            assert!(events.is_valid(&json!({"state":"failed", "code":code})));
        }
        assert!(!events.is_valid(&json!({"state":"failed"})));
        assert!(!events.is_valid(&json!({"state":"failed", "code":"cancelled"})));
        assert!(!events.is_valid(&json!({"state":"cancelled", "code":"download_failed"})));
        assert!(!events.is_valid(&json!({"state":"awaiting_approval", "code":"cancelled"})));
    }
}

#[test]
fn discovery_models_and_voices_match_their_schemas() {
    let spec = spec();
    let cache = cache();
    let setup =
        json!({"operation": "detection", "model": boubou_runtime::models::catalog::DETECTOR})
            .to_string();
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
        if apis.is_none() {
            for (accept, media) in [
                ("", "application/x-ndjson"),
                (
                    "Accept: application/x-ndjson;approval=1\r\n",
                    "application/x-ndjson;approval=1",
                ),
            ] {
                let response = request(
                    link,
                    &format!(
                        "POST /v1/models/prepare HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\n\
                         {accept}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{setup}",
                        address(link),
                        key(link),
                        setup.len()
                    ),
                );
                assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
                assert!(response.contains(&format!("\r\nContent-Type: {media}\r\n")));
                let schema = &spec["paths"]["/models/prepare"]["post"]["responses"]["200"]["content"]
                    [media]["schema"];
                let events: Vec<Value> = response
                    .split_once("\r\n\r\n")
                    .unwrap()
                    .1
                    .lines()
                    .filter(|line| line.starts_with('{'))
                    .map(|line| serde_json::from_str(line).unwrap())
                    .collect();
                assert_eq!(events.last(), Some(&json!({"state": "prepared"})));
                for event in &events {
                    conforms(&spec, schema, event);
                }
            }
            let bad_gen = json!({"model": "qwen3.5:2b", "prompt": " "}).to_string();
            let response = request(
                link,
                &format!(
                    "POST /api/generate HTTP/1.1\r\nHost: {}\r\nOrigin: https://{}\r\nAuthorization: Bearer {}\r\n\
                     Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{bad_gen}",
                    address(link),
                    address(link),
                    key(link),
                    bad_gen.len()
                ),
            );
            assert!(response.starts_with("HTTP/1.1 400 "), "{response}");
            assert!(response.contains("\r\nAccess-Control-Expose-Headers: "));
            assert!(response.contains("\r\nx-should-retry: false\r\n"));
            let body: Value =
                serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap();
            let schema = &resolve(
                &spec,
                &spec["paths"]["/api/generate"]["post"]["responses"]["400"],
            )["content"]["application/json"]["schema"];
            conforms(&spec, schema, &body);
        }
    }
    let check_door = Door::open(&Options::loopback(0), &cache, local_service(&cache)).unwrap();
    let link = &check_door.links.here;
    let response = request(
        link,
        &format!(
            "POST /v1/models/check HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{setup}",
            address(link),
            key(link),
            setup.len()
        ),
    );
    assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
    let body: Value = serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap();
    let schema = &spec["paths"]["/models/check"]["post"]["responses"]["200"]["content"]["application/json"]
        ["schema"];
    conforms(&spec, schema, &body);
    drop(check_door);
    fs::remove_dir_all(cache).unwrap();
}

fn pinned_id() -> String {
    format!("bd1.{}", "A".repeat(43))
}

fn pinned_model(payload_len: usize) -> String {
    assert_ne!(payload_len % 4, 1);
    format!("bb1.{}", "A".repeat(payload_len))
}

#[test]
fn capabilities_advertise_model_pins_generation_and_exclusive_check_or_prepare() {
    let spec = spec();
    let capabilities = validator(
        &spec,
        &spec["paths"]["/capabilities"]["get"]["responses"]["200"]["content"]["application/json"]["schema"],
    );
    let base = json!({
        "object": "boubou.capabilities",
        "api_version": 3,
        "service": "boubou",
        "selection": "request",
        "models": "/v1/models",
        "model_pins": ["bb1"],
        "detection": null,
        "speech": null,
        "transcription": null,
        "generation": {"path": "/api/generate"},
        "realtime": null
    });
    let mut desktop = base.clone();
    desktop["prepare"] = "/v1/models/prepare".into();
    assert!(capabilities.is_valid(&desktop));

    let mut standalone = base.clone();
    standalone["check"] = "/v1/models/check".into();
    standalone["generation"] = Value::Null;
    standalone["model_pins"] = json!([]);
    assert!(capabilities.is_valid(&standalone));

    let mut both = desktop.clone();
    both["check"] = "/v1/models/check".into();
    assert!(!capabilities.is_valid(&both));

    for (field, value) in [
        ("check", json!("/models/check")),
        ("model_pins", json!(["bb2"])),
        ("model_pins", json!(["bb1", "bb1"])),
        ("model_pins", json!("bb1")),
        ("generation", json!(true)),
        ("generation", json!({})),
        ("generation", json!({"path": "/v1/generate"})),
        ("generation", json!({"formats": ["sse"]})),
        ("unknown", json!(true)),
    ] {
        let mut invalid = standalone.clone();
        invalid[field] = value;
        assert!(
            !capabilities.is_valid(&invalid),
            "accepted {field}={invalid}"
        );
    }
}

#[test]
fn generate_request_and_responses_enforce_the_contract() {
    let spec = spec();
    let item = &spec["paths"]["/api/generate"];
    assert_eq!(item["servers"][0]["url"], "https://127.0.0.1:2682");
    assert_eq!(
        request_target(&spec, "/api/generate", item),
        "/api/generate"
    );

    let req = validator(
        &spec,
        &item["post"]["requestBody"]["content"]["application/json"]["schema"],
    );
    let id = pinned_id();
    let pin = pinned_model(128);
    for valid in [
        json!({"model": "qwen3.5:2b", "prompt": "Explain gravity"}),
        json!({"model": id, "prompt": "Explain gravity", "backend": "llama.cpp", "stream": false}),
        json!({"model": "Qwen3.5-4B-Q4_K_M", "prompt": "Hi", "stream": true}),
    ] {
        assert!(req.is_valid(&valid), "rejected {valid}");
    }
    for invalid in [
        json!({"prompt": "Explain gravity"}),
        json!({"model": "qwen3.5:2b"}),
        json!({"model": "qwen3.5:2b", "prompt": ""}),
        json!({"model": "qwen3.5:2b", "prompt": "   \n\t "}),
        json!({"model": "qwen3.5:2b", "prompt": "Hi", "backend": ""}),
        json!({"model": "qwen3.5:2b", "prompt": "Hi", "backend": " "}),
        json!({"model": "qwen3.5:2b", "prompt": "Hi", "stream": "false"}),
        json!({"model": "qwen3.5:2b", "prompt": "Hi", "options": {}}),
        json!({"model": "qwen3.5:2b", "prompt": "Hi", "messages": []}),
        json!({"model": "qwen3.5:2b", "prompt": "Hi", "tools": []}),
        json!({"model": pin, "prompt": "Hi"}),
    ] {
        assert!(!req.is_valid(&invalid), "accepted {invalid}");
    }

    let ok = &item["post"]["responses"]["200"]["content"];
    let ndjson = validator(&spec, &ok["application/x-ndjson"]["schema"]);
    let buffered = validator(&spec, &ok["application/json"]["schema"]);
    for valid in [
        json!({"model": "qwen3.5:2b", "response": "Gravity ", "done": false}),
        json!({"model": "qwen3.5:2b", "response": "", "done": true, "done_reason": "stop"}),
        json!({"model": "qwen3.5:2b", "response": "", "done": true, "done_reason": "length"}),
    ] {
        assert!(ndjson.is_valid(&valid), "ndjson rejected {valid}");
    }
    for invalid in [
        json!({}),
        json!({"model": "qwen3.5:2b", "response": "", "done": true}),
        json!({"model": "qwen3.5:2b", "response": "", "done": false}),
        json!({"model": "qwen3.5:2b", "response": "", "done": true, "done_reason": "error"}),
        json!({"model": id, "response": "extra", "done": true, "done_reason": "stop"}),
        json!({"model": "qwen3.5:2b", "response": "x", "done": false, "done_reason": "stop"}),
        json!({"model": "qwen3.5:2b", "response": "x", "done": false, "extra": 1}),
        json!({"error": "plain string"}),
        json!({"error": {"message": "Failed", "type": "server_error", "param": "model", "code": "inference_failed"}}),
    ] {
        assert!(!ndjson.is_valid(&invalid), "ndjson accepted {invalid}");
    }
    for valid in [
        json!({"model": "qwen3.5:2b", "response": "Gravity pulls.", "done": true, "done_reason": "stop"}),
        json!({"model": id, "response": "Partial", "done": true, "done_reason": "length"}),
    ] {
        assert!(buffered.is_valid(&valid), "json rejected {valid}");
    }
    for invalid in [
        json!({"model": "qwen3.5:2b", "response": "Hi", "done": false}),
        json!({"model": "qwen3.5:2b", "response": "Hi", "done": true}),
        json!({"model": "qwen3.5:2b", "response": "", "done": true, "done_reason":"stop"}),
        json!({"model": "qwen3.5:2b", "response": "Hi", "done": true, "done_reason": "cancelled"}),
        json!({"error": {"message": "Failed", "type": "server_error", "param": null, "code": "inference_failed"}}),
    ] {
        assert!(!buffered.is_valid(&invalid), "json accepted {invalid}");
    }
}

#[test]
fn prepare_check_and_inference_enforce_id_vs_pin_lengths() {
    let spec = spec();
    let prepare = validator(
        &spec,
        &spec["paths"]["/models/prepare"]["post"]["requestBody"]["content"]["application/json"]["schema"],
    );
    let check = validator(
        &spec,
        &spec["paths"]["/models/check"]["post"]["requestBody"]["content"]["application/json"]["schema"],
    );
    let ready = validator(
        &spec,
        &spec["paths"]["/models/check"]["post"]["responses"]["200"]["content"]["application/json"]
            ["schema"],
    );
    assert!(ready.is_valid(&json!({"status": "ready"})));
    for bad in [
        json!({}),
        json!({"status": "prepared"}),
        json!({"status": "ready", "extra": 1}),
    ] {
        assert!(!ready.is_valid(&bad), "ready accepted {bad}");
    }

    let id = pinned_id();
    // The pin must leave 66 bytes for its 47-byte ID, compact JSON framing and trailing newline.
    let large_pin = pinned_model(10_000);
    let max_pin = pinned_model(65_536 - 66 - 4);
    let over_pin = pinned_model(65_536 - 66 - 3);
    for valid in [
        json!({"operation": "generation", "model": "qwen3.5:2b"}),
        json!({"operation": "generation", "model": "qwen3.5:2b", "backend": "llama.cpp"}),
        json!({"operation": "generation", "model": large_pin}),
        json!({"operation": "generation", "model": max_pin}),
        json!({"operation": "speech", "model": large_pin, "voice": "Marlowe"}),
        json!({"operation": "realtime", "llm": large_pin, "tts": large_pin, "voice": "alba"}),
    ] {
        assert!(prepare.is_valid(&valid), "prepare rejected {valid}");
    }
    for invalid in [
        json!({"operation": "generation"}),
        json!({"operation": "generation", "model": id}),
        json!({"operation": "realtime", "stt": id}),
        json!({"operation": "realtime", "llm": "qwen3.5:2b", "voice": "unused"}),
        json!({"operation": "generation", "model": "qwen3.5:2b", "prompt": "Hi"}),
        json!({"operation": "generation", "model": "qwen3.5:2b", "voice": "alba"}),
        json!({"operation": "generation", "model": over_pin}),
        json!({"operation": "generation", "model": "bb1."}),
        json!({"operation": "generation", "model": "bb1.a"}),
        json!({"operation": "generation", "model": "bb1.ab"}),
        json!({"operation": "generation", "model": "bb1.abc="}),
        json!({"operation": "generation", "model": "bb1.abc\n"}),
    ] {
        assert!(!prepare.is_valid(&invalid), "prepare accepted {invalid}");
    }

    for valid in [
        json!({"operation": "generation", "model": "qwen3.5:2b"}),
        json!({"operation": "generation", "model": id, "backend": "llama.cpp"}),
        json!({"operation": "transcription", "model": id}),
        json!({"operation": "detection", "model": id}),
        json!({"operation": "speech", "model": id, "voice": "Marlowe"}),
        json!({"operation": "realtime", "stt": id, "llm": id, "tts": id, "vad": id, "turn": id, "voice": "alba"}),
    ] {
        assert!(check.is_valid(&valid), "check rejected {valid}");
    }
    let short_pin = pinned_model(16);
    for invalid in [
        json!({"operation": "generation", "model": short_pin}),
        json!({"operation": "generation", "model": large_pin}),
        json!({"operation": "realtime", "llm": short_pin}),
        json!({"operation": "realtime", "stt": id, "vad": short_pin}),
        json!({"operation": "generation", "model": id, "prompt": "Hi"}),
        json!({"operation": "speech", "model": id, "input": "Hi"}),
        json!({"operation": "realtime"}),
        json!({"operation": "realtime", "stt": id, "llm_backend":"unused"}),
        json!({"operation": "realtime", "tts": id, "turn":id}),
    ] {
        assert!(!check.is_valid(&invalid), "check accepted {invalid}");
    }

    // Built-in names and canonical 47-character IDs are valid on content routes.
    let model_id = validator(&spec, &spec["components"]["schemas"]["ModelId"]);
    let bad_bd1_short = format!("bd1.{}", "A".repeat(42));
    let bad_bd1_long = format!("bd1.{}", "A".repeat(44));
    let bad_bd1_pad = format!("bd1.{}=", "A".repeat(42));
    let bad_bd1_plus = format!("bd1.{}+", "A".repeat(42));
    let bad_bd1_newline = format!("{id}\n");
    for valid in [
        "qwen3.5",
        "qwen3.5:2b",
        "qwen3.5:4b",
        "qwen3.5:9b",
        "qwen3.5:27b",
        "whisper",
        "whisper:base",
        "whisper:tiny",
        "whisper:turbo",
        "parakeet",
        "phonon",
        "kokoro",
        "silero",
        "pocket-tts:english_2026-10",
        &id,
    ] {
        assert!(model_id.is_valid(&json!(valid)), "ModelId rejected {valid}");
    }
    for model in boubou_runtime::models::catalog::Model::supported() {
        assert!(
            model_id.is_valid(&json!(model.id())),
            "ModelId rejected {model}"
        );
    }
    for invalid in [
        "",
        "   ",
        "hf.co/team/model",
        "https://huggingface.co/team/model",
        "@record.json",
        "bb2.future",
        "bd2.future",
        &bad_bd1_short,
        &bad_bd1_long,
        &bad_bd1_pad,
        &bad_bd1_plus,
        &bad_bd1_newline,
        &format!("bd1.{}", "_".repeat(43)),
        &short_pin,
        &large_pin,
        &format!(" {short_pin}"),
    ] {
        assert!(
            !model_id.is_valid(&json!(invalid)),
            "ModelId accepted {invalid:?}"
        );
    }
    // Verify inference & voice routes use ModelId and reject full pins.
    let speech = validator(&spec, &spec["components"]["schemas"]["SpeechRequest"]);
    assert!(speech.is_valid(&json!({"model": id, "input": "Hello."})));
    assert!(!speech.is_valid(&json!({"model": short_pin, "input": "Hello."})));
    let transcription = validator(
        &spec,
        &spec["components"]["schemas"]["TranscriptionRequest"],
    );
    assert!(transcription.is_valid(&json!({"model": id, "file": "wav"})));
    assert!(!transcription.is_valid(&json!({"model": short_pin, "file": "wav"})));
    let detection = validator(&spec, &spec["components"]["schemas"]["DetectionRequest"]);
    assert!(detection.is_valid(&json!({"model": id, "file": "wav"})));
    assert!(!detection.is_valid(&json!({"model": short_pin, "file": "wav"})));
    for (path, param_names) in [
        ("/audio/voices", &["model"][..]),
        ("/realtime", &["stt", "llm", "tts", "vad", "turn"][..]),
    ] {
        let params = spec["paths"][path]["get"]["parameters"].as_array().unwrap();
        for &name in param_names {
            let param = params.iter().find(|p| p["name"] == name).unwrap();
            let field = validator(&spec, &param["schema"]);
            assert!(field.is_valid(&json!(id)), "{path} {name} rejected id");
            assert!(
                !field.is_valid(&json!(short_pin)),
                "{path} {name} accepted pin"
            );
        }
    }
}
