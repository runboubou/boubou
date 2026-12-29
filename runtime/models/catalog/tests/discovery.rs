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
        let path = dir.join("qwen").join(asset.path);
        fs::create_dir_all(path.parent().unwrap())?;
        fs::File::create(path)?.set_len(asset.size)?;
    }
    assert_eq!(runtime.state(&default), (true, false));
    assert!(runtime.installed(&other));
    assert!(!runtime.installed(&default));
    Ok(())
}

#[test]
fn offline_voice_admission_can_reuse_only_the_other_default_cache() -> Result<()> {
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
    let desktop = crate::models::cache::desktop_root()?;
    let api = dirs::cache_dir().unwrap().join("boubou");
    let host = Inventory::new(desktop.parent().unwrap());
    let cli = Inventory::new(&api);
    for (asset, root) in model.assets().into_iter().zip([&host.root, &cli.root]) {
        let path = root.join(asset.path);
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(path, b"a")?;
    }
    assert!(!cli.present(&model, false));
    let runtime = Runtime::new(&api, true);
    assert!(
        runtime
            .prepare(&model, &|| Ok(()))
            .unwrap_err()
            .is::<crate::InferenceError>()
    );
    assert!(!runtime.installed(&model));
    let desktop = Runtime::desktop(desktop.parent().unwrap());
    assert!(!desktop.installed(&model));
    assert!(desktop.can_reuse(&model));
    assert!(cli.can_reuse(&model, true));
    let custom = Runtime::desktop(&dir);
    assert!(!custom.can_reuse(&model));
    assert!(matches!(
        custom
            .prepare(&model, &|| Ok(()))
            .unwrap_err()
            .downcast_ref(),
        Some(crate::InferenceError::MissingFiles)
    ));
    let lock = crate::models::cache::preparation_lock(&host.root)?;
    assert!(matches!(
        desktop
            .prepare(&model, &|| Ok(()))
            .unwrap_err()
            .downcast_ref(),
        Some(crate::Unavailable::Busy)
    ));
    drop(lock);
    desktop.prepare(&model, &|| Ok(()))?;
    assert!(desktop.installed(&model));
    let files = cli.open(
        &model,
        Access::Reuse,
        std::time::Duration::from_secs(2),
        &|| Ok(()),
    )?;
    assert_eq!(files.len(), 2);
    assert!(cli.present(&model, false));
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
        .map(|asset| dir.join("qwen").join(asset.path))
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
fn peer_import_respects_the_removal_lock_and_recovers_a_complete_partial() -> Result<()> {
    let Some(dir) = isolated_host()? else {
        return Ok(());
    };
    let root = crate::models::cache::desktop_root()?;
    assert!(root.starts_with(&dir));
    let held = crate::models::cache::preparation_lock(&root)?;
    let source = root.join(STT.files[0].path);
    fs::create_dir_all(source.parent().unwrap())?;
    fs::write(&source, b"a")?;
    let cache = dirs::cache_dir().unwrap().join("boubou");
    assert!(cache.starts_with(&dir));
    let inventory = crate::models::cache::Inventory::new(&cache);
    let model = Model::Recognition(Bound::builtin(&STT));
    let import = || inventory.open(&model, Access::Reuse, std::time::Duration::ZERO, &|| Ok(()));
    assert!(matches!(
        import().unwrap_err().downcast_ref(),
        Some(crate::Unavailable::Busy)
    ));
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
    assert_eq!(fs::read(installed)?, b"a");
    Ok(())
}
