//! One gateway for the desktop and headless service.
#[cfg(all(unix, test))]
use boubou_runtime::test_support;
#[cfg(unix)]
use boubou_runtime::{Cancelled, assets, check_cancel, profiles, progress, voices as library};
#[cfg(unix)]
pub mod host;
#[cfg(unix)]
pub mod http;
#[cfg(any(windows, test))]
pub mod windows;
