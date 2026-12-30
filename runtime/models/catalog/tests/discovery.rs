use super::*;
use crate::{
    digest::sha256,
    models::cache::{Access, Inventory},
};
use serde_json::json;

#[test]
fn a_single_nondefault_voice_installs_the_binding_but_not_other_voices() -> Result<()> {
    let Some(dir) = isolated_host()? else {
        return Ok(());
    };
    let runtime = Runtime::new(&dir, true);
    let default = Model::Speech(Bound::builtin(&POCKET));
    let selection = Selection::resolve([("voice", "marius"), ("tts", POCKET.model)])?;
    let other = selection.models().next().unwrap();
    assert_eq!(
        other,
        Model::Speech(Bound::builtin(&POCKET).with_voice(Some("marius")).unwrap())
    );
    test_support::write_program(&dir.join("boubou-pocket"), "#!/bin/sh\nexit 1\n");
    for asset in other.assets() {
        let path = dir.join("models").join(asset.path);
        fs::create_dir_all(path.parent().unwrap())?;
        fs::File::create(path)?.set_len(asset.size)?;
    }
    assert_eq!(runtime.state(&default), (true, false));
    assert!(runtime.installed(&other));
    assert!(!runtime.installed(&default));
    Ok(())
}

#[test]
fn local_admission_never_combines_files_from_separate_stores() -> Result<()> {
    let Some(dir) = isolated_host()? else {
        return Ok(());
    };
    test_support::write_program(&dir.join("boubou-pocket"), "#!/bin/sh\nexit 1\n");
    const VOICE: Speech = Speech {
        files: &[tiny(&POCKET.files[0])],
        state: Some(tiny(POCKET.state.as_ref().unwrap())),
        ..POCKET
    };
    let model = Model::Speech(Bound::builtin(&VOICE));
    let stores = ["first", "second"].map(|name| dir.join(name));
    let write = |store: &Path, asset: Asset<&str>| -> Result<()> {
        let path = store.join("models").join(asset.path);
        fs::create_dir_all(path.parent().unwrap())?;
        Ok(fs::write(path, b"a")?)
    };
    for (store, asset) in stores.iter().zip(model.assets()) {
        write(store, asset)?;
    }
    let [offline, desktop] = [Runtime::new(&stores[0], true), Runtime::desktop(&stores[1])];
    let refused = |host: &Runtime| {
        assert!(!host.installed(&model) && !host.can_reuse(&model));
        assert!(matches!(
            host.prepare(&model, &|| Ok(())).unwrap_err().downcast_ref(),
            Some(crate::InferenceError::MissingFiles)
        ));
    };
    refused(&offline);
    refused(&desktop);
    write(&stores[1], model.assets()[0])?;
    desktop.prepare(&model, &|| Ok(()))?;
    assert!(desktop.installed(&model));
    refused(&offline);
    Ok(())
}

#[test]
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
    let model = Model::Speech(Bound::builtin(&FIXTURE));
    let prepare = || runtime.prepare(&model, &|| Ok(()));
    let worker = "#!/bin/sh\nexit 1\n";
    let helper = dir.join("boubou-pocket");
    test_support::write_program(&helper, worker);
    fs::write(
        dir.join("BUILD.json"),
        json!({"pocket_sha256":sha256(worker.as_bytes())?}).to_string(),
    )?;
    let files = model
        .assets()
        .into_iter()
        .map(|asset| dir.join("models").join(asset.path))
        .collect::<Vec<_>>();
    for path in &files {
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(path, b"a")?;
    }
    prepare()?;
    for path in files {
        fs::remove_file(&path)?;
        assert_eq!(runtime.state(&model), (false, false));
        assert!(prepare().is_err());
        fs::write(&path, b"b")?;
        let complete = path.with_file_name(format!(
            "{}.part",
            path.file_name().unwrap().to_str().unwrap()
        ));
        fs::write(&complete, b"a")?;
        assert_eq!(runtime.state(&model), (true, false));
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

#[test]
fn local_reuse_respects_the_removal_lock_and_recovers_a_complete_partial() -> Result<()> {
    let Some(dir) = isolated_host()? else {
        return Ok(());
    };
    let inventory = Inventory::new(&dir);
    let installed = inventory.root.join(STT.files[0].path);
    let mut partial = installed.as_os_str().to_owned();
    partial.push(".part");
    fs::create_dir_all(installed.parent().unwrap())?;
    fs::write(&partial, b"a")?;
    let model = Model::Recognition(Bound::builtin(&STT));
    let reuse = || inventory.open(&model, Access::Reuse, std::time::Duration::ZERO, &|| Ok(()));
    let removal = crate::models::cache::preparation_lock(&inventory.root)?;
    assert!(matches!(
        reuse().unwrap_err().downcast_ref(),
        Some(crate::Unavailable::Busy)
    ));
    assert!(!installed.exists());
    drop(removal);
    reuse()?;
    assert_eq!(fs::read(installed)?, b"a");
    Ok(())
}
