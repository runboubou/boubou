use super::*;
use crate::activity::{Activity, Source};
use std::{env, sync::atomic::AtomicUsize};

#[cfg(unix)]
#[test]
fn a_new_text_record_needs_an_explicit_isolated_probe_result() -> Result<()> {
    use crate::{
        Cancelled,
        models::pin::{self, Incompatible},
        test_support::{isolated_host, write_program},
    };
    if !pin::supported() {
        return Ok(());
    }
    let Some(dir) = isolated_host()? else {
        return Ok(());
    };
    let host = crate::Runtime::new(&dir, true);
    let inventory = &host.executor.files;
    let manifest = crate::test_support::gguf();
    let mut pending = manifest.clone();
    pending.variant.clear();
    let online = crate::Runtime::new(&dir, false);
    assert!(pin::hub::Candidate::new(pending.clone(), None, Some("other")).is_err());
    let choice = pin::hub::Candidate::new(pending, None, Some("llama.cpp"))?;
    assert!(choice.manifest().record().is_err());
    assert!(!host.can_reuse(choice.preview()));
    // A preview is useful for sizing, but must fail before looking for a
    // worker or claiming space. No executable is installed at this point.
    let Model::Generation(preview) = choice.preview() else {
        unreachable!()
    };
    let selection = crate::models::catalog::Selection::from(preview.clone());
    for error in [
        host.prepare(choice.preview(), &|| Ok(())).unwrap_err(),
        host.verify(choice.preview(), &|| Ok(())).unwrap_err(),
        host.check_session_capacity(&selection, &|| Ok(()))
            .unwrap_err(),
        host.generate_text(preview, "hello", |_| panic!(), &|| Ok(()))
            .unwrap_err(),
    ] {
        assert_eq!(
            error.root_cause().to_string(),
            "Prepare this selection before opening it"
        );
    }
    assert!(
        online
            .prepare_hub(&choice, &|| Err(Cancelled.into()))
            .err()
            .unwrap()
            .is::<Cancelled>()
    );
    assert!(host.prepare_hub(&choice, &|| panic!("offline")).is_err());
    assert!(!inventory.root.exists());
    let digest = &manifest.files[0].sha256;
    let variant = &manifest.variant;
    let path = inventory.root.join("blobs").join(digest);
    fs::create_dir_all(path.parent().unwrap())?;
    fs::write(&path, b"gguf")?;
    let record = manifest.record()?;
    let model = record.model(None, None)?;
    let worker = dir.join("boubou-llama");
    // Exercise the boundary after host inspection. The fake reader checks
    // the handle and launch arguments, without loading weights.
    let prepare = |reply: &str, check: &dyn Fn() -> Result<()>| {
        write_program(
            &worker,
            &format!(
                r#"#!/bin/sh
[ "$1" = --bb1 ] && [ "$6" = probe ] && [ "$7" = '{variant}' ] &&
[ "$8" = '{}' ] && [ "$9" = "$BOUBOU_MODEL_FDS" ] && [ "${{10}}" = 4 ] && [ "${{11}}" = '{digest}' ] &&
[ "$(cat /dev/fd/$9)" = gguf ] || exit 1
printf 'bb1\n{reply}' >&4
[ '{reply}' != 'gguf/1 ' ] || : > "$0.partial"
read -r line <&4
"#,
                crate::protocol::llama::TEXT_VERSION
            ),
        );
        let pending = records::Pending::begin(
            &inventory.root,
            std::slice::from_ref(&model),
            Duration::ZERO,
            check,
        )?;
        let files = [(model.assets()[0], fs::File::open(&path)?)];
        inventory.probe_new(&model, &files, &|m, file| {
            host.executor.probe(m, file, check)
        })?;
        assert_eq!(std::io::Seek::stream_position(&mut &files[0].1)?, 0);
        pending.publish(check)
    };
    let rejected = prepare("gguf/1 invalid\n", &|| Ok(())).unwrap_err();
    assert!(rejected.is::<Incompatible>() && rejected.is::<Model>());
    let ambiguous = prepare("gguf/1 ambiguous\n", &|| Ok(())).unwrap_err();
    assert!(
        ambiguous.is::<Incompatible>()
            && ambiguous.is::<crate::protocol::llama::AmbiguousReasoning>()
    );
    let wrong = prepare("llama/4\n", &|| Ok(())).unwrap_err();
    assert!(!wrong.is::<Incompatible>() && wrong.is::<Model>());
    let partial = dir.join("boubou-llama.partial");
    let reservation = dirs::data_local_dir().unwrap().join("boubou/workers/0");
    let cancel = prepare("gguf/1 ", &|| {
        if partial.exists() {
            assert!(fs2::FileExt::try_lock_exclusive(&fs::File::open(&reservation)?).is_err());
            anyhow::bail!(Cancelled);
        }
        Ok(())
    })
    .unwrap_err();
    assert!(cancel.is::<Cancelled>());
    fs2::FileExt::try_lock_exclusive(&fs::File::open(&reservation)?)?;
    assert!(records::ids(&inventory.root)?.is_empty());
    let error = host.verify(&model, &|| Ok(())).unwrap_err();
    assert!(matches!(
        error.downcast_ref(),
        Some(InferenceError::MissingFiles)
    ));
    prepare("gguf/1 ready\n", &|| Ok(()))?;
    assert_eq!(records::load(&inventory.root, &record.id)?, record);
    // A verified local selection does not need another probe or write.
    use std::os::unix::fs::PermissionsExt;
    let lock = inventory.root.join("install.lock");
    fs::set_permissions(&lock, fs::Permissions::from_mode(0o400))?;
    let check = || Ok(());
    let cached = || {
        inventory.author(
            model.assets()[0],
            None,
            |_| Ok(model.clone()),
            &|_, _| panic!("unexpected probe"),
            &check,
        )
    };
    cached()?;
    fs::remove_file(&lock)?;
    let mode = fs::metadata(&inventory.root)?.permissions();
    fs::set_permissions(&inventory.root, fs::Permissions::from_mode(0o500))?;
    let result = cached();
    // Only this launch keeps the verified file. Removing the path must not
    // bypass inspection of the deliberately invalid GGUF fixture.
    fs::remove_file(path)?;
    if !lock.exists() {
        // A missing file on an unwritable volume needs a writable cache.
        let missing = cached().err().unwrap();
        assert_eq!(
            missing.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::PermissionDenied
        );
    }
    fs::set_permissions(&inventory.root, mode)?;
    let (selected, verified) = result?;
    let Model::Generation(llm) = selected else {
        unreachable!()
    };
    let selection = crate::models::catalog::Selection::from(llm);
    let error = host
        .open_with(selection.clone(), &verified, &check)
        .err()
        .unwrap();
    assert!(error.is::<Incompatible>());
    let error = host.open(selection, &check).err().unwrap();
    assert!(matches!(
        error.downcast_ref(),
        Some(InferenceError::MissingFiles)
    ));
    Ok(())
}

