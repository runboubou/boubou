//! Project the current host into the menu. Game Link still owns its one setup
//! command channel. API operations are observable but have no such controls.
use boubou_desktop::{Action, Activity, Client, Kind, Menu, Page, Row};
use boubou_runtime::activity::{Listener, Phase, Snapshot, Source};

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
        menu.details.push(Row::item("Resume", Action::Resume(0)));
    }
    let single_game = snapshot
        .entries
        .iter()
        .filter(|e| e.source == Source::Game)
        .count()
        == 1;
    for entry in snapshot.entries {
        let game = single_game && entry.source == Source::Game;
        let can_pause = game
            && matches!(setup, Some(Activity::Checking | Activity::WaitingForMemory))
            && !entry.active
            && !entry.connected;
        let activity = match entry.phase {
            _ if entry.active => Activity::Active,
            Phase::Downloading(done, total) if total != 0 => Activity::Transfer {
                done,
                total,
                paused: false,
            },
            Phase::Downloading(..) | Phase::Verifying | Phase::Loading => Activity::Checking,
            _ if entry.connected => Activity::Connected,
            _ if game && setup == Some(Activity::WaitingForMemory) => Activity::WaitingForMemory,
            _ if game && setup == Some(Activity::Checking) => Activity::Checking,
            _ => Activity::Waiting,
        };
        let mut client = Client::new(
            entry.id,
            entry.name.as_deref().unwrap_or_default(),
            activity,
        );
        client.can_pause = can_pause;
        if can_pause && !matches!(activity, Activity::Transfer { .. }) {
            menu.details
                .push(Row::item("Pause", Action::Pause(entry.id)));
        }
        menu.clients.push(client);
    }
    menu
}

#[cfg(test)]
mod tests {
    use super::*;
    use boubou_runtime::activity::Activity as Host;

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
        let pause = rows()[3].action.unwrap();
        assert_eq!(pause, Action::Pause(host.snapshot().entries[1].id));
        game.retire();
        assert!(rows().iter().all(|row| row.action != Some(pause)));
        host.set_listener(Listener::Failed);
        assert_eq!(rows()[0].detail, "Offline");
        assert_eq!(rows()[3].kind, Kind::Separator);
        host.set_listener(Listener::Listening);
        assert_eq!(rows()[0].detail, "Ready");
        assert_eq!(rows()[2].title, "Read & Write");
    }
}
