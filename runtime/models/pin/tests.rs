use super::*;

// This is also the example in the public format description.
const JSON: &str = r#"{"reader":"silero","variant":"16k","sources":[{"repo":"strangelab/silero-vad-v6.3-16k-onnx-fp16-storage","revision":"e6f14c1fb51af4e484883ec4d4c08aab876d69a8"}],"files":[{"role":"graph","source":0,"path":"silero_vad.onnx","size":635493,"sha256":"bbf0c02927ad1911d48a6e47743559487a70a156c005ef7c45b83e3621eee1cf"}],"voices":[]}"#;
const ID: &str = "bd1.5ANTF3Svap0w_7fe-6B1cv2gSsKkC9aAmT-PZPXok2c";
const PIN: &str = "bb1.eyJyZWFkZXIiOiJzaWxlcm8iLCJ2YXJpYW50IjoiMTZrIiwic291cmNlcyI6W3sicmVwbyI6InN0cmFuZ2VsYWIvc2lsZXJvLXZhZC12Ni4zLTE2ay1vbm54LWZwMTYtc3RvcmFnZSIsInJldmlzaW9uIjoiZTZmMTRjMWZiNTFhZjRlNDg0ODgzZWM0ZDRjMDhhYWI4NzZkNjlhOCJ9XSwiZmlsZXMiOlt7InJvbGUiOiJncmFwaCIsInNvdXJjZSI6MCwicGF0aCI6InNpbGVyb192YWQub25ueCIsInNpemUiOjYzNTQ5Mywic2hhMjU2IjoiYmJmMGMwMjkyN2FkMTkxMWQ0OGE2ZTQ3NzQzNTU5NDg3YTcwYTE1NmMwMDVlZjdjNDViODNlMzYyMWVlZTFjZiJ9XSwidm9pY2VzIjpbXX0";

#[test]
fn published_vector_round_trips_and_only_repinned_revisions_move() -> Result<()> {
    let mut manifest: Manifest = serde_json::from_str(JSON)?;
    let record = manifest.record()?;
    assert_eq!(record.id, ID);
    assert_eq!(record.pin, PIN);
    assert_eq!(record, Record::from_pin(PIN)?);
    assert_eq!(serde_json::to_string(&record.manifest()?)?, JSON);
    assert_eq!(format!("{record:?}"), ID);
    manifest.sources[0].revision = "1".repeat(40);
    let moved = manifest.record()?;
    assert_ne!(moved.id, ID);
    assert_eq!(moved.manifest()?.files, record.manifest()?.files);
    assert!(
        Record {
            pin: moved.pin,
            ..record
        }
        .manifest()
        .is_err()
    );
    Ok(())
}

#[test]
fn only_one_encoding_identifies_a_manifest() -> Result<()> {
    for changed in [
        format!("{JSON}\n"),
        JSON.replace(
            r#""reader":"silero","variant":"16k""#,
            r#""variant":"16k","reader":"silero""#,
        ),
        JSON.replace("silero_vad.onnx", r#"silero\u005fvad.onnx"#),
        JSON.replace(r#""voices":[]"#, r#""voices":[],"voices":[]"#),
        JSON.replace(r#""voices":[]"#, r#""voices":[],"url":"ignored""#),
    ] {
        assert!(Record::from_pin(&format!("bb1.{}", B64.encode(changed))).is_err());
    }
    for pin in [
        format!("{PIN}="),
        PIN.replace("bb1.", "bb2."),
        "a".repeat(MAX_PIN + 1),
    ] {
        assert!(Record::from_pin(&pin).is_err());
    }
    let record = Record::from_pin(PIN)?;
    let mut file = serde_json::to_vec(&record)?;
    file.resize(MAX_RECORD, b' ');
    assert_eq!(Record::parse(&file)?, record);
    file.push(b'\n');
    assert!(Record::parse(&file).is_err());
    assert_eq!(MAX_PIN, 65_470);
    Ok(())
}

#[test]
fn a_digest_cannot_authorize_an_unknown_reader_or_change_local_limits() -> Result<()> {
    let base: Manifest = serde_json::from_str(JSON)?;
    let mut other = base.clone();
    other.variant = "32k".into();
    assert!(other.record().unwrap_err().is::<Incompatible>());
    for edit in [
        (|m: &mut Manifest| m.sources[0].repo = "https://another.host/a/b".into())
            as fn(&mut Manifest),
        |m| m.sources[0].revision = "main".into(),
        |m| m.files[0].path = "../model.onnx".into(),
        |m| m.files[0].source = usize::MAX,
        |m| m.files[0].role = "weights".into(),
        |m| m.files[0].sha256 = "x".repeat(64),
        |m| m.files[0].size = 4 * MIB + 1,
        |m| m.voices.push("Other".into()),
    ] {
        let mut invalid = base.clone();
        edit(&mut invalid);
        assert!(invalid.record().is_err());
    }
    Ok(())
}

#[test]
fn speaker_labels_and_files_pair_in_order() -> Result<()> {
    let mut m = phonon();
    m.sources.push(Origin {
        repo: "demo/voices".into(),
        revision: "a".repeat(40),
    });
    for (role, path) in [
        ("index", "voices.jsonl"),
        ("voice", "voices/a.safetensors"),
        ("voice", "voices/b.safetensors"),
    ] {
        m.files.push(Part {
            role: role.into(),
            source: 1,
            path: path.into(),
            size: 1,
            sha256: "b".repeat(64),
        });
    }
    m.voices = vec![" My voice ".into(), "音色".into()];
    let one = m.record()?;
    assert_eq!(one.manifest()?.voices, m.voices);
    m.voices.swap(0, 1);
    assert_ne!(m.record()?.id, one.id);
    for bad in ["音色", " ", "First\nSecond", "\u{202e}"] {
        m.voices[1] = bad.into();
        assert!(m.record().is_err());
    }
    m = one.manifest()?;
    m.files[3].source = 0;
    assert!(m.record().is_err());
    m.files.swap(3, 4);
    assert!(m.record().is_err());
    Ok(())
}

#[test]
fn unsuffixed_whisper_selects_f16_only() {
    assert_eq!(whisper_export("repo/ggml-base.bin"), Some(("base", 1)));
    assert_eq!(whisper_export("ggml-tiny-q8_0.bin"), Some(("tiny", 7)));
    assert_eq!(whisper_export("ggml-base.en.bin"), None);
}

#[test]
fn gguf_preflight_binds_the_selected_recipe_and_padded_context() -> Result<()> {
    let mut m = crate::test_support::gguf();
    let model = m.record()?.model(None, None)?;
    let Model::Generation(llm) = &model else {
        panic!()
    };
    assert!(!llm.supports_tools());
    assert_eq!(llm.defaults.total, 8192);
    assert_eq!(model.peak_for(8193), model.peak_for(8448));
    assert_eq!(
        model.peak_for(8193) - model.peak(),
        256 * (32768 + 128 * 4 * 66)
    );
    m.variant = m.variant.replace(":131072:", ":1024:");
    let Model::Generation(small) = m.record()?.model(None, None)? else {
        panic!()
    };
    assert_eq!(small.defaults.total, 1024);
    assert_eq!(small.defaults.output, Some(512));
    m.files[0].path = "model-Q5_K_M.gguf".into();
    assert!(m.record().is_err());
    m.files[0].path = "model-UD-Q4_K_M.gguf".into();
    m.reader = "qwen35".into();
    m.variant = "2b".into();
    assert!(m.record().is_ok());
    Ok(())
}
