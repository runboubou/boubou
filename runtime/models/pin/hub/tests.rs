use super::*;
use serde_json::{Value, json};

const REV: &str = "0123456789abcdef0123456789abcdef01234567";

fn listing(paths: &[&str]) -> Value {
    let files: Vec<_> = paths
        .iter()
        .map(|path| {
            json!({
                "rfilename": path, "blobId": REV, "size": 123,
                "lfs": {"size":123, "sha256":"a".repeat(64)}
            })
        })
        .collect();
    json!({"id":"org/Export","sha":REV,"private":false,"gated":false,"siblings":files})
}

fn resolve_with(
    source: &str,
    voices: &[String],
    choose: &mut Choose<'_>,
    get: &Get<'_>,
) -> Result<Manifest> {
    Ok(select(source, voices, choose, get)?.0)
}

fn no_choice(options: &[Choice]) -> Result<usize> {
    panic!("Unexpected choices: {options:?}")
}

fn choice(source: &str, voices: &[&str]) -> Choice {
    Choice {
        source: source.into(),
        voices: voices.iter().map(|v| v.to_string()).collect(),
    }
}

#[test]
fn rejects_unsafe_or_malformed_sources_before_a_request() {
    for input in [
        "https://hf.co.example/org/Export",
        "https://user@huggingface.co/org/Export",
        "http://huggingface.co/org/Export",
        "hf.co/org/Export@main",
        "hf.co/org/Export@abc123",
        "hf.co/org/Export:latest",
        "hf.co/org/Export/../a",
        "hf.co/org/Export/a%2fb",
        "hf.co/org/Export/a?download=true",
        "hf.co/org/Export/#readme",
        "https://huggingface.co/org/Export/blob/main",
        "https://huggingface.co/org/Export/tree/main//",
    ] {
        let error =
            resolve_with(input, &[], &mut no_choice, &|_, _| panic!("{input}")).unwrap_err();
        assert!(error.is::<Invalid>(), "{input}: {error}");
    }
}

#[test]
fn ambiguous_whisper_choices_pin_one_commit_even_if_main_moves() -> Result<()> {
    let mut listing = listing(&[
        "ggml-tiny-q8_0.bin",
        "ggml-tiny.en-q8_0.bin",
        "ggml-base-q8_0.bin",
    ]);
    let original = |_: &str, _| Ok(serde_json::to_vec(&listing)?);
    let exact = format!("hf.co/org/Export@{REV}/ggml-tiny-q8_0.bin");
    let trial = resolve_with(
        "hf.co/org/Export:Q8_0",
        &[],
        &mut |choices| {
            assert_eq!(choices.len(), 2);
            assert_eq!(choices[1].source, exact);
            Ok(1)
        },
        &original,
    )?;
    let url = "https://huggingface.co/org/Export/blob/main/ggml-tiny-q8_0.bin";
    assert_eq!(trial, resolve_with(url, &[], &mut no_choice, &original)?);
    let download =
        "https://huggingface.co/org/Export/resolve/main/ggml-tiny-q8_0.bin?download=true";
    assert_eq!(
        trial,
        resolve_with(download, &[], &mut no_choice, &original)?
    );
    assert!(Source::parse(&format!("{download}&token=invalid")).is_err());
    let frozen = serde_json::to_vec(&listing)?;
    listing["sha"] = json!("b".repeat(40));
    listing["siblings"][0]["lfs"]["sha256"] = json!("c".repeat(64));
    let moved = |url: &str, _| {
        if url == format!("api/models/org/Export/revision/{REV}?blobs=true") {
            Ok(frozen.clone())
        } else {
            Ok(serde_json::to_vec(&listing)?)
        }
    };
    assert_ne!(trial, resolve_with(url, &[], &mut no_choice, &moved)?);
    for frozen in [
        exact.clone(),
        url.replace("main", REV),
        download.replace("main", REV),
    ] {
        assert_eq!(
            trial,
            resolve_with(&frozen, &[], &mut no_choice, &moved)?,
            "{frozen}"
        );
    }
    assert!(
        resolve_with(&exact, &[], &mut no_choice, &|_, _| Ok(serde_json::to_vec(
            &listing
        )?))
        .is_err()
    );
    Ok(())
}

