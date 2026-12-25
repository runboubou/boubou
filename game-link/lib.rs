//! File-based game sessions with platform input and playback. Embedders own the UI.
#[cfg(any(windows, all(test, target_os = "linux")))]
mod host;

#[cfg(any(windows, test, all(target_os = "macos", target_arch = "aarch64")))]
mod link;
#[cfg(any(windows, test, all(target_os = "macos", target_arch = "aarch64")))]
mod owner;
#[cfg(any(windows, test, all(target_os = "macos", target_arch = "aarch64")))]
use boubou_runtime::{gaps, trace::trace};
#[cfg(any(windows, test))]
mod trace;

#[cfg(any(all(target_os = "macos", target_arch = "aarch64"), all(test, unix)))]
mod audio;
#[cfg(any(all(target_os = "macos", target_arch = "aarch64"), all(test, unix)))]
mod live;
#[cfg(any(all(target_os = "macos", target_arch = "aarch64"), all(test, unix)))]
pub mod macos;
#[cfg(any(all(target_os = "macos", target_arch = "aarch64"), all(test, unix)))]
mod talk;
#[cfg(all(test, unix))]
use boubou_runtime::test_support;
#[cfg(any(all(target_os = "macos", target_arch = "aarch64"), all(test, unix)))]
use boubou_runtime::{assets, check_cancel, models::install as modular, profiles};

#[cfg(any(windows, test, all(target_os = "macos", target_arch = "aarch64")))]
pub use link::{DeliveryStatus, Host, Shown, desktop::GameLink};

pub const LOG_FILES: [&str; 3] = ["boubou.log", "boubou.1.log", "boubou.2.log"];
#[cfg(windows)]
pub use host::console as windows;
#[cfg(windows)]
pub use host::log;
#[cfg(windows)]
pub use link::reports_folder;
