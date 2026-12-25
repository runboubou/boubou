//! The private T1 runner on Windows: the card it runs on, its verified process tree and one
//! Realtime session at a time.

pub mod adapter;
pub mod exit;
#[cfg(any(windows, test))]
pub mod interrupt;
#[cfg(windows)]
mod key_file;
#[cfg(windows)]
pub use key_file::local_key;
#[cfg(windows)]
mod owner;
#[cfg(windows)]
mod process;
#[cfg(windows)]
mod socket;

#[cfg(windows)]
pub(super) use owner::Footprint;
#[cfg(windows)]
pub use owner::{
    Adapter, Cancelled, Endpoint, Owner, SelectedMode, check_startup, component_occupied, occupied,
    pinned,
};
#[cfg(windows)]
pub use process::{random_hex, windows_folder};

/// Account for both physical RAM and the remaining commit limit. These workers use no VRAM.
#[cfg(windows)]
pub(super) fn capacity(other_active: bool) -> u64 {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut status = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: status is writable and declares the size of the structure.
    if unsafe { GlobalMemoryStatusEx(&mut status) } == 0 {
        return 0;
    }
    // Reserve two threads for the recognizer and keep the foreground conversation responsive.
    let live = occupied();
    if (other_active || live) && std::thread::available_parallelism().map_or(true, |n| n.get() < 4)
    {
        return 0;
    }
    let reserve = if live { 4 } else { 2 } << 30;
    status
        .ullAvailPhys
        .min(status.ullAvailPageFile)
        .saturating_sub(reserve)
}
