use super::*;

#[test]
fn transcription_command_preserves_prepared_paths_and_is_offline() {
    let installed = Path::new("/installed runtime");
    let entry = Path::new("/package/qwen/mac.py");
    let cache = Path::new("/cache root");
    let paths: Vec<PathBuf> = (0..10)
        .map(|index| PathBuf::from(format!("hub/snapshot/file-{index}")))
        .collect();
    let backend = TranscriptionBackend::Whisper;
    let command = transcription_command(installed, entry, cache, &paths, backend);
    let codes = LANGUAGES.map(|(code, _)| code).join(" ");
    assert_eq!(language_codes(&command), Some(Some(codes.as_ref())));
    let args: Vec<_> = command.get_args().collect();
    let mut expected = vec![
        installed.join("bin/python3").into_os_string(),
        "-I".into(),
        "-B".into(),
        entry.as_os_str().to_owned(),
        "serve-transcription".into(),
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
    assert_eq!(
        envs.get(std::ffi::OsStr::new("HF_HUB_OFFLINE")),
        Some(&Some(std::ffi::OsStr::new("1")))
    );
    assert_eq!(
        envs.get(std::ffi::OsStr::new("HF_HUB_DISABLE_TELEMETRY")),
        Some(&Some(std::ffi::OsStr::new("1")))
    );
    assert_eq!(
        envs.get(std::ffi::OsStr::new("BOUBOU_LINK_KEY")),
        Some(&None)
    );
    assert_eq!(
        envs.get(std::ffi::OsStr::new("BOUBOU_DECISION_MODEL")),
        Some(&None)
    );
}

#[test]
fn speech_start_checks_cancellation_before_preparation() {
    let stopped = std::sync::atomic::AtomicBool::new(true);
    let error = crate::Runtime::new(Path::new("/unused"), true)
        .run(
            Model::Speech(&crate::models::catalog::POCKET),
            None,
            &stopped,
        )
        .err()
        .expect("cancelled startup must fail");
    assert!(error.is::<crate::Cancelled>());
}
