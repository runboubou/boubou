//! Windows input, playback and local diagnostics.
mod capture;
mod console;
#[cfg(windows)]
pub use console::*;
#[cfg(windows)]
mod endpoint;
pub mod log;
mod playback;
mod turn;
