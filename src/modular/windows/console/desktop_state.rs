//! What the desktop app's menu says about the game link while it has a runner.

use super::key::front::name;
use crate::shared::link::app::App;
use std::sync::{Mutex, PoisonError};

/// The longest app ID that the menu shows in full, about as long as its other lines.
const LONGEST: usize = 48;

/// Fixed words and names, or the checked ID of an app in the shared folder. No other text that a
/// game sends can show in the menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum State {
    /// The runner is loading for a game, that game has not answered yet, or it went quiet.
    Preparing,
    /// The game has answered. Its app ID, or its name if BouBou knows the game.
    Connected(Option<String>),
}

/// Keeps a state in the menu until it is dropped.
pub(in crate::windows) struct Showing(&'static Mutex<Option<State>>);

impl Showing {
    pub(in crate::windows) fn new(menu: &'static Mutex<Option<State>>) -> Self {
        let showing = Self(menu);
        showing.tell(None);
        showing
    }

    /// The connected app, if one is connected.
    pub(super) fn tell(&self, app: Option<App>) {
        let state = app.map_or(State::Preparing, |app| {
            State::Connected(match app {
                App::Shared(id) => Some(shorten(id)),
                App::Named(game) => name(game).map(Into::into),
            })
        });
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(state);
    }
}

impl Drop for Showing {
    fn drop(&mut self) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }
}

/// An app ID is ASCII, so it can be cut anywhere.
fn shorten(app_id: &str) -> String {
    if app_id.len() <= LONGEST {
        return app_id.into();
    }
    format!("{}…", &app_id[..LONGEST - 1])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::panic::{AssertUnwindSafe, catch_unwind};

    type Menu = &'static Mutex<Option<State>>;

    fn says(menu: Menu) -> Option<State> {
        menu.lock().unwrap().clone()
    }

    #[test]
    fn the_menu_names_only_a_game_that_boubou_knows_or_an_app_id() {
        let menu: Menu = Box::leak(Box::default());
        let showing = Showing::new(menu);
        assert_eq!(says(menu), Some(State::Preparing));
        let (full, long) = ("x".repeat(48), "x".repeat(64));
        let short = format!("{}…", "x".repeat(47));
        for (app, name) in [
            (App::Named("projectzomboid"), Some("Project Zomboid")),
            (App::Named("com.example.reader"), None),
            (App::Named("Project Zomboid"), None),
            (
                App::Shared("com.example.reader"),
                Some("com.example.reader"),
            ),
            // Any app can take this ID.
            (App::Shared("projectzomboid"), Some("projectzomboid")),
            (App::Shared(&full), Some(&*full)),
            (App::Shared(&long), Some(&*short)),
        ] {
            showing.tell(Some(app));
            let connected = State::Connected(name.map(Into::into));
            assert_eq!(says(menu), Some(connected), "{app:?}");
            // Another save has to connect first.
            showing.tell(None);
            assert_eq!(says(menu), Some(State::Preparing));
        }
    }

    #[test]
    fn every_end_takes_the_state_out_of_the_menu() {
        let menu: Menu = Box::leak(Box::default());
        for game in [None, Some(App::Shared("com.example.reader"))] {
            let showing = Showing::new(menu);
            showing.tell(game);
            drop(showing);
            assert_eq!(says(menu), None, "{game:?}");

            let panicked = catch_unwind(AssertUnwindSafe(|| {
                let showing = Showing::new(menu);
                showing.tell(game);
                panic!("expected by this test");
            }));
            assert!(panicked.is_err());
            assert_eq!(says(menu), None, "{game:?}");
        }
    }
}
