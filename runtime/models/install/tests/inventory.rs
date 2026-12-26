use super::*;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn the_speech_lock_deadline_only_applies_while_waiting() -> Result<()> {
    if crate::test_support::passed_alone() {
        return Ok(());
    }
    let cache = env::temp_dir().join(format!("boubou-speech-lock-{}", std::process::id()));
    let inventory = Inventory::new(&cache);
    let prepare = || {
        inventory
            .speech_files(
                &crate::models::catalog::POCKET,
                true,
                std::time::Duration::ZERO,
                &|| Ok(()),
            )
            .unwrap_err()
    };
    let held = assets::preparation_lock(&cache.join("qwen"))?;
    assert!(matches!(
        prepare().downcast_ref(),
        Some(crate::workers::pool::Unavailable::Busy)
    ));
    drop(held);
    assert!(matches!(
        prepare().downcast_ref(),
        Some(crate::tts::SpeechError::MissingFiles)
    ));
    fs::remove_dir_all(cache)?;
    Ok(())
}

#[test]
fn linux_verifies_only_the_requested_component_offline() -> Result<()> {
    let dir = env::temp_dir().join(format!("boubou-linux-files-{}", std::process::id()));
    fs::create_dir(&dir)?;
    let result = (|| -> Result<()> {
        let owners = vec![POCKET_SPEECH_PROFILE.to_owned()];
        let mut records = pocket_speech_manifest_fixture();
        records.retain(|record| record["components"] != json!(["stt"]));
        records.push(
            json!({"path": PARAKEET_ASSET, "url": "https://example.invalid/model",
            "size": 1, "profiles": owners, "components": ["stt"]}),
        );
        let digest = assets::sha256(&b"a"[..], None)?;
        for record in &mut records {
            record["sha256"] = json!(digest);
        }
        let files: Vec<ModelFile> = serde_json::from_value(json!(records))?;
        let verify = |mode| {
            let selected = selected_model_files(&files, &owners, mode)?;
            verified_model_paths(&owners, &dir, &files, &selected, true, mode)
        };
        let path = dir.join(PARAKEET_ASSET);
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(&path, b"a")?;
        assert_eq!(
            verify(Preparation::ParakeetOnly)?,
            [PathBuf::from(PARAKEET_ASSET)]
        );
        assert!(verify(Preparation::PocketSpeech).is_err());
        for file in selected_model_files(&files, &owners, Preparation::PocketSpeech)? {
            let path = dir.join(&file.path);
            fs::create_dir_all(path.parent().unwrap())?;
            fs::write(path, b"a")?;
        }
        fs::write(&path, b"b")?;
        assert!(verify(Preparation::ParakeetOnly).is_err());
        assert_eq!(verify(Preparation::PocketSpeech)?.len(), 3);
        fs::remove_file(path)?;
        assert!(verify(Preparation::ParakeetOnly).is_err());
        Ok(())
    })();
    fs::remove_dir_all(dir)?;
    result
}

fn pocket_speech_manifest_fixture() -> Vec<serde_json::Value> {
    let root = "hub/models--kyutai--pocket-tts-without-voice-cloning/snapshots";
    let latest = "a7056f505a4a8ca72d8b5fb1440071d6f1a35739";
    let tokenizer = "00eac05ed3d16bdc3f6b5d598874019c34a89214";
    let paths = [
        format!("{root}/{latest}/languages/english_2026-10/model.safetensors"),
        format!("{root}/{latest}/languages/english_2026-10/embeddings/alba.safetensors"),
        format!("{root}/{tokenizer}/languages/english_2026-09/tokenizer.json"),
    ];
    let mut records: Vec<_> = paths
        .into_iter()
        .map(|path| {
            json!({
                "path": path, "url": "https://example.invalid/file", "size": 1, "sha256": "fake",
                "profiles": [POCKET_SPEECH_PROFILE], "components": ["tts"]
            })
        })
        .collect();
    for (path, components) in [
        ("license", json!(null)),
        ("stt", json!(["stt"])),
        ("llm", json!(["llm"])),
    ] {
        records.push(json!({
                "path": format!("{root}/{latest}/{path}"), "url": "https://example.invalid/file", "size": 1, "sha256": "fake",
                "profiles": [POCKET_SPEECH_PROFILE], "components": components
            }));
    }
    records
}

