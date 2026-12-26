use super::*;

#[test]
fn a_file_missing_offline_names_one_step() -> Result<()> {
    let dir = env::temp_dir().join(format!("boubou-offline-{}", std::process::id()));
    let root = dir.join("qwen");
    fs::create_dir_all(&root)?;
    let file = serde_json::json!([{
        "profile": "test:1b",
        "path": "hub/models--x/snapshots/a/w.bin",
        "size": 1,
        "sha256": assets::sha256(&b"a"[..], None)?,
        "url": "https://example.invalid/w.bin",
    }]);
    fs::write(dir.join("models.json"), file.to_string())?;
    let voices = Voices::default();
    let files = model_files("test:1b", &dir)?;
    let owner_ids = owners("test:1b", &voices);
    let selected: Vec<_> = files
        .iter()
        .filter(|f| applies_to_any(f, &owner_ids))
        .collect();
    let prepare = |offline| verified_models(&owner_ids, &root, &files, &selected, offline);
    let step = "Cannot prepare test:1b offline. Run it once without --offline: ";
    let message = format!("{:#}", prepare(true).unwrap_err());
    assert!(message.starts_with(step), "{message}");
    assert!(message.contains("offline mode"), "{message}");
    assert_eq!(message.matches("Run ").count(), 1, "{message}");
    let weights = root.join("hub/models--x/snapshots/a/w.bin");
    fs::create_dir_all(weights.parent().unwrap())?;
    fs::write(&weights, b"b")?;
    assert!(format!("{:#}", prepare(true).unwrap_err()).starts_with(step));
    fs::write(&weights, b"a")?;
    prepare(true)?;
    // A file no download removes keeps its own step.
    let stray = weights.with_file_name("stray");
    fs::write(&stray, b"a")?;
    let kept = format!("{:#}", prepare(true).unwrap_err());
    assert!(
        kept.contains("Remove") && !kept.contains("without --offline"),
        "{kept}"
    );
    fs::remove_file(&stray)?;
    // Checking the cache in place keeps its own step.
    fs::remove_file(&weights)?;
    let checked = format!(
        "{:#}",
        model_assets("test:1b", &root, &dir, None).unwrap_err()
    );
    assert!(
        checked.starts_with("Run `") && checked.contains("pull test:1b"),
        "{checked}"
    );
    fs::remove_dir_all(&dir)?;
    Ok(())
}

#[test]
fn online_preparation_errors_and_a_bundled_runner_keep_their_own_step() {
    let error = missing("test:1b", false, anyhow::anyhow!("network down"));
    assert_eq!(format!("{error:#}"), "network down");
    let runner: Runner = serde_json::from_value(serde_json::json!({
        "sha256": "0".repeat(64),
        "tree_sha256": "0".repeat(64),
        "size": 1,
        "min_nvidia_driver": "1",
        "min_glibc": "1",
    }))
    .unwrap();
    let dir = env::temp_dir().join(format!("boubou-bundled-{}", std::process::id()));
    let error = archive(&runner, &dir, &dir.join("engine"), true).unwrap_err();
    assert!(format!("{error:#}").ends_with("Reinstall the package."));
}

#[test]
fn decision_prompts_stay_on_the_packaged_language_model() {
    assert!(uses_packaged_llm(&["--stt".into(), "whisper".into()]));
    for arg in [
        "--llm-backend",
        "--model_name",
        "--responses_api_base_url",
        "--responses-api-base-url=custom",
        "--responses_api_base",
        "--responses_api_stream",
    ] {
        assert!(!uses_packaged_llm(&[arg.into(), "custom".into()]));
    }
}

