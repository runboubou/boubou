//! Windows T1 installation checks and private runner supervision.

#[cfg(any(windows, test))]
pub use boubou_runtime::models::windows as verify;

// Only the desktop app is installed.
#[cfg(any(windows, test))]
pub(crate) mod uninstall;

#[cfg(windows)]
use boubou_runtime::workers::connection;

#[cfg(any(windows, all(test, target_os = "linux")))]
use boubou_runtime::workers::windows::{adapter, exit};

#[cfg(any(windows, all(test, target_os = "linux")))]
pub(crate) mod log;

#[cfg(windows)]
pub mod runner;

#[cfg(any(windows, all(test, target_os = "linux")))]
mod capture;

#[cfg(any(windows, all(test, target_os = "linux")))]
mod playback;

#[cfg(any(windows, all(test, target_os = "linux")))]
mod reply;

#[cfg(any(windows, all(test, target_os = "linux")))]
mod turn;

#[cfg(any(windows, all(test, target_os = "linux")))]
pub(crate) mod console;
