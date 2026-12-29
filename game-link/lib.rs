//! File-based game sessions with platform input and playback. Embedders own the UI.
#[cfg(any(windows, all(test, target_os = "linux")))]
mod host;
#[cfg(any(windows, all(target_os = "macos", target_arch = "aarch64"), test))]
mod link;
#[cfg(any(windows, all(target_os = "macos", target_arch = "aarch64"), test))]
mod owner;
#[cfg(any(windows, all(target_os = "macos", target_arch = "aarch64"), test))]
mod playback;
#[cfg(any(windows, all(test, target_os = "linux")))]
use boubou_runtime::gaps;
#[cfg(any(windows, all(target_os = "macos", target_arch = "aarch64"), test))]
use boubou_runtime::trace::trace;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod macos;
#[cfg(any(windows, all(target_os = "macos", target_arch = "aarch64")))]
mod session;
#[cfg(any(windows, test))]
mod trace;
#[cfg(all(test, unix))]
use boubou_runtime::test_support;

pub const LOG_FILES: [&str; 3] = ["boubou.log", "boubou.1.log", "boubou.2.log"];
#[cfg(windows)]
pub use host::console as windows;
#[cfg(windows)]
pub use host::log;
#[cfg(windows)]
pub use link::reports_folder;
