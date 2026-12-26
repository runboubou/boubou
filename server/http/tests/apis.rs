use super::*;

/// Each list with Realtime loads the full service and differs only in the routes it answers.
#[test]
fn apis_with_realtime_answer_only_the_routes_they_name() {
    for (speech, transcription) in [(false, false), (true, false), (false, true), (true, true)] {
        let case = format!("speech {speech}, transcription {transcription}");
        let mut api = offers(model_server()).unwrap();
        api.profile.beside = Beside {
            speech,
            transcription,
        };
        let cache = cache();
        let service = Service::Modular(api);
        let _door = Door::bind(0, &cache, None, service, None, true, true, Ink::default()).unwrap();
        let links = &_door.links;
        fs::remove_dir_all(cache).unwrap();
        assert_eq!(links.guide.reads_aloud, speech, "{case}");
        let link = &links.here;
        let host = address(link);
        let bearer = format!("Authorization: Bearer {}\r\n", key(link));
        let ask = |line: &str, headers: &str| {
            request(
                link,
                &format!("{line} HTTP/1.1\r\nHost: {host}\r\n{headers}\r\n"),
            )
        };
        let json = |line: &str| {
            let response = ask(line, &bearer);
            assert!(response.starts_with("HTTP/1.1 200 "), "{case}: {response}");
            let body = response.split_once("\r\n\r\n").unwrap().1;
            serde_json::from_str::<serde_json::Value>(body).unwrap()
        };

        let capabilities = json("GET /v1/capabilities");
        assert_eq!(capabilities["speech"].is_object(), speech, "{case}");
        assert_eq!(
            capabilities["transcription"].is_object(),
            transcription,
            "{case}"
        );
        assert_eq!(
            capabilities["queue"].is_object(),
            speech || transcription,
            "{case}"
        );
        assert_eq!(capabilities["realtime"]["ready"], true, "{case}");
        for component in ["stt", "llm", "tts"] {
            assert!(capabilities["components"][component].is_string(), "{case}");
        }
        assert_eq!(json("GET /v1/models")["data"][0]["id"], MODEL, "{case}");

        // A POST without a valid length gets no further than the gateway's own check.
        let invalid = "Content-Length: invalid\r\n";
        for (line, headers, offered) in [
            ("GET /v1/audio/voices", "", speech),
            ("POST /v1/audio/speech", invalid, speech),
            ("POST /v1/audio/transcriptions", invalid, transcription),
        ] {
            // Without the key, nobody learns which operations are off.
            api_refusal(&ask(line, headers), 401, "invalid_api_key");
            let response = ask(line, &format!("{bearer}{headers}"));
            match (offered, headers) {
                (false, _) => api_refusal(&response, 400, "unsupported_profile"),
                (true, "") => assert!(response.starts_with("HTTP/1.1 200 "), "{case}: {response}"),
                (true, _) => api_refusal(&response, 400, "invalid_request"),
            }
        }

        let mut visit = realtime(link, "", Some(key(link)), None).unwrap();
        assert_eq!(
            visit.read().unwrap().to_text().unwrap(),
            "created",
            "{case}"
        );
        visit.send("still talking".into()).unwrap();
        assert_eq!(visit.read().unwrap().to_text().unwrap(), "still talking");
    }
}
