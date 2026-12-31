//! Only the host issues a download token. It changes after every decision.
use boubou_desktop::{Action, Activity, Client, Kind, Menu, Page, Row};
use boubou_runtime::activity::{Activity as Host, Command, Listener, Phase, Snapshot, Source};
use std::collections::{HashMap, HashSet};

/// Opening is a deliberate event. A refresh can retire the current question,
/// but must never open a later one. Back follows the operation, not its token.
#[derive(Default)]
pub struct Navigation {
    pub page: Page,
    deferred: HashSet<u64>,
}

impl Navigation {
    pub fn open(&mut self, snapshot: &Snapshot) {
        self.deferred
            .retain(|id| snapshot.entries.iter().any(|entry| entry.id == *id));
        let mut questions = snapshot.entries.iter().filter_map(|entry| {
            let control = entry.control?;
            (control.action == Command::Approve).then_some((entry.id, control.token))
        });
        self.page = match (questions.next(), questions.next()) {
            (Some((operation, token)), None) if !self.deferred.contains(&operation) => {
                Page::Consent { token, operation }
            }
            _ => Page::Home,
        };
    }

    pub fn back(&mut self) -> bool {
        if let Page::Consent { operation, .. } = self.page {
            self.deferred.insert(operation);
        }
        std::mem::replace(&mut self.page, Page::Home) != Page::Home
    }

    /// A rejected download command must never reach the Game Link channel.
    pub fn activate(&mut self, host: &Host, action: Action) -> bool {
        let (token, command) = match action {
            Action::Show(Page::Home) => {
                self.back();
                return true;
            }
            Action::Show(page) => {
                self.page = page;
                return true;
            }
            Action::Download(id) => (id, Command::Approve),
            Action::Cancel(id) => (id, Command::Cancel),
            Action::Pause { token, .. } => (token, Command::Pause),
            Action::Resume { token, .. } => (token, Command::Resume),
            _ => return false,
        };
        if host.control(token, command)
            && let Page::Consent { operation, .. } = self.page
        {
            self.deferred.remove(&operation);
        }
        self.page = Page::Home;
        true
    }

    pub fn rows(&mut self, mut menu: Menu, retries: &[(u64, String)]) -> Vec<Row> {
        if let Page::Consent { token, .. } | Page::Cancel(token) = self.page
            && !menu.clients.iter().any(|c| {
                c.id == token
                    && c.operation.is_some()
                    && (self.page == Page::Cancel(token)
                        || matches!(c.activity, Activity::Permission(_)))
            })
        {
            self.page = Page::Home;
        }
        if self.page == Page::Home {
            let mut games: Vec<_> = retries
                .iter()
                .map(|(id, name)| Client::new(*id, name, Activity::Failed))
                .collect();
            distinguish(&mut games);
            menu.details
                .extend(games.into_iter().map(|c| Row::retry(&c.name, c.id)));
        }
        menu.rows_on(self.page)
    }
}

fn distinguish(clients: &mut [Client]) {
    let mut counts = HashMap::new();
    for client in clients.iter() {
        *counts.entry(client.name.clone()).or_insert(0) += 1;
    }
    for client in clients {
        if counts[&client.name] > 1 {
            client
                .name
                .push_str(&format!(" · {}", client.operation.unwrap_or(client.id)));
        }
    }
}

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
        Action::Show(Page::Consent { .. } | Page::Cancel(_))
            | Action::Download(_)
            | Action::Cancel(_)
    ) {
        Some(Action::Show(Page::Home))
    } else {
        None
    }
}

