//! Host resources, native process identities and local file checks.
#[cfg(any(windows, test, feature = "test-support"))]
pub mod files;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::*;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::*;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;

#[cfg(any(test, all(windows, feature = "cuda")))]
#[path = "windows/adapter.rs"]
mod adapter;
#[cfg(all(windows, feature = "cuda"))]
#[path = "windows/device.rs"]
mod gpu;
#[cfg(all(windows, feature = "cuda"))]
pub(crate) use gpu::device;

#[cfg(all(windows, feature = "cuda"))]
pub(crate) fn cuda_error(error: &anyhow::Error) -> &'static str {
    error.downcast_ref::<adapter::Unfit>().map_or(
        "Cannot verify the NVIDIA device or driver.",
        adapter::Unfit::reason,
    )
}

#[cfg(all(feature = "cuda", any(windows, target_os = "linux")))]
fn cuda_uuid(id: [u8; 16]) -> anyhow::Result<std::ffi::CString> {
    let id = crate::assets::hex(&id);
    Ok(std::ffi::CString::new(format!(
        "GPU-{}-{}-{}-{}-{}",
        &id[..8],
        &id[8..12],
        &id[12..16],
        &id[16..20],
        &id[20..]
    ))?)
}