#[test]
fn gguf_default_requires_one_model_and_a_standard_quantization() -> Result<()> {
    let listing = listing(&[
        "My Tune/model-Q8_0.gguf",
        "My Tune/model-UD-Q4_K_M.gguf",
        "My Tune/mmproj-Q4_K_M.gguf",
        "My Tune/mtp-model-Q8_0.gguf",
        "My Tune/mtp_model-Q8_0.gguf",
        "My Tune/dflash.model-Q8_0.gguf",
        "My Tune/dflash-model-Q4_K_M.gguf",
        "MTP/eagle3-model-Q4_K_M.gguf",
        "dspark-model-Q8_0.gguf",
        "My Tune/model.imatrix.gguf",
        "adapter/merged-Q4_K_M.gguf",
        "projector/merged-Q4_K_M.gguf",
        "nested/mmproj/merged-Q4_K_M.gguf",
        "lora/model-LoRA.gguf",
        "fine-tune/merged-adapter-Q4_K_M.gguf",
        "My Tune/model-Q4_K_M-imatrix.gguf",
        "My Tune/model-Q4_K_M-00001-of-00002.gguf",
        "My Tune/model-Q4_K_M.gguf",
        "My Tune 2/model-27B.Q4_K_M.gguf",
        "My Tune 2/model.Q4_K_M.gguf",
        "Other/model-MTP-tune.Q8_0.gguf",
        "Other/model-MTP-tune-UD-Q4_K_M.gguf",
    ]);
    let get = |_: &str, _| Ok(serde_json::to_vec(&listing)?);
    let select = |s: &str| resolve_with(s, &[], &mut no_choice, &get);
    let model = select("https://huggingface.co/org/Export/tree/main/My%20Tune")?;
    assert_eq!((&*model.reader, &*model.variant), ("gguf", ""));
    assert_eq!(model.files.len(), 1);
    assert_eq!(model.files[0].path, "My Tune/model-Q4_K_M.gguf");
    assert_eq!(model, select("hf.co/org/Export/My Tune/")?);
    let update = choice("hf.co/org/Export/My Tune/", &[]).for_update(&model)?;
    assert_eq!(model, select(&update.source)?);
    for dir in ["adapter", "projector", "nested/mmproj"] {
        let page = format!("https://huggingface.co/org/Export/tree/main/{dir}");
        assert_eq!(
            select(&page)?.files[0].path,
            format!("{dir}/merged-Q4_K_M.gguf")
        );
    }
    assert!(select("hf.co/org/Export/nested/").is_err());
    assert!(select("https://huggingface.co/org/Export/blob/main/My%20Tune").is_err());
    for path in [
        "My Tune/mtp-model-Q8_0.gguf",
        "adapter/merged-Q4_K_M.gguf",
        "projector/merged-Q4_K_M.gguf",
        "nested/mmproj/merged-Q4_K_M.gguf",
        "lora/model-LoRA.gguf",
        "fine-tune/merged-adapter-Q4_K_M.gguf",
        "My Tune/model-Q4_K_M-imatrix.gguf",
        "My Tune/model-UD-Q4_K_M.gguf",
    ] {
        assert_eq!(
            select(&format!("hf.co/org/Export/{path}"))?.files[0].path,
            path
        );
    }
    for source in [
        "hf.co/org/Export:IQ4_XS",
        "hf.co/org/Export/My Tune/mmproj-Q4_K_M.gguf",
        "hf.co/org/Export/My Tune/model-Q4_K_M-00001-of-00002.gguf",
    ] {
        assert!(select(source).unwrap_err().is::<Invalid>(), "{source}");
    }
    for (source, expected) in [
        // Directories stay distinct, and so do sizes and vendor mixes within one.
        ("", 7),
        (":q4_k_m", 3),
        ("/My Tune 2/", 2),
        ("/Other/", 2),
    ] {
        resolve_with(
            &format!("hf.co/org/Export{source}"),
            &[],
            &mut |choices| {
                assert_eq!(choices.len(), expected, "{source}: {choices:?}");
                Ok(0)
            },
            &get,
        )?;
    }
    Ok(())
}

