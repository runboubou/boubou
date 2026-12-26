//! Game mailboxes, foreground input and playback beside the Mac menu.
mod audio;
mod host;
mod input;
pub use host::{Action, Status, run};
