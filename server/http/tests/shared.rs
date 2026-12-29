use super::*;
use boubou_runtime::models::catalog::Model;
use serde_json::Value;

#[test]
fn the_gateway_answers_the_shared_requests() {
    let requests: Vec<Value> = serde_json::from_str(include_str!("../vectors.json")).unwrap();
    for apis in ["speech", "transcription", "speech,transcription"] {
        let cache = cache();
        let files = Apis {
            speech: apis.contains("speech"),
            transcription: apis.contains("transcription"),
            ..Apis::default()
        };
        let options = Options {
            apis: Some(files),
            require_key: true,
            ..Options::loopback(0)
        };
        let door = Door::open(&options, &cache, local_service(&cache)).unwrap();
        let links = &door.links;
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
            if status == 200 {
                let models = body["data"].as_array().unwrap();
                let mut seen = std::collections::HashSet::new();
                let offered = Model::supported()
                    .filter(|m| match m {
                        Model::Speech(_) | Model::Reference(_) => files.speech,
                        Model::Recognition(_) => files.transcription,
                        _ => false,
                    })
                    .filter(|m| seen.insert(m.id().to_owned()))
                    .map(|m| m.id().to_owned());
                assert!(
                    models
                        .iter()
                        .map(|model| model["id"].as_str().unwrap())
                        .eq(offered),
                    "{case}"
                );
            } else {
                assert_eq!(body["error"]["code"], sent["error"]["code"], "{case}");
                assert_eq!(body["error"]["type"], sent["error"]["type"], "{case}");
                assert!(body["error"]["param"].is_null(), "{case}");
            }
        }
    }
}