#[test]
fn gguf_discovery_distinguishes_training_labels_from_companions() -> Result<()> {
    for model in [
        "Model-iMatrix-NVFP4-MTP.gguf",
        "Model-LoRA-Tune-Q4_K_M.gguf",
        "Model-LoRA-Q4_K_M.gguf",
        "Model-LoRA-F16.gguf",
    ] {
        let files = listing(&[
            model,
            "nested/imatrix-model.gguf",
            "model.imatrix.gguf",
            "lora/Model-LoRA.gguf",
            "Model-LoRA-r16.gguf",
            "LoRA-adapted.gguf",
        ]);
        let get = |_: &str, _| Ok(serde_json::to_vec(&files)?);
        let selected = resolve_with("hf.co/org/Export", &[], &mut no_choice, &get)?;
        assert_eq!(selected.files[0].path, model);
    }
    Ok(())
}

#[test]
fn gguf_default_ignores_vendor_mixes_and_projectors_of_the_same_model() -> Result<()> {
    let mut paths = vec!["mmproj-F16.gguf".to_owned()];
    for label in [
        "BF16",
        "f16",
        "fp16",
        "FP32",
        "MXFP4_MOE",
        "NVFP4",
        "IQ4_NL",
        "Q2_K_L",
        "Q3_K_XL",
        "Q4_0",
        "Q4_0_4_4",
        "Q4_K_L",
        "q4_k_m",
        "Q4_K_P",
        "Q4_K_S",
        "Q6_K",
        "Q6_K_P",
        "QAD-Q4_0",
        "QAD-Q4_K_M",
        "IQ4_NL_4_4",
        "MXFP4",
        "UD-IQ1_M",
        "UD-Q4_K_XL",
        "UD-Q8_K_XL",
    ] {
        paths.push(format!("Model-v0.3-{label}.gguf"));
    }
    let paths: Vec<_> = paths.iter().map(String::as_str).collect();
    let mut listing = listing(&paths);
    let select = |source: &str, listing: &Value| {
        resolve_with(source, &[], &mut no_choice, &|_, _| {
            Ok(serde_json::to_vec(listing)?)
        })
    };
    let model = select("hf.co/org/Export", &listing)?;
    assert_eq!(model.files[0].path, "Model-v0.3-q4_k_m.gguf");
    assert_eq!(model, select("hf.co/org/Export:Q4_K_M", &listing)?);
    let quant = select("hf.co/org/Export:Q4_0", &listing)?;
    assert_eq!(quant.files[0].path, "Model-v0.3-Q4_0.gguf");
    // The summary describes one file. It neither qualifies nor rejects an export.
    listing["gguf"] = json!({"architecture":"unknown","total":1});
    assert_eq!(model, select("hf.co/org/Export", &listing)?);
    Ok(())
}

#[test]
fn gguf_names_promise_a_file_type_only_for_conventional_labels() {
    for (path, expected) in [
        ("a/Model-Q4_K_M.gguf", Some(15)),
        ("a/Model Q4_K_M.gguf", Some(15)),
        ("a/Model UD Q4_K_M.gguf", None),
        ("model_q5_k_m.GGUF", Some(17)),
        ("Q8_0.gguf", Some(7)),
        ("Model.i1-IQ2_XXS.gguf", Some(19)),
        ("Model-BF16.gguf", Some(32)),
        ("Model.fp32.gguf", Some(0)),
        ("Model.f16.gguf", Some(1)),
        ("Model-FP16.gguf", Some(1)),
        ("Model-TQ1_0.gguf", Some(36)),
        ("Model-Q2_0.gguf", Some(41)),
        ("Model-UD-Q4_K_M.gguf", None),
        ("Model-Q4_K_P.gguf", None),
        ("Model-Q4_K_L.gguf", None),
        ("Model-Q4_0_4_4.gguf", None),
        ("ModelQ4_0.gguf", None),
        ("Q4_K_M/Model.gguf", None),
        ("ggml-tiny-q8_0.bin", None),
    ] {
        assert_eq!(gguf_quant(path), expected, "{path}");
    }
}

