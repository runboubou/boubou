use super::*;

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
    let held = assets::preparation_lock(&cache.join("qwen"))?;
    assert!(matches!(
        prepare().downcast_ref(),
        Some(crate::workers::pool::Unavailable::Busy)
    ));
    drop(held);
    assert!(matches!(
        prepare().downcast_ref(),
        Some(crate::workers::InferenceError::MissingFiles)
    ));
    fs::remove_dir_all(cache)?;
    Ok(())
}