#[test]
fn pocket_speech_selection_is_exact_and_fail_closed() -> Result<()> {
    let records = pocket_speech_manifest_fixture();
    let owners = vec![POCKET_SPEECH_PROFILE.to_owned()];
    let parse = |values: &[serde_json::Value]| -> Result<Vec<ModelFile>> {
        Ok(serde_json::from_value(json!(values))?)
    };
    let files = parse(&records)?;
    let selected = selected_model_files(&files, &owners, Preparation::PocketSpeech)?;
    assert_eq!(selected.len(), 3);
    assert!(
        selected
            .iter()
            .zip(&files[..3])
            .all(|(a, b)| std::ptr::eq(*a, b))
    );
    let full = selected_model_files(&files, &owners, Preparation::Full)?;
    assert_eq!(full.len(), records.len());

    for bad in [
        vec![],
        vec!["other".into()],
        vec![owners[0].clone(), "other".into()],
    ] {
        assert!(selected_model_files(&files, &bad, Preparation::PocketSpeech).is_err());
    }
    let rejects = |values: &[serde_json::Value]| -> Result<()> {
        assert!(selected_model_files(&parse(values)?, &owners, Preparation::PocketSpeech).is_err());
        Ok(())
    };
    let mut changed = records.clone();
    changed.remove(0);
    rejects(&changed)?;
    let mut changed = records.clone();
    changed[0]["profiles"] = json!(["other"]);
    rejects(&changed)?;
    for tags in [
        json!(null),
        json!("tts"),
        json!(["tts", "stt"]),
        json!(["stt"]),
    ] {
        let mut changed = records.clone();
        changed[0]["components"] = tags;
        rejects(&changed)?;
    }
    let mut changed = records.clone();
    changed[0].as_object_mut().unwrap().remove("components");
    rejects(&changed)?;
    let mut changed = records.clone();
    changed.push(changed[0].clone());
    rejects(&changed)?;
    let mut changed = records.clone();
    changed.push(json!({
        "path": "hub/other/unexpected", "url": "", "size": 0, "sha256": "",
        "profiles": [POCKET_SPEECH_PROFILE], "components": ["tts"]
    }));
    rejects(&changed)?;
    Ok(())
}

#[test]
fn pocket_speech_verified_paths_reject_missing_and_corrupt_assets() -> Result<()> {
    let dir = env::temp_dir().join(format!("boubou-pocket-verified-{}", std::process::id()));
    fs::create_dir(&dir)?;
    let root = dir.join("qwen");
    let result = (|| -> Result<()> {
        let mut records = pocket_speech_manifest_fixture();
        let digest = assets::sha256(&b"a"[..], None)?;
        for record in &mut records {
            record["sha256"] = json!(digest);
        }
        let files: Vec<ModelFile> = serde_json::from_value(json!(records))?;
        let owners = vec![POCKET_SPEECH_PROFILE.to_owned()];
        let selected = selected_model_files(&files, &owners, Preparation::PocketSpeech)?;
        for file in &selected {
            let path = root.join(&file.path);
            fs::create_dir_all(path.parent().unwrap())?;
            fs::write(path, b"a")?;
        }
        prefetch_models(&selected, &root, true)?;
        let verify = || {
            verified_model_paths(
                &owners,
                &root,
                &files,
                &selected,
                true,
                Preparation::PocketSpeech,
            )
        };
        let paths = verify()?;
        assert_eq!(paths.len(), 3);
        assert_eq!(
            paths,
            selected
                .iter()
                .map(|file| file.path.clone())
                .collect::<Vec<_>>()
        );
        fs::write(root.join(&paths[0]), b"b")?;
        assert!(verify().is_err());
        fs::write(root.join(&paths[0]), b"a")?;
        fs::remove_file(root.join(&paths[1]))?;
        assert!(verify().is_err());
        Ok(())
    })();
    fs::remove_dir_all(dir)?;
    result
}

