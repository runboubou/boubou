use super::*;

#[test]
fn all_workers_must_still_be_alive_when_the_last_one_is_ready() -> Result<()> {
    let Some(dir) = isolated_host()? else {
        return Ok(());
    };
    let runtime = Runtime::new(&dir, true);
    const LLM: LanguageModel = LanguageModel {
        weights: tiny(&GENERATORS[0].weights),
        peak: 1,
        ..GENERATORS[0]
    };
    let models = Selection {
        budget: LLM.defaults,
        stt: Some(Bound::builtin(&STT)),
        llm: Some(Bound::builtin(&LLM)),
        tts: None,
        vad: None,
        turn: None,
    };
    for asset in models.models().flat_map(|m| m.catalog_assets()) {
        let file = dir.join("qwen").join(asset.path);
        fs::create_dir_all(file.parent().unwrap())?;
        fs::write(file, b"a")?;
    }
    let stt = std::str::from_utf8(crate::protocol::whisper::READY)?;
    let llm = std::str::from_utf8(Model::Generation(Bound::builtin(&LLM)).ready())?;
    test_support::write_program(
        &dir.join("boubou-whisper"),
        &format!("#!/bin/sh\nprintf '%s' '{stt}' >&4\nexit 37\n"),
    );
    test_support::write_program(
        &dir.join("boubou-llama"),
        &format!("#!/bin/sh\n/bin/sleep 0.2\nprintf '%s' '{llm}' >&4\nread -r line <&4\n"),
    );
    let err = runtime
        .open(models, &|| Ok(()))
        .err()
        .expect("crashed stage");
    assert_eq!(
        err.downcast_ref::<Model>(),
        Some(&Model::Recognition(Bound::builtin(&STT)))
    );
    Ok(())
}

#[test]
fn a_failed_voice_change_keeps_the_session_reservation_for_recovery() -> Result<()> {
    use std::io::Write;
    let Some(dir) = isolated_host()? else {
        return Ok(());
    };
    const FIRST: Speech = Speech {
        files: &[tiny(&POCKET.files[0]), tiny(&POCKET.files[1])],
        state: Some(tiny(POCKET.state.as_ref().unwrap())),
        peak: 1,
        ..POCKET
    };
    const SECOND: Speech = Speech {
        voice: "other",
        // A label alone would reuse the already loaded speaker.
        state: Some(Asset {
            path: "hub/models--test--pocket/snapshots/fixture/other",
            ..SIX.files[0]
        }),
        ..FIRST
    };
    let first = Model::Speech(Bound::builtin(&FIRST));
    let second = Model::Speech(Bound::builtin(&SECOND));
    for asset in first.assets() {
        let file = dir.join("qwen").join(asset.path);
        fs::create_dir_all(file.parent().unwrap())?;
        fs::write(file, b"a")?;
    }
    let helper = dir.join("boubou-pocket");
    let ready = std::str::from_utf8(first.ready())?;
    let program = format!("#!/bin/sh\nprintf '%s' '{ready}' >&4\nread -r line <&4\n");
    test_support::write_program(&helper, &program);
    let runtime = Runtime::new(&dir, true);
    let models = Selection {
        budget: TokenBudget::default(),
        stt: None,
        llm: None,
        tts: Some(Bound::builtin(&FIRST)),
        vad: None,
        turn: None,
    };
    let session = runtime.session_workers(&models, &|| Ok(()))?;
    let folder = dirs::data_local_dir().unwrap().join("boubou/workers");
    let record = fs::File::open(folder.join("0"))?;
    assert_eq!(runtime.state(&first), (true, true));
    let state = dir.join("qwen").join(FIRST.state.as_ref().unwrap().path);
    fs::remove_file(&state)?;
    assert_eq!(runtime.state(&first), (false, true));
    assert!(session.lease(&second, &|| Ok(())).is_err());
    assert!(session.pool.loaded(&first));
    fs::write(&state, b"a")?;
    let other = dir.join("qwen").join(SECOND.state.unwrap().path);
    fs::create_dir_all(other.parent().unwrap())?;
    fs::write(other, b"abcdef")?;
    fs::remove_file(&helper)?;
    assert!(session.lease(&second, &|| Ok(())).is_err());
    assert!(session.pool.loaded(&first));
    test_support::write_program(&helper, "#!/bin/sh\nexit 37\n");
    assert!(session.lease(&second, &|| Ok(())).is_err());
    assert!(!session.pool.loaded(&first));
    assert_eq!(
        fs2::FileExt::try_lock_exclusive(&record)
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::WouldBlock
    );
    fs::remove_file(&helper)?;
    test_support::write_program(&helper, &program);
    for model in [&second, &first] {
        session.lease(model, &|| Ok(()))?.release();
        assert!(session.pool.loaded(model));
        assert!(!folder.join("1").exists());
    }
    drop(session);
    assert_eq!(runtime.state(&first), (true, false));
    fs2::FileExt::try_lock_exclusive(&record)?;
    drop(record);

    // Another host can make even a replacement impossible. Checking online
    // capacity must not evict the current reader before preparation.
    let online = Runtime::new(&dir, false);
    online.executor.lease(&first, &|| Ok(()))?.release();
    let mut held = fs::File::create_new(folder.join("1"))?;
    fs2::FileExt::lock_exclusive(&held)?;
    write!(held, "{:021}", u64::MAX)?;
    let rejected = online.executor.lease(&second, &|| Ok(())).err().unwrap();
    assert!(matches!(
        rejected.downcast_ref(),
        Some(crate::Unavailable::Capacity)
    ));
    assert!(online.executor.pool.loaded(&first));
    Ok(())
}

#[test]
fn a_session_can_reclaim_only_idle_file_workers_on_capacity_failure() -> Result<()> {
    use crate::Unavailable;
    let Some(dir) = isolated_host()? else {
        return Ok(());
    };
    let file = dir.join("qwen").join(STT.files[0].path);
    fs::create_dir_all(file.parent().unwrap())?;
    fs::write(file, b"a")?;
    let ready = std::str::from_utf8(crate::protocol::whisper::READY)?;
    test_support::write_program(
        &dir.join("boubou-whisper"),
        &format!("#!/bin/sh\nprintf '%s' '{ready}' >&4\nread -r line <&4\n"),
    );
    let runtime = Runtime::new(&dir, true);
    let models = Selection {
        budget: TokenBudget::default(),
        stt: Some(Bound::builtin(&STT)),
        llm: None,
        tts: None,
        vad: None,
        turn: None,
    };
    let session = runtime.session_workers(&models, &|| Ok(()))?;
    let model = Model::Recognition(Bound::builtin(&STT));
    let file = runtime.executor.lease(&model, &|| Ok(()))?;
    let admit = || {
        session.with_capacity(|| {
            anyhow::ensure!(!runtime.executor.pool.loaded(&model), Unavailable::Capacity);
            Ok(())
        })
    };
    assert!(admit().is_err());
    file.release();
    let busy = session.with_capacity::<()>(|| Err(Unavailable::Busy.into()));
    assert!(matches!(
        busy.unwrap_err().downcast_ref(),
        Some(Unavailable::Busy)
    ));
    let pressure = session.with_capacity::<()>(|| {
        Err(anyhow::Error::new(Unavailable::Capacity).context(crate::workers::DeviceMemory))
    });
    assert!(matches!(
        pressure.unwrap_err().downcast_ref(),
        Some(Unavailable::Capacity)
    ));
    assert!(runtime.executor.pool.loaded(&model));
    admit()?;
    assert!(!runtime.executor.pool.loaded(&model));
    assert!(session.pool.loaded(&model));
    Ok(())
}
