use super::*;
use crate::{
    InferenceError, Unavailable,
    activity::{Command, Phase, Source},
    models::{
        cache::{NoSpace, desktop_root, listen, preparation_lock},
        pin::{Manifest, Origin, Part, Record, supported},
    },
};
use std::{
    cell::Cell,
    os::unix::fs::PermissionsExt,
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, Instant},
};

// A minimal ONNX interface and symbol table for the Kokoro inspector. Never executed.
fn graph() -> Vec<u8> {
    fn bytes(field: u8, data: &[u8]) -> Vec<u8> {
        let mut out = vec![field * 8 + 2];
        let mut n = data.len();
        while n >= 128 {
            out.push(n as u8 | 128);
            n >>= 7;
        }
        out.push(n as u8);
        out.extend(data);
        out
    }

    let mut symbols = vec![8, 178, 1, 8, 128, 4, 16, 2]; // [178, 512] uint8
    symbols.extend(bytes(9, &vec![0; 178 * 512]));
    let mut graph = bytes(5, &symbols);
    for (field, name, kind, rank) in [
        (11, "input_ids", 7, 2),
        (11, "style", 1, 2),
        (11, "speed", 1, 1),
        (12, "waveform", 1, 1),
    ] {
        let tensor = [vec![8, kind], bytes(2, &[10, 0].repeat(rank))].concat();
        let outlet = [bytes(1, name.as_bytes()), bytes(2, &bytes(1, &tensor))].concat();
        graph.extend(bytes(field, &outlet));
    }
    bytes(7, &graph)
}

fn install(root: &Path, second: f32) -> Result<Record> {
    let mut manifest = Manifest {
        reader: "kokoro".into(),
        variant: "en".into(),
        sources: vec![Origin {
            repo: "test/voices".into(),
            revision: "a".repeat(40),
        }],
        voices: vec!["First".into(), "Second".into()],
        files: Vec::new(),
    };
    let blobs = root.join("blobs");
    fs::create_dir_all(&blobs)?;
    for (role, path, data) in [
        ("graph", "onnx/model.onnx", graph()),
        (
            "tokenizer",
            "tokenizer.json",
            br#"{"model":{"vocab":{"$":0," ":16}}}"#.to_vec(),
        ),
        ("voice", "voices/af_a.bin", vec![0; 510 * 256 * 4]),
        (
            "voice",
            "voices/am_b.bin",
            second.to_le_bytes().repeat(510 * 256),
        ),
    ] {
        let sha256 = crate::digest::sha256(&data[..])?;
        fs::write(blobs.join(&sha256), &data)?;
        manifest.files.push(Part {
            role: role.into(),
            source: 0,
            path: path.into(),
            size: data.len() as u64,
            sha256,
        });
    }
    manifest.record()
}

fn host() -> Result<Option<std::path::PathBuf>> {
    if !supported() {
        return Ok(None);
    }
    let Some(dir) = test_support::isolated_whisper()? else {
        return Ok(None);
    };
    test_support::write_program(&dir.join("boubou-onnx"), "#!/bin/sh\nexit 1\n");
    Ok(Some(dir))
}

static HASHES: AtomicUsize = AtomicUsize::new(0);

fn count_blobs() {
    listen(|line| {
        if line == "Verifying pinned file" {
            HASHES.fetch_add(1, Ordering::Relaxed);
        }
    });
}

#[test]
fn authoring_checks_every_voice_before_publishing_and_reads_the_base_once() -> Result<()> {
    let Some(dir) = host()? else { return Ok(()) };
    let root = dir.join("qwen");
    let host = Runtime::new(&dir, true);
    let invalid = install(&root, f32::NAN)?;
    let model = invalid.model(None, None)?;
    host.verify(&model, &|| Ok(()))?;
    let error = host.prepare_bundle(&model, &|| Ok(())).unwrap_err();
    assert!(error.is::<crate::models::pin::inspect::Incompatible>());
    assert!(host.record(&invalid.id).is_err());
    host.prepare(&model, &|| Ok(()))?;
    assert_eq!(host.record(&invalid.id)?, invalid);
    // The other speaker's bytes are present, so only its launch finds the layout.
    let Model::Speech(second) = invalid.model(None, Some("Second"))? else {
        unreachable!()
    };
    assert!(!host.executor.missing_voice(&second));
    let error = host.speak(&second, "Hello.", &|| Ok(())).err().unwrap();
    assert!(error.is::<crate::models::pin::Incompatible>());

    let valid = install(&root, 1.)?;
    count_blobs();
    host.prepare_bundle(&valid.model(None, Some("Second"))?, &|| Ok(()))?;
    assert_eq!(HASHES.load(Ordering::Relaxed), 4);
    assert_eq!(host.record(&valid.id)?, valid);
    Ok(())
}