#[test]
fn progress_counts_a_matching_pin_in_another_snapshot_only_when_complete() -> Result<()> {
    use crate::models::catalog::{Selection, reference};

    let cache = env::temp_dir().join(format!("boubou-shared-pin-{}", std::process::id()));
    fs::create_dir(&cache)?;
    let inventory = Inventory::new(&cache);
    let target = Selection::resolve([("tts", "qwen3-tts:0.6b-customvoice")])?;
    let model = Model::Speech(target.tts.clone().unwrap());
    let required = model.assets();
    let source = Model::Reference(reference("qwen3-tts:1.7b-base", None).unwrap());
    let shared = source
        .assets()
        .into_iter()
        .find(|a| a.path.ends_with("/tokenizer_config.json"))
        .unwrap();
    assert!(
        required
            .iter()
            .any(|a| a.path != shared.path && a.sha256 == shared.sha256)
    );
    let file = inventory.root.join(shared.path);
    fs::create_dir_all(file.parent().unwrap())?;
    let partial = fs::File::create(&file)?;
    partial.set_len(shared.size - 1)?;
    assert_eq!(inventory.progress(&target)?.0, 0);
    partial.set_len(shared.size)?;
    drop(partial);
    let done = inventory.progress(&target)?.0;
    // A sibling snapshot is optional. A link rejected by the Windows
    // worker or a file we cannot open must not block a fresh download.
    #[cfg(windows)]
    {
        fs::hard_link(&file, cache.join("linked"))?;
        assert_eq!(inventory.progress(&target)?.0, 0);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&file, fs::Permissions::from_mode(0o000))?;
        if fs::File::open(&file).is_err() {
            assert_eq!(inventory.progress(&target)?.0, 0);
        }
    }
    fs::remove_dir_all(&cache)?;
    assert_eq!(done, shared.size);
    Ok(())
}