#[test]
fn decision_package_is_separate_pinned_and_verified_offline() -> Result<()> {
    let cache = env::temp_dir().join(format!("boubou-action-{}", std::process::id()));
    let root = cache.join("qwen");
    let (snapshot, mut files) = decision_files();
    let weights = files
        .iter()
        .find(|f| f.path.ends_with("model.safetensors"))
        .unwrap();
    assert_eq!(
        weights.sha256,
        "0316e1504c416857f6a9035da56e2c283d7a34c488b0313c74d905be80c5e936"
    );
    assert_eq!(files.len(), 9);
    assert_eq!(decision_part(&cache).files.len(), files.len());
    assert!(!root.exists());
    assert!(prepare_decision(&cache, true).is_err());
    // Exercise the same snapshot and digest checks with a tiny synthetic file for each entry.
    fs::create_dir_all(root.join(&snapshot))?;
    for file in &mut files {
        assert_eq!(file.path.parent(), Some(snapshot.as_path()));
        assert!(file.url.contains(decision::package().revision.as_str()));
        file.size = 1;
        file.sha256 = assets::sha256(&b"a"[..], None)?;
        fs::write(root.join(&file.path), b"a")?;
    }
    let check = || verify_files("action-decider", &root, &files, Some(true));
    check()?;
    let extra = root.join(&snapshot).join("extra");
    fs::write(&extra, b"a")?;
    assert!(check().is_err());
    fs::remove_file(extra)?;
    fs::write(root.join(&files[0].path), b"b")?;
    assert!(check().is_err());
    fs::remove_dir_all(&cache)?;
    Ok(())
}

#[test]
fn one_manifest_preserves_owner_selection_and_snapshot_checks() -> Result<()> {
    let dir = env::temp_dir().join(format!("boubou-owner-snapshot-{}", std::process::id()));
    let root = dir.join("qwen");
    let snapshot = "hub/models--x/snapshots/a";
    fs::create_dir(&dir)?;
    fs::create_dir_all(root.join(snapshot))?;
    let digest = assets::sha256(&b"a"[..], None)?;
    let file = |name: &str, ownership: serde_json::Value| {
        let mut item = serde_json::json!({
            "path": format!("{snapshot}/{name}"),
            "url": format!("https://example.invalid/{name}"),
            "size": 1,
            "sha256": digest,
        });
        item.as_object_mut()
            .unwrap()
            .extend(ownership.as_object().unwrap().clone());
        item
    };
    let manifest = serde_json::json!([
        file("main", serde_json::json!({"profile": "main"})),
        file("reader", serde_json::json!({"profiles": ["reader"]})),
        file("other", serde_json::json!({"profile": "other"})),
        file("shared", serde_json::json!({})),
    ]);
    fs::write(dir.join("models.json"), manifest.to_string())?;
    for name in ["main", "reader", "other", "shared"] {
        fs::write(root.join(snapshot).join(name), b"a")?;
    }
    let result = (|| -> Result<()> {
        let files = model_files("main", &dir)?;
        let owner_ids = vec!["main".to_owned(), "reader".to_owned()];
        let selected: Vec<_> = files
            .iter()
            .filter(|file| applies_to_any(file, &owner_ids))
            .map(|file| file.path.file_name().unwrap().to_str().unwrap())
            .collect();
        assert_eq!(selected, ["main", "reader", "shared"]);
        fs::remove_file(dir.join("models.json"))?;
        let selected: Vec<_> = files
            .iter()
            .filter(|f| applies_to_any(f, &owner_ids))
            .collect();
        verified_models(&owner_ids, &root, &files, &selected, true)?;

        fs::write(root.join(snapshot).join("reader"), b"b")?;
        assert!(verified_models(&owner_ids, &root, &files, &selected, true).is_err());
        fs::write(root.join(snapshot).join("reader"), b"a")?;
        let missing = vec!["main".to_owned(), "absent".to_owned()];
        let error = verified_models(&missing, &root, &files, &selected, true).unwrap_err();
        assert_eq!(error.to_string(), "Missing modular model profile absent");
        Ok(())
    })();
    fs::remove_dir_all(dir)?;
    result
}

