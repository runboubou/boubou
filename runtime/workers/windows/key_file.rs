//! Create a non-inheritable API key file protected for the current Windows user.

use anyhow::{Result, ensure};
use std::os::windows::io::{AsRawHandle, OwnedHandle};
use std::{
    ffi::c_void,
    fs::File,
    io::Write,
    os::windows::{ffi::OsStrExt, io::FromRawHandle},
    path::{Path, PathBuf},
    ptr::null_mut,
};
use windows_sys::Win32::{
    Foundation::{GENERIC_WRITE, INVALID_HANDLE_VALUE, LocalFree},
    Security::{
        Authorization::{
            ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        },
        GetTokenInformation, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
    },
    Storage::FileSystem::{
        CREATE_NEW, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_OPEN_REPARSE_POINT,
    },
    System::Threading::{GetCurrentProcess, OpenProcessToken},
};

struct Local(*mut c_void);
impl Drop for Local {
    fn drop(&mut self) {
        // SAFETY: this allocation came from a Windows LocalAlloc-compatible API.
        unsafe {
            LocalFree(self.0);
        }
    }
}

/// Keep the same per-user credential across restarts of the loopback service.
pub fn local_key(dir: &Path) -> Result<(PathBuf, String)> {
    let path = dir.join("api-key");
    if path.try_exists()? {
        crate::models::windows::local(&path)?;
        ensure!(path.metadata()?.len() == 65, "Invalid API key file.");
        let text = std::fs::read_to_string(&path)?;
        let key = text.trim_end();
        ensure!(
            key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit()),
            "Invalid API key file."
        );
        return Ok((path, key.to_owned()));
    }
    let key = super::random_hex::<32>()?;
    Ok((write(dir, &key)?, key))
}

pub(super) fn write(dir: &Path, key: &str) -> Result<PathBuf> {
    let mut raw = null_mut();
    // SAFETY: the pseudo process handle is valid and raw is writable.
    ensure!(
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw) } != 0,
        "Cannot protect the API key file."
    );
    // SAFETY: OpenProcessToken returned an owned handle.
    let token = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut length = 0;
    // SAFETY: the first call queries the required allocation size.
    unsafe {
        GetTokenInformation(token.as_raw_handle(), TokenUser, null_mut(), 0, &mut length);
    }
    ensure!(
        length as usize >= size_of::<TOKEN_USER>() && length <= 65536,
        "Cannot protect the API key file."
    );
    let mut buffer = vec![0usize; (length as usize).div_ceil(size_of::<usize>())];
    // SAFETY: the aligned buffer is at least length bytes and token remains live.
    ensure!(
        unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                TokenUser,
                buffer.as_mut_ptr().cast(),
                length,
                &mut length,
            )
        } != 0,
        "Cannot protect the API key file."
    );
    // SAFETY: successful TokenUser query populated the aligned buffer.
    let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
    let mut sid = null_mut();
    // SAFETY: the SID belongs to the live token buffer and sid is writable.
    ensure!(
        unsafe { ConvertSidToStringSidW(user.User.Sid, &mut sid) } != 0,
        "Cannot protect the API key file."
    );
    let sid = Local(sid.cast());
    // SAFETY: ConvertSidToStringSidW returned a NUL-terminated UTF-16 string.
    let sid_text = unsafe {
        let mut n = 0;
        let p = sid.0.cast::<u16>();
        while *p.add(n) != 0 {
            n += 1;
        }
        std::slice::from_raw_parts(p, n)
    };
    let mut sddl: Vec<u16> = "D:P(A;;FA;;;".encode_utf16().collect();
    sddl.extend_from_slice(sid_text);
    sddl.extend(")".encode_utf16());
    sddl.push(0);
    let mut descriptor = null_mut();
    // SAFETY: the SDDL is NUL-terminated and descriptor is writable.
    ensure!(
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                1,
                &mut descriptor,
                null_mut(),
            )
        } != 0,
        "Cannot protect the API key file."
    );
    let descriptor = Local(descriptor);
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: 0,
    };
    let path = dir.join("api-key");
    let name: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: name and security attributes remain live; CREATE_NEW never replaces a file.
    let handle = unsafe {
        CreateFileW(
            name.as_ptr(),
            GENERIC_WRITE,
            0,
            &attributes,
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
            null_mut(),
        )
    };
    ensure!(
        handle != INVALID_HANDLE_VALUE,
        "Cannot create the API key file."
    );
    // SAFETY: CreateFileW returned a new owned file handle.
    let mut file = unsafe { File::from_raw_handle(handle) };
    file.write_all(key.as_bytes())
        .and_then(|_| file.write_all(b"\n"))
        .map_err(|_| anyhow::anyhow!("Cannot write the API key file."))?;
    Ok(path)
}
