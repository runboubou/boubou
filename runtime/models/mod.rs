//! Model selection and verified local files.
#[cfg(unix)]
pub mod assets;
#[cfg(windows)]
pub mod assets {
    pub mod stream;
}
pub mod decision;
#[cfg(unix)]
pub mod install;
#[cfg(unix)]
pub mod integrity;
#[cfg(unix)]
pub mod profiles;

#[cfg(unix)]
pub mod catalog;
#[cfg(any(windows, test, feature = "test-support"))]
pub mod windows;
