use super::*;

#[test]
fn withdrawing_an_offer_stops_hashing_a_new_candidate() -> anyhow::Result<()> {
    use crate::{
        Runtime,
        activity::{Command, Phase, Source},
    };
    use std::{cell::Cell, fs, sync::atomic::Ordering};

    let Some(dir) = crate::test_support::isolated_whisper()? else {
        return Ok(());
    };
    const LARGE: Recognizer = Recognizer {
        files: &[Asset {
            size: 4 << 20,
            ..SIX.files[0]
        }],
        ..SIX
    };
    let host = Runtime::desktop(&dir);
    let path = dir.join("models").join(LARGE.files[0].path);
    fs::create_dir_all(path.parent().unwrap())?;
    for retire in [false, true] {
        let op = host.activity.admit(Source::Game, None).unwrap();
        let offered = Cell::new(false);
        let stopped = Cell::new(false);
        let result = host.prepare_for(&[Model::Recognition(Bound::builtin(&LARGE))], &op, &|| {
            assert!(!stopped.get(), "continued hashing after withdrawal");
            if let Phase::Consent(_) = op.phase() {
                if !offered.replace(true) {
                    fs::File::create(&path)?.set_len(LARGE.files[0].size)?;
                    host.executor
                        .files
                        .published
                        .fetch_add(1, Ordering::Relaxed);
                } else {
                    if retire {
                        op.retire();
                    } else {
                        let control = host.activity.snapshot().entries[0].control.unwrap();
                        assert!(host.activity.control(control.token, Command::Cancel));
                    }
                    stopped.set(true);
                }
            }
            Ok(())
        });
        assert!(stopped.get() && result.unwrap_err().is::<crate::Cancelled>());
        fs::remove_file(&path)?;
    }
    Ok(())
}

#[test]
fn an_external_writer_satisfies_only_a_verified_offer() -> anyhow::Result<()> {
    use crate::{
        Runtime,
        activity::{Command, Phase, Source},
    };
    use std::{
        cell::Cell,
        fs,
        time::{Duration, Instant},
    };

    let Some(dir) = crate::test_support::isolated_whisper()? else {
        return Ok(());
    };
    let host = Runtime::desktop(&dir);
    let op = host.activity.admit(Source::Preparation, None).unwrap();
    let file = dir.join("models").join(SIX.files[0].path);
    fs::create_dir_all(file.parent().unwrap())?;
    fs::write(&file, b"badbad")?;
    let files = &host.executor.files;
    let models = [Model::Recognition(Bound::builtin(&SIX))];
    let missing = files.missing(&models, &|| Ok(()))?.unwrap();
    assert!(!host.can_reuse(&models[0]));
    assert!(!files.published_copy(&models, &missing, &|| {
        panic!("rehashed unchanged corrupt candidate")
    }));
    let shown = Cell::new(None);
    let published = Cell::new(false);
    let start = Instant::now();
    // Simulate another process. It cannot signal this Runtime's inventory.
    host.prepare_for(&models, &op, &|| {
        anyhow::ensure!(start.elapsed() < Duration::from_secs(8), "stale offer");
        if let Phase::Consent(6) = op.phase() {
            let token = host.activity.snapshot().entries[0].control.unwrap().token;
            if let Some(first) = shown.replace(Some(token)) {
                assert_eq!(token, first, "a corrupt file must not replace the offer");
            }
            if start.elapsed() > Duration::from_millis(1250) && !published.replace(true) {
                let replacement = file.with_extension("new");
                fs::write(&replacement, b"abcdef")?;
                fs::File::options()
                    .write(true)
                    .open(&replacement)?
                    .set_modified(file.metadata()?.modified()?)?;
                fs::rename(replacement, &file)?;
            }
        }
        Ok(())
    })?;
    assert!(published.get());
    assert!(host.can_reuse(&models[0]));
    assert!(
        !host
            .activity
            .control(shown.get().unwrap(), Command::Approve)
    );
    Ok(())
}

