use super::*;
use crate::trace::Refusal;

#[test]
fn desktop_key_does_not_refresh_heartbeat() {
    let mut fixture = DesktopKeyFixture::new();
    let epoch = fixture.game.link.epoch.as_ref().unwrap();
    let heard = epoch.heard;
    let at = epoch.game.as_ref().unwrap().at;
    fixture.key(100, 400);
    let epoch = fixture.game.link.epoch.as_ref().unwrap();
    assert_eq!(epoch.heard, heard);
    assert_eq!(epoch.game.as_ref().unwrap().at, at);
    let (_, earliest, press, _) = key_times(fixture.sample);
    assert!(
        fixture
            .game
            .claim_talk_key(Some(earliest), press, None)
            .is_some()
    );
}

#[test]
fn desktop_key_barriers_invalidate_queued_and_claimed_reports() {
    for barrier in ["ack", "generation", "decision", "clock"] {
        for claimed in [false, true] {
            let mut f = DesktopKeyFixture::new();
            let (_, earliest, press, _) = key_times(f.sample);
            f.key(100, 400);
            if claimed {
                assert!(f.game.claim_talk_key(Some(earliest), press, None).is_some());
                f.key(100, 400);
            }
            match barrier {
                "ack" | "generation" => {
                    let epoch = f.game.link.epoch.as_ref().unwrap();
                    let welcome = epoch.key_welcome.unwrap();
                    let mut first = status("k3h9x0qa", f.next_s, welcome);
                    if barrier == "ack" {
                        first["ack"] = json!(welcome - 1);
                    } else {
                        first["gen"] = json!(epoch.r#gen + 1);
                    }
                    app(
                        &f.mailbox,
                        2,
                        [first, status("k3h9x0qa", f.next_s + 1, welcome)],
                    );
                    f.game.tick_with(&mut f.host, false).unwrap();
                }
                "decision" => {
                    let epoch = f.game.link.epoch.as_mut().unwrap();
                    epoch.request_decision(
                        DecisionStatus::Enabled,
                        &mut Out::default(),
                        Instant::now(),
                    );
                }
                "clock" => {
                    let epoch = f.game.link.epoch.as_mut().unwrap();
                    let mut offset = f.sample;
                    offset.wall -= Duration::from_secs(2);
                    assert!(epoch.key_matcher.arm(offset));
                    let (up, _, _, at) = key_times(offset);
                    let mut receipt = offset;
                    receipt.before += Duration::from_millis(500);
                    receipt.after += Duration::from_millis(500);
                    receipt.wall += Duration::from_millis(500);
                    assert!(epoch.key_matcher.report(7, up, at, receipt));
                    f.game.tick_with(&mut f.host, false).unwrap();
                }
                _ => unreachable!(),
            }
            assert!(f.game.take_key_reset(), "{barrier}, claimed={claimed}");
            assert!(!f.game.take_key_reset(), "{barrier}, claimed={claimed}");
            assert_eq!(
                f.game.claim_talk_key(Some(earliest), press, None),
                None,
                "{barrier}, claimed={claimed}"
            );
        }
    }
}

#[test]
fn desktop_key_fixture_claims_a_real_report_only_once() {
    for report in [false, true] {
        let mut fixture = crate::link::DesktopKeyFixture::new();
        let base = fixture.base();
        if report {
            fixture.key(100, 400);
        }
        let earliest = base + Duration::from_millis(200);
        let press = base + Duration::from_millis(250);
        assert_eq!(
            fixture
                .game
                .claim_talk_key(Some(earliest), press, None)
                .is_some(),
            report
        );
        assert_eq!(
            fixture.game.claim_talk_key(Some(earliest), press, None),
            None
        );
    }
}

#[test]
fn a_refused_key_tells_a_closed_desktop_from_a_missed_comparison() {
    let mut f = DesktopKeyFixture::new();
    let (_, earliest, press, _) = key_times(f.sample);
    let base = f.base();
    let at = |ms| base + Duration::from_millis(ms);
    let refused = |f: &mut DesktopKeyFixture, earliest, press| {
        assert_eq!(f.game.claim_talk_key(Some(earliest), press, None), None);
        f.game.key_refusal(Some(earliest), press, None)
    };
    assert_eq!(refused(&mut f, earliest, press), Refusal::NoReport);
    f.key(100, 400);
    let refusal = refused(&mut f, at(50), at(95));
    assert!(
        matches!(refusal, Refusal::Report { lower, upper, .. } if lower < 0.0 && upper > 0.0),
        "{refusal}"
    );
    // The pending write closes the key, although the clock is armed again.
    let epoch = f.game.link.epoch.as_mut().unwrap();
    epoch.request_decision(DecisionStatus::Enabled, &mut Out::default(), Instant::now());
    assert!(epoch.key_matcher.armed());
    assert_eq!(refused(&mut f, earliest, press), Refusal::Closed);
    f.game.link.epoch.as_mut().unwrap().hard_fence_key();
    assert_eq!(refused(&mut f, earliest, press), Refusal::Unarmed);
}

#[test]
fn desktop_key_survives_welcome_delivery_before_writer_records_it() {
    let mailbox = Mailbox::new();
    let (mut game, mut host, stage) = staged(&mailbox, 2);
    let sample = past_key_sample();
    game.link.epoch.as_mut().unwrap().staged_key_sample = Some(sample);
    assert!(stage.replace());
    let s = ready(&mailbox).unwrap();
    let (up, earliest, press, at) = key_times(sample);
    app(
        &mailbox,
        2,
        [
            status("k3h9x0qa", 3, s),
            json!({"e": "k3h9x0qa", "s": 4, "t": "key", "up": up, "at": at}),
        ],
    );
    game.tick_with(&mut host, false).unwrap();
    assert_eq!(game.link.epoch.as_ref().unwrap().handled, 2);
    stage.record();
    let deadline = Instant::now() + Duration::from_secs(5);
    while game.link.epoch.as_ref().unwrap().handled < 4 {
        game.tick_with(&mut host, false).unwrap();
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(game.claim_talk_key(Some(earliest), press, None).is_some());
    app(
        &mailbox,
        2,
        [json!({"e": "k3h9x0qa", "s": 4, "t": "key", "up": up, "at": at})],
    );
    game.tick_with(&mut host, false).unwrap();
    assert_eq!(game.claim_talk_key(Some(earliest), press, None), None);
}

#[test]
fn desktop_grant_lapse_fences_before_status_recovery() {
    for (extension, expired) in [(None, true), (Some(1), true), (Some(3), false)] {
        let mailbox = Mailbox::new();
        let (mut game, _host, welcome) = connected(&mailbox, true);
        game.take_key_reset();
        let now = Instant::now();
        let base = now - Duration::from_secs(1);
        let wall = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            - Duration::from_secs(1);
        let wall_ms = wall.as_millis() as u64;
        let sample = |ms| desktop::key::Sample {
            before: base + Duration::from_millis(ms),
            after: base + Duration::from_millis(ms),
            wall: Duration::from_millis(wall_ms + ms),
        };
        let epoch = game.link.epoch.as_mut().unwrap();
        epoch.game.as_mut().unwrap().at = now - Duration::from_secs(2);
        assert!(epoch.key_matcher.arm(sample(0)));
        assert!(
            epoch
                .key_matcher
                .report(7, wall_ms + 10, wall_ms + 30, sample(40))
        );
        let grant =
            extension.map(|seconds| now - Duration::from_secs(2) + Duration::from_secs(seconds));
        game.fence_expired_key(now, grant);
        assert_eq!(game.take_key_reset(), expired);

        // A fresh status in the same mailbox pass cannot restore pre-fence evidence.
        let mut fresh = status("k3h9x0qa", 4, welcome);
        fresh["v"] = json!(2);
        game.link
            .handle(Message::parse(&fresh.to_string()).unwrap(), now);
        let old_press = base + Duration::from_millis(20);
        let claim = game
            .link
            .epoch
            .as_mut()
            .unwrap()
            .key_matcher
            .claim(old_press, old_press, None);
        assert_eq!(claim.is_none(), expired);
    }
}

#[test]
fn desktop_key_pause_resume_invalidates_queued_and_claimed_permission() {
    let mailbox = Mailbox::new();
    let (mut game, _host, s) = connected(&mailbox, true);
    game.take_key_reset();
    let now = Instant::now();
    let wall = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap();
    let base = now - Duration::from_secs(1);
    let wall_ms = wall.as_millis() as u64 - 1000;
    let sample = |ms| desktop::key::Sample {
        before: base + Duration::from_millis(ms),
        after: base + Duration::from_millis(ms),
        wall: Duration::from_millis(wall_ms + ms),
    };
    let matcher = &mut game.link.epoch.as_mut().unwrap().key_matcher;
    assert!(matcher.arm(sample(0)));
    assert!(matcher.report(7, wall_ms + 10, wall_ms + 30, sample(40)));
    let press = base + Duration::from_millis(20);

    let mut paused = status("k3h9x0qa", 4, s);
    paused["v"] = json!(2);
    paused["paused"] = json!(true);
    let mut resumed = status("k3h9x0qa", 5, s);
    resumed["v"] = json!(2);
    game.link
        .handle(Message::parse(&paused.to_string()).unwrap(), now);
    game.link
        .handle(Message::parse(&resumed.to_string()).unwrap(), now);

    assert!(game.take_key_reset());
    assert!(!game.take_key_reset());
    assert_eq!(game.claim_talk_key(Some(press), press, None), None);
    assert!(game.talk_until().is_some());
}

#[test]
fn desktop_key_reset_checks_the_old_clock_before_rearming() {
    for fault in [false, true] {
        let mailbox = Mailbox::new();
        let (mut game, _host, welcome) = connected(&mailbox, true);
        game.take_key_reset();
        let now = Instant::now();
        let sample = desktop::key::Sample {
            before: now,
            after: now,
            wall: Duration::from_secs(1_700_000_000),
        };
        let next = desktop::key::Sample {
            before: now + Duration::from_secs(2),
            after: now + Duration::from_secs(2),
            wall: sample.wall + Duration::from_secs(if fault { 1 } else { 2 }),
        };
        let epoch = game.link.epoch.as_mut().unwrap();
        assert!(epoch.key_matcher.arm(sample));
        epoch.reset_key_with(Some(next));
        assert_eq!(epoch.key_fence, fault.then_some(None));
        assert_eq!(epoch.key_matcher.armed(), !fault);
        assert!(game.take_key_reset());

        if fault {
            let epoch = game.link.epoch.as_mut().unwrap();
            epoch.key_fence = Some(Some(welcome + 1));
            epoch.reset_key_with(Some(next));
            assert_eq!(epoch.key_fence, Some(Some(welcome + 1)));
            assert!(!epoch.key_matcher.armed());
        }
    }

    let mailbox = Mailbox::new();
    let (mut game, _host, _) = connected(&mailbox, true);
    let epoch = game.link.epoch.as_mut().unwrap();
    epoch.reset_key_with(None);
    assert_eq!(epoch.key_fence, Some(None));
    assert!(!epoch.key_matcher.armed());
}

#[test]
fn desktop_post_io_clock_check_fences_claimed_permission_before_grant_expires() {
    for fault in [false, true] {
        let mailbox = Mailbox::new();
        let (mut game, _host, _) = connected(&mailbox, true);
        game.take_key_reset();
        let mut sample = past_key_sample();
        if fault {
            sample.wall += Duration::from_secs(1);
        }
        let (up, earliest, press, at) = key_times(sample);
        let epoch = game.link.epoch.as_mut().unwrap();
        assert!(epoch.key_matcher.arm(sample));
        let receipt = desktop::key::Sample {
            before: sample.before + Duration::from_millis(450),
            after: sample.after + Duration::from_millis(450),
            wall: sample.wall + Duration::from_millis(450),
        };
        assert!(epoch.key_matcher.report(7, up, at, receipt));
        assert!(epoch.key_matcher.claim(earliest, press, None).is_some());
        assert!(game.talk_until().is_some());

        // Model the post-read sample while the earlier grant remains live.
        game.check_desktop_key_clock();
        assert_eq!(game.take_key_reset(), fault);
        assert_eq!(game.talk_until().is_none(), fault);
        assert_eq!(
            game.link.epoch.as_ref().unwrap().key_fence,
            fault.then_some(None)
        );
    }
}

#[test]
fn desktop_clock_fault_requires_a_new_status_acknowledgement() {
    for unavailable in [false, true] {
        let mailbox = Mailbox::new();
        let (mut game, _host, welcome) = connected(&mailbox, true);
        game.take_key_reset();
        let now = Instant::now();
        let sample = desktop::key::Sample {
            before: now,
            after: now,
            wall: Duration::from_secs(1_700_000_000),
        };
        let epoch = game.link.epoch.as_mut().unwrap();
        assert!(epoch.key_matcher.arm(sample));
        let bad = desktop::key::Sample {
            wall: sample.wall + Duration::from_secs(2),
            ..sample
        };
        epoch.check_key_clock((!unavailable).then_some(bad));
        assert_eq!(epoch.key_fence, Some(None));
        epoch.reset_key();
        assert!(!epoch.key_matcher.armed());
        assert!(game.take_key_reset());
        assert!(game.talk_until().is_none());

        let send_status = |game: &mut Game, seq, ack, paused| {
            let mut line = status("k3h9x0qa", seq, ack);
            line["v"] = json!(2);
            line["paused"] = json!(paused);
            game.link
                .handle(Message::parse(&line.to_string()).unwrap(), Instant::now());
        };
        send_status(&mut game, 4, welcome, true);
        send_status(&mut game, 5, welcome, false);
        assert!(game.talk_until().is_none());

        let epoch = game.link.epoch.as_mut().unwrap();
        let body = Message::parse(
            r#"{"v":2,"e":"k3h9x0qa","s":1,"t":"status","ack":0,"b":"k3h9x0qa","mode":"idle"}"#,
        )
        .unwrap()
        .body;
        epoch.queue(body);
        let host_status = epoch.next_s;
        epoch.file(Instant::now());
        assert_eq!(epoch.key_fence, Some(Some(host_status)));
        send_status(&mut game, 6, welcome, false);
        assert!(game.talk_until().is_none());
        send_status(&mut game, 7, host_status, false);
        assert!(game.talk_until().is_some());
        assert!(
            game.take_key_reset(),
            "recovery must not consume the sticky reset"
        );
        assert_eq!(game.claim_talk_key(Some(now), now, None), None);
    }
}

#[test]
fn desktop_key_requires_preceding_ack_and_is_consumed_once() {
    for status_first in [true, false] {
        let mailbox = Mailbox::new();
        let (mut game, mut host, s) = connected(&mailbox, true);
        let epoch = game.link.epoch.as_mut().unwrap();
        epoch.game.as_mut().unwrap().ack = s - 1;
        epoch.awaiting_state = Some(s);

        let sample = past_key_sample();
        assert!(epoch.key_matcher.arm(sample));
        let (up, earliest, press, at) = key_times(sample);

        let (status_s, key_s) = if status_first { (4, 5) } else { (5, 4) };
        let status = status("k3h9x0qa", status_s, s);
        let key = json!({"e": "k3h9x0qa", "s": key_s, "t": "key", "up": up, "at": at});
        if status_first {
            app(&mailbox, 2, [status, key.clone()]);
        } else {
            app(&mailbox, 2, [key.clone(), status]);
        }
        game.tick_with(&mut host, false).unwrap();
        let claim = game.claim_talk_key(Some(earliest), press, None);
        assert_eq!(claim.is_some(), status_first);
        app(&mailbox, 2, [key]);
        game.tick_with(&mut host, false).unwrap();
        assert_eq!(game.claim_talk_key(Some(earliest), press, None), None);
    }
}

const RIGHT_CTRL: Button = Button::Key(157);

#[test]
fn an_app_that_asks_names_changes_and_withdraws_its_talk_key() {
    let side = Button::Mouse(4);
    for (asks, named) in [
        (true, Some(RIGHT_CTRL)),
        (true, Some(side)),
        (true, None),
        (false, Some(side)),
        (false, None),
    ] {
        let mailbox = Mailbox::new();
        let mut greeting = hello("k3h9x0qa");
        if asks {
            greeting["named_key"] = json!(true);
        }
        let (mut game, _host, s) = connected_by(&mailbox, true, greeting);
        let name = |game: &mut Game, seq, named: Option<Button>| {
            let mut line = status("k3h9x0qa", seq, s);
            line["v"] = json!(2);
            if let Some(named) = named {
                line["talk_key"] = json!(named);
            }
            let message = Message::parse(&line.to_string()).unwrap();
            game.link.handle(message, Instant::now());
        };
        name(&mut game, 4, Some(RIGHT_CTRL));
        assert_eq!(game.talk_until().unwrap().1, RIGHT_CTRL);
        game.take_key_reset();
        let sample = past_key_sample();
        let (up, earliest, press, at) = key_times(sample);
        let matcher = &mut game.link.epoch.as_mut().unwrap().key_matcher;
        assert!(matcher.arm(sample));
        assert!(matcher.report(5, up, at, desktop::key::Sample::now().unwrap()));

        name(&mut game, 6, named);
        // Without the request it stays Right Ctrl.
        let counts = if asks { named } else { Some(RIGHT_CTRL) };
        assert_eq!(game.talk_until().map(|(_, named, _)| named), counts);
        // Speech and reports of the last key end with it.
        let same = counts == Some(RIGHT_CTRL);
        assert_eq!(game.take_key_reset(), !same);
        let claim = game.claim_talk_key(Some(earliest), press, None);
        assert_eq!(claim.is_some(), same);
        assert_eq!(game.connected_app(), Some("example"));
    }
}

#[test]
fn held_speech_waits_until_the_game_answers_the_ready_welcome() {
    for version in [1, 2] {
        let mailbox = Mailbox::new();
        let (mut game, mut host) = waiting(&mailbox);
        let app = |mut line: Value| {
            line["v"] = json!(version);
            mailbox.app(&[line]);
        };
        let mut greeting = hello("k3h9x0qa");
        if version == 2 {
            greeting["talk_key"] = json!(true);
        }
        app(greeting);
        game.tick_with(&mut host, false).unwrap();
        assert_eq!(game.talk_until(), None);
        // The game is live, but has been told to wait.
        app(status("k3h9x0qa", 2, 1));
        game.tick_with(&mut host, false).unwrap();
        assert!(game.eligible());
        assert_eq!(game.connected_app(), None);
        assert_eq!(game.talk_until(), None);

        // The session is being set up.
        host.loading = false;
        game.activate_desktop("k3h9x0qa", "test-runner-key", |_| true);
        game.tick_with(&mut host, false).unwrap();
        assert!(game.linked() && game.configuring());
        assert_eq!(game.talk_until(), None);
        let deadline = Instant::now() + Duration::from_secs(5);
        while game.configuring() {
            game.tick_with(&mut host, false).unwrap();
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }

        // The game can read the ready welcome, but its latest status does not answer it.
        let ready = until(&mut game, &mut host, &mailbox, |m| m["text"] == true);
        let s = ready["s"].as_u64().unwrap();
        app(status("k3h9x0qa", 3, s - 1));
        game.tick_with(&mut host, false).unwrap();
        assert!(game.linked() && game.eligible() && !game.configuring());
        assert_eq!(game.talk_until(), None);

        app(status("k3h9x0qa", 4, s));
        game.tick_with(&mut host, false).unwrap();
        let epoch = game.link.epoch.as_ref().unwrap();
        let end = epoch.game.as_ref().unwrap().at + STALE;
        assert_eq!(
            game.talk_until(),
            (version == 2).then_some((App::Named("example"), RIGHT_CTRL, end))
        );
    }
}

#[test]
fn held_speech_lasts_until_the_latest_status_goes_stale_or_pauses() {
    let mailbox = Mailbox::new();
    let (mut game, mut host, s) = connected(&mailbox, true);
    let (_, _, first) = game.talk_until().unwrap();
    // A pass that reads no new status moves nothing.
    game.tick_with(&mut host, false).unwrap();
    assert_eq!(
        game.talk_until(),
        Some((App::Named("example"), RIGHT_CTRL, first))
    );
    app(&mailbox, 2, [status("k3h9x0qa", 4, s)]);
    game.tick_with(&mut host, false).unwrap();
    assert!(game.talk_until().unwrap().2 > first);

    let mut paused = status("k3h9x0qa", 5, s);
    paused["paused"] = json!(true);
    app(&mailbox, 2, [paused]);
    game.tick_with(&mut host, false).unwrap();
    assert!(game.linked());
    assert_eq!(game.talk_until(), None);
    app(&mailbox, 2, [status("k3h9x0qa", 6, s)]);
    game.tick_with(&mut host, false).unwrap();
    assert!(game.talk_until().is_some());

    // The next status is overdue, but the link is still open.
    let epoch = game.link.epoch.as_mut().unwrap();
    epoch.game.as_mut().unwrap().at = Instant::now() - STALE - Duration::from_millis(1);
    assert!(game.linked());
    assert_eq!(game.talk_until(), None);
}

#[test]
fn held_speech_needs_a_welcome_that_offers_voice() {
    let mailbox = Mailbox::new();
    let (game, _host, _) = connected(&mailbox, false);
    assert_eq!(game.connected_app(), Some("example"));
    assert_eq!(game.talk_until(), None);

    // The microphone stops during a conversation.
    let mailbox = Mailbox::new();
    let (mut game, mut host, _) = connected(&mailbox, true);
    assert!(game.talk_until().is_some());
    game.voice_lost();
    assert_eq!(game.talk_until(), None);
    let later = until(&mut game, &mut host, &mailbox, |m| m["voice"] == false);
    app(
        &mailbox,
        2,
        [status("k3h9x0qa", 4, later["s"].as_u64().unwrap())],
    );
    game.tick_with(&mut host, false).unwrap();
    assert_eq!(game.connected_app(), Some("example"));
    assert_eq!(game.talk_until(), None);
}

#[test]
fn held_speech_ends_with_the_connection_and_with_the_save() {
    // The game goes silent.
    let mailbox = Mailbox::new();
    let (mut game, mut host, _) = connected(&mailbox, true);
    assert!(game.talk_until().is_some());
    game.link.epoch.as_mut().unwrap().heard = Instant::now() - SILENT - Duration::from_secs(1);
    game.tick_with(&mut host, false).unwrap();
    assert!(!game.linked());
    assert_eq!(game.talk_until(), None);

    // Another save has to be welcomed first, however live it is.
    let mailbox = Mailbox::new();
    let (mut game, mut host, _) = connected(&mailbox, true);
    mailbox.app(&[hello("m4j0y1rb")]);
    game.tick_with(&mut host, false).unwrap();
    assert_eq!(game.talk_until(), None);
    mailbox.app(&[status("m4j0y1rb", 2, 1)]);
    game.tick_with(&mut host, false).unwrap();
    assert!(game.eligible());
    assert_eq!(game.talk_until(), None);
}

#[test]
fn held_speech_is_not_taken_from_a_game_linked_before_this_start() {
    let mailbox = Mailbox::new();
    let (mut game, mut host) = waiting(&mailbox);
    // Its first lines already answer an earlier BouBou.
    mailbox.app(&[hello("k3h9x0qa"), status("k3h9x0qa", 7, 3)]);
    game.tick_with(&mut host, false).unwrap();
    host.loading = false;
    game.activate_desktop("k3h9x0qa", "test-runner-key", |_| true);
    mailbox.app(&[status("k3h9x0qa", 8, 3)]);
    game.tick_with(&mut host, false).unwrap();
    assert!(!game.linked());
    assert_eq!(game.talk_until(), None);
}