fn whisper_manifest_fixture() -> Vec<serde_json::Value> {
    let owners = ["qwen3-tts:0.6b-customvoice-whisper", "qwen3-tts:clone"];
    let repos: [(&str, &str, &[&str]); 2] = [
        (
            "models--mlx-community--whisper-large-v3-turbo",
            "a4aaeec0636e6fef84abdcbe3544cb2bf7e9f6fb",
            &["config.json", "weights.safetensors"],
        ),
        (
            "models--openai--whisper-large-v3",
            "06f233fe06e710322aca913c1bc4249a0d71fce1",
            &[
                "added_tokens.json",
                "merges.txt",
                "normalizer.json",
                "preprocessor_config.json",
                "special_tokens_map.json",
                "tokenizer.json",
                "tokenizer_config.json",
                "vocab.json",
            ],
        ),
    ];
    let mut files = Vec::new();
    for (repo, revision, names) in repos {
        for name in names {
            files.push(json!({
                "path": format!("hub/{repo}/snapshots/{revision}/{name}"),
                "url": "https://example.invalid/file", "size": 1, "sha256": "fake",
                "profiles": owners, "components": ["stt"]
            }));
        }
        files.push(json!({
            "path": format!("hub/{repo}/snapshots/{revision}/README.md"),
            "url": "https://example.invalid/readme", "size": 1, "sha256": "fake",
            "profiles": owners
        }));
    }
    for component in ["tts", "llm"] {
        files.push(json!({
            "path": format!("hub/models--other/snapshots/revision/{component}"),
            "url": "https://example.invalid/file", "size": 1, "sha256": "fake",
            "profiles": owners, "components": [component]
        }));
    }
    files
}

