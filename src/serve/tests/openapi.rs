//! `docs/openapi.json` describes the API this gateway serves. These tests fail when a route,
//! refusal, error code or discovery field changes without it.

use super::*;
use serde_json::Value;

const SPEC: &str = include_str!("../../../docs/openapi.json");
const RUNNER: &str = include_str!("../../../packaging/qwen/voice.py");

fn spec() -> Value {
    serde_json::from_str(SPEC).expect("docs/openapi.json is JSON")
}

/// An operation as the description keys it: the lowercase method and the path after `/v1`.
type Operation = (&'static str, &'static str);
const CAPABILITIES: Operation = ("get", "/capabilities");
const MODELS: Operation = ("get", "/models");
const VOICES: Operation = ("get", "/audio/voices");
const SPEECH: Operation = ("post", "/audio/speech");
const TRANSCRIPTIONS: Operation = ("post", "/audio/transcriptions");
const REALTIME: Operation = ("get", "/realtime");

/// The operations that can send a refusal. The gateway checks the head, method, upgrade,
/// access and shutdown on every route; uploads, the queue and the seat come later.
fn operations(refusal: &Refusal) -> &'static [Operation] {
    const ALL: &[Operation] = &[
        CAPABILITIES,
        MODELS,
        VOICES,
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
        | Refusal::TlsRequired
        | Refusal::KeyInUrl
        | Refusal::InvalidKey
        | Refusal::AmbiguousCredentials
        | Refusal::ShuttingDown => ALL,
        // Liquid hides Realtime from a robot waiting for approval.
        Refusal::NotFound | Refusal::DeviceDenied => &[REALTIME],
        Refusal::UnsupportedProfile { .. } => &[VOICES, SPEECH, TRANSCRIPTIONS, REALTIME],
        Refusal::TranscriptionOnly | Refusal::VoiceAccessDenied => &[VOICES, SPEECH, REALTIME],
        Refusal::NotSelected => &[VOICES, SPEECH, TRANSCRIPTIONS],
        Refusal::SpeechOnly => &[TRANSCRIPTIONS, REALTIME],
        Refusal::SpeechTranscriptionOnly => &[REALTIME],
        Refusal::Framing
        | Refusal::BodyTooLarge
        | Refusal::UploadTimeout
        | Refusal::QueueFull
        | Refusal::QueueTimeout => &[SPEECH, TRANSCRIPTIONS],
        Refusal::RunnerTimeout => &[TRANSCRIPTIONS],
        Refusal::VoiceUnavailable => &[SPEECH],
        Refusal::Busy | Refusal::RunnerUnavailable => &[SPEECH, TRANSCRIPTIONS, REALTIME],
    }
}

/// Every refusal the gateway can send. A new variant fails to compile in the match below,
/// next to the list it also belongs in.
fn refusals() -> Vec<Refusal> {
    let all = vec![
        Refusal::NotFound,
        Refusal::NoPrefix,
        Refusal::Method("GET"),
        Refusal::Upgrade,
        Refusal::Framing,
        Refusal::LongHead,
        Refusal::TlsRequired,
        Refusal::DeviceDenied,
        Refusal::VoiceAccessDenied,
        Refusal::KeyInUrl,
        Refusal::InvalidKey,
        Refusal::AmbiguousCredentials,
        Refusal::UnsupportedProfile { require_key: false },
        Refusal::TranscriptionOnly,
        Refusal::SpeechOnly,
        Refusal::SpeechTranscriptionOnly,
        Refusal::NotSelected,
        Refusal::Busy,
        Refusal::VoiceUnavailable,
        Refusal::QueueFull,
        Refusal::QueueTimeout,
        Refusal::BodyTooLarge,
        Refusal::UploadTimeout,
        Refusal::RunnerUnavailable,
        Refusal::RunnerTimeout,
        Refusal::ShuttingDown,
    ];
    for refusal in &all {
        match refusal {
            Refusal::NotFound
            | Refusal::NoPrefix
            | Refusal::Method(_)
            | Refusal::Upgrade
            | Refusal::Framing
            | Refusal::LongHead
            | Refusal::TlsRequired
            | Refusal::DeviceDenied
            | Refusal::VoiceAccessDenied
            | Refusal::KeyInUrl
            | Refusal::InvalidKey
            | Refusal::AmbiguousCredentials
            | Refusal::UnsupportedProfile { .. }
            | Refusal::TranscriptionOnly
            | Refusal::SpeechOnly
            | Refusal::SpeechTranscriptionOnly
            | Refusal::NotSelected
            | Refusal::Busy
            | Refusal::VoiceUnavailable
            | Refusal::QueueFull
            | Refusal::QueueTimeout
            | Refusal::BodyTooLarge
            | Refusal::UploadTimeout
            | Refusal::RunnerUnavailable
            | Refusal::RunnerTimeout
            | Refusal::ShuttingDown => {}
        }
    }
    all
}