#[test]
fn desktop_hashes_once_per_attempt_and_releases_locks_on_consent_and_pause() -> Result<()> {
    let Some(dir) = host()? else { return Ok(()) };
    let root = dir.join("qwen");
    let record = install(&root, 1.)?;
    let models = [
        record.model(None, None)?,
        Model::Recognition(Bound::builtin(&SIX)),
    ];
    let host = Runtime::desktop(&dir);
    let op = host.activity.admit(Source::Preparation, None).unwrap();
    let partial = root.join(format!("{}.part", SIX.files[0].path));
    fs::create_dir_all(partial.parent().unwrap())?;
    // Compete only for the record writer. Cleanup should still be able to
    // run while this operation awaits consent or pauses at the writer.
    fs::create_dir_all(root.join("locks"))?;
    let writer = fs::File::create(root.join("locks/records"))?;
    fs2::FileExt::try_lock_exclusive(&writer)?;
    count_blobs();
    let approved = Cell::new(false);
    let paused = Cell::new(false);
    let start = Instant::now();
    let click = |command| {
        let control = host.activity.snapshot().entries[0].control.unwrap();
        assert!(host.activity.control(control.token, command));
    };
    host.prepare_for(&models, &op, &|| {
        anyhow::ensure!(
            start.elapsed() < Duration::from_secs(8),
            "stalled preparation"
        );
        match op.phase() {
            Phase::Consent(bytes) if !approved.replace(true) => {
                assert_eq!(bytes, 6);
                drop(preparation_lock(&root)?);
                fs::write(&partial, b"abcdef")?;
                click(Command::Approve);
            }
            Phase::Waiting if HASHES.load(Ordering::Relaxed) == 6 && !paused.replace(true) => {
                click(Command::Pause);
            }
            Phase::Paused => {
                drop(preparation_lock(&root)?);
                fs2::FileExt::unlock(&writer)?;
                click(Command::Resume);
            }
            Phase::Downloading(..) => anyhow::bail!("unexpected transfer"),
            Phase::Verifying
                if HASHES.load(Ordering::Relaxed) > 0 && host.record(&record.id).is_err() =>
            {
                assert!(preparation_lock(&root).is_err());
            }
            _ => (),
        }
        Ok(())
    })?;
    assert!(approved.get() && paused.get());
    assert_eq!(HASHES.load(Ordering::Relaxed), 9);
    assert_eq!(host.record(&record.id)?, record);
    let op = host.activity.admit(Source::Preparation, None).unwrap();
    host.prepare_for(&models, &op, &|| Ok(()))?;
    assert_eq!(HASHES.load(Ordering::Relaxed), 12);
    Ok(())
}

#[test]
fn local_preparation_respects_removal_and_needs_no_writes_after_installation() -> Result<()> {
    let Some(dir) = host()? else { return Ok(()) };
    let root = dir.join("qwen");
    let model = install(&root, 1.)?.model(None, None)?;
    let host = Runtime::desktop(&dir);
    let removal = preparation_lock(&root)?;
    let start = Instant::now();
    let error = host
        .prepare(&model, &|| {
            anyhow::ensure!(
                start.elapsed() < Duration::from_secs(2),
                "blocked behind cleanup"
            );
            Ok(())
        })
        .unwrap_err();
    assert!(matches!(error.downcast_ref(), Some(Unavailable::Busy)));
    drop(removal);
    host.prepare(&model, &|| Ok(()))?;
    let lock = root.join("install.lock");
    fs::remove_file(&lock)?;
    fs::set_permissions(&root, fs::Permissions::from_mode(0o500))?;
    let result = Runtime::new(&dir, true).prepare(&model, &|| Ok(()));
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
    result?;
    assert!(!lock.exists());
    Ok(())
}

#[test]
fn desktop_refuses_a_full_record_store_before_consent() -> Result<()> {
    let Some(dir) = host()? else { return Ok(()) };
    let root = dir.join("qwen");
    let model = install(&root, 1.)?.model(None, None)?;
    fs::remove_dir_all(root.join("blobs"))?;
    fs::create_dir(root.join("records"))?;
    fs::File::create(root.join("records/filler"))?.set_len(16 << 20)?;
    let host = Runtime::desktop(&dir);
    let op = host.activity.admit(Source::Preparation, None).unwrap();
    let error = host
        .prepare_for(&[model], &op, &|| {
            assert!(!matches!(
                op.phase(),
                Phase::Consent(_) | Phase::Downloading(..)
            ));
            Ok(())
        })
        .unwrap_err();
    assert!(error.is::<NoSpace>());
    assert!(format!("{error:#}").contains("boubou forget ID"));
    Ok(())
}

