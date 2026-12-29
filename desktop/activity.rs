//! Only the host issues a download token. It changes after every decision.
use boubou_desktop::{Action, Activity, Client, Kind, Menu, Page, Row};
use boubou_runtime::activity::{Activity as Host, Command, Listener, Phase, Snapshot, Source};

/// An expired prompt goes back to the current menu. A quit that raced new
/// activity must still ask for confirmation.
pub fn current(rows: &[Row], action: Action) -> Option<Action> {
    let offered = |a| rows.iter().any(|row| row.action == Some(a));
    if offered(action) {
        Some(action)
    } else if (action == Action::Quit && offered(Action::Show(Page::Quit)))
        || (action == Action::Show(Page::Quit) && offered(Action::Quit))
    {
        Some(Action::Show(Page::Quit))
    } else if matches!(
        action,
        Action::Show(Page::Consent(_) | Page::Cancel(_)) | Action::Download(_) | Action::Cancel(_)
    ) {
        Some(Action::Show(Page::Home))
    } else {
        None
    }
}

/// A rejected download command must never reach the Game Link setup channel.
pub fn control(host: &Host, page: &mut Page, action: Action) -> bool {
    let (token, command) = match action {
        Action::Download(id) => (id, Command::Approve),
        Action::Cancel(id) => (id, Command::Cancel),
        Action::Pause { token, .. } => (token, Command::Pause),
        Action::Resume { token, .. } => (token, Command::Resume),
        _ => return false,
    };
    host.control(token, command);
    *page = Page::Home;
    true
}

pub fn menu(snapshot: Snapshot, page: Page, login: bool, setup: Option<Activity>) -> Menu {
    let mut menu = Menu::desktop(page, login);
    // The header describes our own listener. A game can keep working while
    // the local API retries, or fail while the API is still ready.
    menu.offline = snapshot.listener != Listener::Listening;
    if snapshot.listener == Listener::Occupied {
        menu.details
            .push(Row::new(Kind::Text, "Local API", "Activity unknown"));
    }
    // A stored pause can predate the first client. A reservation is not
    // necessarily the selected game when several are waiting.
    if setup == Some(Activity::Paused) {
        menu.details.push(Row::item("Resume", Action::ResumeGame));
    }
    let single_game = snapshot
        .entries
        .iter()
        .filter(|e| e.source == Source::Game)
        .count()
        == 1;
    for entry in snapshot.entries {
        let game = single_game && entry.source == Source::Game;
        let command = entry.control.map(|c| c.action);
        let activity = match entry.phase {
            Phase::Consent(bytes) if command == Some(Command::Approve) => {
                Activity::Permission(bytes)
            }
            Phase::Paused if command == Some(Command::Resume) => Activity::Paused,
            Phase::Downloading(done, total) if total > 0 => Activity::Transfer {
                done,
                total,
                paused: false,
            },
            _ if command == Some(Command::Pause) => Activity::Transfer {
                done: 0,
                total: 0,
                paused: false,
            },
            _ if entry.active => Activity::Active,
            Phase::Downloading(..) | Phase::Verifying | Phase::Loading => Activity::Checking,
            _ if entry.connected => Activity::Connected,
            _ if game && setup == Some(Activity::WaitingForMemory) => {
                menu.details.push(Row::item("Pause", Action::PauseGame));
                Activity::WaitingForMemory
            }
            _ if game && setup == Some(Activity::Checking) => Activity::Checking,
            _ => Activity::Waiting,
        };
        let id = entry.control.map_or(entry.id, |c| c.token);
        let mut client = Client::new(id, entry.name.as_deref().unwrap_or_default(), activity);
        client.operation = entry.control.map(|_| entry.id);
        menu.clients.push(client);
    }
    menu
}

#[cfg(test)]
mod tests {
    use super::*;
    use boubou_runtime::activity::Control;

    #[test]
    fn download_decisions_follow_the_current_offer_even_for_identical_names() {
        use boubou_runtime::{Cancelled, Runtime, models::catalog::Model, test_support};

        let Some(dir) = test_support::isolated_whisper().unwrap() else {
            return;
        };
        let runtime = Runtime::desktop(&dir);
        let host = &runtime.activity;
        let op = host.admit(Source::Preparation, None).unwrap();
        let other = host.admit(Source::Preparation, None).unwrap();
        let shown = || menu(host.snapshot(), Page::Home, false, None);
        let model = Model::select("transcription", "whisper-base").unwrap();

        // Exercise the real grant transitions inside the host check. Cancel
        // before returning to the writer, so no model bytes are requested.
        let result = runtime.prepare_for(&[model], &op, &|| {
            if let Phase::Consent(_) = op.phase() {
                let row = &shown().rows()[2];
                assert_eq!(row.title, "Local App");
                let Some(Action::Show(Page::Consent(token))) = row.action else {
                    panic!("missing consent");
                };
                let mut page = Page::Consent(token);
                let buttons = shown().rows_on(page);
                let decline = buttons[2].action.unwrap();
                assert_eq!(decline, Action::Cancel(token));
                assert!(control(host, &mut page, buttons[3].action.unwrap()));
                assert_eq!(page, Page::Home);
                assert_eq!(shown().rows_on(Page::Consent(token)), shown().rows());
                let pause = shown().rows()[2].action.unwrap();
                assert!(control(host, &mut page, pause));
                assert_eq!(op.phase(), Phase::Paused);
                assert!(control(host, &mut page, shown().rows()[2].action.unwrap()));
                assert_eq!(op.phase(), Phase::Waiting);
                assert!(control(host, &mut page, decline));
                assert!(control(host, &mut page, pause));
                assert!(!op.cancelled());
                assert_eq!(op.phase(), Phase::Waiting);
                let cancel = shown()
                    .rows_on(Page::More)
                    .into_iter()
                    .find(|row| row.title == "Cancel Download…")
                    .unwrap();
                let Some(Action::Show(confirm)) = cancel.action else {
                    panic!("missing confirmation");
                };
                assert!(control(
                    host,
                    &mut page,
                    shown().rows_on(confirm)[3].action.unwrap()
                ));
                assert!(op.cancelled() && !other.cancelled());
            }
            Ok(())
        });
        assert!(result.unwrap_err().is::<Cancelled>());
    }

