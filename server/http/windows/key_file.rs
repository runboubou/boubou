//! Create a non-inheritable API key file protected for the current Windows user.

use anyhow::{Result, ensure};
use boubou_runtime::platform::random_hex;
use std::os::windows::io::{AsRawHandle, OwnedHandle};
use std::{
    ffi::c_void,
    fs::File,
    io::{Read, Write},
    os::windows::{ffi::OsStrExt, io::FromRawHandle},
    path::{Path, PathBuf},
    ptr::null_mut,
};
use windows_sys::Win32::{
    Foundation::{GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE, LocalFree},
    Security::{
        ACCESS_ALLOWED_ACE, ACE_HEADER,
        Authorization::{
            ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
            GetSecurityInfo, SE_FILE_OBJECT,
        },
        DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetSecurityDescriptorControl,
        GetTokenInformation, OWNER_SECURITY_INFORMATION, SE_DACL_PROTECTED, SECURITY_ATTRIBUTES,
        TOKEN_QUERY, TOKEN_USER, TokenUser,
    },
    Storage::FileSystem::{
        CREATE_NEW, CreateFileW, FILE_ALL_ACCESS, FILE_ATTRIBUTE_NORMAL,
        FILE_FLAG_OPEN_REPARSE_POINT,
    },
    System::{
        SystemServices::ACCESS_ALLOWED_ACE_TYPE,
        Threading::{GetCurrentProcess, OpenProcessToken},
    },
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

// The owner can change permissions regardless of the current access list.
fn private(file: &File, user: &TOKEN_USER) -> Result<()> {
    let (mut owner, mut dacl, mut descriptor) = (null_mut(), null_mut(), null_mut());
    // SAFETY: the file stays open, and Windows allocates the descriptor and its DACL together.
    let status = unsafe {
        GetSecurityInfo(
            file.as_raw_handle(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            &mut dacl,
            null_mut(),
            &mut descriptor,
        )
    };
    ensure!(status == 0, "Cannot verify API key permissions.");
    let descriptor = Local(descriptor);
    let (mut control, mut revision, mut ace) = (0, 0, null_mut());
    // SAFETY: GetAce returns a pointer into the live descriptor. Its header
    // establishes the type and size before accessing the mask and SID.
    let protected = unsafe {
        !owner.is_null()
            && EqualSid(owner, user.User.Sid) != 0
            && GetSecurityDescriptorControl(descriptor.0, &mut control, &mut revision) != 0
            && control & SE_DACL_PROTECTED != 0
            && !dacl.is_null()
            && (*dacl).AceCount == 1
            && GetAce(dacl, 0, &mut ace) != 0
            && {
                let header = &*ace.cast::<ACE_HEADER>();
                u32::from(header.AceType) == ACCESS_ALLOWED_ACE_TYPE
                    && header.AceFlags == 0
                    && usize::from(header.AceSize) >= size_of::<ACCESS_ALLOWED_ACE>()
                    && (*ace.cast::<ACCESS_ALLOWED_ACE>()).Mask == FILE_ALL_ACCESS
                    && EqualSid(
                        (&raw mut (*ace.cast::<ACCESS_ALLOWED_ACE>()).SidStart).cast(),
                        user.User.Sid,
                    ) != 0
            }
    };
    ensure!(protected, "API key permissions are not private.");
    Ok(())
}

fn read(path: &Path, user: &TOKEN_USER) -> Result<String> {
    let mut file = boubou_runtime::platform::files::open(path)?;
    private(&file, user)?;
    ensure!(file.metadata()?.len() == 65, "Invalid API key file.");
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    ensure!(
        text.pop() == Some('\n') && text.bytes().all(|b| b.is_ascii_hexdigit()),
        "Invalid API key file."
    );
    Ok(text)
}

/// Keep the same per-user credential across restarts of the loopback service.
pub(in crate::http) fn local_key(dir: &Path) -> Result<(PathBuf, String)> {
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
    let path = dir.join("api-key");
    if path.try_exists()? {
        let key = read(&path, user)?;
        return Ok((path, key));
    }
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
    let mut sddl: Vec<u16> = "O:".encode_utf16().collect();
    sddl.extend_from_slice(sid_text);
    sddl.extend("D:P(A;;FA;;;".encode_utf16());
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
    let key = random_hex::<32>()?;
    let name: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: name and security attributes remain live; CREATE_NEW never replaces a file.
    let handle = unsafe {
        CreateFileW(
            name.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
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
    // Some volumes accept security attributes but cannot enforce them.
    private(&file, user)?;
    file.write_all(key.as_bytes())
        .and_then(|_| file.write_all(b"\n"))
        .map_err(|_| anyhow::anyhow!("Cannot write the API key file."))?;
    Ok((path, key))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn only_an_unlinked_private_key_survives_restart() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("boubou-key-{}", random_hex::<16>()?));
        fs::create_dir(&dir)?;
        let (path, key) = local_key(&dir)?;
        assert!(local_key(&dir)?.1 == key);
        let alias = dir.join("alias");
        fs::hard_link(&path, &alias)?;
        assert!(local_key(&dir).is_err());
        fs::remove_file(alias)?;
        fs::remove_file(&path)?;
        fs::write(&path, format!("{}\n", "0".repeat(64)))?;
        assert!(local_key(&dir).is_err());
        fs::remove_dir_all(dir)?;
        Ok(())
    }
}
