//! Windows T1 installation checks and private runner supervision.

pub(crate) mod verify;

// The CLI currently exposes the read-only installation check alone.
#[cfg(windows)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) mod runner;
