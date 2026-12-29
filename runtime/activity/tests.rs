use super::*;

#[test]
fn work_and_maintenance_exclude_each_other_until_the_last_owner_leaves() {
    let host = Activity::default();
    let game = host.admit(Source::Game, None).unwrap();
    let copy = game.clone();
    game.retire();
    drop(game);
    assert!(host.snapshot().entries.is_empty());
    assert!(matches!(host.maintenance(), Err(Busy::Game)));
    let http = host.admit(Source::Http, None).unwrap();
    drop(copy);
    assert!(matches!(host.maintenance(), Err(Busy::Other)));
    let view = host.snapshot();
    drop(http);
    let claim = host.maintenance().unwrap();
    assert!(host.admit(Source::Realtime, None).is_none());
    drop(claim);
    let next = host.admit(Source::Game, None).unwrap();
    assert_ne!(view.entries[0].id, host.snapshot().entries[0].id);
    drop(next);
    host.maintenance().unwrap().commit();
    assert!(host.admit(Source::Http, None).is_none());
}

#[test]
fn a_game_blocks_replacement_regardless_of_which_app_arrived_first() {
    for order in [
        [Source::Realtime, Source::Game],
        [Source::Game, Source::Realtime],
    ] {
        let host = Activity::default();
        let _calls = order.map(|source| host.admit(source, None).unwrap());
        assert!(matches!(host.maintenance(), Err(Busy::Game)));
    }
}

#[test]
fn playback_and_overlapping_stages_only_light_their_own_operation() {
    let host = Activity::default();
    let game = host.admit(Source::Game, Some("Reader".into())).unwrap();
    let _http = host.admit(Source::Http, Some("Reader".into())).unwrap();
    game.set_connected(true);
    let generating = game.run(processing);
    let speaking = game.run(processing);
    let view = || host.snapshot().entries;
    assert!(view()[0].active && !view()[1].active);
    drop(generating);
    assert!(view()[0].active);
    game.set_active(true);
    drop(speaking);
    assert!(view()[0].active);
    game.set_active(false);
    assert!(view()[0].connected && !view()[0].active);
    assert!(current().is_none());
}