#[test]
fn tdt_binds_siblings_and_verifies_git_bytes_before_hashing_the_pin() -> Result<()> {
    let mut metadata = listing(&[
        "de/nemo128.onnx",
        "de/encoder-model.int8.onnx",
        "de/decoder_joint-model.int8.onnx",
        "en/vocab.txt",
    ]);
    let source = "hf.co/org/Export/de/encoder-model.int8.onnx";
    assert!(
        resolve_with(source, &[], &mut no_choice, &|_, _| Ok(serde_json::to_vec(
            &metadata
        )?))
        .is_err()
    );
    metadata["siblings"][3] = json!({"rfilename":"de/vocab.txt","size":10,"blobId":"6d11709f721a890b00847327a4d4de74c46b6bc8"});
    let model = |data: &[u8]| {
        resolve_with(source, &[], &mut no_choice, &|url, limit| {
            if url.starts_with("api/") {
                return Ok(serde_json::to_vec(&metadata)?);
            }
            assert_eq!(url, format!("org/Export/raw/{REV}/de/vocab.txt"));
            assert_eq!(limit, 10);
            Ok(data.to_vec())
        })
    };
    assert!(model(b"Vocabulary").is_err());
    let files = model(b"vocabulary")?.files;
    assert_eq!(
        files.iter().map(|p| p.role.as_str()).collect::<Vec<_>>(),
        ["features", "encoder", "decoder", "vocab"]
    );
    assert_eq!(
        files[3].sha256,
        "0c7e0de28a70f3c4f8d98ff2d64cbfbbe4c49c80a79096f5edc783417d8edc27"
    );
    Ok(())
}

#[test]
fn zipformer_variants_in_one_folder_are_chosen_by_encoder() -> Result<()> {
    const LEFT_64: &str = "encoder-epoch-99-avg-1-chunk-16-left-64.int8.onnx";
    const LEFT_128: &str = "encoder-epoch-99-avg-1-chunk-16-left-128.int8.onnx";
    // The second folder lacks a decoder, joiner and tokens.
    let mut paths = vec!["tokens.txt".to_owned(), format!("partial/{LEFT_64}")];
    for encoder in [
        LEFT_64,
        LEFT_128,
        // Full precision, another chunk size and an export without a streaming layout.
        "encoder-epoch-99-avg-1-chunk-16-left-128.onnx",
        "encoder-epoch-99-avg-1-chunk-16-left-256.int8.onnx",
        "encoder-epoch-99-avg-1-chunk-32-left-128.int8.onnx",
        "encoder-epoch-99-avg-1.int8.onnx",
    ] {
        paths.extend(["encoder", "decoder", "joiner"].map(|role| encoder.replace("encoder", role)));
    }
    let paths: Vec<_> = paths.iter().map(String::as_str).collect();
    let mut metadata = listing(&paths);
    metadata["siblings"][0] = json!({"rfilename":"tokens.txt","size":10,"blobId":"6d11709f721a890b00847327a4d4de74c46b6bc8"});
    let get = |url: &str, _| {
        if url.starts_with("api/") {
            return Ok(serde_json::to_vec(&metadata)?);
        }
        assert_eq!(url, format!("org/Export/raw/{REV}/tokens.txt"));
        Ok(b"vocabulary".to_vec())
    };
    let bare = choice("hf.co/org/Export", &[]);
    // The shared tokens leave the same choice as the whole repository.
    for source in [bare.source.clone(), format!("{}/tokens.txt", bare.source)] {
        let selected = resolve_with(
            &source,
            &[],
            &mut |choices| {
                let sources: Vec<_> = choices.iter().map(|c| c.source.as_str()).collect();
                assert_eq!(
                    sources,
                    [LEFT_128, LEFT_64].map(|name| format!("hf.co/org/Export@{REV}/{name}"))
                );
                Ok(1)
            },
            &get,
        )?;
        let files: Vec<_> = selected
            .files
            .iter()
            .map(|f| (f.role.as_str(), f.path.as_str()))
            .collect();
        assert_eq!(
            files,
            [
                ("encoder", LEFT_64),
                ("decoder", &LEFT_64.replace("encoder", "decoder")),
                ("joiner", &LEFT_64.replace("encoder", "joiner")),
                ("vocab", "tokens.txt"),
            ]
        );
        selected.record()?;
        let update = bare.for_update(&selected)?;
        assert_eq!(
            resolve_with(&update.source, &[], &mut no_choice, &get)?,
            selected
        );
    }
    Ok(())
}