#[test]
#[cfg(unix)]
fn a_publication_during_a_larger_prompt_keeps_the_remaining_download_controllable() -> Result<()> {
    use crate::activity::{Command, Phase, Source};
    let Some(dir) = test_support::isolated_whisper()? else {
        return Ok(());
    };
    let runtime = Runtime::desktop(&dir);
    let activity = &runtime.activity;
    let app = activity.admit(Source::Preparation, None).unwrap();
    let other = activity.admit(Source::Game, None).unwrap();
    let first = Model::Recognition(Bound::builtin(&SIX));
    const SECOND: Recognizer = Recognizer {
        files: &[tiny(&RECOGNIZERS[1].files[0])],
        ..STT
    };
    let partial = dir
        .join("models")
        .join(format!("{}.part", SIX.files[0].path));
    fs::create_dir_all(partial.parent().unwrap())?;
    fs::write(&partial, b"abc")?;
    let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let models = [first, Model::Recognition(Bound::builtin(&SECOND))];
    let result = runtime.prepare_for(&models, &app, &|| {
        assert!(std::time::Instant::now() < until);
        let entry = &activity.snapshot().entries[0];
        match entry.phase {
            Phase::Consent(4) => {
                fs::remove_file(&partial)?;
                assert!(activity.control(entry.control.unwrap().token, Command::Approve));
            }
            Phase::Consent(7) => {
                // A peer publishes the first file while the larger estimate is unanswered.
                fs::write(&partial, b"abcdef")?;
                runtime.prepare_for(&models[..1], &other, &|| Ok(()))?;
            }
            Phase::Consent(amount) => panic!("Unnecessary approval for {amount}"),
            Phase::Downloading(_, _) => {
                let button = entry
                    .control
                    .expect("approved transfer must remain controllable");
                assert_eq!(button.action, Command::Pause);
                assert!(activity.control(button.token, Command::Cancel));
            }
            _ => {}
        }
        Ok(())
    });
    assert!(result.unwrap_err().is::<crate::Cancelled>() && app.cancelled());
    Ok(())
}

#[test]
fn same_name_preparations_pause_cancel_and_reuse_another_publication() -> anyhow::Result<()> {
    use crate::{
        Cancelled, Runtime,
        activity::{Command, Phase, Source},
    };
    use std::{
        fs, thread,
        time::{Duration, Instant},
    };

    let Some(dir) = crate::test_support::isolated_whisper()? else {
        return Ok(());
    };
    let runtime = Runtime::desktop(&dir);
    let activity = &runtime.activity;
    let requests = [Source::Game, Source::Preparation, Source::Preparation]
        .map(|source| activity.admit(source, Some("Reader".into())).unwrap());
    let root = dir.join("models");
    let partial = root.join(format!("{}.part", SIX.files[0].path));
    fs::create_dir_all(partial.parent().unwrap())?;
    fs::write(&partial, b"abc")?;
    let lock = crate::models::cache::preparation_lock(&root)?;
    let until = Instant::now() + Duration::from_secs(10);
    let click = |index: usize, action| loop {
        assert!(Instant::now() < until);
        if let Some(button) = activity.snapshot().entries[index].control
            && (button.action == action || action == Command::Cancel)
        {
            assert!(activity.control(button.token, action));
            break button.token;
        }
        thread::sleep(Duration::from_millis(5));
    };
    thread::scope(|scope| -> anyhow::Result<()> {
        let [game, reader, waiting] = requests.each_ref().map(|operation| {
            let host = &runtime;
            scope.spawn(move || {
                host.prepare_for(
                    &[Model::Recognition(Bound::builtin(&SIX))],
                    operation,
                    &|| {
                        anyhow::ensure!(Instant::now() < until, "Preparation stalled");
                        anyhow::ensure!(
                            !matches!(operation.phase(), Phase::Downloading(..)),
                            "Unexpected fetch"
                        );
                        Ok(())
                    },
                )
            })
        });
        click(0, Command::Approve);
        click(1, Command::Approve);
        while requests[2].phase() != Phase::Consent(3) {
            assert!(Instant::now() < until);
            thread::sleep(Duration::from_millis(5));
        }
        let stale = click(1, Command::Pause);
        click(0, Command::Cancel);
        assert!(game.join().unwrap().unwrap_err().is::<Cancelled>());
        assert_eq!(requests[1].phase(), Phase::Paused);
        assert!(activity.maintenance().is_err());
        fs::write(&partial, b"abcdef")?;
        drop(lock);
        click(1, Command::Resume);
        assert!(!activity.control(stale, Command::Cancel));
        reader.join().unwrap()?;
        // The third caller never approved a download. It can use the verified publication.
        waiting.join().unwrap()?;
        Ok(())
    })?;
    assert_eq!(fs::read(root.join(SIX.files[0].path))?, b"abcdef");
    assert!(!partial.exists());
    Ok(())
}

