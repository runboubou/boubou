use super::*;

#[test]
fn a_gap_expires_start_controls_but_never_prevents_stopping() {
    use std::time::Duration;
    let host = Activity::default();
    let game = host.admit(Source::Game, None).unwrap();
    let current = || host.snapshot().entries[0].control.unwrap();
    let renew = || game.controls_until(Instant::now() + Duration::from_secs(2));
    assert!(game.commit(None, Transition::Consent(24)).unwrap());
    let old = current();
    game.controls_until(Instant::now());
    renew();
    assert!(!host.control(old.token, Command::Approve));
    assert!(host.control(current().token, Command::Approve));
    let pause = current();
    game.controls_until(Instant::now());
    assert!(host.control(pause.token, Command::Pause));
    assert_eq!(current().action, Command::Cancel);
    renew();
    let resume = current();
    assert_eq!(resume.action, Command::Resume);
    game.controls_until(Instant::now());
    assert!(!host.control(resume.token, Command::Resume));
    assert!(host.control(current().token, Command::Cancel));
}

#[test]
fn a_shown_stop_survives_lost_authority_before_and_after_a_refresh() {
    for action in [Command::Approve, Command::Pause, Command::Resume] {
        for refreshed in [false, true] {
            let host = Activity::default();
            let game = host.admit(Source::Game, None).unwrap();
            let current = || host.snapshot().entries[0].control.unwrap();
            assert!(game.commit(None, Transition::Consent(24)).unwrap());
            while current().action != action {
                assert!(host.control(current().token, current().action));
            }
            let shown = current();
            game.controls_until(Instant::now());
            if refreshed {
                assert_eq!(current().token, shown.token);
            }
            if action != Command::Pause {
                assert!(!host.control(shown.token, action));
            }
            assert!(host.control(shown.token, Command::Cancel));
            assert!(game.cancelled());
        }
    }
}

#[test]
fn a_stop_during_a_publication_check_wins_over_its_result() {
    for found in [false, true] {
        let host = Activity::default();
        let game = host.admit(Source::Game, None).unwrap();
        assert!(game.commit(None, Transition::Consent(24)).unwrap());
        let shown = host.snapshot().entries[0].control.unwrap();
        game.controls_until(Instant::now());
        let result = game.ready(&|| Ok(()), false, || {
            assert!(host.control(shown.token, Command::Cancel));
            found
        });
        assert!(result.unwrap_err().is::<crate::Cancelled>());
    }
}

#[test]
fn buttons_expire_when_the_operation_prompt_or_host_changes() {
    for name in [None, Some("Reader".to_string())] {
        let host = Activity::default();
        let writer = host.admit(Source::Preparation, name.clone()).unwrap();
        let other = host.admit(Source::Preparation, name).unwrap();
        let ask = |op: &Operation, bytes| {
            let ticket = op.ready(&|| Ok(()), false, || false).unwrap();
            assert!(op.commit(ticket, Transition::Consent(bytes)).unwrap());
            op.0.lock().unwrap().entry.control.unwrap().token
        };
        let first = ask(&writer, 3);
        let second = ask(&other, 3);
        assert!(!Activity::default().control(first, Command::Approve));
        assert!(!host.control(first, Command::Resume));
        assert!(host.control(first, Command::Approve));
        let full = ask(&writer, 6);
        assert!(!host.control(first, Command::Approve));
        assert!(host.control(full, Command::Approve));
        let button = || host.snapshot().entries[0].control.unwrap().token;
        let ticket = host.snapshot().entries[0].control;
        let pause = ticket.unwrap().token;
        assert!(writer.commit(ticket, Transition::Retry).unwrap());
        assert_eq!(button(), pause);
        writer.set_phase(Phase::Downloading(3, 6));
        assert!(host.control(pause, Command::Pause));
        writer.set_phase(Phase::Verifying);
        assert_eq!(writer.phase(), Phase::Paused);
        assert!(host.control(button(), Command::Resume));
        let resumed = button();
        assert!(writer.check_ticket(ticket).is_err());
        assert!(!writer.commit(ticket, Transition::Consent(9)).unwrap());
        assert!(!writer.commit(ticket, Transition::Retry).unwrap());
        assert!(!writer.commit(ticket, Transition::Complete).unwrap());
        assert_eq!(button(), resumed);
        assert_eq!(writer.phase(), Phase::Waiting);
        assert!(!host.control(pause, Command::Cancel));
        assert!(host.control(second, Command::Cancel));
        other.set_phase(Phase::Downloading(6, 6));
        assert_eq!(other.phase(), Phase::Waiting);
        assert!(other.cancelled() && !writer.cancelled());
        let late = button();
        writer.retire();
        assert!(!host.control(late, Command::Pause));
        assert!(host.maintenance().is_err());
    }
}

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

#[test]
fn detaching_ends_open_questions_and_keeps_approved_work() {
    let host = Activity::default();
    let ops = [(); 4].map(|()| host.admit(Source::Preparation, None).unwrap());
    let [running, paused, asking, idle] = &ops;
    let button = |i: usize| host.snapshot().entries[i].control;
    let ask = |op: &Operation| op.commit(None, Transition::Consent(3));
    for op in [running, paused, asking] {
        assert!(ask(op).unwrap());
    }
    assert!(host.control(button(0).unwrap().token, Command::Approve));
    assert!(host.control(button(1).unwrap().token, Command::Approve));
    assert!(host.control(button(1).unwrap().token, Command::Pause));
    let ticket = button(0);
    let old = [0, 1, 2].map(|i| button(i).unwrap());

    host.set_controls_available(false);
    assert!(!host.controls_available());
    assert!((0..4).all(|i| button(i).is_none()));
    assert!(asking.cancelled());
    assert!(asking.ready(&|| Ok(()), false, || false).is_err());
    let unseen = host.admit(Source::Preparation, None).unwrap();
    assert!(ask(&unseen).unwrap_err().is::<crate::Cancelled>());

    host.set_controls_available(true);
    for control in old {
        assert!(!host.control(control.token, control.action));
        assert!(!host.control(control.token, Command::Cancel));
    }
    // The writer never notices that its button was replaced.
    running.check_ticket(ticket).unwrap();
    assert!(running.commit(ticket, Transition::Retry).unwrap());
    assert_eq!(paused.phase(), Phase::Paused);
    assert!(host.control(button(0).unwrap().token, Command::Pause));
    assert!(host.control(button(1).unwrap().token, Command::Resume));
    // Work that had not asked yet can still get an answer.
    assert!(ask(idle).unwrap());
    assert!(host.control(button(3).unwrap().token, Command::Approve));

    // Approval of a smaller amount does not answer a larger question.
    let ticket = button(3);
    host.set_controls_available(false);
    assert!(idle.commit(ticket, Transition::Consent(6)).is_err());
    assert!(idle.cancelled() && !running.cancelled() && !paused.cancelled());
}
