use super::*;
#[cfg(unix)]
use crate::test_support::isolated_host;
#[cfg(unix)]
use crate::{Runtime, assets::sha256, models::catalog::POCKET, test_support};
#[cfg(unix)]
use anyhow::Result;
#[cfg(unix)]
use std::fs;
use std::{collections::HashSet, path::Path};

#[test]
fn each_native_binding_pins_distinct_files_for_its_worker() {
    for model in Model::catalogued() {
        if matches!(model, Model::Detector(d) if d.embedded()) {
            assert!(model.assets().is_empty());
            continue;
        }
        let files = model.assets();
        assert!(!files.is_empty(), "{model:?}");
        let mut paths = HashSet::new();
        for asset in files {
            assert!(paths.insert(asset.path) && asset.size > 0);
            let (_, snapshot) = asset.path.split_once("/snapshots/").unwrap();
            let (revision, _) = snapshot.split_once('/').unwrap();
            for (pin, length) in [(revision, 40), (asset.sha256, 64)] {
                assert_eq!(pin.len(), length);
                assert!(pin.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
            }
        }
        if let Model::Speech(s) = model
            && matches!(s.reader, Synth::Pocket(_))
        {
            assert_eq!(
                Path::new(s.state.as_ref().unwrap().path)
                    .file_stem()
                    .unwrap(),
                s.voice
            );
        }
    }
}

#[cfg(unix)]
const fn tiny(asset: &Asset) -> Asset {
    Asset {
        path: asset.path,
        size: 1,
        sha256: "ca978112ca1bbdcafac231b39a23dc4da786eff8147c4e72b9807785afee48bb",
    }
}

#[test]
fn a_voice_needs_its_own_language_files_to_count_as_installed() {
    let kokoro = speech("kokoro:82m", None).unwrap();
    let hindi = kokoro.with_voice(Some("hf_alpha")).unwrap();
    let state = hindi.state.as_ref().unwrap();
    assert!(!kokoro.available(|asset| asset == state || kokoro.files.contains(asset)));
    assert!(kokoro.available(|asset| asset == state || hindi.files.contains(asset)));
}

#[test]
#[cfg(unix)]
fn a_single_nondefault_voice_installs_the_binding_but_not_other_voices() -> Result<()> {
    let Some(dir) = isolated_host()? else {
        return Ok(());
    };
    let runtime = Runtime::new(&dir, true);
    let default = Model::Speech(&POCKET);
    let selection = Selection::resolve([("voice", "marius"), ("tts", POCKET.model)])?;
    let other = selection.models().next().unwrap();
    assert_eq!(
        other,
        Model::Speech(POCKET.with_voice(Some("marius")).unwrap())
    );
    test_support::write_program(&dir.join("boubou-pocket"), "#!/bin/sh\nexit 1\n");
    for asset in other.assets() {
        let path = dir.join("qwen").join(asset.path);
        fs::create_dir_all(path.parent().unwrap())?;
        fs::File::create(path)?.set_len(asset.size)?;
    }
    assert_eq!(runtime.state(default), (true, false));
    assert!(runtime.installed(other));
    assert!(!runtime.installed(default));
    Ok(())
}

#[test]
#[cfg(unix)]
fn offline_voice_admission_can_reuse_only_the_other_default_cache() -> Result<()> {
    use crate::models::install::Inventory;
    let Some(dir) = isolated_host()? else {
        return Ok(());
    };
    test_support::write_program(&dir.join("boubou-pocket"), "#!/bin/sh\nexit 1\n");
    const VOICE: Speech = Speech {
        files: &[tiny(&POCKET.files[0])],
        state: Some(tiny(POCKET.state.as_ref().unwrap())),
        ..POCKET
    };
    let model = Model::Speech(&VOICE);
    let desktop = crate::models::install::desktop_root()?;
    let api = dirs::cache_dir().unwrap().join("boubou");
    let host = Inventory::new(desktop.parent().unwrap(), true);
    let cli = Inventory::new(&api, true);
    for (asset, root) in model.assets().into_iter().zip([&host.root, &cli.root]) {
        let path = root.join(asset.path);
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(path, b"a")?;
    }
    assert!(!cli.installed(model, false));
    assert!(host.can_prepare_offline(model));
    assert!(cli.can_prepare_offline(model));
    assert!(!Inventory::new(&dir, true).can_prepare_offline(model));
    let files = cli.native_files(
        model,
        Some(true),
        std::time::Duration::from_secs(2),
        &|| Ok(()),
    )?;
    assert_eq!(files.len(), 2);
    assert!(cli.installed(model, false));
    Ok(())
}

#[test]
#[cfg(unix)]
fn discovery_does_not_replace_offline_verification_or_worker_readiness() -> Result<()> {
    let Some(dir) = isolated_host()? else {
        return Ok(());
    };
    let runtime = Runtime::new(&dir, true);
    const FIXTURE: Speech = Speech {
        files: &[tiny(&POCKET.files[0]), tiny(&POCKET.files[1])],
        state: Some(tiny(POCKET.state.as_ref().unwrap())),
        ..POCKET
    };
    let model = Model::Speech(&FIXTURE);
    let prepare = || runtime.prepare(model, &|| Ok(()));
    let worker = "#!/bin/sh\nexit 1\n";
    let helper = dir.join("boubou-pocket");
    test_support::write_program(&helper, worker);
    fs::write(
        dir.join("BUILD.json"),
        json!({"pocket_sha256":sha256(worker.as_bytes())?}).to_string(),
    )?;
    let files = FIXTURE
        .files()
        .map(|asset| dir.join("qwen").join(asset.path))
        .collect::<Vec<_>>();
    for path in &files {
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(path, b"a")?;
    }
    prepare()?;
    for path in files {
        fs::remove_file(&path)?;
        assert_eq!(runtime.state(model), (false, false));
        assert!(prepare().is_err());
        fs::write(&path, b"b")?;
        let complete = path.with_file_name(format!(
            "{}.part",
            path.file_name().unwrap().to_str().unwrap()
        ));
        fs::write(&complete, b"a")?;
        assert_eq!(runtime.state(model), (true, false));
        assert!(prepare().is_err());
        assert_eq!(fs::read(&path)?, b"b");
        fs::remove_file(complete)?;
        fs::write(&path, b"a")?;
    }
    prepare()?;
    fs::write(helper, "#!/bin/sh\nexit 0\n")?;
    assert!(prepare().is_err());
    Ok(())
}

#[cfg(unix)]
const STT: Recognizer = Recognizer {
    files: &[tiny(&RECOGNIZERS[0].files[0])],
    peak: 1,
    ..RECOGNIZERS[0]
};

const SIX: Recognizer = Recognizer {
    files: &[Asset {
        path: RECOGNIZERS[0].files[0].path,
        size: 6,
        sha256: "bef57ec7f53a6d40beb640a780a639c83bc29ac8a9816f1fc6c5c6dcd93c4721",
    }],
    peak: 1,
    ..RECOGNIZERS[0]
};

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
    let lock = crate::assets::preparation_lock(&root)?;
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
        activity::{Command, Phase, Source},
        workers::InferenceError,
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
            let lock = crate::assets::preparation_lock(&dir.join("qwen"))?;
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
    use crate::workers::pool::Unavailable;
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
    assert_eq!(open().downcast_ref(), Some(&Model::Speech(&VOICE)));
    assert!(runtime.ops.files.offline);
    Ok(())
}

