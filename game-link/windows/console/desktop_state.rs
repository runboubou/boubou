//! Publish the active game, voice switch and output state to Desktop.

use super::super::turn::Sink;
use super::desktop_status::{State, Switch};
use super::key::front::name;
use crate::link::app::App;
use crate::windows::log::{Event, Phase, note};
use std::sync::{Mutex, PoisonError};

impl State {
    fn phase(&self) -> Phase {
        match self {
            Self::Preparing => Phase::Preparing,
            Self::Connected(_, _, sound) => Phase::Connected { sound: *sound },
        }
    }
}

/// Keeps a state in the menu until it is dropped.
pub(in crate::windows) struct Showing(&'static Mutex<Option<State>>);

impl Showing {
    pub(in crate::windows) fn new(menu: &'static Mutex<Option<State>>) -> Self {
        let showing = Self(menu);
        showing.set(State::Preparing);
        showing
    }

    /// The connected app, if one is connected, the switch for its voice, and where its replies
    /// play.
    pub(super) fn tell(&self, app: Option<App>, switch: Option<Switch>, sink: &impl Sink) {
        let state = app.map_or(State::Preparing, |app| {
            let name = match app {
                App::Shared(id) => Some(id.into()),
                App::Named(game) => name(game).map(Into::into),
            };
            State::Connected(name, switch, !sink.silent())
        });
        self.set(state);
    }

    fn set(&self, state: State) {
        let mut menu = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let phase = state.phase();
        let before = menu.replace(state).map(|before| before.phase());
        drop(menu);
        if before != Some(phase) {
            note(Event::Phase(phase));
        }
    }
}

impl Drop for Showing {
    fn drop(&mut self) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = None;
        note(Event::Phase(Phase::Released));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::windows::turn::{FakeSink, device::only};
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
        let long = "x".repeat(64);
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
            (App::Shared(&long), Some(&*long)),
        ] {
            showing.tell(Some(app), None, &FakeSink::default());
            let connected = State::Connected(name.map(Into::into), None, true);
            assert_eq!(says(menu), Some(connected), "{app:?}");
            // Another save has to connect first.
            showing.tell(None, None, &FakeSink::default());
            assert_eq!(says(menu), Some(State::Preparing));
        }
    }

    #[test]
    fn the_menu_says_whether_replies_of_the_connected_app_can_sound() {
        let menu: Menu = Box::leak(Box::default());
        let showing = Showing::new(menu);
        for device in [true, false] {
            let sink = only(device.then(FakeSink::default));
            showing.tell(Some(App::Named("projectzomboid")), None, &sink);
            let name = Some("Project Zomboid".into());
            assert_eq!(says(menu), Some(State::Connected(name, None, device)));
        }
    }

    #[test]
    fn every_end_takes_the_state_out_of_the_menu() {
        let menu: Menu = Box::leak(Box::default());
        for game in [None, Some(App::Shared("com.example.reader"))] {
            let showing = Showing::new(menu);
            showing.tell(game, None, &FakeSink::default());
            drop(showing);
            assert_eq!(says(menu), None, "{game:?}");

            let panicked = catch_unwind(AssertUnwindSafe(|| {
                let showing = Showing::new(menu);
                showing.tell(game, None, &FakeSink::default());
                panic!("expected by this test");
            }));
            assert!(panicked.is_err());
            assert_eq!(says(menu), None, "{game:?}");
        }
    }
}
