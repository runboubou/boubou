use super::*;
#[cfg(unix)]
use base64::engine::general_purpose::STANDARD;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};

fn get(link: &str, path: &str) -> String {
    request(
        link,
        &format!(
            "GET {path} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\n\r\n",
            address(link),
            key(link)
        ),
    )
}

fn missing(reply: &str, param: &str) {
    assert!(reply.starts_with("HTTP/1.1 503 "), "{reply}");
    let error = &body(reply)["error"];
    assert_eq!(error["code"], "missing_files", "{reply}");
    assert_eq!(error["param"], param, "{reply}");
    assert!(reply.contains("BOUBOU_HOME or --cache-dir"), "{reply}");
}

#[test]
fn content_and_checks_accept_only_ids_and_report_a_missing_record_before_use() {
    let cache = cache();
    let door = offline(&cache);
    let link = &door.links.here;
    let id = format!("bd1.{}", "A".repeat(43));
    let post = |path, input: Value| {
        let text = message(link, &input.to_string(), "").replacen(PREPARE, path, 1);
        request(link, &text)
    };
    let upgrade = |model: &str| {
        let headers = UPGRADE.replace("localhost", address(link));
        request(
            link,
            &format!(
                "GET /v1/realtime?stt=whisper&vad={model} HTTP/1.1\r\n{headers}Authorization: Bearer {}\r\n\r\n",
                key(link)
            ),
        )
    };
    for model in [id.as_str(), "bb1.e30"] {
        let validate = |reply: String, field| {
            if model == id {
                missing(&reply, field);
                assert!(
                    body(&reply)["error"]["message"]
                        .as_str()
                        .unwrap()
                        .contains("boubou pull \"@file\"")
                );
            } else {
                refused(&reply, field, "invalid_request");
            }
            assert!(!reply.contains(model));
        };
        validate(
            post(GENERATE, json!({"model":model,"prompt":"Hello"})),
            "model",
        );
        validate(
            post("/v1/audio/speech", json!({"model":model,"input":"Hello"})),
            "model",
        );
        validate(
            get(link, &format!("/v1/audio/voices?model={model}")),
            "model",
        );
        for path in ["transcriptions", "detections", "speech"] {
            validate(upload(link, path, &[("model", model)], b"audio"), "model");
        }
        validate(
            check(link, &json!({"operation":"generation","model":model})),
            "model",
        );
        validate(
            check(
                link,
                &json!({"operation":"realtime","stt":"whisper","vad":model}),
            ),
            "vad",
        );
        validate(upgrade(model), "vad");
    }
    drop(door);
    let door = desktop(&cache);
    let link = &door.links.here;
    let missing = get(link, &format!("/v1/audio/voices?model={id}"));
    assert_eq!(body(&missing)["error"]["code"], "missing_files");
    assert!(missing.contains("Prepare the original pin"));
    let activity = door.desk.upgrade().unwrap().runtime.activity.clone();
    activity.set_controls_available(false);
    let missing = check(link, &json!({"operation":"transcription","model":id}));
    assert!(missing.starts_with("HTTP/1.1 503 "), "{missing}");
    assert_eq!(body(&missing)["error"]["code"], "missing_files");
    assert_eq!(body(&missing)["error"]["param"], "model");
    assert!(missing.contains("Read /v1/capabilities again"));
    assert!(missing.contains("original pin to the advertised prepare route"));
    assert!(missing.contains("@file"));
    activity.set_controls_available(true);
    for model in [id.as_str(), "bb1.e30", "@file", "hf.co/owner/model"] {
        let setup = json!({"operation":"transcription","model":model});
        refused(
            &request(link, &message(link, &setup.to_string(), "")),
            "model",
            "invalid_request",
        );
    }
    assert!(!cache.join("models").exists());
    drop(door);
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn a_reader_this_build_lacks_is_unsupported_and_never_reported_as_missing() -> Result<()> {
    use boubou_runtime::models::pin::{Manifest, Origin, Part, Record};
    use sha2::{Digest, Sha256};

    let cache = cache();
    let records = cache.join("models/records");
    fs::create_dir_all(&records)?;
    for (reader, variant, path) in [
        ("silero", "32k", "model.onnx"),
        ("qwen35", "2b", "model-Q2_K.gguf"),
        ("qwen35", "4b", "model-Q8_0.gguf"),
    ] {
        let manifest = Manifest {
            reader: reader.into(),
            variant: variant.into(),
            sources: vec![Origin {
                repo: "test/later".into(),
                revision: "a".repeat(40),
            }],
            files: vec![Part {
                role: "weights".into(),
                source: 0,
                path: path.into(),
                size: 1,
                sha256: "b".repeat(64),
            }],
            voices: Vec::new(),
        };
        let encoded = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&manifest)?);
        let pin = format!("bb1.{encoded}");
        let digest = Sha256::digest(&pin);
        let id = format!("bd1.{}", URL_SAFE_NO_PAD.encode(digest));
        // Another build stored this valid record in the shared cache.
        fs::write(
            records.join(boubou_runtime::hex(&digest)),
            serde_json::to_vec(&Record {
                id: id.clone(),
                pin: pin.clone(),
            })?,
        )?;
        let choice = |model| json!({"operation":"generation","model":model});
        let door = desktop(&cache);
        let link = &door.links.here;
        let reply = request(link, &message(link, &choice(&pin).to_string(), ""));
        refused(&reply, "model", "unsupported_model");
        drop(door);
        let door = offline(&cache);
        let reply = check(&door.links.here, &choice(&id));
        refused(&reply, "model", "unsupported_model");
    }
    fs::remove_dir_all(cache)?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn preparation_persists_the_pin_and_a_fresh_host_verifies_the_exact_speaker() -> Result<()> {
    use boubou_runtime::{
        models::{
            catalog::Selection,
            pin::{Manifest, Origin, Part},
        },
        test_support::{isolated_host, loaded_reader, responding_to_speech, write_program},
    };
    use sha2::{Digest, Sha256};

    if responding_to_speech()? {
        return Ok(());
    }
    if !boubou_runtime::models::pin::supported() {
        return Ok(());
    }
    let Some(dir) = isolated_host()? else {
        return Ok(());
    };
    write_program(&dir.join("boubou-onnx"), "#!/bin/sh\nexit 1\n");
    let cache = dir.join("models");
    let blobs = cache.join("models/blobs");
    fs::create_dir_all(&blobs)?;
    // Synthetic ONNX Identity(style) with Kokoro's I/O and a zeroed 178-by-512 symbol table.
    let mut graph = STANDARD.decode(
        "CAg6qMkFChsKBXN0eWxlEgh3YXZlZm9ybSIISWRlbnRpdHkSBHRlc3QqlcgFCLIBCIAEEAJCB3N5bWJvbHNKgMgF",
    )?;
    graph.resize(graph.len() + 178 * 512, 0);
    graph.extend(STANDARD.decode(
        "Wh4KCWlucHV0X2lkcxIRCg8IBxILCgIIAQoFEgNsZW5aGAoFc3R5bGUSDwoNCAESCQoCCAEKAwiAAloTCgVzcGVl\
         ZBIKCggIARIECgIIAWIbCgh3YXZlZm9ybRIPCg0IARIJCgIIAQoDCIACQgQKABAN",
    )?);
    let file = |role: &str, path: &str, bytes: &[u8]| -> Result<Part> {
        let sha256 = boubou_runtime::hex(&Sha256::digest(bytes));
        fs::write(blobs.join(&sha256), bytes)?;
        Ok(Part {
            role: role.into(),
            source: 0,
            path: path.into(),
            size: bytes.len() as u64,
            sha256,
        })
    };
    let first = "Reader $(test)";
    let chosen = "第二 Voice";
    let speaker = vec![0; 510 * 256 * 4];
    let mut manifest = Manifest {
        reader: "kokoro".into(),
        variant: "en".into(),
        sources: vec![Origin {
            repo: "test/voices".into(),
            revision: "a".repeat(40),
        }],
        files: vec![
            file("graph", "onnx/model.onnx", &graph)?,
            file(
                "tokenizer",
                "tokenizer.json",
                br#"{"model":{"vocab":{"$":0," ":16}}}"#,
            )?,
            file("voice", "voices/af_first.bin", &vec![1; speaker.len()])?,
            file("voice", "voices/bm_second.bin", &speaker)?,
        ],
        voices: vec![first.into(), chosen.into()],
    };
    fs::remove_file(blobs.join(&manifest.files[2].sha256))?;
    let record = manifest.record()?;
    let fields = |model| {
        [
            ("stt", "whisper:tiny"),
            ("tts", model),
            ("tts_backend", "onnxruntime"),
            ("voice", chosen),
        ]
    };
    let expected = Selection::resolve_pins(fields(&record.pin))?;
    assert_eq!(expected.fields()["tts"], record.id);
    assert_eq!(expected.fields()["stt"], "whisper-tiny");
    let door = desktop(&cache);
    let link = &door.links.here;
    let speech = |model: &str| {
        json!({
            "operation":"speech","model":model,"backend":"onnxruntime","voice":chosen
        })
    };
    let realtime = |model: &str| {
        json!({
            "operation":"realtime","tts":model,"tts_backend":"onnxruntime","voice":chosen
        })
    };
    let prepared = records(stream(link, realtime(&record.pin), ""))
        .last()
        .unwrap();
    assert_eq!(prepared, json!({"state":"prepared"}));
    let mut invalid = speech(&record.pin);
    invalid["backend"] = "other".into();
    refused(
        &request(link, &message(link, &invalid.to_string(), "")),
        "backend",
        "unsupported_backend",
    );
    manifest.files[0] = file("graph", "onnx/model.onnx", b"wrong graph")?;
    let wrong = manifest.record()?;
    let failed = records(stream(link, speech(&wrong.pin), ""))
        .last()
        .unwrap();
    assert_eq!(failed, json!({"state":"failed","code":"unsupported_model"}));
    drop(door);

    let runtime = Arc::new(Runtime::new(&cache, false));
    assert!(runtime.record(&wrong.id).is_err());
    assert_eq!(runtime.record(&record.id)?, record);
    assert_eq!(runtime.resolve_ids(fields(&record.id))?, expected);
    let door = Door::open(&Options::loopback(0), &cache, runtime.clone())?;
    let link = &door.links.here;
    assert!(!get(link, "/v1/models").contains(&record.id));
    let response = get(link, &format!("/v1/audio/voices?model={}", record.id));
    let voices = &body(&response)["voices"];
    for (i, label) in [first, chosen].into_iter().enumerate() {
        assert_eq!(voices[i]["id"], label);
        assert_eq!(voices[i]["name"], label);
        assert_eq!(voices[i]["installed"], i == 1);
    }
    let ready = speech(&record.id);
    refused(
        &check(link, &speech(&record.pin)),
        "model",
        "invalid_request",
    );
    refused(
        &check(
            link,
            &json!({"operation":"transcription","model":record.id}),
        ),
        "model",
        "unsupported_model",
    );
    let mut select = ready.clone();
    select["voice"] = "第二 voice".into();
    refused(&check(link, &select), "voice", "invalid_request");
    select["voice"] = first.into();
    let absent = check(link, &select);
    missing(&absent, "model");
    assert!(!absent.contains(first));
    assert!(absent.contains(&format!("boubou pull {} --backend onnxruntime", record.id)));
    assert!(absent.contains("--voice") && !absent.contains("@file"));
    let staged = check(link, &ready);
    assert!(staged.starts_with("HTTP/1.1 200 "), "{staged}");
    assert_eq!(body(&staged), json!({"status":"ready"}));
    assert_eq!(
        body(&check(link, &realtime(&record.id))),
        json!({"status":"ready"})
    );
    assert!(!runtime.state(&record.model(None, Some(chosen))?).1);
    let path = blobs.join(&manifest.files[3].sha256);
    fs::write(&path, vec![1; speaker.len()])?;
    missing(&check(link, &realtime(&record.id)), "tts");
    fs::write(&path, &speaker)?;
    let saved = fs::read_dir(cache.join("models/records"))?
        .next()
        .unwrap()?
        .path();
    fs::write(&saved, b"broken")?;
    let broken = check(link, &ready);
    missing(&broken, "model");
    assert!(broken.contains("@file") && broken.contains("--voice"));
    assert_eq!(fs::read(saved)?, b"broken");
    drop(door);
    let door = desktop(&cache);
    let reply = stream(&door.links.here, speech(&record.pin), "");
    assert_eq!(records(reply).last().unwrap(), json!({"state":"prepared"}));
    assert_eq!(runtime.record(&record.id)?, record);
    drop(door);

    let model = record.model(None, Some(chosen))?;
    let runtime = Runtime::with_workers(&cache, vec![(model, loaded_reader()?)]);
    let door = Door::open(&Options::loopback(0), &cache, Arc::new(runtime))?;
    let link = &door.links.here;
    let input = json!({"model":record.id,"voice":chosen,"input":"Hello.","response_format":"pcm","stream":true});
    let text = message(link, &input.to_string(), "").replacen(PREPARE, "/v1/audio/speech", 1);
    let spoken = request(link, &text);
    let (head, _) = spoken.split_once("\r\n\r\n").unwrap();
    assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
    assert!(head.is_ascii() && !head.contains("Boubou-Voice"), "{head}");
    Ok(())
}