#[test]
fn selected_model_files_are_prefetched_and_verified_without_other_assets() -> Result<()> {
    let dir = env::temp_dir().join(format!("boubou-model-selection-{}", std::process::id()));
    fs::create_dir(&dir)?;
    let root = dir.join("qwen");
    let (url, server) = crate::test_support::serve_sequence(&[
        "HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nfirst!",
        "HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nsecond",
    ]);
    let base = url.strip_suffix("/weights").unwrap();
    let snapshot = "hub/models--whisper/snapshots/revision";
    let entries = [
        ("whisper-config", b"first!" as &[u8]),
        ("whisper-weights", b"second"),
        ("tts", b"unused"),
        ("llm", b"unused"),
    ];
    let files: Vec<ModelFile> = entries
        .iter()
        .map(|(name, bytes)| {
            Ok(ModelFile {
                path: Path::new(snapshot).join(name),
                url: format!("{base}/{name}"),
                size: bytes.len() as u64,
                sha256: assets::sha256(*bytes, None)?,
                profile: Some("main".to_owned()),
                profiles: vec![],
                components: None,
            })
        })
        .collect::<Result<_>>()?;
    let owners = vec!["main".to_owned()];
    let selected: Vec<_> = files
        .iter()
        .filter(|f| {
            matches!(
                f.path.file_name().unwrap().to_str().unwrap(),
                "whisper-config" | "whisper-weights"
            )
        })
        .collect();
    let result = (|| -> Result<()> {
        prefetch_models(&selected, &root, false)?;
        verified_models(&owners, &root, &files, &selected, false)?;
        let requests = server.join().unwrap();
        let requests: Vec<_> = requests
            .lines()
            .filter(|line| line.starts_with("GET "))
            .collect();
        assert_eq!(
            requests,
            [
                "GET /whisper-config HTTP/1.1",
                "GET /whisper-weights HTTP/1.1"
            ]
        );
        assert_eq!(fs::read(root.join(&files[0].path))?, b"first!");
        assert_eq!(fs::read(root.join(&files[1].path))?, b"second");
        assert!(!root.join(&files[2].path).exists());
        assert!(!root.join(&files[3].path).exists());

        prefetch_models(&selected, &root, true)?;
        verified_models(&owners, &root, &files, &selected, true)?;
        fs::write(root.join(&files[2].path), b"keep")?;
        verified_models(&owners, &root, &files, &selected, true)?;
        assert_eq!(fs::read(root.join(&files[2].path))?, b"keep");
        let error = verified_models(&owners, &root, &files, &[], true).unwrap_err();
        assert!(error.to_string().contains("contains no snapshots"));
        fs::write(root.join(&files[0].path), b"broken")?;
        assert!(verified_models(&owners, &root, &files, &selected, true).is_err());
        Ok(())
    })();
    fs::remove_dir_all(dir)?;
    result
}