#[test]
#[cfg(unix)]
fn desktop_rechecks_the_approved_amount_and_never_parks_content_behind_a_writer() -> Result<()> {
    use crate::{
        InferenceError,
        activity::{Command, Phase, Source},
    };
    use std::cell::Cell;
    let Some(dir) = test_support::isolated_whisper()? else {
        return Ok(());
    };
    let models = Selection {
        stt: Some(Bound::builtin(&SIX)),
        ..Selection::resolve([("stt", SIX.model)]).unwrap()
    };
    let host = Runtime::desktop(&dir);
    let file = dir.join("models").join(SIX.files[0].path);
    let partial = file.with_file_name(format!(
        "{}.part",
        file.file_name().unwrap().to_str().unwrap()
    ));
    fs::create_dir_all(file.parent().unwrap())?;
    fs::write(&partial, b"abc")?;
    let op = host.activity.admit(Source::Preparation, None).unwrap();
    let first = Cell::new(None);
    let prepare = |check: &dyn Fn() -> Result<()>| {
        host.prepare_for(&[Model::Recognition(Bound::builtin(&SIX))], &op, check)
    };
    prepare(&|| {
        let entry = host.activity.snapshot().entries.pop().unwrap();
        assert!(!matches!(entry.phase, Phase::Downloading(..)));
        if let Phase::Consent(bytes) = entry.phase {
            let button = entry.control.unwrap().token;
            // Consent never holds a file lock. A competing writer need not wait.
            let lock = crate::models::cache::preparation_lock(&dir.join("models"))?;
            assert!(!entry.active && host.activity.maintenance().is_err());
            if let Some(old) = first.get() {
                assert_eq!(bytes, 6);
                assert!(!host.activity.control(old, Command::Approve));
                let error = host.open(models.clone(), &|| Ok(())).err().unwrap();
                assert!(matches!(
                    error.downcast_ref(),
                    Some(InferenceError::MissingFiles)
                ));
                fs::write(&file, b"abcdef")?;
            } else {
                assert_eq!(bytes, 3);
                first.set(Some(button));
                fs::write(&partial, b"xxxxxx")?;
            }
            assert!(host.activity.control(button, Command::Approve));
            drop(lock);
        }
        Ok(())
    })?;
    assert!(first.get().is_some());
    assert!(host.activity.snapshot().entries[0].control.is_none());
    assert_eq!(fs::read(&file)?, b"abcdef");
    // Verified files are reusable. The worker can still fail after preparation.
    prepare(&|| {
        assert!(!matches!(op.phase(), Phase::Consent(_)));
        Ok(())
    })?;
    assert!(host.open(models.clone(), &|| Ok(())).is_err());
    Ok(())
}