#[test]
#[cfg(unix)]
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
        stt: Some(&STT),
        llm: Some(&LLM),
        tts: None,
        vad: None,
        turn: None,
    };
    for asset in models.models().flat_map(Model::assets) {
        let file = dir.join("qwen").join(asset.path);
        fs::create_dir_all(file.parent().unwrap())?;
        fs::write(file, b"a")?;
    }
    let stt = std::str::from_utf8(crate::workers::native::whisper::READY)?;
    let llm = std::str::from_utf8(Model::Generation(&LLM).ready())?;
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
    assert_eq!(err.downcast_ref::<Model>(), Some(&Model::Recognition(&STT)));
    Ok(())
}

#[test]
#[cfg(unix)]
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
        ..FIRST
    };
    let first = Model::Speech(&FIRST);
    let second = Model::Speech(&SECOND);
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
        tts: Some(&FIRST),
        vad: None,
        turn: None,
    };
    let session = runtime.session_workers(models, &|| Ok(()))?;
    let folder = dirs::data_local_dir().unwrap().join("boubou/workers");
    let record = fs::File::open(folder.join("0"))?;
    let state = dir.join("qwen").join(FIRST.state.as_ref().unwrap().path);
    fs::remove_file(&state)?;
    assert!(session.lease(second, &|| Ok(())).is_err());
    assert!(session.pool.loaded(first));
    fs::write(&state, b"a")?;
    fs::remove_file(&helper)?;
    assert!(session.lease(second, &|| Ok(())).is_err());
    assert!(session.pool.loaded(first));
    test_support::write_program(&helper, "#!/bin/sh\nexit 37\n");
    assert!(session.lease(second, &|| Ok(())).is_err());
    assert!(!session.pool.loaded(first));
    assert_eq!(
        fs2::FileExt::try_lock_exclusive(&record)
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::WouldBlock
    );
    fs::remove_file(&helper)?;
    test_support::write_program(&helper, &program);
    for model in [second, first] {
        session.lease(model, &|| Ok(()))?.release();
        assert!(session.pool.loaded(model));
        assert!(!folder.join("1").exists());
    }
    drop(session);
    fs2::FileExt::try_lock_exclusive(&record)?;
    drop(record);

    // Another host can make even a replacement impossible. Checking online
    // capacity must not evict the current reader before preparation.
    let online = Runtime::new(&dir, false);
    online.ops.lease(first, &|| Ok(()))?.release();
    let mut held = fs::File::create_new(folder.join("1"))?;
    fs2::FileExt::lock_exclusive(&held)?;
    write!(held, "{:021}", u64::MAX)?;
    let rejected = online.ops.lease(second, &|| Ok(())).err().unwrap();
    assert!(matches!(
        rejected.downcast_ref(),
        Some(crate::workers::pool::Unavailable::Capacity)
    ));
    assert!(online.ops.pool.loaded(first));
    Ok(())
}