#[test]
fn asset_ownership_accepts_legacy_and_grouped_profiles() {
    let file = |ownership: &str| {
        serde_json::from_str::<ModelFile>(&format!(
                r#"{{"path":"hub/config.json","url":"https://example.invalid/config.json","size":1,"sha256":"digest"{ownership}}}"#
            )).unwrap()
    };
    assert!(file("").applies_to("chattts:whisper"));
    assert!(file(r#", "profile":"chattts:en""#).applies_to("chattts:en"));
    assert!(!file(r#", "profile":"chattts:en""#).applies_to("chattts:whisper"));
    let grouped = file(r#", "profiles":["chattts:whisper","qwen3-tts:0.6b-customvoice-whisper"]"#);
    assert!(grouped.applies_to("chattts:whisper"));
    assert!(grouped.applies_to("qwen3-tts:0.6b-customvoice-whisper"));
    assert!(!grouped.applies_to("chattts:en"));
}

#[test]
fn a_pocket_preset_downloads_only_its_own_voice_state() -> Result<()> {
    let root = env::temp_dir().join(format!("boubou-pocket-voice-{}", std::process::id()));
    let cache = root.join("cache");
    fs::create_dir_all(&root)?;
    let id = "pocket-tts:french_24l";
    let file = |path: &str, profile: &str| {
        let url = format!("https://example.invalid/{path}");
        serde_json::json!({"path": path, "url": url, "size": 1, "sha256": "a".repeat(64), "profiles": [profile]})
    };
    let files = serde_json::json!([
        file("model", id),
        file("estelle", id),
        file("lola", "pocket-tts:french_24l/lola"),
        file("jean", "pocket-tts:french_24l/jean"),
        file("other", "pocket-tts:german/lola"),
    ]);
    fs::write(root.join("models.json"), files.to_string())?;
    let paths = |voice: Option<&str>| -> Result<Vec<String>> {
        let voice = voice.map(|name| (name.to_owned(), "French"));
        let files = needed(
            id,
            &Voices::serve(profiles::Model(id), voice, None, &[], &cache),
            &root,
        )?;
        Ok(files
            .into_iter()
            .map(|f| f.path.display().to_string())
            .collect())
    };
    let result = (|| -> Result<()> {
        assert_eq!(paths(None)?, ["model", "estelle"]);
        assert_eq!(paths(Some("estelle"))?, ["model", "estelle"]);
        assert_eq!(paths(Some("lola"))?, ["model", "estelle", "lola"]);
        let phonon = ("Zoey".to_owned(), "English");
        assert_eq!(
            owners(
                "phonon:31m-en",
                &Voices::local("phonon:31m-en", Some(phonon), &cache)
            ),
            ["phonon:31m-en"]
        );
        Ok(())
    })();
    fs::remove_dir_all(root)?;
    result
}

#[test]
fn resource_estimates_select_only_the_requested_pipeline_without_downloading() -> Result<()> {
    let root = env::temp_dir().join(format!("boubou-modular-estimate-{}", std::process::id()));
    fs::create_dir(&root)?;
    let result = (|| -> Result<()> {
        let cache = root.join("cache");
        let digest = "a".repeat(64);
        let manifest = |url| serde_json::json!({"url": url, "size": 100, "sha256": digest, "tree_sha256": digest, "min_macos": "15.0"});
        fs::write(
            root.join("runtime.json"),
            manifest(serde_json::Value::Null).to_string(),
        )?;
        fs::write(root.join("models.json"), serde_json::json!([
                {"path":"shared", "url":"https://example.invalid/shared", "size":200, "sha256":digest},
                {"path":"whisper", "url":"https://example.invalid/whisper", "size":300, "sha256":digest, "profiles":["chinese"]},
                {"path":"parakeet", "url":"https://example.invalid/parakeet", "size":400, "sha256":digest, "profile":"english"}
            ]).to_string())?;
        let chinese = estimate("chinese", &cache, &root)?;
        assert_eq!(chinese.min_macos, (15, 0, 0));
        assert_eq!(chinese.download, 500);
        assert_eq!(chinese.disk, 1300);
        assert!(
            !cache.exists(),
            "Estimation must not create or download assets"
        );
        assert!(estimate("missing", &cache, &root).is_err());
        fs::create_dir_all(cache.join("qwen"))?;
        fs::write(cache.join("qwen/shared"), vec![0; 200])?;
        assert_eq!(estimate("chinese", &cache, &root)?.download, 300);
        assert_eq!(estimate("english", &cache, &root)?.download, 400);
        fs::write(
            root.join("runtime.json"),
            manifest(serde_json::json!("https://example.invalid/runner.tar.gz")).to_string(),
        )?;
        let remote = estimate("chinese", &cache, &root)?;
        assert_eq!(remote.download, 400);
        assert_eq!(remote.disk, 1200);
        // The Linux runner has no macOS version, and its archive is less compressed.
        let linux = serde_json::json!({"url": "https://example.invalid/runner.tar.gz", "size": 100, "sha256": digest, "tree_sha256": digest, "min_nvidia_driver": "580.65.06", "min_glibc": "2.39"});
        fs::write(root.join("runtime.json"), linux.to_string())?;
        let linux = estimate("english", &cache, &root)?;
        assert_eq!(linux.min_macos, (0, 0, 0));
        assert_eq!(linux.download, 500);
        assert_eq!(linux.disk, 700);
        fs::remove_file(root.join("runtime.json"))?;
        assert!(estimate("chinese", &cache, &root).is_err());
        Ok(())
    })();
    fs::remove_dir_all(root)?;
    result
}
