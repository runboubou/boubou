//! Reject nonlocal paths, alternate names, linked files and cloud placeholders.
#[cfg(windows)]
pub mod private;

use anyhow::{Result, ensure};
use std::fs::File;
use std::{fs, io, path::Path, thread, time::Duration};

/// Validate the open handle before truncation, even after waiting for a
/// competing writer or a network response.
pub fn managed_file(path: &Path, write: bool) -> Result<File> {
    let mut options = File::options();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .mode(0o600);
    }
    #[cfg(windows)]
    {
        use anyhow::Context;
        use std::os::windows::fs::OpenOptionsExt;
        local(path.parent().context("Missing file parent")?)?;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options
        .create(write)
        .truncate(false)
        .read(true)
        .write(write)
        .open(path)?;
    #[cfg(windows)]
    validate(&file)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = file.metadata()?;
        ensure!(meta.is_file() && meta.nlink() == 1, "Invalid cache entry");
    }
    Ok(file)
}

/// Publish a staged record or credential. On Windows a short-lived reader
/// can deny replacement. Keep the old file intact and bound the wait.
pub fn replace(partial: &Path, path: &Path, check: &dyn Fn() -> Result<()>) -> Result<()> {
    const ACCESS_DENIED: i32 = 5;
    const SHARING_VIOLATION: i32 = 32;
    let mut attempts = 0;
    while let Err(error) = fs::rename(partial, path) {
        let held = cfg!(windows)
            && matches!(
                error.raw_os_error(),
                Some(ACCESS_DENIED | SHARING_VIOLATION)
            );
        attempts += 1;
        if !held || attempts == 100 {
            return Err(error.into());
        }
        check()?;
        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

// Check the drive before any file access and every parent before descending.
// A local-looking path can otherwise traverse a junction or a mapped share.
#[cfg(windows)]
pub fn local(path: &Path) -> Result<()> {
    use std::path::{Component, PathBuf, Prefix, absolute};
    use windows_sys::Win32::{
        Storage::FileSystem::GetDriveTypeW,
        System::WindowsProgramming::{DRIVE_CDROM, DRIVE_FIXED, DRIVE_RAMDISK, DRIVE_REMOVABLE},
    };

    let path = absolute(path)?;
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        anyhow::bail!("Expected a drive");
    };
    let Prefix::Disk(letter) = prefix.kind() else {
        anyhow::bail!("Expected a local path");
    };
    let drive = [letter as u16, b':' as u16, b'\\' as u16, 0];
    // SAFETY: drive is a NUL-terminated UTF-16 drive root.
    let kind = unsafe { GetDriveTypeW(drive.as_ptr()) };
    ensure!(matches!(
        kind,
        DRIVE_FIXED | DRIVE_REMOVABLE | DRIVE_CDROM | DRIVE_RAMDISK
    ));
    let mut current = PathBuf::new();
    for part in path.components() {
        current.push(part);
        if let Component::Normal(name) = part {
            // FindFirstFileW takes a search pattern. Only query an exact name.
            ensure!(
                !name
                    .as_encoded_bytes()
                    .iter()
                    .any(|b| b":*?<>\"".contains(b))
            );
            ensure!(
                !name.as_encoded_bytes().ends_with(b".")
                    && !name.as_encoded_bytes().ends_with(b" "),
                "Invalid file name"
            );
            check_listing(&current)?;
            ensure!(ordinary(&current.symlink_metadata()?));
        }
    }
    Ok(())
}

#[cfg(windows)]
fn extended_name(path: &Path) -> Result<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt;
    // Extend absolute drive paths. A private WAV output can already have a verbatim prefix.
    let prefix = if path.as_os_str().as_encoded_bytes().starts_with(br"\\") {
        ""
    } else {
        r"\\?\"
    };
    let mut name: Vec<_> = prefix
        .encode_utf16()
        .chain(path.as_os_str().encode_wide())
        .collect();
    ensure!(!name.contains(&0), "Invalid file name");
    name.push(0);
    Ok(name)
}

#[cfg(windows)]
fn check_listing(path: &Path) -> Result<()> {
    use windows_sys::Win32::{
        Foundation::INVALID_HANDLE_VALUE,
        Storage::FileSystem::{FindClose, FindFirstFileW, WIN32_FIND_DATAW},
    };

    // RECALL_ON_OPEN is only reported during enumeration. Even symlink_metadata
    // opens a handle, so check the listing first, including for the index.
    let wide = extended_name(path)?;
    let mut data = WIN32_FIND_DATAW::default();
    // SAFETY: wide is a terminated absolute drive path and data is writable.
    let handle = unsafe { FindFirstFileW(wide.as_ptr(), &mut data) };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error().into());
    }
    // SAFETY: the search handle was just returned and is closed exactly once.
    ensure!(unsafe { FindClose(handle) } != 0);
    ensure!(ordinary_attributes(data.dwFileAttributes));
    Ok(())
}

#[cfg(windows)]
fn ordinary_attributes(attributes: u32) -> bool {
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
        FILE_ATTRIBUTE_RECALL_ON_OPEN, FILE_ATTRIBUTE_REPARSE_POINT,
    };
    attributes
        & (FILE_ATTRIBUTE_REPARSE_POINT
            | FILE_ATTRIBUTE_OFFLINE
            | FILE_ATTRIBUTE_RECALL_ON_OPEN
            | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS)
        == 0
}

#[cfg(windows)]
pub fn ordinary(info: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    ordinary_attributes(info.file_attributes())
}

#[cfg(unix)]
pub fn ordinary(info: &fs::Metadata) -> bool {
    !info.is_symlink()
}

pub fn is_folder(path: &Path) -> io::Result<bool> {
    let info = path.symlink_metadata()?;
    Ok(ordinary(&info) && info.is_dir())
}

/// Open a single-link local file for reading and validate the resulting handle.
#[cfg(windows)]
pub fn open(path: &Path) -> Result<File> {
    open_identified(path).map(|(file, _)| file)
}

#[cfg(windows)]
pub(crate) fn open_identified(path: &Path) -> Result<(File, u64)> {
    local(path)?;
    let mut options = File::options();
    options.read(true);

    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
        };
        options
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .share_mode(FILE_SHARE_READ);
    }
    let file = options.open(path)?;
    let id = validate(&file)?;
    Ok((file, id))
}

#[cfg(windows)]
pub(crate) fn validate(file: &File) -> Result<u64> {
    let info = file.metadata()?;
    ensure!(
        ordinary(&info) && info.is_file(),
        "Expected an ordinary file"
    );

    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
        };
        let mut data = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: the handle stays open and data is writable for the call.
        ensure!(unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut data) } != 0);
        ensure!(data.nNumberOfLinks == 1, "Linked files are unsupported");
        Ok((u64::from(data.nFileIndexHigh) << 32) | u64::from(data.nFileIndexLow))
    }
}