#[test]
#[cfg(unix)]
fn a_session_can_reclaim_only_idle_file_workers_on_capacity_failure() -> Result<()> {
    use crate::workers::pool::Unavailable;
    let Some(dir) = isolated_host()? else {
        return Ok(());
    };
    let file = dir.join("qwen").join(STT.files[0].path);
    fs::create_dir_all(file.parent().unwrap())?;
    fs::write(file, b"a")?;
    let ready = std::str::from_utf8(crate::workers::native::whisper::READY)?;
    test_support::write_program(
        &dir.join("boubou-whisper"),
        &format!("#!/bin/sh\nprintf '%s' '{ready}' >&4\nread -r line <&4\n"),
    );
    let runtime = Runtime::new(&dir, true);
    let models = Selection {
        budget: TokenBudget::default(),
        stt: Some(&STT),
        llm: None,
        tts: None,
        vad: None,
        turn: None,
    };
    let session = runtime.session_workers(models, &|| Ok(()))?;
    let model = Model::Recognition(&STT);
    let file = runtime.ops.lease(model, &|| Ok(()))?;
    let admit = || {
        session.with_capacity(|| {
            anyhow::ensure!(!runtime.ops.pool.loaded(model), Unavailable::Capacity);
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
        Err(anyhow::Error::new(Unavailable::Capacity).context(crate::workers::budget::DeviceMemory))
    });
    assert!(matches!(
        pressure.unwrap_err().downcast_ref(),
        Some(Unavailable::Capacity)
    ));
    assert!(runtime.ops.pool.loaded(model));
    admit()?;
    assert!(!runtime.ops.pool.loaded(model));
    assert!(session.pool.loaded(model));
    Ok(())
}

#[test]
#[cfg(unix)]
fn desktop_removal_waits_for_other_owners_and_the_install_lock() -> Result<()> {
    let Some(dir) = isolated_host()? else {
        return Ok(());
    };
    use std::sync::Arc;
    let root = crate::models::install::desktop_root()?;
    assert!(root.starts_with(&dir));
    let service = || Arc::new(Runtime::new(root.parent().unwrap(), true));
    let runtime = service();
    let held = crate::assets::preparation_lock(&root)?;
    let source = root.join(STT.files[0].path);
    fs::create_dir_all(source.parent().unwrap())?;
    fs::write(&source, b"a")?;
    let cache = dirs::cache_dir().unwrap().join("boubou");
    assert!(cache.starts_with(&dir));
    let inventory = crate::models::install::Inventory::new(&cache, true);
    let import = || {
        inventory.native_files(
            Model::Recognition(&STT),
            Some(true),
            std::time::Duration::ZERO,
            &|| Ok(()),
        )
    };
    assert!(matches!(
        import().unwrap_err().downcast_ref(),
        Some(crate::workers::pool::Unavailable::Busy)
    ));
    let download = root.join("incomplete.part");
    fs::write(&download, b"unfinished")?;
    let voices = root.parent().unwrap().join("voices");
    fs::create_dir(&voices)?;
    assert!(runtime.clone().remove_desktop_files().is_err());
    assert!(runtime.remove_desktop_files().is_err());
    assert!(download.exists());
    drop(held);
    import()?;
    // An unreadable peer cannot block recovery from our own complete partial.
    use std::os::unix::fs::PermissionsExt;
    let installed = inventory.root.join(STT.files[0].path);
    let mut partial = installed.as_os_str().to_owned();
    partial.push(".part");
    fs::rename(&installed, &partial)?;
    fs::set_permissions(&source, fs::Permissions::from_mode(0o000))?;
    import()?;
    service().remove_desktop_files()?;
    assert!(!download.exists());
    assert!(!source.exists());
    assert_eq!(fs::read(installed)?, b"a");
    assert!(voices.is_dir() && root.join("install.lock").is_file());
    Ok(())
}