#[test]
fn missing_bytes_follow_verified_files_and_count_each_digest_once() -> Result<()> {
    if crate::test_support::passed_alone() {
        return Ok(());
    }
    let cache = env::temp_dir().join(format!("boubou-missing-{}", std::process::id()));
    let inventory = Inventory::new(&cache);
    let digest = crate::digest::sha256(&b"abcdef"[..])?;
    let [first, second] = [
        "hub/models--owner--name/snapshots/one/weights",
        "hub/models--owner--name/snapshots/two/weights",
    ]
    .map(|path| {
        fs::create_dir_all(inventory.root.join(path).parent().unwrap()).unwrap();
        Asset {
            path,
            size: 6,
            sha256: digest.as_str(),
        }
    });
    let missing = || {
        inventory.missing_assets(
            [first, second].into_iter(),
            &mut Verified::default(),
            &|| Ok(()),
        )
    };
    let file = inventory.root.join(first.path);
    let partial = inventory.root.join(format!("{}.part", first.path));
    assert_eq!(missing()?.unwrap().bytes(), 6);
    // Only the snapshot that receives the download can resume.
    fs::write(
        inventory.root.join(format!("{}.part", second.path)),
        b"abcde",
    )?;
    assert_eq!(missing()?.unwrap().bytes(), 6);
    fs::write(&partial, b"abc")?;
    assert_eq!(missing()?.unwrap().bytes(), 3);
    fs::write(&file, b"badbad")?;
    assert_eq!(missing()?.unwrap().bytes(), 3);
    fs::write(&partial, b"badbad")?;
    assert_eq!(missing()?.unwrap().bytes(), 6);
    fs::write(&partial, b"abcdef")?;
    assert_eq!(missing()?, Some(Missing::default()));
    fs::remove_file(&partial)?;
    fs::write(&file, b"abcdef")?;
    assert_eq!(missing()?, None);
    fs::remove_dir_all(cache)?;
    Ok(())
}

