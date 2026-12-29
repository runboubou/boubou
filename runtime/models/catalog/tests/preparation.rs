use super::*;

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
    let first = Model::Recognition(&SIX);
    const SECOND: Recognizer = Recognizer {
        files: &[tiny(&RECOGNIZERS[1].files[0])],
        ..STT
    };
    let partial = dir.join("qwen").join(format!("{}.part", SIX.files[0].path));
    fs::create_dir_all(partial.parent().unwrap())?;
    fs::write(&partial, b"abc")?;
    let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let result = runtime.prepare_for(&[first, Model::Recognition(&SECOND)], &app, &|| {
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
                runtime.prepare_for(&[first], &other, &|| Ok(()))?;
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
    let root = dir.join("qwen");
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
                host.prepare_for(&[Model::Recognition(&SIX)], operation, &|| {
                    anyhow::ensure!(Instant::now() < until, "Preparation stalled");
                    anyhow::ensure!(
                        !matches!(operation.phase(), Phase::Downloading(..)),
                        "Unexpected fetch"
                    );
                    Ok(())
                })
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
        stt: Some(&SIX),
        ..Selection::resolve([("stt", SIX.model)]).unwrap()
    };
    let host = Runtime::desktop(&dir);
    let file = dir.join("qwen").join(SIX.files[0].path);
    let partial = file.with_file_name(format!(
        "{}.part",
        file.file_name().unwrap().to_str().unwrap()
    ));
    fs::create_dir_all(file.parent().unwrap())?;
    fs::write(&partial, b"abc")?;
    let op = host.activity.admit(Source::Preparation, None).unwrap();
    let first = Cell::new(None);
    let prepare =
        |check: &dyn Fn() -> Result<()>| host.prepare_for(&[Model::Recognition(&SIX)], &op, check);
    prepare(&|| {
        let entry = host.activity.snapshot().entries.pop().unwrap();
        assert!(!matches!(entry.phase, Phase::Downloading(..)));
        if let Phase::Consent(bytes) = entry.phase {
            let button = entry.control.unwrap().token;
            // Consent never holds a file lock. A competing writer need not wait.
            let lock = crate::models::cache::preparation_lock(&dir.join("qwen"))?;
            assert!(!entry.active && host.activity.maintenance().is_err());
            if let Some(old) = first.get() {
                assert_eq!(bytes, 6);
                assert!(!host.activity.control(old, Command::Approve));
                let error = host.open(models, &|| Ok(())).err().unwrap();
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
    assert!(host.open(models, &|| Ok(())).is_err());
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
        stt: Some(&STT),
        tts: Some(&VOICE),
        ..Selection::resolve([("stt", STT.model)]).unwrap()
    };
    assert!(models.check_capacity().is_ok());
    // Any attempt to prepare the first stage would fail on this file.
    fs::write(dir.join("qwen"), b"not a directory")?;
    test_support::write_program(&dir.join("boubou-whisper"), "#!/bin/sh\nexit 1\n");
    let open = || runtime.open(models, &|| Ok(())).err().unwrap();

    let workers = dirs::data_local_dir().unwrap().join("boubou/workers");
    assert!(workers.starts_with(&dir));
    fs::create_dir_all(&workers)?;
    let mut held = fs::File::create_new(workers.join("0"))?;
    fs2::FileExt::lock_exclusive(&held)?;
    write!(held, "{:021}", u64::MAX)?;
    assert!(matches!(open().downcast_ref(), Some(Unavailable::Capacity)));
    assert!(matches!(
        runtime
            .check_session_capacity(models, &|| Ok(()))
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
    assert_eq!(err.downcast_ref(), Some(&Model::Speech(&VOICE)));
    assert!(runtime.activity.snapshot().entries[0].control.is_none());
    assert_eq!(op.phase(), crate::activity::Phase::Idle);
    assert_eq!(open().downcast_ref(), Some(&Model::Speech(&VOICE)));
    assert!(runtime.is_desktop());
    Ok(())
}
