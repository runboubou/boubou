//! Windows input and playback for a Rust Game Link session.
mod clock;
pub(super) mod desktop_setup;
mod desktop_speech;
mod desktop_state;
pub(super) mod desktop_trouble;
#[cfg(windows)]
mod game;
mod held;
mod key;
mod lazy;
mod live;
mod mic;
mod packets;

#[cfg(windows)]
pub use crate::session::{Action, Status, run};
#[cfg(windows)]
pub use desktop_setup::{Action as SetupAction, Bar, Page, Setup};
#[cfg(windows)]
pub use desktop_state::{SILENT, State, Switch, shorten};
#[cfg(windows)]
pub use desktop_trouble::{ATTENTION, Trouble, VoiceOff};
#[cfg(windows)]
pub(crate) use game::{Audio, Input};
#[cfg(windows)]
pub use game::{Options, RESERVED};
#[cfg(windows)]
pub use key::front::{
    Approvals, Approved,
    win::{approve, choose, restore},
};
