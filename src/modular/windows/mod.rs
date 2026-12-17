//! Windows T1 installation checks and private runner supervision.

#[path = "../decision.rs"]
mod decision;

pub(crate) mod verify;

#[cfg(windows)]
#[cfg_attr(not(test), allow(dead_code))]
#[path = "../chat/connection.rs"]
mod connection;

// Writes the game's mailbox file. `boubou run` does not link a game yet.
#[cfg(windows)]
#[cfg_attr(not(test), allow(dead_code))]
#[path = "../../link/writer.rs"]
mod writer;

// The CLI verifies an installation and talks with it from a console.
#[cfg(windows)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) mod runner;

#[cfg(any(windows, test))]
#[cfg_attr(not(test), allow(dead_code))]
mod adapter;

#[cfg(any(windows, all(test, target_os = "linux")))]
#[cfg_attr(not(test), allow(dead_code))]
mod capture;

#[cfg(any(windows, all(test, target_os = "linux")))]
#[cfg_attr(not(test), allow(dead_code))]
mod playback;

#[cfg(any(windows, all(test, target_os = "linux")))]
#[cfg_attr(not(test), allow(dead_code))]
mod reply;

#[cfg(any(windows, all(test, target_os = "linux")))]
#[cfg_attr(not(test), allow(dead_code))]
mod turn;

#[cfg(any(windows, all(test, target_os = "linux")))]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) mod console;
