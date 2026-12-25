use super::*;
use crate::library;

/// A library with the private voice `granny`, and what a start with `--share-voice granny` shares.
pub(super) fn granny() -> (std::path::PathBuf, Share) {
    let folder = cache().join("voices");
    library::keep(&folder, "granny", "en");
    let voice = library::read(Some(folder.clone()), "granny").unwrap();
    (folder, Share::new(&voice).unwrap())
}

#[test]
fn a_shared_voice_gets_a_random_id_and_says_nothing_else_about_itself() {
    let (folder, first) = granny();
    let voice = library::read(Some(folder.clone()), "granny").unwrap();
    let second = Share::new(&voice).unwrap();
    let list: serde_json::Value = serde_json::from_str(&first.listed(VOICES)).unwrap();
    let id = list["voices"][1]["id"].as_str().unwrap();
    let digits = id.strip_prefix("shared-").unwrap();
    assert!(digits.len() == 8 && digits.bytes().all(|digit| digit.is_ascii_hexdigit()));
    assert_ne!(first.listed(VOICES), second.listed(VOICES));
    assert_eq!(
        list,
        serde_json::json!({"voices": [{"id": "default"}, {
            "id": id, "name": "Shared voice", "languages": [{"code": "en", "title": "English"}],
        }]})
    );
    assert_eq!(
        first.ready().join("\n"),
        format!(
            "Sharing a private voice as {id} (English, read by Qwen3-TTS).\n\
             Anyone with the key can have it read any text. Stopping boubou serve ends this."
        )
    );
    fs::remove_dir_all(folder.parent().unwrap()).unwrap();
}

#[test]
fn only_a_request_with_the_key_reaches_the_shared_voice() {
    let runner = TcpListener::bind("127.0.0.1:0").unwrap();
    let address_of_runner = runner.local_addr().unwrap();
    let (received, arrived) = mpsc::channel();
    thread::spawn(move || {
        for mut stream in runner.incoming().flatten() {
            received.send(fixed_post(&stream)).unwrap();
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nRIFF");
        }
    });
    let (folder, share) = granny();
    let share = Arc::new(share);
    for require_key in [false, true] {
        let mut api = offers(address_of_runner).unwrap();
        api.share = Some(share.clone());
        let cache = cache();
        let (_door, links) = loopback(&cache, Some(api), require_key);
        fs::remove_dir_all(cache).unwrap();
        let link = &links.here;
        let with_key = format!("Authorization: Bearer {}\r\n", key(link));
        for (credential, has_key) in [
            (with_key.as_str(), true),
            ("", false),
            ("Authorization: Bearer unused\r\n", false),
        ] {
            let case = format!("require_key {require_key}, {credential:?}");
            let ask = |line: &str, rest: &str| {
                let host = address(link);
                let reply = request(
                    link,
                    &format!("{line} HTTP/1.1\r\nHost: {host}\r\n{credential}{rest}"),
                );
                assert!(!reply.contains("granny"), "{case}: {reply}");
                reply
            };
            let list = ask("GET /v1/audio/voices", "\r\n");
            // A client cannot claim the key itself.
            let body = "Boubou-Shared-Voice: live\r\nContent-Length: 2\r\n\r\n{}";
            let posts = ["/v1/audio/speech", "/v1/audio/transcriptions"]
                .map(|path| (path, ask(&format!("POST {path}"), body)));
            if require_key && !has_key {
                api_refusal(&list, 401, "invalid_api_key");
                for (_, reply) in posts {
                    api_refusal(&reply, 401, "invalid_api_key");
                }
                continue;
            }
            let expected = if has_key {
                share.listed(VOICES)
            } else {
                VOICES.to_owned()
            };
            assert!(list.ends_with(&expected), "{case}: {list}");
            for (path, reply) in posts {
                assert!(reply.ends_with("RIFF"), "{case}: {reply}");
                let sent = arrived.recv_timeout(Duration::from_secs(5)).unwrap();
                let sent = String::from_utf8(sent).unwrap().to_lowercase();
                assert!(sent.starts_with(&format!("post {path} ")), "{sent}");
                let shares = usize::from(has_key && path == "/v1/audio/speech");
                assert_eq!(
                    sent.matches("boubou-shared-voice: live\r\n").count(),
                    shares,
                    "{case}: {sent}"
                );
            }
        }
    }
    assert!(arrived.try_recv().is_err());
    fs::remove_dir_all(folder.parent().unwrap()).unwrap();
}
