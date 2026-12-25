//! Windows T1 installation checks and private runner supervision.

#[path = "../decision.rs"]
mod decision;

pub(crate) mod verify;

// Only the desktop app is installed.
#[cfg(any(windows, test))]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) mod uninstall;

#[cfg(windows)]
#[cfg_attr(not(test), allow(dead_code))]
#[path = "../chat/connection.rs"]
mod connection;

#[cfg(any(windows, test))]
mod exit;

#[cfg(any(windows, all(test, target_os = "linux")))]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) mod log;

// The CLI verifies an installation and talks with it from a console.
#[cfg(windows)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) mod runner;

#[cfg(windows)]
pub(crate) mod selected;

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
