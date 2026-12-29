use super::*;
use crate::activity::{Activity, Source};

#[test]
fn progress_counts_a_matching_pin_in_another_snapshot_only_when_complete() -> Result<()> {
    use crate::models::catalog::{Selection, reference};

    let cache = env::temp_dir().join(format!("boubou-shared-pin-{}", std::process::id()));
    fs::create_dir(&cache)?;
    let inventory = Inventory::new(&cache, true);
    let target = Selection::resolve([("tts", "qwen3-tts:0.6b-customvoice")])?;
    let required = Model::Speech(target.tts.unwrap()).assets();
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
    assert_eq!(inventory.progress(target)?.0, 0);
    partial.set_len(shared.size)?;
    drop(partial);
    let done = inventory.progress(target)?.0;
    // A sibling snapshot is optional. A link rejected by the Windows
    // worker or a file we cannot open must not block a fresh download.
    #[cfg(windows)]
    {
        fs::hard_link(&file, cache.join("linked"))?;
        assert_eq!(inventory.progress(target)?.0, 0);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&file, fs::Permissions::from_mode(0o000))?;
        if fs::File::open(&file).is_err() {
            assert_eq!(inventory.progress(target)?.0, 0);
        }
    }
    fs::remove_dir_all(&cache)?;
    assert_eq!(done, shared.size);
    Ok(())
}

#[test]
fn the_speech_lock_deadline_only_applies_while_waiting() -> Result<()> {
    if crate::test_support::passed_alone() {
        return Ok(());
    }
    let cache = env::temp_dir().join(format!("boubou-speech-lock-{}", std::process::id()));
    let inventory = Inventory::new(&cache, true);
    let prepare = || {
        inventory
            .native_files(
                Model::Speech(&crate::models::catalog::POCKET),
                Some(true),
                std::time::Duration::ZERO,
                &|| Ok(()),
            )
            .unwrap_err()
    };
    let activity = Activity::default();
    let operation = activity.admit(Source::Http, None).unwrap();
    let held = assets::preparation_lock(&cache.join("qwen"))?;
    assert!(matches!(
        operation.run(prepare).downcast_ref(),
        Some(crate::workers::pool::Unavailable::Busy)
    ));
    assert_eq!(activity.snapshot().entries[0].phase, Phase::Waiting);
    drop(held);
    assert!(matches!(
        prepare().downcast_ref(),
        Some(crate::workers::InferenceError::MissingFiles)
    ));
    fs::remove_dir_all(cache)?;
    Ok(())
}
