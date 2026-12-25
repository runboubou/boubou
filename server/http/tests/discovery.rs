use super::*;

#[test]
fn discovery_separates_tool_support_from_the_optional_component() {
    let mut api = offers("127.0.0.1:1".parse().unwrap()).unwrap();
    api.profile.decision_model = true;
    let public = api.capabilities("busy");
    assert_eq!(public["state"], "busy");
    assert_eq!(public["realtime"]["decision_model"], true);
    assert_eq!(public["speech"]["default_voice"], "default");
    assert_eq!(public["speech"]["max_input_chars"], 4096);
    assert_eq!(public["speech"]["max_body_bytes"], 65536);
    assert_eq!(public["transcription"]["max_file_bytes"], 26214400);
    assert_eq!(public["transcription"]["max_body_bytes"], 27262976);
    assert_eq!(public["transcription"]["max_seconds"], 600);
    let queue = serde_json::json!({"max_waiters": 8, "max_wait_seconds": QUEUE_WAIT.as_secs()});
    assert_eq!(public["queue"], queue);
    assert_eq!(public["realtime"]["max_message_bytes"], 65536);
    api.voices = Some(r#"{"voices":[{"id":"aiden"}]}"#.into());
    api.profile.id = "kitten-tts:mini-0.8";
    let single = api.capabilities("idle");
    assert_eq!(single["profile_id"], api.profile.id);
    assert_eq!(single["components"]["tts"], api.profile.id);
    assert_eq!(single["speech"]["voice_selection"], false);
    let turns = |value: &serde_json::Value| {
        ["turn_detection", "max_turn_seconds", "min_input_ms"]
            .map(|name| value["realtime"].get(name).cloned())
    };
    let manual = serde_json::json!(["server_vad", "manual"]);
    assert_eq!(
        turns(&single),
        [Some(manual), Some(60.into()), Some(32.into())]
    );
    api.profile.id = "custom";
    let custom = api.capabilities("idle");
    assert_eq!(
        turns(&custom),
        [Some(serde_json::json!(["server_vad"])), None, None]
    );
    api.voices = None;
    let private = api.capabilities("idle");
    assert_eq!(private["profile_id"], "custom");
    assert!(private["realtime"].is_null());
    assert!(private["speech"].is_null());
    assert_eq!(private["transcription"]["ready"], true);
    assert_eq!(private["transcription"]["max_seconds"], 600);
    // Transcription stays permitted, and so does its queue.
    assert_eq!(private["queue"], queue);
    api.reservation = Weak::new();
    let unavailable = api.capabilities("idle");
    assert_eq!(unavailable["state"], "unavailable");
    assert!(unavailable["speech"].is_null());
    assert!(unavailable["realtime"].is_null());
    assert_eq!(unavailable["transcription"]["ready"], false);
}

#[test]
fn discovery_offers_a_language_hint_only_with_the_large_whisper() {
    let api = |id: &'static str| {
        let mut api = offers("127.0.0.1:1".parse().unwrap()).unwrap();
        api.profile.id = id;
        api
    };
    let whisper = crate::host::WHISPER_PROFILE;
    let pocket = crate::host::POCKET_SPEECH_PROFILE;
    let (heard, parakeet) = (
        TranscriptionBackend::Whisper,
        TranscriptionBackend::Parakeet,
    );
    let tiny = crate::profiles::presets()
        .iter()
        .find(|preset| preset.stt == "whisper-tiny")
        .unwrap()
        .id;
    let full = |id| api(id).capabilities("idle");
    for (name, capabilities, hint) in [
        // Linux runs Parakeet in every full service.
        ("full", full(whisper), !cfg!(target_os = "linux")),
        ("Parakeet", full("kokoro:82m"), false),
        ("whisper-tiny", full(tiny), false),
        ("pipeline options", full("custom"), false),
        (
            "transcription",
            api(whisper).transcription_capabilities("idle", heard),
            true,
        ),
        (
            "both",
            api(pocket).combined_capabilities(&api(whisper), "idle", heard),
            true,
        ),
        (
            "Linux transcription",
            api(pocket).transcription_capabilities("idle", parakeet),
            false,
        ),
        (
            "Linux both",
            api(pocket).combined_capabilities(&api(pocket), "idle", parakeet),
            false,
        ),
    ] {
        let offer = &capabilities["transcription"];
        assert_eq!(offer["language_hint"], hint, "{name}");
        let codes = crate::host::LANGUAGES.map(|(code, _)| code);
        let listed = hint.then(|| codes.as_slice().into());
        assert_eq!(offer.get("language_codes"), listed.as_ref(), "{name}");
    }
    // An operation that is not offered stays null.
    let mut api = api(whisper);
    api.profile.beside.transcription = false;
    assert!(api.capabilities("idle")["transcription"].is_null());
}

#[test]
fn discovery_publishes_the_limits_the_runner_enforces() {
    let runner = include_str!("../../../engines/voice.py");
    let value = |name: &str| {
        let line = runner
            .lines()
            .find(|line| line.trim_start().starts_with(&format!("{name} = ")))
            .unwrap_or_else(|| panic!("voice.py sets {name}"));
        line.split('=').nth(1).unwrap().trim().to_string()
    };
    assert_eq!(value("MAX_INPUT_CHARS"), MAX_INPUT_CHARS.to_string());
    assert_eq!(value("MAX_FILE_BYTES"), "25 * 1024 * 1024");
    assert_eq!(MAX_FILE_BYTES, 25 * 1024 * 1024);
    assert_eq!(value("MAX_SECONDS"), MAX_SECONDS.to_string());
}

#[test]
fn discovery_checks_browser_and_proxy_credentials_before_revealing_the_profile() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let cache = cache();
    let door = loopback(&cache, offers(server.local_addr().unwrap()), false);
    fs::remove_dir_all(cache).unwrap();
    let link = &door.links.here;
    let get = |fields: &str| {
        let host = address(link);
        let head = format!("GET /v1/capabilities HTTP/1.1\r\nHost: {host}\r\n{fields}\r\n");
        request(link, &head)
    };
    for auth in ["", "Authorization: Bearer unused\r\n"] {
        api_error(
            &get(&format!("Origin: null\r\n{auth}")),
            401,
            "invalid_api_key",
        );
        for marker in ["Sec-Fetch-Mode: cors", "X-Forwarded-For: 127.0.0.1"] {
            api_refusal(&get(&format!("{marker}\r\n{auth}")), 401, "invalid_api_key");
        }
        let reply = get(auth);
        assert!(reply.starts_with("HTTP/1.1 200 "));
        assert!(reply.contains(r#""tools":true"#) && reply.contains(r#""decision_model":false"#));
        assert!(!reply.contains(RUNNER_KEY));
    }
    assert!(door.asks.is_empty());
    server.set_nonblocking(true).unwrap();
    assert_eq!(server.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
}