#[test]
fn kokoro_binds_english_speakers_from_the_graphs_own_bundle() -> Result<()> {
    let mut metadata = listing(&[
        "a/onnx/model_int8.onnx",
        "a/tokenizer.json",
        "a/voices/af_sol.bin",
        "a/voices/bm_bob.bin",
        "a/voices/zf_001.bin",
        "b/onnx/model.onnx",
        "b/tokenizer.json",
        "b/voices/zf_002.bin",
    ]);
    let get = |_: &str, _| Ok(serde_json::to_vec(&metadata)?);
    let source = "hf.co/org/Export";
    let trial = resolve_with(
        source,
        &[],
        &mut |choices| {
            assert_eq!(choices.len(), 2);
            assert_eq!(choices[1].voices, ["bm_bob"]);
            Ok(1)
        },
        &get,
    )?;
    assert_eq!(trial.voices, ["bm_bob"]);
    let update = choice(source, &[]).for_update(&trial)?;
    assert_eq!(
        resolve_with(&update.source, &update.voices, &mut no_choice, &get)?,
        trial
    );
    let named = choice(source, &["Bob=bm_bob"]);
    let saved = resolve_with(source, &named.voices, &mut no_choice, &get)?;
    assert_eq!(named.for_update(&saved)?.voices, named.voices);
    metadata["siblings"][7]["rfilename"] = json!("b/voices/af_sol.bin");
    let get = |_: &str, _| Ok(serde_json::to_vec(&metadata)?);
    let voices = ["My Voice=af_sol".to_owned(), "bm_bob".to_owned()];
    let chosen = resolve_with(source, &voices, &mut no_choice, &get)?;
    assert_eq!(chosen.voices, ["My Voice", "bm_bob"]);
    assert_eq!(chosen.files[2].path, "a/voices/af_sol.bin");
    resolve_with(
        source,
        &voices[..1],
        &mut |options| {
            assert_eq!(options.len(), 2);
            assert!(options.iter().all(|c| c.voices == ["My Voice=af_sol"]));
            Ok(0)
        },
        &get,
    )?;
    for voices in [&["af_name=zf_001"][..], &["A=bm_bob", "B=bm_bob"]] {
        let voices: Vec<_> = voices.iter().map(|s| s.to_string()).collect();
        let error = resolve_with(source, &voices, &mut no_choice, &get).unwrap_err();
        assert!(error.is::<Invalid>(), "{voices:?}: {error}");
    }
    metadata["siblings"][3]["rfilename"] = json!("a/voices/bm_new.bin");
    let get = |_: &str, _| Ok(serde_json::to_vec(&metadata)?);
    assert!(resolve_with(&update.source, &update.voices, &mut no_choice, &get).is_err());
    Ok(())
}

#[test]
fn phonon_freezes_the_index_and_matches_ids_independently_of_labels() -> Result<()> {
    let index = br#"{"filename":"voices/a.safetensors","voice_id":"a","language":"en"}
{"filename":"voices/b.safetensors","voice_id":"b","language":"en"}
{"filename":"voices/c.safetensors","voice_id":"c","language":"de"}"#;
    let mut metadata = listing(&[
        "voices/a.safetensors",
        "voices/b.safetensors",
        "voices/c.safetensors",
        "voices.jsonl",
    ]);
    metadata["siblings"][3] = json!({"rfilename":"voices.jsonl","size":index.len(),"blobId":"afd832d23829b66727708b622c91bc46c00abf75"});
    let source = "phonon:31m-en";
    let voices = [
        "First Name=hf.co/org/Export/voices/b.safetensors".into(),
        format!("Ada=hf.co/org/Export@{REV}/voices/a.safetensors"),
    ];
    let requests = std::cell::Cell::new(0);
    let selected = resolve_with(source, &voices, &mut no_choice, &|url, _| {
        requests.set(requests.get() + 1);
        if url.starts_with("api/") {
            assert_eq!(
                url,
                format!("api/models/org/Export/revision/{REV}?blobs=true")
            );
            return Ok(serde_json::to_vec(&metadata)?);
        }
        assert_eq!(url, format!("org/Export/raw/{REV}/voices.jsonl"));
        Ok(index.to_vec())
    })?;
    assert_eq!(requests.get(), 2);
    assert_eq!(selected.voices, ["First Name", "Ada"]);
    let last = &selected.files[3..];
    assert_eq!(last[0].role, "index");
    assert_eq!(last[1].path, "voices/b.safetensors");
    for voice in &voices {
        let request = choice(source, &[voice]);
        let update = request.for_update(&selected)?;
        assert_eq!(update.source, source);
        assert_eq!(update.key()?, request.key()?);
    }
    assert!(last.iter().all(|f| f.source == 1));
    let refused = |voices: &[&str], index: &[u8]| {
        let voices: Vec<_> = voices
            .iter()
            .map(|s| s.replace('=', "=hf.co/org/Export/voices/") + ".safetensors")
            .collect();
        resolve_with(source, &voices, &mut no_choice, &|url, _| {
            if url.starts_with("api/") {
                Ok(serde_json::to_vec(&metadata)?)
            } else {
                Ok(index.to_vec())
            }
        })
        .unwrap_err()
    };
    for voices in [&["A=c"][..], &["A=missing"], &["A=a", "B=a"]] {
        let error = refused(voices, index);
        assert!(error.is::<Invalid>(), "{voices:?}: {error}");
    }
    assert!(!refused(&["A=a"], b"corrupt").is::<Invalid>());
    assert!(
        resolve_with(
            source,
            &[voices[0].clone(), voices[0].clone()],
            &mut no_choice,
            &|_, _| panic!()
        )
        .unwrap_err()
        .is::<Invalid>()
    );
    Ok(())
}

