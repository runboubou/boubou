use super::*;

#[test]
fn filters_limit_discovery_and_requests_without_loading_a_model() {
    use boubou_runtime::Runtime;
    for (speech, transcription, detection, realtime, generation) in [
        (true, false, false, false, false),
        (false, true, false, false, false),
        (true, true, false, false, false),
        (false, false, true, false, false),
        (false, false, false, true, false),
        (false, true, false, true, false),
        (false, false, false, false, true),
        (true, true, true, true, true),
    ] {
        let cache = cache();
        let options = Options {
            apis: Some(Apis {
                speech,
                transcription,
                detection,
                realtime,
                generation,
            }),
            ..Options::loopback(0)
        };
        let runtime = Arc::new(Runtime::new(&cache, true));
        let door = Door::open(&options, &cache, runtime).unwrap();
        let link = &door.links.here;
        let ask = |line: &str| {
            request(
                link,
                &format!(
                    "{line} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\n\r\n",
                    address(link),
                    key(link)
                ),
            )
        };
        let get = |path: &str| {
            let reply = ask(&format!("GET {path}"));
            assert!(reply.starts_with("HTTP/1.1 200 "), "{reply}");
            serde_json::from_str::<serde_json::Value>(reply.split_once("\r\n\r\n").unwrap().1)
                .unwrap()
        };
        let details = get("/v1/capabilities");
        assert_eq!(details["speech"].is_object(), speech);
        assert_eq!(details["transcription"].is_object(), transcription);
        assert_eq!(details["detection"].is_object(), detection);
        assert_eq!(details["realtime"].is_object(), realtime);
        assert_eq!(
            details["generation"]["path"].as_str(),
            generation.then_some("/api/generate")
        );
        if realtime {
            assert_eq!(details["realtime"]["max_message_bytes"], 2 << 20);
            assert_eq!(details["realtime"]["max_queued_bytes"], 4 << 20);
            assert_eq!(
                details["realtime"]["selection"],
                serde_json::json!(["stt", "llm", "tts", "vad", "turn"])
            );
        }
        let models = get("/v1/models");
        let listed = |id: &str| {
            models["data"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["id"] == id)
        };
        assert_eq!(listed("pocket-tts:english_2026-10"), speech || realtime);
        assert_eq!(listed("whisper-base"), transcription || realtime);
        assert_eq!(listed("silero-vad:5"), detection || realtime);
        assert_eq!(listed("Qwen3.5-4B-Q4_K_M"), generation || realtime);
        for model in boubou_runtime::models::catalog::Model::supported() {
            let boubou_runtime::models::catalog::Model::Reference(binding) = model else {
                continue;
            };
            let entry = models["data"]
                .as_array()
                .unwrap()
                .iter()
                .find(|m| m["id"] == model.id());
            assert_eq!(entry.is_some(), speech);
            if let Some(entry) = entry {
                let backends = entry["operations"]["speech"]["backends"]
                    .as_array()
                    .unwrap();
                let backend = backends
                    .iter()
                    .find(|b| b["id"] == binding.backend)
                    .unwrap();
                let codes: Vec<_> = binding.languages().collect();
                assert!(!codes.is_empty());
                assert_eq!(
                    backend["reference_language_codes"],
                    serde_json::json!(codes)
                );
                for name in ["voices", "default_voice", "voice_registration"] {
                    assert!(backend.get(name).is_none());
                }
            }
        }
        assert_eq!(details["api_version"], 3);
        assert!(details.get("voice_registration").is_none());
        assert!(ask("GET /").starts_with("HTTP/1.1 404 "));
        let detect = ask("POST /v1/audio/detections");
        assert!(detect.starts_with(if detection {
            "HTTP/1.1 400 "
        } else {
            "HTTP/1.1 404 "
        }));
        let unprefixed = ask("POST /audio/detections");
        assert_eq!(unprefixed.contains("Start API paths with /v1"), detection);
        let upgrade = UPGRADE.replace("localhost", address(link));
        let reply = request(
            link,
            &format!(
                "GET /v1/realtime HTTP/1.1\r\n{upgrade}Authorization: Bearer {}\r\n\r\n",
                key(link)
            ),
        );
        assert!(reply.starts_with("HTTP/1.1 400 "));
        assert_eq!(reply.contains("--apis"), !realtime);
        assert_eq!(reply.contains("selection"), realtime);
        assert!(ask("POST /v1/audio/voices").starts_with("HTTP/1.1 405 "));
        api_refusal(&ask("DELETE /v1/audio/voices/old"), 404, "not_found");
        if speech || realtime {
            let voices = get("/v1/audio/voices?model=pocket-tts:english_2026-10");
            let first = &voices["voices"][0];
            assert_eq!(first["id"], "alba");
            assert_eq!(first["installed"], false);
            assert_eq!(first["languages"][0]["code"], "en");
        } else {
            api_refusal(&ask("GET /v1/audio/voices"), 400, "invalid_request");
        }
        for (line, offered) in [
            ("POST /api/generate", generation),
            ("POST /v1/audio/speech", speech),
            ("POST /v1/audio/transcriptions", transcription),
        ] {
            let reply = request(
                link,
                &format!(
                    "{line} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nContent-Length: invalid\r\n\r\n",
                    address(link),
                    key(link)
                ),
            );
            api_refusal(&reply, 400, "invalid_request");
            assert!(reply.contains("\r\nx-should-retry: false\r\n"));
            assert_eq!(reply.contains("--apis"), !offered);
        }
        assert!(!cache.join("models").exists());
        drop(door);
        fs::remove_dir_all(cache).unwrap();
    }
}