/// The status and `error.code` a refusal sends.
fn sent(refusal: Refusal) -> (u16, String) {
    let mut reply = Vec::new();
    refusal.send(&mut reply, "", false).unwrap();
    let reply = String::from_utf8(reply).unwrap();
    let status = reply[9..12].parse().unwrap();
    let (_, body) = reply.split_once("\r\n\r\n").unwrap();
    let body: Value = serde_json::from_str(body).unwrap();
    (status, body["error"]["code"].as_str().unwrap().to_owned())
}

/// Each documented method, path, status and code. A response lists its codes twice, for
/// readers and for its schema, and the two must agree.
fn documented(spec: &Value) -> Vec<(String, String, u16, String)> {
    let mut documented = Vec::new();
    for (path, item) in spec["paths"].as_object().unwrap() {
        for (method, operation) in item.as_object().unwrap() {
            let Some(responses) = operation["responses"].as_object() else {
                continue;
            };
            for (status, response) in responses {
                let Some(listed) = response["x-boubou-codes"].as_array() else {
                    continue;
                };
                let schema = &response["content"]["application/json"]["schema"];
                let enumerated = &schema["properties"]["error"]["properties"]["code"]["enum"];
                let set = |codes: &Value| {
                    let mut codes: Vec<_> = codes.as_array().unwrap().to_vec();
                    codes.sort_by_key(|code| code.to_string());
                    codes
                };
                assert_eq!(
                    set(&listed.clone().into()),
                    set(enumerated),
                    "{method} {path} {status}"
                );
                for code in listed {
                    let code = code.as_str().unwrap().to_owned();
                    let status = status.parse().unwrap();
                    documented.push((method.clone(), path.clone(), status, code));
                }
            }
        }
    }
    documented
}

/// The operation, status and code of each error the voice runner builds with `invalid(...)`.
fn runner_errors() -> Vec<(Operation, u16, String)> {
    let mut errors = Vec::new();
    // Each part of the runner, in file order, answers these operations. The reading helpers
    // before `with_speech` serve both routes.
    let parts: [(&str, &[Operation]); 5] = [
        ("def register_transcriptions(", &[TRANSCRIPTIONS]),
        ("def register_speech(", &[SPEECH]),
        ("def read_aloud(", &[SPEECH, TRANSCRIPTIONS]),
        ("def with_speech(", &[SPEECH]),
        ("_transcription_decoder(invalid", &[TRANSCRIPTIONS]),
    ];
    let mut starts = Vec::new();
    let mut from = 0;
    for (anchor, operations) in parts {
        let start = from
            + RUNNER[from..]
                .find(anchor)
                .unwrap_or_else(|| panic!("The runner no longer has {anchor} in this order"));
        starts.push((start, operations));
        from = start + anchor.len();
    }
    for (at, _) in RUNNER.match_indices("invalid(") {
        let call = &RUNNER[at + "invalid(".len()..];
        if call.starts_with("param,") {
            continue;
        }
        let operations = starts
            .iter()
            .rev()
            .find(|(start, _)| *start <= at)
            .unwrap_or_else(|| panic!("No route owns the runner error at byte {at}"))
            .1;
        // Split the arguments at top-level commas, skipping over strings and brackets.
        let (mut arguments, mut current, mut depth, mut quote) =
            (Vec::new(), String::new(), 0, None);
        let mut chars = call.chars();
        while let Some(c) = chars.next() {
            match (quote, c) {
                (Some(_), '\\') => {
                    current.push(c);
                    current.extend(chars.next());
                    continue;
                }
                (Some(q), _) if c == q => quote = None,
                (Some(_), _) => {}
                (None, '"' | '\'') => quote = Some(c),
                (None, '(' | '[' | '{') => depth += 1,
                (None, ')') if depth == 0 => break,
                (None, ')' | ']' | '}') => depth -= 1,
                (None, ',') if depth == 0 => {
                    arguments.push(std::mem::take(&mut current));
                    continue;
                }
                _ => {}
            }
            current.push(c);
        }
        arguments.push(current);
        let code = arguments
            .get(2)
            .map_or("invalid_request", |code| code.trim().trim_matches('"'));
        let status = arguments
            .get(3)
            .map_or(400, |status| status.trim().parse().unwrap());
        for &operation in operations {
            errors.push((operation, status, code.to_owned()));
        }
    }
    assert!(
        errors.len() > 30,
        "Found only {} runner errors",
        errors.len()
    );
    errors
}

