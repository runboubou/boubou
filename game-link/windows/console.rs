//! Windows input and playback for a Rust Game Link session.
mod clock;
mod desktop_speech;
mod desktop_state;
pub(super) mod desktop_status;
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
pub use desktop_status::{ProgramRefusal, Setup, State, Switch, Trouble, VoiceOff};
#[cfg(windows)]
pub use game::Options;
#[cfg(windows)]
pub(crate) use game::{Audio, Input};
#[cfg(windows)]
pub use key::front::{
    Approvals, Approved,
    win::{approve, choose, restore},
};
