use super::*;

#[test]
fn file_filters_limit_discovery_and_requests_without_loading_a_model() {
    use boubou_runtime::Runtime;
    for (speech, transcription) in [(true, false), (false, true), (true, true)] {
        let cache = cache();
        let options = Options {
            files: Some(FileApis {
                speech,
                transcription,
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
        assert!(details["realtime"].is_null() && details["detection"].is_null());
        assert_eq!(details["voice_registration"], false);
        assert!(ask("GET /").starts_with("HTTP/1.1 404 "));
        assert!(ask("POST /v1/audio/detections").starts_with("HTTP/1.1 404 "));
        assert!(ask("POST /v1/audio/voices").starts_with("HTTP/1.1 405 "));
        if speech {
            let voices = get("/v1/audio/voices?model=pocket-tts:english_2026-10");
            let first = &voices["voices"][0];
            assert_eq!(first["id"], "alba");
            assert_eq!(first["installed"], false);
            assert_eq!(first["languages"][0]["code"], "en");
        } else {
            api_refusal(&ask("GET /v1/audio/voices"), 400, "invalid_request");
        }
        for (line, offered) in [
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
            assert_eq!(reply.contains("--apis"), !offered);
        }
        assert!(!cache.join("qwen").exists());
        drop(door);
        fs::remove_dir_all(cache).unwrap();
    }
}
