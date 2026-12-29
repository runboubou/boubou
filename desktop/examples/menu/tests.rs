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
    click(&mut app, "Not Now");
    assert_eq!(app.menu.clients[0].activity, Activity::Permission(FILES));
    click(&mut app, "Audiobook Reader");
    click(&mut app, "Download");
    assert_eq!(app.menu.clients[0].activity, TRANSFER);
    click(&mut app, "More");
    click(&mut app, "Automatic Updates");
    assert!(app.menu.login && !app.menu.updates);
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
    assert_ne!(service.rows()[0].detail, "Ready");
    click(&mut service, "Local service");
    assert_eq!(service.rows(), Preview::new("idle").unwrap().rows());
}

#[cfg(any(windows, all(target_os = "macos", target_arch = "aarch64")))]
#[test]
fn link_reports_never_invent_an_app_or_leak_diagnostics() {
    assert!(game_link(Status::Ready).is_none());
    let connected = game_link(Status::Connected(" A\tTest\nApp ".into())).unwrap();
    assert_eq!(connected.name, "A Test App");
    let download = game_link(Status::Download(12, 30)).unwrap();
    assert_eq!(download.name, "Local App");
    assert_eq!(game_link(Status::DiskSpace(None)).unwrap().activity, Activity::LowSpace);
    assert_eq!(game_link(Status::ModelFailed).unwrap().activity, Activity::Failed("Retry"));
    assert_eq!(game_link(Status::Interrupted).unwrap().activity, Activity::Failed("The conversation stopped."));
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
