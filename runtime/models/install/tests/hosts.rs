use super::*;

#[test]
fn linux_speech_uses_private_entry_and_exact_pinned_assets() {
    let host = Host::Cuda {
        min_nvidia_driver: "580.65.06".into(),
        min_glibc: "2.39".into(),
    };
    check_selection_host(&host, Preparation::PocketSpeech).unwrap();
    let installed = Path::new("/installed");
    let entry = Path::new("/package/qwen/pocket_speech.py");
    let cache = Path::new("/cache");
    let paths: Vec<_> = crate::models::catalog::POCKET
        .files()
        .map(|asset| PathBuf::from(asset.path))
        .into();
    let command = private_command(installed, entry, cache, &paths, PrivateApi::Speech);
    let args: Vec<_> = command.get_args().collect();
    let mut expected = vec![
        installed.join("bin/python3").into_os_string(),
        "-I".into(),
        "-B".into(),
        entry.as_os_str().to_owned(),
        "serve-speech".into(),
        cache.join("qwen").into_os_string(),
    ];
    expected.extend(paths.iter().map(|path| path.as_os_str().to_owned()));
    assert!(
        args.ends_with(
            &expected
                .iter()
                .map(|arg| arg.as_os_str())
                .collect::<Vec<_>>()
        )
    );
    let envs: std::collections::HashMap<_, _> = command.get_envs().collect();
    for name in ["HF_HUB_OFFLINE", "HF_HUB_DISABLE_TELEMETRY"] {
        assert_eq!(
            envs.get(std::ffi::OsStr::new(name)),
            Some(&Some(std::ffi::OsStr::new("1")))
        );
    }
    for name in ["BOUBOU_LINK_KEY", "BOUBOU_DECISION_MODEL"] {
        assert_eq!(envs.get(std::ffi::OsStr::new(name)), Some(&None));
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn linux_speech_checks_the_actual_host_and_glibc() -> Result<()> {
    let mut runner: Runner = serde_json::from_value(json!({
        "size": 1, "sha256": "a".repeat(64), "tree_sha256": "a".repeat(64),
        "min_nvidia_driver": "580.65.06", "min_glibc": "0"
    }))?;
    check_host_for(&runner, Preparation::PocketSpeech)?;
    let Host::Cuda { min_glibc, .. } = &mut runner.host else {
        unreachable!()
    };
    *min_glibc = "9999.0".into();
    assert!(
        check_host_for(&runner, Preparation::PocketSpeech)
            .unwrap_err()
            .to_string()
            .contains("glibc 9999.0")
    );
    Ok(())
}

#[test]
fn linux_cpu_speech_requires_glibc_but_only_full_requires_driver() -> Result<()> {
    check_linux_requirements(
        "2.39",
        "580.65.06",
        Preparation::PocketSpeech,
        (2, 39, 0),
        || panic!("CPU-only speech must not inspect the NVIDIA driver"),
    )?;
    let error = check_linux_requirements(
        "2.39",
        "580.65.06",
        Preparation::PocketSpeech,
        (2, 38, 0),
        || panic!("glibc must be checked first"),
    )
    .unwrap_err();
    assert!(error.to_string().contains("glibc 2.39"));
    let preparation = Preparation::Full;
    let error = check_linux_requirements("2.39", "580.65.06", preparation, (2, 39, 0), || {
        anyhow::bail!("no NVIDIA driver")
    })
    .unwrap_err();
    assert!(error.to_string().contains("no NVIDIA driver"));
    assert!(
        check_linux_requirements("2.39", "580.65.06", preparation, (2, 39, 0), || {
            Ok("NVRM version: 575.57.08".into())
        })
        .is_err()
    );
    check_linux_requirements("2.39", "580.65.06", preparation, (2, 39, 0), || {
        Ok("NVRM version: 580.65.06".into())
    })?;
    Ok(())
}

#[test]
fn cards_older_than_rtx_30_need_the_driver_of_the_runners_cuda() {
    for (capabilities, driver) in [
        ("8.6\n12.0\n", "580.65.06"),
        ("12.0\n7.5\n", "615"),
        ("[N/A]\n", "580.65.06"),
        ("", "580.65.06"),
    ] {
        assert_eq!(
            needed_driver("580.65.06", capabilities),
            driver,
            "{capabilities:?}"
        );
    }
}

#[test]
fn parakeet_selection_and_cpu_requirements() -> Result<()> {
    let owners = vec![POCKET_SPEECH_PROFILE.to_owned()];
    let asset = json!({"path": PARAKEET_ASSET, "url": "https://example.invalid/model",
            "size": 1, "sha256": "a".repeat(64), "profiles": owners, "components": ["stt"]});
    let readme = json!({"path": PARAKEET_ASSET.replace("parakeet-tdt-0.6b-v3.nemo", "README.md"),
            "url": "", "size": 1, "sha256": "a".repeat(64), "profiles": owners, "components": ["stt"]});
    let parse = |values: Vec<serde_json::Value>| -> Result<Vec<ModelFile>> {
        Ok(serde_json::from_value(json!(values))?)
    };
    let files = parse(vec![asset.clone(), readme.clone()])?;
    let selected = selected_model_files(&files, &owners, Preparation::ParakeetOnly)?;
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].path, Path::new(PARAKEET_ASSET));
    for values in [vec![readme.clone()], vec![asset.clone(), asset.clone()]] {
        assert!(selected_model_files(&parse(values)?, &owners, Preparation::ParakeetOnly).is_err());
    }
    let mut changed = asset.clone();
    changed["path"] = json!(PARAKEET_ASSET.replace("541d1f99", "00000000"));
    assert!(
        selected_model_files(&parse(vec![changed])?, &owners, Preparation::ParakeetOnly).is_err()
    );
    let mut changed = asset.clone();
    changed["profiles"] = json!(["other"]);
    assert!(
        selected_model_files(&parse(vec![changed])?, &owners, Preparation::ParakeetOnly).is_err()
    );
    for tags in [json!(null), json!("stt"), json!(["stt", "tts"])] {
        let mut changed = asset.clone();
        changed["components"] = tags;
        assert!(
            selected_model_files(&parse(vec![changed])?, &owners, Preparation::ParakeetOnly)
                .is_err()
        );
    }
    let mut mixed = readme;
    mixed["components"] = json!(["stt", "tts"]);
    assert!(
        selected_model_files(
            &parse(vec![asset, mixed])?,
            &owners,
            Preparation::ParakeetOnly
        )
        .is_err()
    );
    assert!(selected_model_files(&files, &["other".into()], Preparation::ParakeetOnly).is_err());
    check_linux_requirements(
        "2.39",
        "580.65.06",
        Preparation::ParakeetOnly,
        (2, 39, 0),
        || panic!("driver must not be checked"),
    )?;
    assert!(
        check_linux_requirements(
            "2.39",
            "580.65.06",
            Preparation::ParakeetOnly,
            (2, 38, 0),
            || panic!("driver must not be checked")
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
    assert!(check_selection_host(&mac, Preparation::ParakeetOnly).is_err());
    check_selection_host(&linux, Preparation::ParakeetOnly)?;
    let command = private_command(
        Path::new("/installed"),
        &Path::new("/package").join(linux.entry()),
        Path::new("/cache"),
        &[PathBuf::from(PARAKEET_ASSET)],
        PrivateApi::Transcription,
    );
    let envs: std::collections::HashMap<_, _> = command.get_envs().collect();
    for key in ["HF_HUB_OFFLINE", "HF_HUB_DISABLE_TELEMETRY"] {
        assert_eq!(envs[OsStr::new(key)], Some(OsStr::new("1")));
    }
    for key in ["BOUBOU_LINK_KEY", "BOUBOU_DECISION_MODEL"] {
        assert_eq!(envs[OsStr::new(key)], None);
    }
    let args: Vec<_> = command
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    assert!(args.ends_with(&[
        "/installed/bin/python3".into(),
        "-I".into(),
        "-B".into(),
        "/package/cuda.py".into(),
        "serve-transcription".into(),
        "/cache/qwen".into(),
        PARAKEET_ASSET.into()
    ]));
    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    {
        let stopped = std::sync::atomic::AtomicBool::new(true);
        assert!(
            start_transcription(Path::new("/unused"), true, &stopped)
                .err()
                .unwrap()
                .is::<crate::Cancelled>()
        );
    }
    Ok(())
}

#[test]
fn runner_manifests_name_their_host() {
    let manifest = |host: &str| {
        serde_json::from_str::<Runner>(&format!(
            r#"{{"url":null,"size":1,"sha256":"{0}","tree_sha256":"{0}"{host}}}"#,
            "a".repeat(64)
        ))
    };
    let mac = manifest(r#","min_macos":"15.0""#).unwrap();
    assert_eq!(mac.host.entry(), "mac.py");
    let cuda =
        manifest(r#","sources_sha256":"c","min_nvidia_driver":"580.65.06","min_glibc":"2.39""#)
            .unwrap();
    assert_eq!(cuda.host.entry(), "cuda.py");
    assert!(manifest("").is_err());
    // A runner built for the other system stops before anything is downloaded.
    let foreign = if cfg!(target_os = "macos") { cuda } else { mac };
    assert!(check_host(&foreign).is_err());
}

#[test]
fn nvidia_driver_version_comes_from_the_loaded_kernel_module() {
    let text = "NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  595.84  Release Build  (dvs-builder@U22-I3-AM02-24-3)  Thu Oct 30 2026\nGCC version:  gcc version 13.3.0 (Ubuntu 13.3.0-6ubuntu2~24.04)\n";
    assert_eq!(nvidia_driver(text), Some("595.84"));
    assert!(version("595.84").unwrap() >= version("580.65.06").unwrap());
    assert!(version("575.57.08").unwrap() < version("580.65.06").unwrap());
    assert_eq!(nvidia_driver("NVRM version: unavailable"), None);
}