#[test]
fn the_description_lists_each_route_with_the_method_the_gateway_takes() {
    let spec = spec();
    assert_eq!(spec["openapi"], "3.1.0");
    assert_eq!(spec["servers"][0]["url"], "http://127.0.0.1:2682/v1");
    let paths = spec["paths"].as_object().unwrap();
    let mut routes = Vec::new();
    for (path, item) in paths {
        let (method, route) = Route::at(&format!("/v1{path}")).expect("a gateway route");
        let mut operations: Vec<_> = item.as_object().unwrap().keys().cloned().collect();
        operations.sort();
        let mut expected = vec![method.to_ascii_lowercase(), "options".to_owned()];
        expected.sort();
        assert_eq!(operations, expected, "{path}");
        routes.push(match route {
            Route::Capabilities => 0,
            Route::Models => 1,
            Route::Voices => 2,
            Route::Speech => 3,
            Route::Transcriptions => 4,
            Route::Realtime => 5,
        });
    }
    routes.sort();
    assert_eq!(routes, [0, 1, 2, 3, 4, 5], "Every route is described once");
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
    for (operation, status, code) in runner_errors() {
        assert!(
            documents(operation, status, &code),
            "{operation:?} does not document the runner's {status} {code}"
        );
        sendable.push((operation, status, code));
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
    // The enum names exactly what the gateway and the voice runner can send.
    sent_codes.sort();
    sent_codes.dedup();
    let mut codes: Vec<String> = codes.into_iter().map(str::to_owned).collect();
    codes.sort();
    assert_eq!(codes, sent_codes);
}

/// Keywords [`conforms`] reads. Annotations change nothing, and it does not check `pattern`.
const KEYWORDS: &[&str] = &[
    "$ref",
    "oneOf",
    "allOf",
    "const",
    "enum",
    "type",
    "required",
    "properties",
    "items",
    "additionalProperties",
    "minimum",
    "maximum",
    "minLength",
    "maxLength",
    "minItems",
    "maxItems",
    "pattern",
    "description",
    "title",
    "default",
    "examples",
    "format",
];

/// Whether `value` matches `schema`, as JSON Schema 2020-12 would for the keywords the
/// description uses. An unknown keyword fails the test rather than pass unchecked.
fn conforms(spec: &Value, schema: &Value, value: &Value, at: &str) -> Result<(), String> {
    for keyword in schema.as_object().into_iter().flat_map(|s| s.keys()) {
        assert!(
            KEYWORDS.contains(&keyword.as_str()),
            "{at}: {keyword} is not checked"
        );
    }
    for part in schema["allOf"].as_array().into_iter().flatten() {
        conforms(spec, part, value, at)?;
    }
    if let Some(target) = schema["$ref"].as_str() {
        let resolved = spec.pointer(target.trim_start_matches('#')).unwrap();
        return conforms(spec, resolved, value, at);
    }
    if let Some(alternatives) = schema["oneOf"].as_array() {
        let matches = alternatives
            .iter()
            .filter(|alternative| conforms(spec, alternative, value, at).is_ok())
            .count();
        return (matches == 1)
            .then_some(())
            .ok_or(format!("{at}: {matches} alternatives match {value}"));
    }
    if let Some(constant) = schema.get("const")
        && constant != value
    {
        return Err(format!("{at}: {value} is not {constant}"));
    }
    if let Some(allowed) = schema["enum"].as_array()
        && !allowed.contains(value)
    {
        return Err(format!("{at}: {value} is not listed"));
    }
    let types: Vec<&str> = match &schema["type"] {
        Value::String(one) => vec![one],
        Value::Array(many) => many.iter().filter_map(Value::as_str).collect(),
        _ => vec![],
    };
    let kind = match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(n) if n.is_u64() || n.is_i64() => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    };
    let typed = types.contains(&kind) || kind == "integer" && types.contains(&"number");
    if !types.is_empty() && !typed {
        return Err(format!("{at}: {kind} is not {types:?}"));
    }
    if let Value::Object(fields) = value {
        for name in schema["required"].as_array().into_iter().flatten() {
            let name = name.as_str().unwrap();
            if !fields.contains_key(name) {
                return Err(format!("{at}: {name} is missing"));
            }
        }
        for (name, field) in fields {
            match &schema["properties"][name] {
                Value::Null if schema["additionalProperties"] == false => {
                    return Err(format!("{at}: {name} is not described"));
                }
                Value::Null => {}
                property => conforms(spec, property, field, &format!("{at}.{name}"))?,
            }
        }
    }
    let within = |size: usize, low: &str, high: &str| {
        let size = size as u64;
        schema[low].as_u64().is_none_or(|limit| size >= limit)
            && schema[high].as_u64().is_none_or(|limit| size <= limit)
    };
    match value {
        Value::String(text) if !within(text.chars().count(), "minLength", "maxLength") => {
            return Err(format!("{at}: {text:?} has the wrong length"));
        }
        Value::Array(items) if !within(items.len(), "minItems", "maxItems") => {
            return Err(format!("{at}: {} items", items.len()));
        }
        Value::Number(n) => {
            let n = n.as_f64().unwrap();
            let low = schema["minimum"].as_f64().is_none_or(|limit| n >= limit);
            let high = schema["maximum"].as_f64().is_none_or(|limit| n <= limit);
            if !(low && high) {
                return Err(format!("{at}: {n} is out of range"));
            }
        }
        _ => {}
    }
    if let (Value::Array(items), Some(item)) = (value, schema.get("items")) {
        for (n, entry) in items.iter().enumerate() {
            conforms(spec, item, entry, &format!("{at}[{n}]"))?;
        }
    }
    Ok(())
}

