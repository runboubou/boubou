use super::*;

fn click(app: &mut Preview, label: &str) {
    let row = app
        .rows()
        .into_iter()
        .find(|row| row.title == label)
        .unwrap();
    app.activate(row.action.unwrap());
}

#[test]
fn transfer_controls_leave_the_other_apps_alone() {
    let mut app = Preview::new("menu").unwrap();
    let rows = app.rows();
    assert_eq!(rows[0].detail, "Ready");
    assert_eq!(
        (rows[2].kind, rows[3].kind),
        (Kind::Connected, Kind::Active)
    );
    assert_eq!(rows[4].detail, "1.2 / 4.3 GB");
    assert_eq!(
        rows[4].kind,
        Kind::Transfer {
            percent: 28,
            paused: false
        }
    );
    click(&mut app, "Audiobook Reader");
    assert_eq!(
        app.rows()[4].kind,
        Kind::Transfer {
            percent: 28,
            paused: true
        }
    );
    click(&mut app, "Audiobook Reader");
    assert_eq!(app.rows(), rows);
    click(&mut app, "More");
    click(&mut app, "Cancel Download…");
    click(&mut app, "Go Back");
    assert_eq!(app.rows(), rows);
    click(&mut app, "More");
    click(&mut app, "Cancel Download…");
    click(&mut app, "Cancel Download");
    assert_eq!(app.rows()[..4], rows[..4]);
    assert_eq!(app.menu.clients.len(), 2);
}

#[test]
fn removal_requires_an_explicit_selection_and_confirmation() {
    let mut app = Preview::new("storage").unwrap();
    assert_eq!(app.rows().last().unwrap().kind, Kind::Disabled);
    app.activate(Action::Remove);
    assert_eq!(app.menu.downloads.len(), 2);
    click(&mut app, "Radio · Project Zomboid");
    click(&mut app, "Voice Notes");
    assert_eq!(app.rows().last().unwrap().title, "Remove 3 GB…");
    click(&mut app, "Voice Notes");
    click(&mut app, "Remove 2.4 GB…");
    click(&mut app, "Back");
    assert_eq!(app.menu.downloads.len(), 2);
    click(&mut app, "Remove 2.4 GB…");
    click(&mut app, "Remove");
    assert_eq!(app.menu.downloads.len(), 1);
    assert_eq!(app.menu.downloads[0].name, "Voice Notes");
    assert_eq!(app.menu.selected_bytes(), 0);
}

#[test]
fn consent_quit_and_settings_have_distinct_actions() {
    let mut app = Preview::new("consent").unwrap();
    assert_eq!(
        app.rows(),
        [
            Row::new(Kind::Header, "AI files for Audiobook Reader · 4.3 GB", ""),
            Row::item("Download", Action::Download(3)),
            Row::separator(),
            Row::item("Back", Action::Show(Page::Home)),
        ]
    );
    click(&mut app, "Back");
    assert_eq!(app.rows()[2].detail, "Download 4.3 GB…");
    click(&mut app, "More");
    click(&mut app, "Cancel Download…");
    click(&mut app, "Cancel Download");
    assert!(app.menu.clients.is_empty());
    let mut app = Preview::new("consent").unwrap();
    assert!(app.back());
    click(&mut app, "Audiobook Reader");
    click(&mut app, "Download");
    assert_eq!(app.menu.clients[0].activity, TRANSFER);
    click(&mut app, "More");
    click(&mut app, "Automatic Updates");
    assert!(app.menu.login && app.menu.updates == Some(false));
    click(&mut app, "Open at Login");
    assert!(!app.menu.login);
    click(&mut app, "Back");
    click(&mut app, "Quit BouBou…");
    click(&mut app, "Keep Running");
    assert!(!app.closed());
    click(&mut app, "Quit BouBou…");
    click(&mut app, "Quit BouBou");
    assert!(app.closed());
}

#[test]
fn the_host_can_stay_ready_while_one_app_reconnects() {
    let mut app = Preview::new("disconnected").unwrap();
    assert_eq!(app.rows()[0].detail, "Ready");
    click(&mut app, "Project Zomboid");
    assert_eq!(app.rows(), Preview::new("menu").unwrap().rows());
    let mut service = Preview::new("unavailable").unwrap();
    assert_eq!(service.rows()[0].detail, "Offline");
    assert_eq!(service.rows()[2].detail, "Retry");
    assert_eq!(service.rows().last().unwrap().action, Some(Action::Quit));
    click(&mut service, "Local Service");
    assert_eq!(service.rows(), Preview::new("idle").unwrap().rows());
}

