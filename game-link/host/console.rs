//! Windows input and playback for a Rust Game Link session.
mod clock;
mod desktop_speech;
mod desktop_state;
pub(super) mod desktop_status;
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
pub use desktop_state::{SILENT, shorten};
#[cfg(windows)]
pub use desktop_status::{Setup, State, Switch, Trouble};
#[cfg(windows)]
pub use desktop_trouble::VoiceOff;
#[cfg(windows)]
pub(crate) use game::{Audio, Input};
#[cfg(windows)]
pub use game::{Options, RESERVED};
#[cfg(windows)]
pub use key::front::{
    Approvals, Approved,
    win::{approve, choose, restore},
};
