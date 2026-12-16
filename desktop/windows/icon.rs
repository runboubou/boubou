//! The toucan for the notification area. `icon.py` makes `boubou.ico` from the logo: one PNG
//! for each common small-icon size.

use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateIconFromResourceEx, HICON, LR_DEFAULTCOLOR,
};

const ICO: &[u8] = include_bytes!("boubou.ico");
/// The resource format version `CreateIconFromResourceEx` expects.
const VERSION: u32 = 0x0003_0000;

/// The toucan `size` pixels square, or null if Windows cannot make it.
pub(super) fn load(size: i32) -> HICON {
    let Some(image) = image(ICO, size.max(1) as u32) else {
        return std::ptr::null_mut();
    };
    // SAFETY: `image` is a complete PNG inside a static buffer.
    unsafe {
        CreateIconFromResourceEx(
            image.as_ptr(),
            image.len() as u32,
            1,
            VERSION,
            size,
            size,
            LR_DEFAULTCOLOR,
        )
    }
}

/// The image of the smallest size that is at least `wanted` pixels, or else of the largest.
fn image(ico: &[u8], wanted: u32) -> Option<&[u8]> {
    entries(ico)?
        .into_iter()
        .min_by_key(|&(size, _)| (size < wanted, size.abs_diff(wanted)))
        .map(|(_, image)| image)
}

/// Each image's width and bytes.
fn entries(ico: &[u8]) -> Option<Vec<(u32, &[u8])>> {
    let word = |at: usize| Some(u16::from_le_bytes(ico.get(at..at + 2)?.try_into().ok()?));
    let long = |at: usize| Some(u32::from_le_bytes(ico.get(at..at + 4)?.try_into().ok()?));
    if word(0)? != 0 || word(2)? != 1 {
        return None;
    }
    (0..usize::from(word(4)?))
        .map(|index| {
            let at = 6 + 16 * index;
            let size = match *ico.get(at)? {
                0 => 256,
                size => u32::from(size),
            };
            let (length, offset) = (long(at + 8)? as usize, long(at + 12)? as usize);
            Some((size, ico.get(offset..offset.checked_add(length)?)?))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::UI::WindowsAndMessaging::DestroyIcon;

    /// The width and height a PNG declares.
    fn png_size(image: &[u8]) -> (u32, u32) {
        assert_eq!(&image[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(&image[12..16], b"IHDR");
        let number = |at: usize| u32::from_be_bytes(image[at..at + 4].try_into().unwrap());
        (number(16), number(20))
    }

    #[test]
    fn the_icon_holds_one_png_for_each_small_icon_size() {
        let entries = entries(ICO).unwrap();
        let sizes: Vec<u32> = entries.iter().map(|&(size, _)| size).collect();
        assert_eq!(sizes, [16, 20, 24, 32, 40, 48, 64]);
        for (size, image) in entries {
            assert_eq!(png_size(image), (size, size));
        }
    }

    #[test]
    fn windows_gets_the_nearest_size_that_is_not_smaller() {
        for (wanted, size) in [(16, 16), (18, 20), (24, 24), (30, 32), (64, 64), (96, 64)] {
            assert_eq!(
                png_size(image(ICO, wanted).unwrap()).0,
                size,
                "for {wanted}"
            );
        }
        assert!(image(b"not an icon", 16).is_none());
    }

    #[test]
    fn windows_makes_an_icon_from_each_size() {
        for size in [16, 20, 24, 32, 48] {
            let icon = load(size);
            assert!(!icon.is_null(), "size {size}");
            // SAFETY: `load` returned a new icon this test owns.
            unsafe { DestroyIcon(icon) };
        }
    }
}
