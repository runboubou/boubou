//! What the desktop app's menu says about the game link while it has a runner.

use super::key::front::name;
use std::sync::{Mutex, PoisonError, atomic::AtomicBool};

/// Whether a game uses BouBou, even one that paused before its runner started. Setup changes
/// nothing then.
pub(crate) static RESERVED: AtomicBool = AtomicBool::new(false);

/// Fixed words and names, so nothing that a game sends can show in the menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum State {
    /// The runner is loading for a game, that game has not answered yet, or it went quiet.
    Preparing,
    /// The game has answered. Its name, if BouBou knows the game.
    Connected(Option<&'static str>),
}

/// Keeps a state in the menu until it is dropped.
pub(in crate::windows) struct Showing(&'static Mutex<Option<State>>);

impl Showing {
    pub(in crate::windows) fn new(menu: &'static Mutex<Option<State>>) -> Self {
        let showing = Self(menu);
        showing.tell(None);
        showing
    }

    /// `game` is what the connected game calls itself in its `hello`, if one is connected.
    pub(super) fn tell(&self, game: Option<&str>) {
        let state = game.map_or(State::Preparing, |game| State::Connected(name(game)));
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(state);
    }
}

impl Drop for Showing {
    fn drop(&mut self) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::panic::{AssertUnwindSafe, catch_unwind};

    type Menu = &'static Mutex<Option<State>>;

    fn says(menu: Menu) -> Option<State> {
        *menu.lock().unwrap()
    }

    #[test]
    fn the_menu_names_only_a_game_that_boubou_knows() {
        let menu: Menu = Box::leak(Box::default());
        let showing = Showing::new(menu);
        assert_eq!(says(menu), Some(State::Preparing));
        for (game, name) in [
            ("projectzomboid", Some("Project Zomboid")),
            ("example", None),
            ("Project Zomboid", None),
            ("", None),
        ] {
            showing.tell(Some(game));
            assert_eq!(says(menu), Some(State::Connected(name)), "{game}");
            // Another save has to connect first.
            showing.tell(None);
            assert_eq!(says(menu), Some(State::Preparing));
        }
    }

    #[test]
    fn every_end_takes_the_state_out_of_the_menu() {
        let menu: Menu = Box::leak(Box::default());
        for game in [None, Some("projectzomboid")] {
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
