//! CUDA visibility and VRAM accounting follow the same physical adapter.
use super::adapter::{cuda, find};
use anyhow::{Context, Result, ensure};
use std::{
    ffi::{CStr, CString, c_char},
    os::windows::io::{AsRawHandle, OwnedHandle},
    sync::OnceLock,
};
use windows::{
    Wdk::Graphics::Direct3D::{
        D3DKMT_CLOSEADAPTER, D3DKMT_MEMORY_SEGMENT_GROUP_LOCAL, D3DKMT_OPENADAPTERFROMLUID,
        D3DKMT_QUERYVIDEOMEMORYINFO, D3DKMTCloseAdapter, D3DKMTOpenAdapterFromLuid,
        D3DKMTQueryVideoMemoryInfo,
    },
    Win32::Foundation::{HANDLE, LUID, STATUS_SUCCESS},
};
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};

pub(crate) struct Device {
    pub(crate) luid: u64,
    pub(crate) uuid: CString,
    total: u64,
    handle: usize,
    memory_info: unsafe extern "system" fn(usize, *mut Memory) -> i32,
}

#[repr(C)]
#[derive(Default)]
struct Memory {
    total: u64,
    free: u64,
    used: u64,
}

/// Pin the physical device at the first successful selection. A change of
/// driver or adapter must never redirect an existing worker or its budget.
pub(crate) fn device() -> Result<&'static Device> {
    static DEVICE: OnceLock<Device> = OnceLock::new();
    if let Some(device) = DEVICE.get() {
        return Ok(device);
    }
    let card = find()?;
    let luid = card.luid.unsigned();
    let id = cuda::capabilities()
        .get(&luid)
        .context("CUDA device missing")?
        .uuid;
    let uuid = crate::platform::cuda_uuid(id)?;
    // NVML measures free VRAM across applications. A DXGI process budget
    // alone would miss a game or another process already using this card.
    let name: Vec<_> = "nvml.dll\0".encode_utf16().collect();
    // SAFETY: search the system directory only, and keep the library
    // loaded for all subsequent reads of the selected device.
    let library = unsafe {
        LoadLibraryExW(
            name.as_ptr(),
            std::ptr::null_mut(),
            LOAD_LIBRARY_SEARCH_SYSTEM32,
        )
    };
    ensure!(!library.is_null(), "Cannot load NVIDIA memory counters");
    let symbol = |name: &CStr| {
        // SAFETY: library is loaded and the name is NUL terminated.
        unsafe { GetProcAddress(library, name.as_ptr().cast()) }
            .context("Missing NVIDIA memory counter")
    };
    type Proc = unsafe extern "system" fn() -> isize;
    // SAFETY: these are the corresponding NVML signatures. Device handles
    // are opaque pointers and never dereferenced here.
    let (init, by_uuid, memory_info) = unsafe {
        use std::mem::transmute;
        (
            transmute::<Proc, unsafe extern "system" fn() -> i32>(symbol(c"nvmlInit_v2")?),
            transmute::<Proc, unsafe extern "system" fn(*const c_char, *mut usize) -> i32>(symbol(
                c"nvmlDeviceGetHandleByUUID",
            )?),
            transmute::<Proc, unsafe extern "system" fn(usize, *mut Memory) -> i32>(symbol(
                c"nvmlDeviceGetMemoryInfo",
            )?),
        )
    };
    let mut handle = 0;
    // SAFETY: UUID is terminated and the handle output is writable.
    ensure!(
        unsafe { init() == 0 && by_uuid(uuid.as_ptr(), &mut handle) == 0 },
        "Cannot identify the NVIDIA memory budget"
    );
    Ok(DEVICE.get_or_init(|| Device {
        luid,
        uuid,
        total: card.dedicated_bytes,
        handle,
        memory_info,
    }))
}

impl Device {
    pub(crate) fn memory(&self) -> Result<(u64, u64)> {
        let mut info = Memory::default();
        // SAFETY: this handle comes from NVML and the output has the v1 layout.
        ensure!(
            unsafe { (self.memory_info)(self.handle, &mut info) == 0 },
            "Cannot read NVIDIA memory"
        );
        Ok((self.total.min(info.total), info.free))
    }

    pub(crate) fn resident(&self, process: &OwnedHandle) -> u64 {
        let mut adapter = D3DKMT_OPENADAPTERFROMLUID {
            AdapterLuid: LUID {
                LowPart: self.luid as u32,
                HighPart: (self.luid >> 32) as i32,
            },
            ..Default::default()
        };
        // SAFETY: this is the selected LUID, and the OS supplies the output handle.
        if unsafe { D3DKMTOpenAdapterFromLuid(&mut adapter) } != STATUS_SUCCESS {
            return 0;
        }
        let mut query = D3DKMT_QUERYVIDEOMEMORYINFO {
            hProcess: HANDLE(process.as_raw_handle()),
            hAdapter: adapter.hAdapter,
            MemorySegmentGroup: D3DKMT_MEMORY_SEGMENT_GROUP_LOCAL,
            ..Default::default()
        };
        let close = D3DKMT_CLOSEADAPTER {
            hAdapter: adapter.hAdapter,
        };
        // SAFETY: both handles are live during the query. Always close
        // the adapter and charge the whole peak on any failure.
        unsafe {
            let status = D3DKMTQueryVideoMemoryInfo(&mut query);
            if D3DKMTCloseAdapter(&close) == STATUS_SUCCESS && status == STATUS_SUCCESS {
                return query.CurrentUsage;
            }
        }
        0
    }
}