#[test]
fn whisper_inventory_selection_is_pin_bounded_and_fail_closed() -> Result<()> {
    let owner = "qwen3-tts:0.6b-customvoice-whisper".to_owned();
    let owners = vec![owner.clone()];
    let records = whisper_manifest_fixture();
    let parse = |values: &[serde_json::Value]| -> Result<Vec<ModelFile>> {
        Ok(serde_json::from_value(json!(values))?)
    };
    let files = parse(&records)?;
    let expected: Vec<_> = files
        .iter()
        .filter(|f| f.components.as_ref() == Some(&json!(["stt"])))
        .collect();
    let selected = selected_model_files(&files, &owners, Preparation::WhisperOnly)?;
    assert_eq!(selected.len(), 10);
    assert!(
        selected
            .iter()
            .zip(&expected)
            .all(|(a, b)| std::ptr::eq(*a, *b))
    );

    for bad_owners in [
        vec![],
        vec!["other".to_owned()],
        vec![owner.clone(), "other".to_owned()],
    ] {
        assert!(selected_model_files(&files, &bad_owners, Preparation::WhisperOnly).is_err());
    }

    let mut legacy = records.clone();
    for (i, value) in [
        json!(null),
        json!("stt"),
        json!({"stt": true}),
        json!([1, false]),
    ]
    .into_iter()
    .enumerate()
    {
        legacy[i]["components"] = value;
    }
    legacy[4].as_object_mut().unwrap().remove("components");
    let legacy = parse(&legacy)?;
    let all = selected_model_files(&legacy, &owners, Preparation::Full)?;
    assert_eq!(all.len(), legacy.len());
    assert!(all.iter().zip(&legacy).all(|(a, b)| std::ptr::eq(*a, b)));

    let rejects = |values: &[serde_json::Value]| -> Result<()> {
        assert!(selected_model_files(&parse(values)?, &owners, Preparation::WhisperOnly).is_err());
        Ok(())
    };
    let mut changed = records.clone();
    changed.remove(0);
    rejects(&changed)?;
    let mut changed = records.clone();
    changed[0]["profiles"] = json!(["other"]);
    rejects(&changed)?;
    let mut changed = records.clone();
    changed[0].as_object_mut().unwrap().remove("components");
    rejects(&changed)?;
    for tag in [
        json!(null),
        json!("stt"),
        json!({"stt": true}),
        json!([1, false]),
    ] {
        let mut changed = records.clone();
        changed[0]["components"] = tag;
        rejects(&changed)?;
    }
    let mut changed = records.clone();
    changed.push(changed[0].clone());
    rejects(&changed)?;
    let mut changed = records.clone();
    let mut untagged = changed[0].clone();
    untagged.as_object_mut().unwrap().remove("components");
    changed.push(untagged);
    rejects(&changed)?;
    let mut changed = records.clone();
    let mut mixed = changed[0].clone();
    mixed["components"] = json!(["stt", "tts"]);
    changed.push(mixed);
    rejects(&changed)?;
    for (index, revision) in [
        (0, "a4aaeec0636e6fef84abdcbe3544cb2bf7e9f6fb"),
        (3, "06f233fe06e710322aca913c1bc4249a0d71fce1"),
    ] {
        let mut changed = records.clone();
        changed[index]["path"] = json!(
            changed[index]["path"]
                .as_str()
                .unwrap()
                .replace(revision, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",)
        );
        rejects(&changed)?;
    }
    let mut changed = records.clone();
    changed[0]["path"] = json!(format!("{}/extra", changed[0]["path"].as_str().unwrap()));
    rejects(&changed)?;
    let mut changed = records.clone();
    changed[0]["path"] = json!(
        changed[0]["path"]
            .as_str()
            .unwrap()
            .replacen("hub/", "hub//", 1)
    );
    rejects(&changed)?;
    let mut changed = records.clone();
    changed.push(json!({
        "path": "hub/models--other/snapshots/revision/extra",
        "url": "", "size": 0, "sha256": "", "profiles": [owner], "components": ["stt"]
    }));
    rejects(&changed)?;
    Ok(())
}

#[test]
fn whisper_selection_requires_a_mac_runner_manifest() -> Result<()> {
    let mac = Host::Mac {
        min_macos: "15".into(),
    };
    let cuda = Host::Cuda {
        min_nvidia_driver: "1".into(),
        min_glibc: "1".into(),
    };
    check_selection_host(&mac, Preparation::WhisperOnly)?;
    assert!(check_selection_host(&mac, Preparation::PocketSpeech).is_err());
    check_selection_host(&mac, Preparation::Full)?;
    check_selection_host(&cuda, Preparation::Full)?;
    assert!(check_selection_host(&cuda, Preparation::WhisperOnly).is_err());
    check_selection_host(&cuda, Preparation::PocketSpeech)?;
    Ok(())
}

#[test]
fn whisper_verified_paths_use_only_the_pinned_selection() -> Result<()> {
    let dir = env::temp_dir().join(format!("boubou-whisper-verified-{}", std::process::id()));
    fs::create_dir(&dir)?;
    let root = dir.join("qwen");
    let result = (|| -> Result<()> {
        let mut records = whisper_manifest_fixture();
        let digest = assets::sha256(&b"a"[..], None)?;
        for record in &mut records {
            record["sha256"] = json!(digest);
        }
        let files: Vec<ModelFile> = serde_json::from_value(json!(records))?;
        let owners = vec!["qwen3-tts:0.6b-customvoice-whisper".to_owned()];
        let selected = selected_model_files(&files, &owners, Preparation::WhisperOnly)?;
        for file in &selected {
            let path = root.join(&file.path);
            fs::create_dir_all(path.parent().unwrap())?;
            fs::write(path, b"a")?;
        }

        prefetch_models(&selected, &root, true)?;
        let paths = verified_model_paths(
            &owners,
            &root,
            &files,
            &selected,
            true,
            Preparation::WhisperOnly,
        )?;
        let expected: Vec<_> = selected.iter().map(|file| file.path.clone()).collect();
        assert_eq!(paths, expected);
        assert_eq!(paths.len(), 10);
        for file in files
            .iter()
            .filter(|file| !selected.iter().any(|f| std::ptr::eq(*f, *file)))
        {
            assert!(!root.join(&file.path).exists());
        }
        assert!(
            verified_model_paths(&owners, &root, &files, &selected, true, Preparation::Full)?
                .is_empty()
        );
        fs::write(root.join(&paths[0]), b"b")?;
        assert!(
            verified_model_paths(
                &owners,
                &root,
                &files,
                &selected,
                true,
                Preparation::WhisperOnly
            )
            .is_err()
        );
        Ok(())
    })();
    fs::remove_dir_all(dir)?;
    result
}
