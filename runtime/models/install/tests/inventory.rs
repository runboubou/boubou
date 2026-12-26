use super::*;

#[test]
fn linux_combined_inventory_and_host_guards() -> Result<()> {
    let owners = vec![POCKET_SPEECH_PROFILE.to_owned()];
    let mut records = pocket_speech_manifest_fixture();
    records.retain(|record| record["components"] != json!(["stt"]));
    records.push(
        json!({"path": PARAKEET_ASSET, "url": "https://example.invalid/model",
            "size": 1, "sha256": "a".repeat(64), "profiles": owners, "components": ["stt"]}),
    );
    let parse = |values: &[serde_json::Value]| -> Result<Vec<ModelFile>> {
        Ok(serde_json::from_value(json!(values))?)
    };
    let files = parse(&records)?;
    let selected = selected_model_files(&files, &owners, Preparation::LinuxSpeechTranscription)?;
    assert_eq!(selected.len(), 4);
    assert_eq!(selected[3].path, Path::new(PARAKEET_ASSET));
    assert!(selected[..3].iter().all(|f| f.path != selected[3].path));
    let mut with_readme = records.clone();
    let mut readme = records.last().unwrap().clone();
    readme["path"] = json!(Path::new(PARAKEET_ASSET).with_file_name("README.md"));
    with_readme.push(readme);
    let parakeet = |records: &[serde_json::Value]| -> Result<usize> {
        Ok(selected_model_files(&parse(records)?, &owners, Preparation::ParakeetOnly)?.len())
    };
    assert_eq!(parakeet(&with_readme)?, 1);
    with_readme.remove(records.len() - 1);
    assert_eq!(
        parakeet(&with_readme).unwrap_err().to_string(),
        "Missing Parakeet asset"
    );
    with_readme.last_mut().unwrap()["components"] = json!(["stt", "tts"]);
    assert_eq!(
        parakeet(&with_readme).unwrap_err().to_string(),
        "Invalid Parakeet component tags"
    );
    for index in [0, records.len() - 1] {
        let mut missing = records.clone();
        missing.remove(index);
        assert!(
            selected_model_files(
                &parse(&missing)?,
                &owners,
                Preparation::LinuxSpeechTranscription
            )
            .is_err()
        );
        let mut duplicate = records.clone();
        duplicate.push(duplicate[index].clone());
        assert!(
            selected_model_files(
                &parse(&duplicate)?,
                &owners,
                Preparation::LinuxSpeechTranscription
            )
            .is_err()
        );
        let mut forged = records.clone();
        forged[index]["path"] = json!("hub/forged");
        assert!(
            selected_model_files(
                &parse(&forged)?,
                &owners,
                Preparation::LinuxSpeechTranscription
            )
            .is_err()
        );
        let mut wrong = records.clone();
        wrong[index]["components"] = json!(["llm"]);
        assert!(
            selected_model_files(
                &parse(&wrong)?,
                &owners,
                Preparation::LinuxSpeechTranscription
            )
            .is_err()
        );
    }
    let mut extra = records.clone();
    extra.push(json!({"path":"hub/extra", "url":"", "size":1, "sha256":"x", "profiles":owners, "components":["stt"]}));
    assert!(
        selected_model_files(
            &parse(&extra)?,
            &owners,
            Preparation::LinuxSpeechTranscription
        )
        .is_err()
    );
    assert!(
        selected_model_files(
            &files,
            &["other".into()],
            Preparation::LinuxSpeechTranscription
        )
        .is_err()
    );
    check_linux_requirements(
        "2.39",
        "580.65.06",
        Preparation::LinuxSpeechTranscription,
        (2, 39, 0),
        || panic!("driver must not be checked"),
    )?;
    assert!(
        check_linux_requirements(
            "2.39",
            "580.65.06",
            Preparation::LinuxSpeechTranscription,
            (2, 38, 0),
            || panic!("glibc first")
        )
        .is_err()
    );
    let mac = Host::Mac {
        min_macos: "15".into(),
    };
    let linux = Host::Cuda {
        min_nvidia_driver: "580.65.06".into(),
        min_glibc: "2.39".into(),
    };
    assert!(check_selection_host(&mac, Preparation::LinuxSpeechTranscription).is_err());
    check_selection_host(&linux, Preparation::LinuxSpeechTranscription)?;
    assert!(check_selection_host(&linux, Preparation::SpeechTranscription).is_err());
    Ok(())
}

