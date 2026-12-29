use super::*;
use boubou_runtime::{
    models::catalog::{self, Model},
    test_support::{loaded_generator, passed_alone, responding_to_generation},
};
use std::io::BufReader;

const MODEL: &str = "Qwen3.5-2B-Q4_K_M";

fn message(link: &str, body: &str) -> String {
    format!(
        "POST /api/generate?app_name=Writer HTTP/1.1\r\nHost: {0}\r\nOrigin: http://{0}\r\n\
         Authorization: Bearer {1}\r\nContent-Type: application/json\r\nContent-Length: {2}\r\n\r\n{body}",
        address(link),
        key(link),
        body.len()
    )
}

#[test]
fn generation_authenticates_and_limits_uploads_before_inference() {
    let cache = cache();
    let door = offline(&cache);
    let link = &door.links.here;
    let head = message(link, "{}").replace(
        "Content-Length: 2\r\n\r\n{}",
        "Expect: 100-continue\r\nContent-Length: 65537\r\n\r\n",
    );
    let send = |head: &str| {
        let reply = request(link, head);
        assert!(reply.contains("\r\nx-should-retry: false\r\n"), "{reply}");
        reply
    };
    api_error(
        &send(&head.replace(key(link), "wrong")),
        401,
        "invalid_api_key",
    );
    api_error(&send(&head), 413, "body_too_large");
    let anonymous = head.replace(&format!("Authorization: Bearer {}\r\n", key(link)), "");
    api_error(&send(&anonymous), 401, "invalid_api_key");
    let local = anonymous.replace(&format!("Origin: http://{}\r\n", address(link)), "");
    let wrong_host = send(&local.replace(address(link), "other.test"));
    if cfg!(windows) {
        api_refusal(&send(&local), 401, "invalid_api_key");
        api_refusal(&wrong_host, 403, "invalid_request");
        api_error(
            &send(&head.replace("Origin: http:", "Origin: https:")),
            403,
            "invalid_request",
        );
    } else {
        api_refusal(&send(&local), 413, "body_too_large");
        api_refusal(&wrong_host, 401, "invalid_api_key");
    }
    refused(
        &send(&head.replace("application/json", "multipart/form-data; boundary=x")),
        "Content-Type",
        "invalid_request",
    );
    refused(
        &send(&head.replace("app_name", "prompt")),
        "prompt",
        "invalid_request",
    );
    for (input, field, code) in [
        (json!({"model":MODEL}), "prompt", "invalid_request"),
        (json!({"prompt":"text"}), "model", "invalid_request"),
        (
            json!({"model":MODEL,"prompt":"  "}),
            "prompt",
            "invalid_request",
        ),
        (
            json!({"model":RECOGNIZER,"prompt":"text"}),
            "model",
            "unsupported_model",
        ),
        (
            json!({"model":MODEL,"prompt":"text","backend":null}),
            "backend",
            "invalid_request",
        ),
        (
            json!({"model":MODEL,"prompt":"text","backend":"other"}),
            "backend",
            "unsupported_backend",
        ),
        (
            json!({"model":MODEL,"prompt":"text","stream":null}),
            "stream",
            "invalid_request",
        ),
        (
            json!({"model":MODEL,"prompt":"text","tools":[]}),
            "tools",
            "invalid_request",
        ),
    ] {
        refused(&send(&message(link, &input.to_string())), field, code);
    }
    refused(
        &send(&message(link, r#"{"prompt":"a","prompt":"b"}"#)),
        "prompt",
        "invalid_request",
    );
    let mut prompt = json!({"model":MODEL,"prompt":"text","backend":"llama.cpp"}).to_string();
    prompt.push_str(&" ".repeat(65536 - prompt.len()));
    let unavailable = send(&message(link, &prompt));
    assert!(unavailable.starts_with("HTTP/1.1 503 "), "{unavailable}");
    drop(door);
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn generation_checks_the_rendered_prompt_and_waits_for_a_clean_finish() -> Result<()> {
    let binding = catalog::generation(MODEL, None).unwrap();
    if responding_to_generation(&binding)? || passed_alone() {
        return Ok(());
    }
    let cache = cache();
    fs::create_dir(&cache)?;
    let worker = loaded_generator(&binding, &cache.join("record"))?;
    let model = Model::Generation(binding);
    let runtime = Arc::new(Runtime::with_workers(&cache, vec![(model.clone(), worker)]));
    let door = Door::open(&Options::loopback(0), &cache, runtime.clone())?;
    let link = &door.links.here;
    let post = |prompt: &str, stream: bool| {
        let mut data = json!({"model":MODEL,"prompt":prompt});
        if !stream {
            data["stream"] = false.into();
            data["backend"] = "llama.cpp".into();
        }
        message(link, &data.to_string())
    };
    let run = |prompt, stream| request(link, &post(prompt, stream));
    let alias = json!({"model":"qwen3.5:2b","prompt":"normal","stream":false});
    let reply = body(&request(link, &message(link, &alias.to_string())));
    assert_eq!(reply["model"], alias["model"]);
    assert_eq!(reply["response"], "First\n二");
    for prompt in ["overflow", "refuse"] {
        refused(&run(prompt, true), "prompt", "invalid_request");
    }
    for failed in [run("empty", true), run("invalid", false)] {
        api_error(&failed, 500, "inference_failed");
        assert!(failed.contains("\r\nx-should-retry: false\r\n") && !failed.contains("First"));
    }
    for (prompt, reason) in [("normal", "stop"), ("length", "length")] {
        let plain = run(prompt, false);
        assert!(plain.starts_with("HTTP/1.1 200 "), "{plain}");
        assert!(plain.contains("Content-Type: application/json"));
        assert!(plain.contains("Boubou-Backend: llama.cpp\r\n"));
        let streamed = run(prompt, true);
        assert!(streamed.starts_with("HTTP/1.1 200 "), "{streamed}");
        assert!(streamed.contains("Content-Type: application/x-ndjson"));
        assert!(streamed.contains("Boubou-Backend: llama.cpp\r\n"));
        assert!(streamed.ends_with("0\r\n\r\n"));
        let mut done = json!({"model":MODEL,"response":"","done":true,"done_reason":reason});
        assert_eq!(
            records(streamed.as_bytes()).collect::<Vec<_>>(),
            [
                json!({"model":MODEL,"response":"First\n","done":false}),
                json!({"model":MODEL,"response":"二","done":false}),
                done.clone(),
            ]
        );
        done["response"] = "First\n二".into();
        assert_eq!(body(&plain), done);
    }

    // The first fragment must arrive while generation is still blocked.
    let wait = |link: &str| -> Result<_> {
        let mut client = TcpStream::connect(address(link))?;
        client.set_read_timeout(Some(Duration::from_secs(5)))?;
        let input = json!({"model":MODEL,"prompt":"wait","stream":true});
        client.write_all(message(link, &input.to_string()).as_bytes())?;
        let mut stream = BufReader::new(client);
        assert_eq!(records(&mut stream).next().unwrap()["response"], "First\n");
        Ok(stream)
    };
    let stream = wait(link)?;
    let busy = run("normal", false);
    api_error(&busy, 409, "busy");
    assert!(busy.contains("\r\nx-should-retry: false\r\n"));
    drop(stream);
    eventually(|| runtime.activity.snapshot().entries.is_empty());
    assert!(runtime.state(&model).1);
    let closing = Door::open(&Options::loopback(0), &cache, runtime.clone())?;
    let stream = wait(&closing.links.here)?;
    drop(closing);
    assert!(records(stream).all(|record| record["done"] == false));
    assert_eq!(body(&run("again", false))["response"], "First\n二");

    for error in ["invalid", "dirty"] {
        let cut = run(error, true);
        assert!(cut.starts_with("HTTP/1.1 200 ") && cut.contains("First"));
        assert!(!cut.ends_with("0\r\n\r\n"));
        assert!(records(cut.as_bytes()).all(|record| record["done"] == false));
    }
    assert!(!runtime.state(&model).1);
    drop((door, runtime));
    fs::remove_dir_all(cache)?;
    Ok(())
}
