use super::*;
use boubou_runtime::{Runtime, models::catalog::Model};
use serde_json::Value;

/// The Windows voice API answers the same list in `engines/windows/test_speech_api.py`.
#[test]
fn the_gateway_answers_the_shared_requests() {
    let requests: Vec<Value> = serde_json::from_str(include_str!("../vectors.json")).unwrap();
    for apis in ["speech", "transcription", "speech,transcription"] {
        let cache = cache();
        let files = Beside {
            speech: apis.contains("speech"),
            transcription: apis.contains("transcription"),
        };
        let service = Service::Local(Arc::new(Runtime::new(&cache, true)), Some(files));
        // Only Apple silicon transcribes without a fixed runner.
        let local = files.speech || cfg!(all(target_os = "macos", target_arch = "aarch64"));
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        let service = if local {
            service
        } else {
            let api = offers("127.0.0.1:1".parse().unwrap()).unwrap();
            Service::Transcription(api)
        };
        let _door = Door::bind(0, &cache, None, service, None, true, true, Ink::default()).unwrap();
        let links = &_door.links;
        fs::remove_dir_all(cache).unwrap();
        let fill = |value: &Value| value.as_str().unwrap().replace("{key}", key(&links.here));
        for sent in &requests {
            if !sent["apis"].as_array().unwrap().iter().any(|a| a == apis) {
                continue;
            }
            let case = format!("{} with --apis {apis}", sent["name"]);
            let mut text = format!(
                "{} {} HTTP/1.1\r\nHost: {}\r\n",
                fill(&sent["method"]),
                fill(&sent["path"]),
                address(&links.here)
            );
            for header in sent["headers"].as_array().unwrap() {
                text += &format!("{}: {}\r\n", fill(&header[0]), fill(&header[1]));
            }
            let response = request(&links.here, &(text + "\r\n"));
            let (head, body) = response.split_once("\r\n\r\n").unwrap();
            let status = head.split(' ').nth(1).unwrap().parse::<u16>().unwrap();
            assert_eq!(status, sent["status"], "{case}: {response}");
            for name in ["Allow", "Retry-After", "WWW-Authenticate"] {
                let found = head.lines().find_map(|line| {
                    let (header, value) = line.split_once(": ")?;
                    header.eq_ignore_ascii_case(name).then_some(value)
                });
                assert_eq!(
                    found,
                    sent["reply_headers"][name].as_str(),
                    "{case}: {name}"
                );
            }
            let body: Value = serde_json::from_str(body).unwrap();
            if let Some(expected) = sent.get("body") {
                if !local {
                    assert_eq!(&body, expected, "{case}");
                } else {
                    // The local service lists the individual models, without a profile alias.
                    let models = body["data"].as_array().unwrap();
                    let mut ids = Vec::new();
                    if files.speech {
                        ids.push(boubou_runtime::models::POCKET_SPEECH_PROFILE);
                    }
                    if files.transcription {
                        let recognizers =
                            Model::supported().filter(|model| model.operation() == "transcription");
                        ids.extend(recognizers.map(Model::id));
                    }
                    assert_eq!(models.len(), ids.len());
                    for (model, id) in models.iter().zip(ids) {
                        assert_eq!(model["id"], id);
                        assert!(model.get("realtime_voices").is_none());
                    }
                }
            } else {
                assert_eq!(body["error"]["code"], sent["error"]["code"], "{case}");
                assert_eq!(body["error"]["type"], sent["error"]["type"], "{case}");
                assert!(body["error"]["param"].is_null(), "{case}");
            }
        }
    }
}
