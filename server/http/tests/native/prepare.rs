use super::*;
use boubou_runtime::activity::{Command, Control, Source};
use std::io::{BufRead, BufReader};

fn desktop(cache: &Path) -> Door {
    let runtime = Arc::new(Runtime::desktop(cache));
    Door::open(&Options::loopback(0), cache, runtime).unwrap()
}

fn head(link: &str, fields: &str) -> String {
    format!(
        "POST {PREPARE}?app_name=Reader HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\n{fields}\r\n",
        address(link),
        key(link)
    )
}

fn message(link: &str, body: &str, headers: &str) -> String {
    let fields = format!(
        "{headers}Content-Type: application/json\r\nContent-Length: {}\r\n",
        body.len()
    );
    head(link, &fields) + body
}

fn capabilities(link: &str) -> Value {
    let (host, key) = (address(link), key(link));
    let text = format!(
        "GET /v1/capabilities HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {key}\r\n\r\n"
    );
    body(&request(link, &text))
}

fn records(reply: impl BufRead) -> impl Iterator<Item = Value> {
    reply
        .lines()
        .map(|line| line.unwrap())
        .filter(|line| line.starts_with('{'))
        .map(|line| serde_json::from_str(&line).unwrap())
}

fn eventually(ready: impl Fn() -> bool) {
    let until = Instant::now() + Duration::from_secs(5);
    while !ready() {
        assert!(Instant::now() < until, "Never happened");
        thread::sleep(Duration::from_millis(5));
    }
}

fn stream(link: &str, body: Value, headers: &str) -> BufReader<TcpStream> {
    let mut client = TcpStream::connect(address(link)).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    client
        .write_all(message(link, &body.to_string(), headers).as_bytes())
        .unwrap();
    let mut reply = BufReader::new(client);
    let mut status = String::new();
    reply.read_line(&mut status).unwrap();
    assert!(status.starts_with("HTTP/1.1 200 "));
    reply
}

/// A plain stream reports both a resource wait and pending approval as waiting.
fn waiting(link: &str) -> BufReader<TcpStream> {
    let mut reply = stream(
        link,
        json!({"operation": "transcription", "model": RECOGNIZER}),
        "",
    );
    assert_eq!(
        records(&mut reply).find(|record| record["state"] != "verifying"),
        Some(json!({"state": "waiting"}))
    );
    reply
}

