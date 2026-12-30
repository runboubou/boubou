use super::*;

fn whisper_host() -> Result<Option<(Runtime, Selection)>> {
    let Some(dir) = isolated_host()? else {
        return Ok(None);
    };
    let file = dir.join("models").join(STT.files[0].path);
    fs::create_dir_all(file.parent().unwrap())?;
    fs::write(file, b"a")?;
    let ready = std::str::from_utf8(crate::protocol::whisper::READY)?;
    test_support::write_program(
        &dir.join("boubou-whisper"),
        &format!("#!/bin/sh\nprintf '%s' '{ready}' >&4\nread -r line <&4\n"),
    );
    let models = Selection {
        budget: TokenBudget::default(),
        stt: Some(Bound::builtin(&STT)),
        llm: None,
        tts: None,
        vad: None,
        turn: None,
    };
    Ok(Some((Runtime::new(&dir, true), models)))
}

/// Another host's live claim, too large to admit anything beside it.
fn full_peer(path: &Path) -> Result<fs::File> {
    use std::io::Write;
    let mut record = fs::File::create_new(path)?;
    fs2::FileExt::lock_exclusive(&record)?;
    write!(record, "{:021}", u64::MAX)?;
    Ok(record)
}

#[test]
fn all_workers_must_still_be_alive_when_the_last_one_is_ready() -> Result<()> {
    let Some(dir) = isolated_host()? else {
        return Ok(());
    };
    let runtime = Runtime::new(&dir, true);
    const LLM: LanguageModel = LanguageModel {
        weights: Some(tiny(&GENERATORS[0].weights.unwrap())),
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
        let file = dir.join("models").join(asset.path);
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
        let file = dir.join("models").join(asset.path);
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
    let session = runtime.session_workers(&models, &Default::default(), &|| Ok(()))?;
    let folder = dirs::data_local_dir().unwrap().join("boubou/workers");
    let record = fs::File::open(folder.join("0"))?;
    assert_eq!(runtime.state(&first), (true, true));
    let state = dir.join("models").join(FIRST.state.as_ref().unwrap().path);
    fs::remove_file(&state)?;
    assert_eq!(runtime.state(&first), (false, true));
    assert!(session.lease(&second, &|| Ok(())).is_err());
    assert!(session.pool.loaded(&first));
    fs::write(&state, b"a")?;
    let other = dir.join("models").join(SECOND.state.unwrap().path);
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

    // Another host can make even a replacement impossible. Checking capacity
    // before retiring the current reader must preserve it across all modes.
    let session = runtime.session_workers(&models, &Default::default(), &|| Ok(()))?;
    let [desktop, online] = [Runtime::desktop(&dir), Runtime::new(&dir, false)];
    for executor in [
        &*session,
        &runtime.executor,
        &desktop.executor,
        &online.executor,
    ] {
        executor.lease(&first, &|| Ok(()))?.release();
        let peer = full_peer(&folder.join("9"))?;
        let rejected = executor.lease(&second, &|| Ok(())).err().unwrap();
        assert!(matches!(
            rejected.downcast_ref(),
            Some(crate::Unavailable::Capacity)
        ));
        assert!(executor.pool.loaded(&first));
        drop(peer);
        fs::remove_file(folder.join("9"))?;
    }
    Ok(())
}

#[test]
fn a_session_preserves_its_reader_and_file_workers_when_reclaim_cannot_help() -> Result<()> {
    use crate::Unavailable;
    let Some((runtime, models)) = whisper_host()? else {
        return Ok(());
    };
    let session = runtime.session_workers(&models, &Default::default(), &|| Ok(()))?;
    let model = Model::Recognition(Bound::builtin(&STT));
    let file = runtime.executor.lease(&model, &|| Ok(()))?;
    let folder = dirs::data_local_dir().unwrap().join("boubou/workers");
    let peer = full_peer(&folder.join("2"))?;
    let refused = || session.lease(&model, &|| Ok(())).err().unwrap();
    assert!(matches!(
        refused().downcast_ref(),
        Some(Unavailable::Capacity)
    ));
    file.release();
    assert!(matches!(
        refused().downcast_ref(),
        Some(Unavailable::Capacity)
    ));
    assert!(runtime.executor.pool.loaded(&model));
    assert!(session.pool.loaded(&model));
    drop(peer);
    session.lease(&model, &|| Ok(()))?.release();
    Ok(())
}

#[test]
fn only_capacity_lost_after_preflight_is_reported_as_late() -> Result<()> {
    use crate::{
        AfterVerification, Unavailable,
        activity::{Phase, Source},
    };
    let Some((runtime, models)) = whisper_host()? else {
        return Ok(());
    };
    let folder = dirs::data_local_dir().unwrap().join("boubou/workers");
    fs::create_dir_all(&folder)?;
    // Admission ignores the locked record until its name becomes a number.
    let [hidden, live] = ["peer", "9"].map(|name| folder.join(name));
    let _peer = full_peer(&hidden)?;
    let op = runtime.activity.admit(Source::Game, None).unwrap();
    // The peer appears before preflight, before reservation, then while loading.
    for (phase, late) in [
        (Phase::Waiting, false),
        (Phase::Verifying, true),
        (Phase::Loading, true),
    ] {
        let check = || -> Result<()> {
            if op.phase() == phase && hidden.exists() {
                fs::rename(&hidden, &live)?;
            }
            Ok(())
        };
        let error = op
            .run(|| runtime.open(models.clone(), &check))
            .err()
            .unwrap();
        assert!(
            matches!(error.downcast_ref(), Some(Unavailable::Capacity)),
            "{phase:?}: {error:#}"
        );
        assert_eq!(error.is::<AfterVerification>(), late, "{phase:?}");
        fs::rename(&live, &hidden)?;
    }
    Ok(())
}
