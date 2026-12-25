//! The private T1 runner on Windows: the card it runs on, its verified process tree and one
//! Realtime session at a time.

pub mod adapter;
pub mod exit;
#[cfg(any(windows, test))]
pub mod interrupt;
#[cfg(windows)]
mod key_file;
#[cfg(windows)]
mod owner;
#[cfg(windows)]
mod process;
#[cfg(windows)]
mod socket;

#[cfg(all(windows, feature = "test-support"))]
pub use owner::occupied;
#[cfg(windows)]
pub use owner::{Adapter, Cancelled, Endpoint, Owner, SelectedMode, check_startup, pinned};
#[cfg(windows)]
pub use process::{random_hex, windows_folder};