#[test]
fn a_paused_transfer_can_be_cancelled_without_stopping_a_second_download() {
    let mut app = Preview::new("transfers").unwrap();
    let other = app.menu.clients[1].activity;
    click(&mut app, "More");
    let cancel = app
        .rows()
        .into_iter()
        .find(|r| r.detail == "Audiobook Reader")
        .unwrap();
    app.activate(cancel.action.unwrap());
    click(&mut app, "Cancel Download");
    assert_eq!(app.menu.clients.len(), 1);
    assert_eq!(app.menu.clients[0].activity, other);
    assert_eq!(app.rows()[2].detail, "150 / 600 MB");
}

#[test]
fn confirmations_follow_the_operation_even_if_names_repeat_or_rows_change() {
    let mut app = Preview::new("transfers").unwrap();
    app.menu.clients[1].name = app.menu.clients[0].name.clone();
    click(&mut app, "More");
    click(&mut app, "Cancel Download…");
    app.menu.clients.swap(0, 1);
    click(&mut app, "Cancel Download");
    assert_eq!(app.menu.clients.len(), 1);
    assert_eq!(app.rows()[2].detail, "150 / 600 MB");

    click(&mut app, "More");
    click(&mut app, "Cancel Download…");
    let cancel = app.rows().last().unwrap().action.unwrap();
    app.menu.clients[0].id += 1;
    assert_eq!(app.rows(), app.menu.rows_on(Page::Home));
    app.activate(cancel);
    assert_eq!(app.menu.clients.len(), 1);
    assert!(app.back());
    assert_eq!(app.rows()[2].detail, "150 / 600 MB");

    let mut consent = Preview::new("consent").unwrap();
    let download = consent.rows()[1].action.unwrap();
    consent.menu.clients.clear();
    assert_eq!(consent.rows(), consent.menu.rows_on(Page::Home));
    consent.activate(download);
    assert!(consent.back());
    assert_eq!(consent.rows(), Preview::new("idle").unwrap().rows());
}

#[test]
fn back_cancels_selection_and_quit_respects_local_activity() {
    let mut app = Preview::new("storage").unwrap();
    click(&mut app, "Voice Notes");
    click(&mut app, "Remove 600 MB…");
    assert!(app.back());
    assert_eq!(app.menu.selected_bytes(), 600_000_000);
    assert!(app.back());
    assert_eq!(app.menu.selected_bytes(), 0);
    assert!(!app.back());
    click(&mut app, "Quit BouBou");
    assert!(app.closed());
    for scene in ["menu", "transfers"] {
        let mut app = Preview::new(scene).unwrap();
        click(&mut app, "Quit BouBou…");
        assert!(!app.closed());
        click(&mut app, "Keep Running");
        assert_eq!(app.menu.page, Page::Home);
    }
}

#[test]
fn recovery_stays_with_the_affected_app() {
    let mut failed = Preview::new("failed").unwrap();
    assert_eq!(failed.rows()[2].title, "Setup failed");
    assert_eq!(failed.rows()[3], Row::retry("Project Zomboid", 1));
    click(&mut failed, "Project Zomboid");
    assert_eq!(failed.rows(), Preview::new("idle").unwrap().rows());
    let waiting = Preview::new("memory").unwrap().rows();
    assert_eq!(waiting[2].detail, "Waiting");
    assert!(waiting[2].action.is_none());
    let mut app = Preview::new("offline").unwrap();
    assert_eq!(app.rows()[2].detail, "Retry");
    app.menu.clients.insert(0, game());
    click(&mut app, "Audiobook Reader");
    assert_eq!(app.rows()[2].kind, Kind::Connected);
    assert_eq!(app.menu.clients[1].activity, TRANSFER);
    let mut app = Preview::new("disk").unwrap();
    click(&mut app, "Audiobook Reader");
    click(&mut app, "Voice Notes");
    click(&mut app, "Remove 600 MB…");
    click(&mut app, "Remove");
    click(&mut app, "Done");
    assert_eq!(app.rows()[2].detail, "Retry");
    click(&mut app, "Audiobook Reader");
    assert_eq!(app.menu.clients[0].activity, TRANSFER);
}

#[test]
fn progress_is_not_readiness_and_a_late_pause_cannot_replace_a_retry() {
    let mut app = Preview::new("download").unwrap();
    let pause = app.rows()[2].action.unwrap();
    let transfer = |done, total| Activity::Transfer {
        done,
        total,
        paused: false,
    };
    for (done, total, percent) in [(999, 1000, 99), (1000, 1000, 100), (u64::MAX, 1, 100)] {
        app.menu.clients[0].activity = transfer(done, total);
        assert_eq!(
            app.rows()[2].kind,
            Kind::Transfer {
                percent,
                paused: false
            }
        );
    }
    app.menu.clients[0].activity = transfer(20, 0);
    assert_eq!(app.rows()[2].detail, "Pause");
    app.menu.clients[0].activity = Activity::Failed;
    app.activate(pause);
    assert_eq!(app.rows()[2].detail, "Retry");
}
