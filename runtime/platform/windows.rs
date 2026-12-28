//! Charge both physical RAM and the remaining Windows commit limit.
use anyhow::{Result, ensure};
use std::{
    fs::File,
    os::windows::{
        fs::FileExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
};
use windows_sys::Win32::{
    Foundation::HANDLE,
    System::{
        ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX},
        SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX},
        Threading::{
            APP_MEMORY_INFORMATION, GetCurrentProcess, GetProcessInformation, GetProcessTimes,
            OpenProcess, PROCESS_QUERY_INFORMATION, PROCESS_VM_READ, ProcessAppMemoryInfo,
        },
    },
};

fn status() -> Option<MEMORYSTATUSEX> {
    let mut status = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: status is writable and declares the size of the structure.
    (unsafe { GlobalMemoryStatusEx(&mut status) } != 0).then_some(status)
}

pub fn memory() -> Option<u64> {
    Some(status()?.ullTotalPhys)
}

pub(crate) fn available() -> Option<u64> {
    Some(status()?.ullAvailPhys)
}

pub(crate) fn commit() -> Option<(u64, u64)> {
    let status = status()?;
    // A job can cap the whole host tree below the system commit limit.
    let mut app = APP_MEMORY_INFORMATION::default();
    // SAFETY: The current process is live. The buffer matches the selected class.
    let ok = unsafe {
        GetProcessInformation(
            GetCurrentProcess(),
            ProcessAppMemoryInfo,
            (&raw mut app).cast(),
            size_of_val(&app) as u32,
        )
    };
    (ok != 0).then_some((
        status.ullTotalPageFile,
        status.ullAvailPageFile.min(app.AvailableCommit),
    ))
}

fn creation(process: HANDLE) -> Option<u64> {
    let (mut start, mut exit, mut kernel, mut user) = Default::default();
    // SAFETY: process is live and every output points to its own FILETIME.
    let ok = unsafe { GetProcessTimes(process, &mut start, &mut exit, &mut kernel, &mut user) };
    (ok != 0).then(|| (u64::from(start.dwHighDateTime) << 32) | u64::from(start.dwLowDateTime))
}

pub(crate) fn identify(file: &File, offset: u64, process: HANDLE, pid: u32) -> Result<()> {
    let created = creation(process).ok_or_else(std::io::Error::last_os_error)?;
    let mut identity = [0; 16];
    identity[..8].copy_from_slice(&u64::from(pid).to_le_bytes());
    identity[8..].copy_from_slice(&created.to_le_bytes());
    ensure!(
        file.seek_write(&identity, offset)? == identity.len(),
        "Cannot identify worker"
    );
    Ok(())
}

/// An unrelated process may now have the same PID. Check the creation
/// time on the handle used to measure memory.
pub(crate) fn process(file: &File, offset: u64) -> Option<OwnedHandle> {
    let mut id = [0; 16];
    if file.seek_read(&mut id, offset).ok()? != id.len() {
        return None;
    }
    let pid = u32::from_le_bytes(id[..4].try_into().unwrap());
    let created = u64::from_le_bytes(id[8..].try_into().unwrap());
    // SAFETY: the OS validates the PID and requested process rights.
    let raw = unsafe { OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, 0, pid) };
    if raw.is_null() {
        return None;
    }
    // SAFETY: OpenProcess returned an owned handle.
    let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
    (creation(raw)? == created).then_some(handle)
}

/// WDDM can commit device allocations without adding them to the working set.
pub(crate) fn resident(process: &OwnedHandle) -> (u64, u64) {
    let mut counters = PROCESS_MEMORY_COUNTERS_EX::default();
    let size = size_of_val(&counters) as u32;
    // SAFETY: use a live process handle and the size of the extended buffer.
    if unsafe { K32GetProcessMemoryInfo(process.as_raw_handle(), (&raw mut counters).cast(), size) }
        == 0
    {
        return (0, 0);
    }
    (counters.WorkingSetSize as u64, counters.PrivateUsage as u64)
}

mod key_file;
pub use key_file::local_key;
use std::{ffi::OsString, os::windows::ffi::OsStringExt, ptr::null_mut};
use windows_sys::Win32::{
    Security::Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom},
    System::SystemInformation::GetSystemWindowsDirectoryW,
};

pub fn random_hex<const N: usize>() -> Result<String> {
    let mut bytes = [0; N];
    // SAFETY: the system provider takes a null algorithm and a writable byte buffer.
    ensure!(
        unsafe {
            BCryptGenRandom(
                null_mut(),
                bytes.as_mut_ptr(),
                N as u32,
                BCRYPT_USE_SYSTEM_PREFERRED_RNG,
            )
        } == 0,
        "Cannot obtain Windows randomness."
    );
    Ok(crate::assets::hex(&bytes))
}

pub fn windows_folder() -> Result<OsString> {
    let mut root = [0; 260];
    // SAFETY: pass the buffer's capacity in UTF-16 code units.
    let len = unsafe { GetSystemWindowsDirectoryW(root.as_mut_ptr(), root.len() as u32) } as usize;
    ensure!(len > 0 && len < root.len(), "Cannot locate Windows.");
    Ok(OsString::from_wide(&root[..len]))
}

/// Refuse any second owner of this loopback port, including a listener
/// that enables SO_REUSEADDR after this service has started.
pub fn listen_local(port: u16) -> std::io::Result<std::net::TcpListener> {
    use socket2::{Domain, Socket, Type};
    use std::{
        io::{Error, ErrorKind},
        net::{Ipv4Addr, SocketAddr},
        os::windows::io::AsRawSocket,
    };
    use windows_sys::Win32::Networking::WinSock::{
        SO_EXCLUSIVEADDRUSE, SOL_SOCKET, SOMAXCONN, WSAEACCES, WSAGetLastError, setsockopt,
    };
    let bind = |socket: &Socket, ip| {
        socket
            .bind(&SocketAddr::from((ip, port)).into())
            .map_err(|error| {
                if error.raw_os_error() == Some(WSAEACCES) {
                    Error::from(ErrorKind::AddrInUse)
                } else {
                    error
                }
            })
    };
    // Windows permits an exclusive loopback bind over a wildcard listener
    // owned by the same user. Reserve the wildcard without listening on it
    // until our loopback socket owns the port.
    let wildcard;
    if port != 0 {
        wildcard = Socket::new(Domain::IPV4, Type::STREAM, None)?;
        bind(&wildcard, Ipv4Addr::UNSPECIFIED)?;
    }
    let socket = Socket::new(Domain::IPV4, Type::STREAM, None)?;
    let exclusive = 1i32;
    // SAFETY: the socket is live and the value is a Windows BOOL.
    if unsafe {
        setsockopt(
            socket.as_raw_socket() as _,
            SOL_SOCKET,
            SO_EXCLUSIVEADDRUSE,
            (&raw const exclusive).cast(),
            size_of_val(&exclusive) as i32,
        )
    } != 0
    {
        return Err(Error::from_raw_os_error(unsafe { WSAGetLastError() }));
    }
    bind(&socket, Ipv4Addr::LOCALHOST)?;
    socket.listen(SOMAXCONN as i32)?;
    Ok(socket.into())
}