#[test]
fn rejects_gated_repositories_and_inconsistent_large_file_metadata() {
    let path = "silero_vad.onnx";
    for changes in [
        json!({"gated":"manual"}),
        json!({"private":true}),
        json!({"id":"other/Export"}),
        json!({"siblings": listing(&[path,path])["siblings"]}),
        json!({"siblings":[{"rfilename":path, "size":123, "blobId":REV, "lfs":{"sha256":"b".repeat(64), "size":124}}]}),
    ] {
        let mut metadata = listing(&[path]);
        metadata
            .as_object_mut()
            .unwrap()
            .extend(changes.as_object().unwrap().clone());
        let get = |_: &str, _| Ok(serde_json::to_vec(&metadata)?);
        let error = resolve_with("hf.co/org/Export", &[], &mut no_choice, &get).unwrap_err();
        assert!(!error.is::<Invalid>(), "{error}");
    }
}

#[test]
fn request_keys_join_equivalent_links_and_separate_variants() -> Result<()> {
    // Keep a saved name readable when a reader changes how it represents quantization.
    assert_eq!(
        choice("hf.co/org/Export:Q8_0", &[]).key()?,
        "8487a2bcf2e66ae6fc5eb0389f0ad740c6d4049b051ff282386329f41949dc4d"
    );
    let web = "https://huggingface.co/org/Export";
    for (short, link) in [
        ("", "https://hf.co/ORG/export/tree/main".into()),
        (":q4_k_m", "https://hf.co/org/export:Q4_K_M".into()),
        ("/a b.gguf", format!("{web}/blob/main/a%20b.gguf")),
        (
            "/a b.gguf",
            format!("{web}/resolve/main/a%20b.gguf?download=true"),
        ),
        ("/a", format!("{web}/tree/main/a")),
        (
            format!("@{REV}/a.gguf").as_str(),
            format!("{web}/blob/{REV}/a.gguf"),
        ),
    ] {
        let short = choice(&format!("hf.co/org/Export{short}"), &[]);
        assert_eq!(short.key()?, choice(&link, &[]).key()?, "{link}");
    }
    let source = "hf.co/org/Export";
    assert_eq!(
        choice(source, &["af_sol"]).key()?,
        choice(source, &["af_sol=af_sol"]).key()?
    );
    let voice = "Ada=hf.co/org/Voices/voices/a.safetensors";
    let link = "Ada=https://huggingface.co/org/voices/blob/main/voices/a.safetensors";
    let phonon = "phonon:31m-en";
    assert_eq!(
        choice(phonon, &[voice]).key()?,
        choice(phonon, &[link]).key()?
    );
    let distinct = [
        choice(source, &[]),
        choice(&format!("{source}@{REV}"), &[]),
        choice(&format!("{source}:Q4_K_M"), &[]),
        choice(&format!("{source}/a.gguf"), &[]),
        choice(&format!("{source}/A.gguf"), &[]),
        choice(source, &["af_sol"]),
        choice(source, &["Sol=af_sol"]),
        choice(phonon, &[voice]),
        choice(phonon, &[&voice.replace("Ada", "Eve")]),
        choice(
            phonon,
            &[&voice.replace("/voices/", &format!("@{REV}/voices/"))],
        ),
    ];
    let keys = distinct
        .iter()
        .map(Choice::key)
        .collect::<Result<HashSet<_>>>()?;
    assert_eq!(keys.len(), distinct.len());
    Ok(())
}

