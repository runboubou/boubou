//! Windows input, playback and local diagnostics.
mod capture;
pub mod console;
#[cfg(windows)]
mod endpoint;
pub mod log;
mod playback;
mod turn;
