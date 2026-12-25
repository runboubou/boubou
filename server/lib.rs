//! One gateway for the desktop and headless service.
#[cfg(unix)]
use boubou_runtime::{Cancelled, assets, check_cancel, progress, voices as library};
#[cfg(all(unix, test))]
use boubou_runtime::{profiles, test_support};
#[cfg(unix)]
pub mod host;
#[cfg(unix)]
pub mod http;
#[cfg(unix)]
pub mod local;
#[cfg(any(windows, test))]
pub mod windows;