#[test]
fn preparation_rechecks_a_larger_download_and_stays_cancellable() -> Result<()> {
    if crate::test_support::passed_alone() {
        return Ok(());
    }
    let cache = env::temp_dir().join(format!("boubou-recheck-{}", std::process::id()));
    let inventory = Inventory::new(&cache);
    let model = Model::Speech(crate::models::catalog::POCKET);
    let asset = model.assets()[0];
    let partial = inventory.root.join(format!("{}.part", asset.path));
    fs::create_dir_all(partial.parent().unwrap())?;
    fs::File::create(&partial)?.set_len(asset.size - 2)?;

    let mut approved = Missing(BTreeMap::from([(asset.sha256.to_owned(), 1)]));
    let estimate = approved.clone();
    let transfer = |grant: &Missing, check: &dyn Fn() -> Result<()>| {
        inventory.files(
            &model.assets(),
            &Verified::default(),
            Duration::MAX,
            check,
            Access::Approved(grant),
        )
    };
    let error = transfer(&approved, &|| Ok(())).unwrap_err();
    let reason = error.downcast_ref::<Recheck>().unwrap();
    assert_eq!((reason.digest.as_str(), reason.bytes), (asset.sha256, 2));
    assert_eq!(partial.metadata()?.len(), asset.size - 2);
    approved.expand(reason);
    assert_eq!(approved.bytes(), 2);
    assert!(approved.covers(&estimate) && !estimate.covers(&approved));
    let mut available = Missing::default();
    available.expand(reason);
    assert_eq!(available, Missing::default());

    let writer = download::preparation(&inventory.root, asset.sha256, &|| Ok(()))?;
    let checks = std::cell::Cell::new(0);
    let error = transfer(&approved, &|| {
        checks.set(checks.get() + 1);
        ensure!(checks.get() < 4, crate::Cancelled);
        Ok(())
    })
    .unwrap_err();
    assert!(error.is::<crate::Cancelled>());
    drop(writer);
    fs::remove_dir_all(cache)?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn migration_extends_only_matching_prefixes_and_verifies_complete_files() -> Result<()> {
    let Some(home) = crate::test_support::isolated_host()? else {
        return Ok(());
    };
    let cache = account_root()?;
    let old = dirs::cache_dir().unwrap().join("boubou/qwen");
    assert!(cache.starts_with(&home) && old.starts_with(&home));
    let sha256 = crate::digest::sha256(&b"abcdef"[..])?;
    let asset = Asset {
        path: "hf.co/owner/model/weights",
        sha256: &sha256,
        size: 6,
    };
    let relative = format!("blobs/{sha256}.part");
    let source = old.join(&relative);
    let partial = root(&cache).join(&relative);
    fs::create_dir_all(source.parent().unwrap())?;
    fs::write(&source, b"abcd")?;
    fs::create_dir_all(old.join("records"))?;
    fs::write(old.join("records/notes"), b"keep")?;
    migrate(&cache, &|| Ok(()))?;
    assert!(!root(&cache).exists());

    let inventory = Inventory::new(&cache);
    let target = crate::models::catalog::Selection::resolve([("stt", "whisper-tiny")])?;
    let model = target.models().next().unwrap();
    let weights = model.assets()[0];
    let path = old.join(weights.path);
    fs::create_dir_all(path.parent().unwrap())?;
    fs::File::create(path)?.set_len(weights.size)?;
    assert_eq!(inventory.progress(&target)?, (weights.size, weights.size));
    // A matching size is just a preflight hint. The bytes still need verification.
    assert!(
        inventory
            .import(
                weights,
                &pin(weights)?,
                Access::Inspect,
                Duration::ZERO,
                0,
                &|| Ok(())
            )?
            .is_none()
    );
    assert_eq!(inventory.progress(&target)?.0, 0);

    let reuse = || {
        inventory.files(
            &[asset],
            &Verified::default(),
            Duration::ZERO,
            &|| Ok(()),
            Access::Reuse,
        )
    };
    // A content request cannot make use of an incomplete prefix.
    assert!(reuse().unwrap_err().is::<InferenceError>());
    assert!(!partial.exists());
    let missing =
        || inventory.missing_assets([asset].into_iter(), &mut Verified::default(), &|| Ok(()));
    fs::create_dir_all(partial.parent().unwrap())?;
    fs::write(&partial, b"ab")?;
    assert_eq!(missing()?.unwrap().bytes(), 2);
    assert_eq!(fs::read(&partial)?, b"abcd");
    for other in [&b"xy"[..], b"wrong", b"badbad", b"toolong"] {
        fs::write(&source, other)?;
        assert_eq!(missing()?.unwrap().bytes(), 2);
        assert_eq!(fs::read(&partial)?, b"abcd");
    }
    fs::write(&source, b"abcd")?;
    fs::write(&partial, b"abcdXX")?;
    assert_eq!(missing()?.unwrap().bytes(), 6);
    fs::write(&source, b"abcdef")?;
    let installed = inventory.root.join(location(asset));
    // The remaining downloads need all the available space. Use this file in place.
    let files = inventory.files(
        &[asset],
        &Verified::default(),
        Duration::ZERO,
        &|| Ok(()),
        Access::Download(u64::MAX),
    )?;
    assert_eq!(std::io::read_to_string(&files[0].1)?, "abcdef");
    assert!(!installed.exists());
    drop(files);
    assert_eq!(std::io::read_to_string(&reuse()?[0].1)?, "abcdef");
    assert_eq!(missing()?, None);
    assert_eq!(fs::read(&installed)?, b"abcdef");
    assert!(!partial.exists());
    fs::write(&installed, b"broken")?;
    assert_eq!(fs::read(&source)?, b"abcdef");
    Ok(())
}

#[test]
fn the_speech_lock_deadline_only_applies_while_waiting() -> Result<()> {
    if crate::test_support::passed_alone() {
        return Ok(());
    }
    let cache = env::temp_dir().join(format!("boubou-speech-lock-{}", std::process::id()));
    let inventory = Inventory::new(&cache);
    let prepare = || {
        inventory
            .open(
                &Model::Speech(crate::models::catalog::POCKET),
                Access::Reuse,
                std::time::Duration::ZERO,
                &|| Ok(()),
            )
            .unwrap_err()
    };
    let activity = Activity::default();
    let operation = activity.admit(Source::Http, None).unwrap();
    static NOTICES: AtomicUsize = AtomicUsize::new(0);
    listen(|message| {
        if message.starts_with("Waiting") {
            NOTICES.fetch_add(1, Ordering::Relaxed);
        }
    });
    let held = download::preparation_lock(&inventory.root)?;
    let error = operation.run(prepare);
    assert!(matches!(
        error.downcast_ref(),
        Some(crate::Unavailable::Busy)
    ));
    assert_eq!(activity.snapshot().entries[0].phase, Phase::Waiting);
    assert_eq!(NOTICES.load(Ordering::Relaxed), 0);

    let message = format!("{error:#}");
    assert!(
        message.contains("model files") && !message.contains("worker"),
        "{message}"
    );
    let checks = std::cell::Cell::new(0);
    let error = download::retain(&inventory.root, &|| {
        checks.set(checks.get() + 1);
        ensure!(checks.get() < 3, crate::Cancelled);
        Ok(())
    })
    .unwrap_err();
    assert!(error.is::<crate::Cancelled>());
    assert_eq!(NOTICES.load(Ordering::Relaxed), 1);
    drop(held);
    assert!(matches!(
        prepare().downcast_ref(),
        Some(crate::InferenceError::MissingFiles)
    ));
    fs::remove_dir_all(cache)?;
    Ok(())
}