#[test]
#[cfg(unix)]
fn a_game_checks_headroom_and_every_worker_before_preparing_its_first_asset() -> Result<()> {
    use crate::Unavailable;
    use std::io::Write;

    let Some(dir) = isolated_host()? else {
        return Ok(());
    };
    let runtime = Runtime::desktop(&dir);
    const VOICE: Speech = Speech { peak: 1, ..POCKET };
    let models = Selection {
        stt: Some(Bound::builtin(&STT)),
        tts: Some(Bound::builtin(&VOICE)),
        ..Selection::resolve([("stt", STT.model)]).unwrap()
    };
    assert!(models.check_capacity().is_ok());
    // Any attempt to prepare the first stage would fail on this file.
    fs::write(dir.join("models"), b"not a directory")?;
    test_support::write_program(&dir.join("boubou-whisper"), "#!/bin/sh\nexit 1\n");
    let open = || runtime.open(models.clone(), &|| Ok(())).err().unwrap();

    let workers = dirs::data_local_dir().unwrap().join("boubou/workers");
    assert!(workers.starts_with(&dir));
    fs::create_dir_all(&workers)?;
    let mut held = fs::File::create_new(workers.join("0"))?;
    fs2::FileExt::lock_exclusive(&held)?;
    write!(held, "{:021}", u64::MAX)?;
    assert!(matches!(open().downcast_ref(), Some(Unavailable::Capacity)));
    assert!(matches!(
        runtime
            .check_session_capacity(&models, &|| Ok(()))
            .unwrap_err()
            .downcast_ref(),
        Some(Unavailable::Capacity)
    ));
    drop(held);
    let op = runtime
        .activity
        .admit(crate::activity::Source::Game, None)
        .unwrap();
    let err = runtime
        .prepare_for(&models.models().collect::<Vec<_>>(), &op, &|| Ok(()))
        .unwrap_err();
    assert_eq!(
        err.downcast_ref(),
        Some(&Model::Speech(Bound::builtin(&VOICE)))
    );
    assert!(runtime.activity.snapshot().entries[0].control.is_none());
    assert_eq!(op.phase(), crate::activity::Phase::Idle);
    assert_eq!(
        open().downcast_ref(),
        Some(&Model::Speech(Bound::builtin(&VOICE)))
    );
    assert!(runtime.is_desktop());
    Ok(())
}

#[test]
#[cfg(unix)]
fn a_local_group_waits_for_every_reader_before_hashing_its_first_file() -> Result<()> {
    use crate::{AfterVerification, InferenceError, Unavailable};
    use std::io::Write;

    if !crate::models::pin::supported() {
        return Ok(());
    }
    let Some(dir) = test_support::isolated_whisper()? else {
        return Ok(());
    };
    test_support::write_program(&dir.join("boubou-llama"), "#!/bin/sh\nexit 1\n");
    let runtime = Runtime::desktop(&dir);
    let models = [
        Model::Recognition(Bound::builtin(&SIX)),
        test_support::gguf().record()?.model(None, None)?,
    ];
    let root = dir.join("models");
    // Only hashing can tell that the first file is corrupt.
    let first = root.join(SIX.files[0].path);
    fs::create_dir_all(first.parent().unwrap())?;
    fs::write(first, b"badbad")?;
    fs::create_dir_all(root.join("blobs"))?;
    fs::write(
        root.join("blobs").join(models[1].assets()[0].sha256),
        b"gguf",
    )?;
    assert!(models.iter().all(|m| runtime.can_reuse(m)));

    let workers = dirs::data_local_dir().unwrap().join("boubou/workers");
    assert!(workers.starts_with(&dir));
    fs::create_dir_all(&workers)?;
    let mut held = fs::File::create_new(workers.join("0"))?;
    fs2::FileExt::lock_exclusive(&held)?;
    write!(held, "{:021}", u64::MAX)?;
    let prepare = || runtime.prepare_models(&models, &|| Ok(())).unwrap_err();
    let error = prepare();
    assert!(
        matches!(error.downcast_ref(), Some(Unavailable::Capacity)),
        "{error:#}"
    );
    assert!(!error.is::<AfterVerification>());
    drop(held);
    assert!(matches!(
        prepare().downcast_ref(),
        Some(InferenceError::MissingFiles)
    ));
    Ok(())
}