pub fn menu(snapshot: Snapshot, page: Page, login: bool, setup: Option<Activity>) -> Menu {
    let mut menu = Menu::desktop(page, login);
    if page == Page::More {
        crate::updates::settings(&mut menu);
    }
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
            _ if command == Some(Command::Cancel) => Activity::Waiting,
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
    distinguish(&mut menu.clients);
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
                assert!(row.title.starts_with("Local App · "));
                assert_ne!(row.title, shown().rows()[3].title);
                let Some(Action::Show(question @ Page::Consent { token, .. })) = row.action else {
                    panic!("missing consent");
                };
                let mut navigation = Navigation::default();
                navigation.open(&host.snapshot());
                assert_eq!(navigation.page, question);
                navigation.back();
                assert!(navigation.activate(host, row.action.unwrap()));
                let buttons = navigation.rows(shown(), &[]);
                let decline = shown().rows_on(Page::Cancel(token))[3].action.unwrap();
                assert_eq!(decline, Action::Cancel(token));
                assert!(navigation.activate(host, buttons[1].action.unwrap()));
                assert!(navigation.deferred.is_empty());
                assert_eq!(navigation.page, Page::Home);
                assert_eq!(shown().rows_on(question), shown().rows());
                let pause = shown().rows()[2].action.unwrap();
                assert!(navigation.activate(host, pause));
                assert_eq!(op.phase(), Phase::Paused);
                assert!(navigation.activate(host, shown().rows()[2].action.unwrap()));
                assert_eq!(op.phase(), Phase::Waiting);
                assert!(navigation.activate(host, decline));
                assert!(navigation.activate(host, pause));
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
                assert!(navigation.activate(host, shown().rows_on(confirm)[3].action.unwrap()));
                assert!(op.cancelled() && !other.cancelled());
            }
            Ok(())
        });
        assert!(result.unwrap_err().is::<Cancelled>());
    }

    #[test]
    fn only_a_deliberate_open_can_skip_home_for_a_single_fresh_question() {
        let host = Host::default();
        let first = host.admit(Source::Game, Some("Reader".into())).unwrap();
        let offer = |token, action| {
            let mut snapshot = host.snapshot();
            let entry = &mut snapshot.entries[0];
            entry.phase = Phase::Consent(147_951_465);
            entry.control = Some(Control { token, action });
            snapshot
        };
        let rows =
            |nav: &mut Navigation, snapshot| nav.rows(menu(snapshot, nav.page, false, None), &[]);
        let mut nav = Navigation::default();
        nav.open(&host.snapshot());
        let home = rows(&mut nav, offer(11, Command::Approve));
        assert_eq!(home[2].detail, "Download 148 MB…");
        let question = home[2].action.unwrap();
        nav.open(&offer(11, Command::Approve));
        assert_eq!(Action::Show(nav.page), question);
        // Dismissal does not count as Back.
        nav.open(&offer(11, Command::Approve));
        let consent = rows(&mut nav, offer(11, Command::Approve));
        assert_eq!(consent[0].title, "AI files for Reader · 148 MB");
        assert_eq!(consent[1].action, Some(Action::Download(11)));
        nav.activate(&host, consent[3].action.unwrap());
        assert_eq!(nav.page, Page::Home);

        // A heartbeat gap changes the token twice. Only Cancel survives the gap.
        nav.open(&offer(12, Command::Cancel));
        assert_eq!(rows(&mut nav, offer(12, Command::Cancel))[2].action, None);
        nav.page = Page::More;
        let cancel = Action::Show(Page::Cancel(12));
        assert_eq!(
            current(&rows(&mut nav, offer(12, Command::Cancel)), cancel),
            Some(cancel)
        );
        nav.open(&offer(13, Command::Approve));
        assert_eq!(nav.page, Page::Home);
        let _second = host
            .admit(Source::Preparation, Some("Reader".into()))
            .unwrap();
        let mut both = offer(13, Command::Approve);
        both.entries[1].phase = Phase::Consent(40);
        both.entries[1].control = Some(Control {
            token: 14,
            action: Command::Approve,
        });
        nav.open(&both);
        let home = rows(&mut nav, both);
        assert_eq!(nav.page, Page::Home);
        assert_ne!(home[2].title, home[3].title);
        nav.activate(&host, home[2].action.unwrap());
        first.retire();
        let remaining = rows(&mut nav, offer(14, Command::Approve));
        assert_eq!(nav.page, Page::Home);
        assert_eq!(
            current(&remaining, Action::Download(13)),
            Some(Action::Show(Page::Home))
        );
        assert!(!nav.back());
        nav.open(&offer(14, Command::Approve));
        assert_eq!(
            rows(&mut nav, offer(14, Command::Approve))[1].action,
            Some(Action::Download(14))
        );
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
