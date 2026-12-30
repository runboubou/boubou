//! Create and verify files and folders accessible only to the current Windows user.

use anyhow::{Context, Result, ensure};
use std::os::windows::io::{AsRawHandle, OwnedHandle};
use std::{
    ffi::c_void,
    fs::File,
    io,
    os::windows::{fs::OpenOptionsExt, io::FromRawHandle},
    path::Path,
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
        CREATE_NEW, CreateDirectoryW, CreateFileW, DELETE, FILE_ALL_ACCESS, FILE_ATTRIBUTE_NORMAL,
        FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FileDispositionInfo, SetFileInformationByHandle,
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
    ensure!(status == 0, "Cannot verify file permissions.");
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
    ensure!(protected, "File permissions are not private.");
    Ok(())
}

fn with_user<T>(use_token: impl FnOnce(&TOKEN_USER) -> Result<T>) -> Result<T> {
    let mut raw = null_mut();
    // SAFETY: the pseudo process handle is valid and raw is writable.
    ensure!(
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw) } != 0,
        "Cannot protect the file."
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
        "Cannot protect the file."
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
        "Cannot protect the file."
    );
    // SAFETY: successful TokenUser query populated the aligned buffer.
    let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
    use_token(user)
}

pub fn verify(file: &File) -> Result<()> {
    with_user(|user| private(file, user))
}

fn with_attributes<T>(
    path: &Path,
    create: impl FnOnce(&TOKEN_USER, &[u16], &SECURITY_ATTRIBUTES) -> Result<T>,
) -> Result<T> {
    with_user(|user| {
        let mut sid = null_mut();
        // SAFETY: the SID belongs to the live token buffer and sid is writable.
        ensure!(
            unsafe { ConvertSidToStringSidW(user.User.Sid, &mut sid) } != 0,
            "Cannot protect the file."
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
            "Cannot protect the file."
        );
        let descriptor = Local(descriptor);
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0,
            bInheritHandle: 0,
        };
        let name = super::extended_name(&std::path::absolute(path)?)?;
        create(user, &name, &attributes)
    })
}

/// Create or verify a direct child of a validated local folder. Children need their own ACLs.
pub fn directory(path: &Path) -> Result<()> {
    with_attributes(path, |user, name, attributes| {
        // SAFETY: name is NUL-terminated and the security descriptor remains live.
        if unsafe { CreateDirectoryW(name.as_ptr(), attributes) } == 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::AlreadyExists {
                return Err(error.into());
            }
            super::check_listing(&std::path::absolute(path)?)?;
        }
        let folder = File::options()
            .read(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        let info = folder.metadata()?;
        ensure!(
            info.is_dir() && super::ordinary(&info),
            "Expected an ordinary folder."
        );
        private(&folder, user)
    })
    .context("Use a private folder owned by this Windows account. Links are unsupported.")
}

/// Create a new file and check the effective permissions before writing any data.
pub fn create(path: &Path) -> Result<File> {
    with_attributes(path, |user, name, attributes| {
        // SAFETY: name and security attributes remain live; CREATE_NEW never replaces a file.
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                GENERIC_READ | GENERIC_WRITE | DELETE,
                0,
                attributes,
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
                null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error().into());
        }
        // SAFETY: CreateFileW returned a new owned file handle.
        let file = unsafe { File::from_raw_handle(handle) };
        // Some volumes accept security attributes but cannot enforce them.
        if let Err(error) = private(&file, user) {
            // Delete the empty file by handle. Another writer could reuse the path after close.
            let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
            // SAFETY: the file is open for deletion and the record matches FileDispositionInfo.
            unsafe {
                SetFileInformationByHandle(
                    file.as_raw_handle(),
                    FileDispositionInfo,
                    (&raw const disposition).cast(),
                    size_of::<FILE_DISPOSITION_INFO>() as u32,
                );
            }
            return Err(error);
        }
        Ok(file)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn private_service_files_work_beyond_max_path() -> Result<()> {
        let root = tempfile::tempdir()?;
        let component = "data 语音 ".repeat(12) + "x";
        let store = root
            .path()
            .join(&component)
            .join(&component)
            .join(&component);
        std::fs::create_dir_all(&store)?;
        let folder = store.join("serve");
        directory(&folder)?;
        directory(&folder)?;
        let key = folder.join("key");
        drop(create(&key)?);
        verify(&File::open(key)?)?;
        let output = folder.canonicalize()?.join("voice.wav");
        drop(create(&output)?);
        verify(&File::open(output)?)
    }

    #[test]
    fn only_an_ordinary_private_folder_can_be_reused() -> Result<()> {
        let root = tempfile::tempdir()?;
        let folder = root.path().join("private");
        directory(&folder)?;
        directory(&folder)?;
        let file = folder.join("file");
        drop(create(&file)?);
        assert!(directory(&file).is_err());
        assert!(directory(root.path()).is_err());

        let junction = Command::new("cmd.exe")
            .current_dir(root.path())
            .args(["/D", "/C", "mklink", "/J", "link", "private"])
            .output()?;
        assert!(junction.status.success());
        assert!(directory(&root.path().join("link")).is_err());
        Ok(())
    }
}