#[test]
fn only_the_desktop_offers_preparation() {
    let cache = cache();
    let runtime = Arc::new(Runtime::new(&cache, false));
    let door = Door::open(&Options::loopback(0), &cache, runtime).unwrap();
    let link = &door.links.here;
    assert!(capabilities(link).get("prepare").is_none());
    let fields = "Content-Type: application/json\r\nContent-Length: 2\r\nExpect: 100-continue\r\n";
    // The refusal comes first, without an invitation to send the body.
    api_refusal(&request(link, &head(link, fields)), 404, "not_found");
    drop(door);

    let options = Options {
        apis: Some(Apis {
            transcription: true,
            ..Apis::default()
        }),
        ..Options::loopback(0)
    };
    let door = Door::open(&options, &cache, Arc::new(Runtime::desktop(&cache))).unwrap();
    let link = &door.links.here;
    let offered = capabilities(link);
    assert_eq!(offered["prepare"], PREPARE);
    assert!(offered["speech"].is_null());
    let speech = json!({"operation": "speech", "model": POCKET});
    api_refusal(
        &request(link, &message(link, &speech.to_string(), "")),
        400,
        "invalid_request",
    );
    let anonymous = head(link, fields).replace(key(link), "wrong");
    api_refusal(&request(link, &anonymous), 401, "invalid_api_key");
    drop(door);
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn preparation_refuses_content_and_choices_inference_would_refuse() {
    let cache = cache();
    let door = desktop(&cache);
    let link = &door.links.here;
    let invalid = "invalid_request";
    for (body, param, code) in [
        (json!([]), "body", invalid),
        (json!({"model": RECOGNIZER}), "operation", invalid),
        (json!({"operation": "generation"}), "operation", invalid),
        (json!({"operation": "transcription"}), "model", invalid),
        (
            json!({"operation": "transcription", "model": 1}),
            "model",
            invalid,
        ),
        (
            json!({"operation": "transcription", "model": POCKET}),
            "model",
            "unsupported_model",
        ),
        (
            json!({"operation": "transcription", "model": RECOGNIZER, "backend": "xn"}),
            "backend",
            "unsupported_backend",
        ),
        (
            json!({"operation": "transcription", "model": RECOGNIZER, "file": "a.wav"}),
            "file",
            invalid,
        ),
        (
            json!({"operation": "detection", "model": DETECTOR, "voice": "alba"}),
            "voice",
            invalid,
        ),
        (
            json!({"operation": "speech", "model": POCKET, "input": "Hello."}),
            "input",
            invalid,
        ),
        (
            json!({"operation": "speech", "model": POCKET, "voice": "af_heart"}),
            "voice",
            invalid,
        ),
        (
            json!({"operation": "speech", "model": "omnivoice:clone", "voice": "alba"}),
            "voice",
            invalid,
        ),
        (json!({"operation": "realtime"}), "selection", invalid),
        (
            json!({"operation": "realtime", "tts": POCKET, "input": "Hello."}),
            "selection",
            invalid,
        ),
        (
            json!({"operation": "realtime", "llm": RECOGNIZER}),
            "llm",
            "unsupported_model",
        ),
    ] {
        let reply = request(link, &message(link, &body.to_string(), ""));
        refused(&reply, param, code);
    }
    let repeated = r#"{"operation":"speech","operation":"speech"}"#;
    refused(
        &request(link, &message(link, repeated, "")),
        "operation",
        invalid,
    );
    let form = "Content-Type: multipart/form-data; boundary=x\r\nContent-Length: 0\r\n";
    refused(&request(link, &head(link, form)), "Content-Type", invalid);
    let large = "Content-Type: application/json\r\nContent-Length: 65537\r\n";
    api_refusal(&request(link, &head(link, large)), 413, "body_too_large");
    drop(door);
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn only_an_explicit_acceptable_range_enables_approval_events() {
    let cache = cache();
    let door = desktop(&cache);
    let link = &door.links.here;
    let body = json!({"operation": "detection", "model": DETECTOR}).to_string();
    for (headers, suffix) in [
        ("", ""),
        ("Accept: */*, application/x-ndjson\r\n", ""),
        ("Accept: application/x-ndjson;approval=1;q=0, */*\r\n", ""),
        ("Accept: application/x-ndjson;q=0.000;approval=1\r\n", ""),
        (
            "Accept: text/plain;note=\"a,application/x-ndjson;approval=1,b\"\r\n",
            "",
        ),
        ("Accept: application/x-ndjson;approval=1\r\n", ";approval=1"),
        (
            "Accept: text/plain\r\naCCept: */*, Application/X-NDJSON; Approval=\"1\"; q=0.01\r\n",
            ";approval=1",
        ),
    ] {
        let reply = request(link, &message(link, &body, headers));
        assert!(reply.starts_with("HTTP/1.1 200 "), "{reply}");
        assert!(
            reply.contains(&format!(
                "\r\nContent-Type: application/x-ndjson{suffix}\r\n"
            )),
            "{headers} → {reply}"
        );
        assert!(reply.ends_with("\r\n0\r\n\r\n"), "{reply}");
        assert_eq!(
            records(reply.as_bytes()).last(),
            Some(json!({"state": "prepared"}))
        );
    }
    drop(door);
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn a_local_refusal_and_a_shutdown_each_end_the_stream_with_a_reason() {
    if boubou_runtime::test_support::isolated_whisper()
        .unwrap()
        .is_none()
    {
        return;
    }
    let cache = cache();
    let door = desktop(&cache);
    let link = &door.links.here;
    let activity = door.desk.upgrade().unwrap().runtime.activity.clone();

    let mut client = records(waiting(link));
    let control = || {
        activity
            .snapshot()
            .entries
            .iter()
            .find_map(|entry| entry.control)
    };
    eventually(|| control().is_some());
    let entry = activity.snapshot().entries.remove(0);
    assert_eq!(entry.source, Source::Preparation);
    assert_eq!(entry.name.as_deref(), Some("Reader"));
    assert!(!entry.active);
    let Control { token, .. } = control().unwrap();
    // Runner verification can separate the initial wait from the consent prompt.
    // Observe a repeated wait before cancelling, regardless of scheduling.
    let mut was_waiting = true;
    loop {
        let state = client.next().unwrap();
        let waiting = state == json!({"state": "waiting"});
        if waiting && was_waiting {
            break;
        }
        assert!(waiting || state == json!({"state": "verifying"}), "{state}");
        was_waiting = waiting;
    }
    assert!(activity.control(token, Command::Cancel));
    assert_eq!(
        client.last(),
        Some(json!({"state": "cancelled", "code": "cancelled"}))
    );
    assert!(!activity.control(token, Command::Approve));

    // A second request can distinguish the local decision from a held writer lock.
    let mut client = records(stream(
        link,
        json!({"operation": "realtime", "stt": RECOGNIZER}),
        "Accept: application/x-ndjson;approval=1\r\n",
    ));
    let consent = json!({"state": "awaiting_approval"});
    assert!(client.by_ref().take(5).any(|event| event == consent));
    let lock = fs::File::create(cache.join("qwen/install.lock")).unwrap();
    lock.lock().unwrap();
    assert!(activity.control(control().unwrap().token, Command::Approve));
    // Approval itself can briefly set waiting. Observe a repeat under the lock.
    let mut waits = client
        .by_ref()
        .take(5)
        .filter(|event| event["state"] == "waiting");
    assert!(waits.nth(1).is_some());
    assert!(activity.control(control().unwrap().token, Command::Cancel));
    assert_eq!(
        client.last(),
        Some(json!({"state": "cancelled", "code": "cancelled"}))
    );
    drop(lock);

    let client = records(waiting(link));
    drop(door);
    assert_eq!(
        client.last(),
        Some(json!({"state": "failed", "code": "shutting_down"}))
    );
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn waiting_preparations_leave_connections_free_and_end_with_their_clients() {
    if boubou_runtime::test_support::isolated_whisper()
        .unwrap()
        .is_none()
    {
        return;
    }
    let cache = cache();
    let door = desktop(&cache);
    let link = &door.links.here;
    // Keep an invalid upload open after reading the refusal. Draining the socket
    // must not occupy a preparation slot.
    let mut refused = TcpStream::connect(address(link)).unwrap();
    refused
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let invalid = "Content-Type: application/json\r\nContent-Length: 65537\r\n";
    refused.write_all(head(link, invalid).as_bytes()).unwrap();
    let mut reply = String::new();
    refused.read_to_string(&mut reply).unwrap();
    api_refusal(&reply, 413, "body_too_large");
    let clients: Vec<_> = (0..MAX_PREPARATIONS).map(|_| waiting(link)).collect();
    drop(refused);
    let fields = "Content-Type: application/json\r\nContent-Length: 2\r\nExpect: 100-continue\r\n";
    let busy = request(link, &head(link, fields));
    api_refusal(&busy, 409, "busy");
    assert!(!busy.contains("x-should-retry: false"));
    assert_eq!(capabilities(link)["prepare"], PREPARE);
    drop(clients);
    let desk = door.desk.upgrade().unwrap();
    eventually(|| desk.preparing.load(Ordering::SeqCst) == 0);
    assert!(desk.runtime.activity.snapshot().entries.is_empty());
    drop(waiting(link));
    drop((desk, door));
    fs::remove_dir_all(cache).unwrap();
}