#[test]
fn linux_combined_verifies_both_partitions_offline() -> Result<()> {
    let dir = env::temp_dir().join(format!("boubou-linux-combined-{}", std::process::id()));
    fs::create_dir(&dir)?;
    let result = (|| -> Result<()> {
        let owners = vec![POCKET_SPEECH_PROFILE.to_owned()];
        let mut records = pocket_speech_manifest_fixture();
        records.retain(|record| record["components"] != json!(["stt"]));
        records.push(json!({"path": PARAKEET_ASSET, "url": "https://example.invalid/model",
                "size": 1, "sha256": assets::sha256(&b"a"[..], None)?, "profiles": owners, "components": ["stt"]}));
        let digest = assets::sha256(&b"a"[..], None)?;
        for record in &mut records {
            record["sha256"] = json!(digest);
        }
        let files: Vec<ModelFile> = serde_json::from_value(json!(records))?;
        let selected =
            selected_model_files(&files, &owners, Preparation::LinuxSpeechTranscription)?;
        for file in &selected {
            let path = dir.join(&file.path);
            fs::create_dir_all(path.parent().unwrap())?;
            fs::write(path, b"a")?;
        }
        assert_eq!(
            verified_model_paths(
                &owners,
                &dir,
                &files,
                &selected,
                true,
                Preparation::LinuxSpeechTranscription
            )?
            .len(),
            4
        );
        for index in [0, 3] {
            let path = dir.join(&selected[index].path);
            fs::write(&path, b"b")?;
            assert!(
                verified_model_paths(
                    &owners,
                    &dir,
                    &files,
                    &selected,
                    true,
                    Preparation::LinuxSpeechTranscription
                )
                .is_err()
            );
            fs::remove_file(&path)?;
            assert!(
                verified_model_paths(
                    &owners,
                    &dir,
                    &files,
                    &selected,
                    true,
                    Preparation::LinuxSpeechTranscription
                )
                .is_err()
            );
            fs::write(&path, b"a")?;
        }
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
fn speech_transcription_selection_and_offline_verification() -> Result<()> {
    let dir = env::temp_dir().join(format!("boubou-combined-verified-{}", std::process::id()));
    fs::create_dir(&dir)?;
    let root = dir.join("qwen");
    let result = (|| -> Result<()> {
        let mut records = pocket_speech_manifest_fixture();
        records.extend(whisper_manifest_fixture());
        let digest = assets::sha256(&b"a"[..], None)?;
        for record in &mut records {
            record["sha256"] = json!(digest);
        }
        let parse = |values: &[serde_json::Value]| -> Result<Vec<ModelFile>> {
            Ok(serde_json::from_value(json!(values))?)
        };
        let files = parse(&records)?;
        let owners = vec![POCKET_SPEECH_PROFILE.to_owned()];
        let whisper_owners = vec![WHISPER_PROFILE.to_owned()];
        let pocket = selected_model_files(&files, &owners, Preparation::PocketSpeech)?;
        let whisper = selected_model_files(&files, &whisper_owners, Preparation::WhisperOnly)?;
        let combined = selected_model_files(&files, &owners, Preparation::SpeechTranscription)?;
        assert_eq!(pocket.len(), 3);
        assert_eq!(whisper.len(), 10);
        assert_eq!(combined.len(), 13);
        assert!(
            combined[..3]
                .iter()
                .zip(&pocket)
                .all(|(a, b)| std::ptr::eq(*a, *b))
        );
        assert!(
            combined[3..]
                .iter()
                .zip(&whisper)
                .all(|(a, b)| std::ptr::eq(*a, *b))
        );
        assert!(
            pocket
                .iter()
                .all(|a| whisper.iter().all(|b| a.path != b.path))
        );
        for bad in [
            vec![],
            vec![WHISPER_PROFILE.to_owned()],
            vec![owners[0].clone(), "other".into()],
        ] {
            assert!(selected_model_files(&files, &bad, Preparation::SpeechTranscription).is_err());
        }
        for index in [0, pocket_speech_manifest_fixture().len()] {
            let mut missing = records.clone();
            missing.remove(index);
            assert!(
                selected_model_files(&parse(&missing)?, &owners, Preparation::SpeechTranscription)
                    .is_err()
            );
            let mut wrong_tag = records.clone();
            wrong_tag[index]["components"] = json!(["llm"]);
            assert!(
                selected_model_files(
                    &parse(&wrong_tag)?,
                    &owners,
                    Preparation::SpeechTranscription
                )
                .is_err()
            );
            let mut duplicate = records.clone();
            duplicate.push(duplicate[index].clone());
            assert!(
                selected_model_files(
                    &parse(&duplicate)?,
                    &owners,
                    Preparation::SpeechTranscription
                )
                .is_err()
            );
        }
        for (owner, component) in [(POCKET_SPEECH_PROFILE, "tts"), (WHISPER_PROFILE, "stt")] {
            let mut extra = records.clone();
            extra.push(json!({
                "path": format!("hub/extra/{component}"), "url": "", "size": 0, "sha256": "",
                "profiles": [owner], "components": [component]
            }));
            assert!(
                selected_model_files(&parse(&extra)?, &owners, Preparation::SpeechTranscription)
                    .is_err()
            );
        }
        for file in &combined {
            let path = root.join(&file.path);
            fs::create_dir_all(path.parent().unwrap())?;
            fs::write(path, b"a")?;
        }
        prefetch_models(&combined, &root, true)?;
        let verify = || {
            verified_model_paths(
                &owners,
                &root,
                &files,
                &combined,
                true,
                Preparation::SpeechTranscription,
            )
        };
        let paths = verify()?;
        assert_eq!(
            paths,
            combined.iter().map(|f| f.path.clone()).collect::<Vec<_>>()
        );
        for file in files
            .iter()
            .filter(|file| !combined.iter().any(|f| std::ptr::eq(*f, *file)))
        {
            assert!(!root.join(&file.path).exists());
        }
        for index in [0, 3] {
            fs::write(root.join(&paths[index]), b"b")?;
            assert!(verify().is_err());
            fs::write(root.join(&paths[index]), b"a")?;
            fs::remove_file(root.join(&paths[index]))?;
            assert!(verify().is_err());
            fs::write(root.join(&paths[index]), b"a")?;
        }
        Ok(())
    })();
    fs::remove_dir_all(dir)?;
    result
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
    check_selection_host(&mac, Preparation::PocketSpeech)?;
    check_selection_host(&mac, Preparation::SpeechTranscription)?;
    check_selection_host(&mac, Preparation::Full)?;
    check_selection_host(&cuda, Preparation::Full)?;
    assert!(check_selection_host(&cuda, Preparation::WhisperOnly).is_err());
    check_selection_host(&cuda, Preparation::PocketSpeech)?;
    assert!(check_selection_host(&cuda, Preparation::SpeechTranscription).is_err());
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
