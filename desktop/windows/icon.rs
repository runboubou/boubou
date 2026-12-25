//! The toucan for the notification area and the setup window: the icon `build.rs` puts in the
//! program.

use std::ptr;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::LoadIconWithScaleDown;
use windows_sys::Win32::UI::WindowsAndMessaging::HICON;

/// The toucan `size` pixels square, or null if Windows cannot make it.
pub(super) fn load(size: i32) -> HICON {
    let mut icon = ptr::null_mut();
    // SAFETY: icon group 1 is in this program, and `icon` stays null on failure.
    unsafe {
        LoadIconWithScaleDown(
            GetModuleHandleW(ptr::null()),
            ptr::without_provenance(1),
            size,
            size,
            &mut icon,
        );
    }
    icon
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::UI::WindowsAndMessaging::DestroyIcon;

    #[test]
    fn the_program_holds_an_icon_for_each_size() {
        for size in [16, 18, 20, 24, 32, 48, 256] {
            let icon = load(size);
            assert!(!icon.is_null(), "size {size}");
            // SAFETY: `load` returned a new icon this test owns.
            unsafe { DestroyIcon(icon) };
        }
    }
}