fn body(response: &str) -> Value {
    assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
    serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap()
}

/// Clients test their decoders with these examples, so they have to be what the server sends.
#[test]
fn the_capabilities_examples_are_what_the_server_sends() {
    let spec = spec();
    let content = &spec["paths"]["/capabilities"]["get"]["responses"]["200"]["content"];
    let json = &content["application/json"];
    let api = |id: &'static str| {
        let mut api = offers("127.0.0.1:1".parse().unwrap()).unwrap();
        api.profile.id = id;
        api
    };
    let pocket = crate::modular::POCKET_SPEECH_PROFILE;
    let full = api("kokoro:82m");
    let mut lost = api("kokoro:82m");
    lost.reservation = Weak::new();
    let mut talks = api("kokoro:82m");
    talks.profile.beside = Beside {
        speech: false,
        transcription: false,
    };
    let hears = api(crate::modular::WHISPER_PROFILE);
    let whisper = TranscriptionBackend::Whisper;
    let mut sent = [
        ("idle", full.capabilities("idle")),
        ("busy", full.capabilities("busy")),
        ("unavailable", lost.capabilities("idle")),
        ("speech_only", api(pocket).speech_capabilities("idle")),
        (
            "transcription_only",
            hears.transcription_capabilities("idle", whisper),
        ),
        (
            "speech_and_transcription",
            api(pocket).combined_capabilities(&hears, "idle", whisper),
        ),
        ("realtime_only", talks.capabilities("idle")),
    ];
    let examples = json["examples"].as_object().unwrap();
    assert_eq!(examples.len(), sent.len());
    for (name, sent) in &mut sent {
        let example = &examples[*name]["value"];
        conforms(&spec, &json["schema"], example, name).unwrap_or_else(|error| panic!("{error}"));
        if sent["queue"].is_object() {
            sent["queue"]["max_wait_seconds"] = RELEASE_QUEUE_WAIT.into();
        }
        if !cfg!(target_os = "linux") && sent["components"]["llm"].is_string() {
            // The full profile has other models on a Mac.
            sent["components"] = example["components"].clone();
        }
        assert_eq!(sent, example, "{name}");
    }
}