#[test]
fn updates_keep_the_selected_file_when_a_new_default_appears() -> Result<()> {
    let resolve = |request: &Choice, listing: &Value, index: Option<usize>| {
        resolve_with(
            &request.source,
            &request.voices,
            &mut |options| index.map_or_else(|| no_choice(options), Ok),
            &|_, _| Ok(serde_json::to_vec(listing)?),
        )
    };
    let bare = choice("hf.co/org/Export", &[]);
    let path = "a/model-Q8_0.gguf";
    let saved = resolve(&bare, &listing(&["a/model-Q5_0.gguf", path]), Some(1))?;
    assert_eq!(saved.files[0].path, path);
    let update = choice("hf.co/ORG/export", &[]).for_update(&saved)?;
    assert_eq!(Source::parse(&update.source)?.repo, "org/Export");
    let mut moved = listing(&["a/model-Q4_K_M.gguf", path]);
    moved["sha"] = json!("b".repeat(40));
    let updated = resolve(&update, &moved, None)?;
    assert_eq!(updated.files[0].path, path);
    assert_eq!(updated.sources[0].revision, "b".repeat(40));
    // A directory that takes the file's name is not the same selection.
    let replaced = listing(&["a/model-Q8_0.gguf/model-Q4_K_M.gguf"]);
    assert!(
        resolve(&update, &replaced, None)
            .unwrap_err()
            .is::<Invalid>()
    );

    let pinned = choice(&format!("hf.co/org/Export@{REV}"), &[]);
    assert!(resolve(&pinned.for_update(&saved)?, &moved, None).is_err());
    assert!(pinned.for_update(&updated).is_err());
    let web = "https://huggingface.co/org/Export";
    choice(&format!("{web}/tree/main/a"), &[]).for_update(&saved)?;
    for link in ["blob/main/a", "tree/main/a/model-Q8_0.gguf"] {
        let error = choice(&format!("{web}/{link}"), &[])
            .for_update(&saved)
            .unwrap_err();
        assert!(error.is::<Invalid>(), "{link}: {error}");
    }

    Ok(())
}

#[test]
fn git_gguf_waits_for_preflight_and_reuses_the_verified_body() -> Result<()> {
    let mut metadata = listing(&["tiny.gguf"]);
    metadata["siblings"][0] = json!({
        "rfilename":"tiny.gguf", "size":10, "blobId":"6d11709f721a890b00847327a4d4de74c46b6bc8"
    });
    let listed = |listing: &Value| {
        select("hf.co/org/Export", &[], &mut no_choice, &|url, _| {
            assert!(
                url.starts_with("api/"),
                "transferred weights during selection"
            );
            Ok(serde_json::to_vec(listing)?)
        })
    };
    let (mut manifest, git) = listed(&metadata)?;
    metadata["siblings"][0]["size"] = json!((4 << 20) + 1);
    assert!(listed(&metadata).is_err());
    let mut lfs = listing(&["tiny.gguf"]);
    lfs["siblings"][0]["size"] = json!(u64::MAX);
    lfs["siblings"][0]["lfs"]["size"] = json!(u64::MAX);
    let (bad, kind) = listed(&lfs)?;
    assert!(Candidate::new(bad, kind, None).is_err());
    let temp = tempfile::tempdir()?;
    assert!(manifest.record().is_err());
    let id = git.as_deref().unwrap();
    let origin = &manifest.sources[0];
    let part = &mut manifest.files[0];
    assert!(
        part.read_git(origin, id, &|_, _| Ok(b"Vocabulary".to_vec()))
            .is_err()
    );
    let data = part.read_git(origin, id, &|url, size| {
        assert_eq!(url, format!("org/Export/raw/{REV}/tiny.gguf"));
        assert_eq!(size, 10);
        Ok(b"vocabulary".to_vec())
    })?;
    let inventory = cache::Inventory::new(temp.path());
    let asset = manifest.asset(&manifest.files[0]);
    let result = inventory.author(
        asset.borrowed(),
        Some(&data),
        |file| {
            assert_eq!(std::io::read_to_string(file)?, "vocabulary");
            anyhow::bail!(super::super::Incompatible)
        },
        &|_, _| panic!("invalid file reached the worker"),
        &|| Ok(()),
    );
    assert!(result.err().unwrap().is::<super::super::Incompatible>());
    assert!(records::ids(&inventory.root)?.is_empty());
    Ok(())
}