    #[test]
    fn losing_the_game_leaves_dictation_and_a_download_intact() {
        let host = Host::default();
        let rows = || menu(host.snapshot(), Page::Home, false, None).rows();
        host.set_listener(Listener::Occupied);
        let game = host
            .admit(Source::Game, Some("Project Zomboid".into()))
            .unwrap();
        game.set_connected(true);
        assert_eq!(rows()[2].kind, Kind::Connected);
        assert_eq!(rows()[0].detail, "Offline");
        assert_eq!(rows()[3].detail, "Activity unknown");
        host.set_listener(Listener::Listening);
        let call = host.admit(Source::Http, Some("Dictation".into())).unwrap();
        let reader = host.admit(Source::Realtime, None).unwrap();
        reader.set_phase(Phase::Downloading(3, 6));
        let writing = call.run(boubou_runtime::activity::processing);
        assert_eq!(rows()[3].kind, Kind::Active);
        game.retire();
        let remaining = rows();
        assert_eq!(remaining[2].title, "Dictation");
        assert_eq!(remaining[2].kind, Kind::Active);
        assert_eq!(remaining[3].title, "Local App");
        assert_eq!(
            remaining[3].kind,
            Kind::Transfer {
                percent: 50,
                paused: false
            }
        );
        assert!(remaining[3].action.is_none());
        assert_eq!(
            remaining.last().unwrap().action,
            Some(Action::Show(Page::Quit))
        );
        assert_eq!(
            current(&remaining, Action::Quit),
            Some(Action::Show(Page::Quit))
        );
        drop(writing);
        assert_eq!(rows()[2].kind, Kind::Text);
        drop(call);
        reader.set_phase(Phase::Verifying);
        assert_eq!(rows()[2].detail, "Preparing…");
        reader.set_phase(Phase::Idle);
        reader.set_connected(true);
        assert_eq!(rows()[2].kind, Kind::Connected);
        drop(reader);
        assert_eq!(rows().last().unwrap().action, Some(Action::Quit));
        // A hidden worker can still hold a maintenance claim.
        assert!(host.maintenance().is_err());
    }

    #[test]
    fn the_game_channel_never_controls_an_api_transfer_with_the_same_name() {
        let host = Host::default();
        let rows = || menu(host.snapshot(), Page::Home, false, Some(Activity::Checking)).rows();
        let api = host
            .admit(Source::Http, Some("Read & Write".into()))
            .unwrap();
        api.set_phase(Phase::Downloading(12, 30));
        let game = host
            .admit(Source::Game, Some("Read & Write".into()))
            .unwrap();
        game.set_phase(Phase::Downloading(12, 30));
        assert_eq!(rows()[2].action, None);
        assert_eq!(rows()[3].action, None);
        let mut offered = host.snapshot();
        offered.entries[1].control = Some(Control {
            token: 77,
            action: Command::Pause,
        });
        let shown = menu(offered, Page::Home, false, None);
        let pause = shown.rows()[3].action.unwrap();
        assert!(matches!(pause, Action::Pause { token: 77, .. }));
        let cancel = Action::Show(Page::Cancel(77));
        assert_eq!(
            shown
                .rows_on(Page::More)
                .iter()
                .filter(|r| r.action == Some(cancel))
                .count(),
            1
        );
        game.retire();
        assert_eq!(current(&rows(), pause), None);
        assert_eq!(
            current(
                &menu(host.snapshot(), Page::More, false, None).rows(),
                cancel
            ),
            Some(Action::Show(Page::Home))
        );
        host.set_listener(Listener::Failed);
        assert_eq!(rows()[0].detail, "Offline");
        assert_eq!(rows()[3].kind, Kind::Separator);
        host.set_listener(Listener::Listening);
        assert_eq!(rows()[0].detail, "Ready");
        assert_eq!(rows()[2].title, "Read & Write");
    }
}
