use super::*;
use crate::{Runtime, assets::sha256, models::catalog::POCKET, test_support};
use anyhow::Result;
use std::{collections::HashSet, env, fs, path::Path, process};

#[test]
fn each_native_binding_pins_distinct_files_for_its_worker() {
    for model in Model::supported().filter(|m| *m != Model::PrivateVoice) {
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
        if let Model::Speech(s) = model {
            assert_eq!(Path::new(s.state.path).file_stem().unwrap(), s.voice);
        }
    }
}

fn isolated_host() -> Result<Option<std::path::PathBuf>> {
    // Run beside an isolated build receipt without mutating the Cargo binaries.
    let exe = env::current_exe()?;
    if !exe.ends_with("test-host") {
        let dir = env::temp_dir().join(format!(
            "boubou-assets-{}-{:?}",
            process::id(),
            std::thread::current().id()
        ));
        fs::create_dir(&dir)?;
        let test = dir.join("test-host");
        fs::copy(exe, &test)?;
        let output = process::Command::new(test)
            .args(["--exact", std::thread::current().name().unwrap()])
            .env("HOME", &dir)
            .output()?;
        fs::remove_dir_all(dir)?;
        let log = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && log.contains("1 passed"), "{log}");
        return Ok(None);
    }
    Ok(Some(exe.parent().unwrap().to_owned()))
}

const fn tiny(asset: &Asset) -> Asset {
    Asset {
        path: asset.path,
        size: 1,
        sha256: "ca978112ca1bbdcafac231b39a23dc4da786eff8147c4e72b9807785afee48bb",
    }
}

#[test]
fn discovery_does_not_replace_offline_verification_or_worker_readiness() -> Result<()> {
    let Some(dir) = isolated_host()? else {
        return Ok(());
    };
    let runtime = Runtime::new(&dir, true);
    const FIXTURE: Speech = Speech {
        tokenizer: tiny(&POCKET.tokenizer),
        weights: tiny(&POCKET.weights),
        state: tiny(&POCKET.state),
        ..POCKET
    };
    let model = Model::Speech(&FIXTURE);
    let prepare = || runtime.prepare(model, &|| Ok(()));
    let worker = "#!/bin/sh\nexit 1\n";
    let helper = dir.join("boubou-pocket");
    test_support::write_program(&helper, worker);
    fs::write(
        dir.join("BUILD.json"),
        json!({"pocket_sha256":sha256(worker.as_bytes(), None)?}).to_string(),
    )?;
    let files = FIXTURE
        .files()
        .map(|asset| dir.join("qwen").join(asset.path));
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

const STT: Recognizer = Recognizer {
    weights: tiny(&RECOGNIZERS[0].weights),
    peak: 1,
    ..RECOGNIZERS[0]
};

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
        stt: Some(&STT),
        llm: Some(&LLM),
        tts: None,
    };
    for asset in models.models().flat_map(Model::assets) {
        let file = dir.join("qwen").join(asset.path);
        fs::create_dir_all(file.parent().unwrap())?;
        fs::write(file, b"a")?;
    }
    let stt = std::str::from_utf8(crate::workers::native::whisper::READY)?;
    let llm = std::str::from_utf8(crate::generation::READY)?;
    test_support::write_program(
        &dir.join("boubou-whisper"),
        &format!("#!/bin/sh\nprintf '%s' '{stt}' >&4\nexit 37\n"),
    );
    test_support::write_program(
        &dir.join("boubou-llama"),
        &format!("#!/bin/sh\n/bin/sleep 0.2\nprintf '%s' '{llm}' >&4\nread -r line <&4\n"),
    );
    let err = runtime
        .open(models, crate::realtime::Mode::Public, &|| Ok(()))
        .err()
        .expect("crashed stage");
    assert_eq!(err.downcast_ref::<Model>(), Some(&Model::Recognition(&STT)));
    Ok(())
}

#[test]
fn a_session_can_reclaim_only_idle_file_workers_on_capacity_failure() -> Result<()> {
    use crate::workers::pool::Unavailable;
    let Some(dir) = isolated_host()? else {
        return Ok(());
    };
    let file = dir.join("qwen").join(STT.weights.path);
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
    assert!(runtime.ops.pool.loaded(model));
    admit()?;
    assert!(!runtime.ops.pool.loaded(model));
    assert!(session.pool.loaded(model));
    Ok(())
}

#[test]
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
    let source = root.join(STT.weights.path);
    fs::create_dir_all(source.parent().unwrap())?;
    fs::write(&source, b"a")?;
    let cache = dirs::cache_dir().unwrap().join("boubou");
    assert!(cache.starts_with(&dir));
    let inventory = crate::models::install::Inventory::new(&cache);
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
    service().remove_desktop_files()?;
    assert!(!download.exists());
    assert!(!source.exists());
    assert_eq!(fs::read(cache.join("qwen").join(STT.weights.path))?, b"a");
    assert!(voices.is_dir() && root.join("install.lock").is_file());
    Ok(())
}
