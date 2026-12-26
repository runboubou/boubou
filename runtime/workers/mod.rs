#[cfg(unix)]
pub(crate) mod budget;
pub mod connection;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub(crate) mod native;
pub mod pool;
#[cfg(unix)]
pub mod unix;
#[cfg(any(windows, test, feature = "test-support"))]
pub mod windows;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub use native::InferenceError;
