//! What the desktop app's menu says about the game link while it has a runner.

use super::super::turn::Sink;
use super::key::front::name;
use crate::shared::link::app::App;
use crate::windows::log::{Event, Phase, note};
use std::sync::{Mutex, PoisonError};

/// The longest app ID that the menu shows in full, about as long as its other lines.
const LONGEST: usize = 48;

/// Fixed words and names, or the checked ID of an app in the shared folder. No other text that a
/// game sends can show in the menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum State {
    /// The runner is loading for a game, that game has not answered yet, or it went quiet.
    Preparing,
    /// The game has answered. Its app ID, or its name if BouBou knows the game, and the switch for
    /// its voice, if it has one. Then whether replies can sound.
    Connected(Option<String>, Option<Switch>, bool),
}

impl State {
    fn phase(&self) -> Phase {
        match self {
            Self::Preparing => Phase::Preparing,
            Self::Connected(_, _, sound) => Phase::Connected { sound: *sound },
        }
    }
}

/// Why replies do not sound, and what to do about it. BouBou keeps looking for an output.
pub(crate) const SILENT: [&str; 2] = [
    "BouBou cannot open a sound output.",
    "Check your speakers or headset. Typing goes on.",
];

/// Whether the app in the shared folder may have voice, as the person decides in the menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Switch {
    pub(crate) app_id: String,
    pub(crate) on: bool,
    /// The person cannot change it now.
    pub(crate) fixed: bool,
}

impl Switch {
    /// The row in the menu. The dots say that a dialog follows.
    pub(crate) fn label(&self) -> String {
        let app_id = shorten(&self.app_id);
        if self.on {
            return format!("Voice in {app_id}");
        }
        format!("Voice in {}…", app_id.trim_end_matches('…'))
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
                App::Shared(id) => Some(shorten(id)),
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
    fn a_switch_names_its_app_and_says_whether_a_dialog_follows() {
        let long = "x".repeat(64);
        let cut = "x".repeat(47);
        for (app_id, on, label) in [
            ("com.example.reader", false, "Voice in com.example.reader…"),
            ("com.example.reader", true, "Voice in com.example.reader"),
            (&long, false, &*format!("Voice in {cut}…")),
            (&long, true, &*format!("Voice in {cut}…")),
        ] {
            let switch = Switch {
                app_id: app_id.into(),
                on,
                fixed: false,
            };
            assert_eq!(switch.label(), label);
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