#[test]
fn online_content_neither_imports_nor_reserves_download_space_for_pins() -> Result<()> {
    let Some(dir) = host()? else { return Ok(()) };
    let desktop = desktop_root()?;
    let api = dirs::cache_dir().unwrap().join("boubou");
    assert!(desktop.starts_with(&dir) && api.starts_with(&dir));
    let model = install(&desktop, 1.)?.model(None, Some("Second"))?;
    let Model::Speech(voice) = &model else {
        unreachable!()
    };
    let host = Runtime::new(&api, false);
    assert!(host.can_reuse(&model));
    assert!(host.executor.missing_voice(voice));
    let selection = Selection::resolve_with([("tts", model.id())], |_, _, _| Ok(model.clone()))?;
    host.executor.files.check_space(&selection)?;
    let error = host.verify(&model, &|| Ok(())).unwrap_err();
    assert!(matches!(
        error.downcast_ref(),
        Some(InferenceError::MissingFiles)
    ));
    assert!(!api.join("qwen").exists());
    Runtime::desktop(&api).prepare(&model, &|| Ok(()))?;
    assert!(!host.executor.missing_voice(voice));
    host.verify(&model, &|| Ok(()))?;

    let speaker = model.assets().pop().unwrap();
    let file = api.join("qwen/blobs").join(speaker.sha256);
    fs::write(file, vec![0; speaker.size as usize])?;
    assert!(host.verify(&model, &|| Ok(())).is_err());
    assert!(host.executor.missing_voice(voice));

    // Name the damaged file, not its digest.
    fs::remove_dir_all(desktop.join("blobs"))?;
    let error = Runtime::desktop(&api)
        .prepare(&model, &|| Ok(()))
        .unwrap_err();
    assert!(format!("{error:#}").contains("am_b.bin is missing or corrupted"));
    Ok(())
}

#[test]
fn an_unstaged_pin_fails_before_a_built_in_download() -> Result<()> {
    let Some(dir) = host()? else { return Ok(()) };
    let record = Manifest {
        reader: "silero".into(),
        variant: "16k".into(),
        sources: vec![Origin {
            repo: "test/vad".into(),
            revision: "a".repeat(40),
        }],
        files: vec![Part {
            role: "graph".into(),
            source: 0,
            path: "model.onnx".into(),
            size: 1,
            sha256: "b".repeat(64),
        }],
        voices: Vec::new(),
    }
    .record()?;
    let Model::Detector(vad) = record.model(None, None)? else {
        unreachable!()
    };
    let models = Selection {
        stt: Some(Bound::builtin(&SIX)),
        vad: Some(vad),
        ..Selection::resolve([("stt", SIX.model)]).unwrap()
    };
    let host = Runtime::new(&dir, false);
    let op = host.activity.admit(Source::Realtime, None).unwrap();
    // Stops before the first request if the built-in model comes first.
    let check = || {
        anyhow::ensure!(
            !matches!(op.phase(), Phase::Downloading(..)),
            "started a download"
        );
        Ok(())
    };
    let error = op.run(|| host.open(models, &check)).err().unwrap();
    assert!(
        matches!(error.downcast_ref(), Some(InferenceError::MissingFiles)),
        "{error:#}"
    );
    Ok(())
}

#[test]
fn a_full_desktop_store_names_its_own_cache() -> Result<()> {
    let Some(_) = host()? else { return Ok(()) };
    let root = desktop_root()?;
    let model = install(&root, 1.)?.model(None, None)?;
    fs::create_dir(root.join("records"))?;
    fs::File::create(root.join("records/filler"))?.set_len(16 << 20)?;
    let cache = root.parent().unwrap();
    let error = Runtime::desktop(cache)
        .prepare(&model, &|| Ok(()))
        .unwrap_err();
    let space = error.downcast_ref::<NoSpace>().unwrap().to_string();
    assert!(space.contains("boubou list --pins --desktop"), "{space}");
    assert!(space.contains("boubou forget ID --desktop"), "{space}");
    assert!(!space.contains(&*cache.to_string_lossy()), "{space}");
    Ok(())
}