#[test]
fn discovery_and_lists_match_their_schemas() {
    let spec = spec();
    let schema = |name: &str| spec["components"]["schemas"][name].clone();
    let check = |name: &str, value: &Value| {
        // Tests wait out a shorter queue than a release build, which the description gives.
        let mut value = value.clone();
        if value["queue"].is_object() {
            assert_eq!(value["queue"]["max_wait_seconds"], QUEUE_WAIT.as_secs());
            value["queue"]["max_wait_seconds"] = RELEASE_QUEUE_WAIT.into();
        }
        conforms(&spec, &schema(name), &value, name).unwrap_or_else(|error| panic!("{error}"));
    };
    let mut api = offers("127.0.0.1:1".parse().unwrap()).unwrap();
    check("Capabilities", &api.capabilities("idle"));
    check("Capabilities", &api.capabilities("busy"));
    api.reservation = Weak::new();
    check("Capabilities", &api.capabilities("idle"));
    api.voices = None;
    api.profile.id = "custom";
    check("Capabilities", &api.capabilities("idle"));
    let mut speech = offers("127.0.0.1:1".parse().unwrap()).unwrap();
    speech.profile.id = crate::modular::POCKET_SPEECH_PROFILE;
    speech.voices = Some(crate::modular::voices(speech.profile.id, None));
    for (state, ready) in [("idle", true), ("unavailable", false)] {
        if !ready {
            speech.reservation = Weak::new();
        }
        let capabilities = speech.speech_capabilities("idle");
        assert_eq!(capabilities["state"], state);
        assert_eq!(capabilities["speech"]["ready"], ready);
        assert!(capabilities["components"]["stt"].is_null());
        assert!(capabilities["components"]["llm"].is_null());
        assert_eq!(
            capabilities["components"]["tts"],
            crate::modular::POCKET_SPEECH_PROFILE
        );
        assert!(capabilities["transcription"].is_null());
        assert!(capabilities["realtime"].is_null());
        check("Capabilities", &capabilities);
    }
    let mut speech = offers("127.0.0.1:1".parse().unwrap()).unwrap();
    speech.profile.id = crate::modular::POCKET_SPEECH_PROFILE;
    speech.voices = Some(crate::modular::voices(speech.profile.id, None));
    let mut transcription = offers("127.0.0.1:2".parse().unwrap()).unwrap();
    transcription.profile.id = crate::modular::WHISPER_PROFILE;
    for (speech_ready, transcription_ready) in
        [(true, true), (true, false), (false, true), (false, false)]
    {
        let mut s = offers(speech.address).unwrap();
        s.profile.id = speech.profile.id;
        s.voices = speech.voices.clone();
        let mut t = offers(transcription.address).unwrap();
        t.profile.id = transcription.profile.id;
        if !speech_ready {
            s.reservation = Weak::new();
        }
        if !transcription_ready {
            t.reservation = Weak::new();
        }
        let capabilities = s.combined_capabilities(&t, "idle", TranscriptionBackend::Whisper);
        assert_eq!(
            capabilities["state"],
            if speech_ready && transcription_ready {
                "idle"
            } else {
                "unavailable"
            }
        );
        assert_eq!(capabilities["speech"]["ready"], speech_ready);
        assert_eq!(capabilities["transcription"]["ready"], transcription_ready);
        assert_eq!(capabilities["components"]["stt"], "whisper-large-v3-turbo");
        assert_eq!(
            capabilities["components"]["tts"],
            crate::modular::POCKET_SPEECH_PROFILE
        );
        assert!(capabilities["components"]["llm"].is_null());
        assert!(capabilities["realtime"].is_null());
        check("Capabilities", &capabilities);
        let capabilities = s.combined_capabilities(&t, "idle", TranscriptionBackend::Parakeet);
        assert_eq!(capabilities["components"]["stt"], "parakeet-tdt-0.6b-v3");
        assert_eq!(capabilities["speech"]["ready"], speech_ready);
        assert_eq!(capabilities["transcription"]["ready"], transcription_ready);
        assert!(capabilities["components"]["llm"].is_null());
        assert!(capabilities["realtime"].is_null());
        check("Capabilities", &capabilities);
    }
    // Liquid's snapshot and both model lists come from the door itself.
    let (_door, link) = local();
    let key = key(&link);
    let ask = |path: &str| {
        let text = format!("GET {path} HTTP/1.1\r\nAuthorization: Bearer {key}\r\n\r\n");
        body(&request(&link, &text))
    };
    check("Capabilities", &ask("/v1/capabilities"));
    check("ModelList", &ask("/v1/models"));
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let cache = cache();
    let (_door, links) = loopback(&cache, offers(server.local_addr().unwrap()), false);
    fs::remove_dir_all(cache).unwrap();
    let key = super::key(&links.here);
    let ask = |path: &str| {
        let text = format!("GET {path} HTTP/1.1\r\nAuthorization: Bearer {key}\r\n\r\n");
        body(&request(&links.here, &text))
    };
    check("ModelList", &ask("/v1/models"));
    let runner = TcpListener::bind("127.0.0.1:0").unwrap();
    let reservation = Arc::new(socket2::Socket::from(runner.try_clone().unwrap()));
    let mut transcription = offers(runner.local_addr().unwrap()).unwrap();
    transcription.reservation = Arc::downgrade(&reservation);
    transcription.voices = None;
    transcription.profile.id = crate::modular::WHISPER_PROFILE;
    let cache = super::cache();
    let (door, links) = Door::bind(
        0,
        &cache,
        None,
        Service::Transcription(transcription, TranscriptionBackend::Whisper),
        None,
        true,
        true,
    )
    .unwrap();
    let key = super::key(&links.here);
    let response = request(
        &links.here,
        &format!("GET /v1/capabilities HTTP/1.1\r\nAuthorization: Bearer {key}\r\n\r\n"),
    );
    let capabilities = body(&response);
    assert_eq!(capabilities["components"]["stt"], "whisper-large-v3-turbo");
    assert!(capabilities["components"]["llm"].is_null());
    assert!(capabilities["components"]["tts"].is_null());
    check("Capabilities", &capabilities);
    for (path, method, headers) in [
        ("/audio/voices", "get", ""),
        ("/audio/speech", "post", "Content-Length: 0\r\n"),
        ("/realtime", "get", UPGRADE),
    ] {
        let response = request(
            &links.here,
            &format!(
                "{} /v1{path} HTTP/1.1\r\n{headers}Authorization: Bearer {key}\r\n\r\n",
                method.to_ascii_uppercase()
            ),
        );
        assert!(response.starts_with("HTTP/1.1 400 "), "{response}");
        let error: Value =
            serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(error["error"]["code"], "unsupported_profile");
        let documented = &spec["paths"][path][method]["responses"]["400"];
        assert!(
            documented["x-boubou-codes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|code| code == "unsupported_profile")
        );
        conforms(
            &spec,
            &documented["content"]["application/json"]["schema"],
            &error,
            path,
        )
        .unwrap_or_else(|error| panic!("{error}"));
    }
    drop(door);
    fs::remove_dir_all(cache).unwrap();

    let runner = TcpListener::bind("127.0.0.1:0").unwrap();
    let reservation = Arc::new(socket2::Socket::from(runner.try_clone().unwrap()));
    let mut transcription = offers(runner.local_addr().unwrap()).unwrap();
    transcription.reservation = Arc::downgrade(&reservation);
    transcription.voices = None;
    transcription.profile.id = crate::modular::POCKET_SPEECH_PROFILE;
    let cache = super::cache();
    let (door, links) = Door::bind(
        0,
        &cache,
        None,
        Service::Transcription(transcription, TranscriptionBackend::Parakeet),
        None,
        true,
        true,
    )
    .unwrap();
    let key = super::key(&links.here);
    let response = request(
        &links.here,
        &format!("GET /v1/capabilities HTTP/1.1\r\nAuthorization: Bearer {key}\r\n\r\n"),
    );
    let capabilities = body(&response);
    assert_eq!(
        capabilities["profile_id"],
        crate::modular::POCKET_SPEECH_PROFILE
    );
    assert_eq!(capabilities["components"]["stt"], "parakeet-tdt-0.6b-v3");
    assert!(capabilities["components"]["llm"].is_null());
    assert!(capabilities["components"]["tts"].is_null());
    assert!(capabilities["speech"].is_null());
    assert!(capabilities["realtime"].is_null());
    assert_eq!(capabilities["transcription"]["ready"], true);
    check("Capabilities", &capabilities);
    drop(door);
    fs::remove_dir_all(cache).unwrap();
    // The door lists the catalog it is given. The catalogs serve gives it come from here.
    let ryan = ("Ryan".to_owned(), "de");
    for (id, voice) in [
        ("kokoro:82m", None),
        ("qwen3-tts:0.6b-customvoice", None),
        ("qwen3-tts:0.6b-customvoice", Some(&ryan)),
        ("kitten-tts:mini-0.8", None),
    ] {
        let listed = serde_json::from_str(&crate::modular::voices(id, voice)).unwrap();
        check("VoiceList", &listed);
    }
    // The response schemas are closed, so a field the gateway never sent is caught.
    let mut extra = api.capabilities("idle");
    extra["surprise"] = true.into();
    assert!(conforms(&spec, &schema("Capabilities"), &extra, "").is_err());
}
