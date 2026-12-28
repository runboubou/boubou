//! The driver resolves CUDA_VISIBLE_DEVICES, including reordered ordinals.
//! NVML must measure that same physical device without creating a context.
use anyhow::{Context, Result, ensure};
use libloading::Library;
use std::{ffi::CString, sync::OnceLock};

pub(crate) struct Device {
    pub(crate) id: [u8; 16],
    pub(crate) uuid: CString,
    handle: usize,
    _driver: Library,
    _nvml: Library,
    memory: unsafe extern "C" fn(usize, *mut Memory) -> i32,
    processes: unsafe extern "C" fn(usize, *mut u32, *mut Process) -> i32,
}

#[repr(C)]
#[derive(Default)]
struct Memory {
    total: u64,
    free: u64,
    used: u64,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct Process {
    pid: u32,
    used: u64,
    gpu_instance: u32,
    compute_instance: u32,
}

// A failed driver or a later loss of capacity must never switch a host
// from CUDA to CPU or move an existing reservation to another GPU.
pub(crate) fn device() -> Result<Option<&'static Device>> {
    static DEVICE: OnceLock<Result<Option<Device>>> = OnceLock::new();
    DEVICE
        .get_or_init(probe)
        .as_ref()
        .map(Option::as_ref)
        .map_err(|e| anyhow::anyhow!("{e}"))
}

fn probe() -> Result<Option<Device>> {
    // SAFETY: load the installed driver ABI. A CPU-only machine has no driver.
    let driver = match unsafe { Library::new("libcuda.so.1") } {
        Ok(library) => library,
        Err(_) if !std::path::Path::new("/dev/nvidiactl").exists() => return Ok(None),
        Err(e) => return Err(e).context("Cannot load the NVIDIA driver"),
    };
    let mut id = [0u8; 16];
    // SAFETY: these are the CUDA Driver API signatures. Each output is
    // writable and the UUID is exactly 16 bytes. No CUDA context is created.
    unsafe {
        let init = driver.get::<unsafe extern "C" fn(u32) -> i32>(c"cuInit")?;
        let count = driver.get::<unsafe extern "C" fn(*mut i32) -> i32>(c"cuDeviceGetCount")?;
        match init(0) {
            100 => return Ok(None), // CUDA_ERROR_NO_DEVICE
            0 => {}
            _ => anyhow::bail!("Cannot initialize the NVIDIA driver"),
        }
        let mut visible = 0;
        ensure!(count(&mut visible) == 0, "Cannot enumerate CUDA devices");
        if visible == 0 {
            return Ok(None);
        }
        let version = driver.get::<unsafe extern "C" fn(*mut i32) -> i32>(c"cuDriverGetVersion")?;
        let get = driver.get::<unsafe extern "C" fn(*mut i32, i32) -> i32>(c"cuDeviceGet")?;
        let attribute = driver
            .get::<unsafe extern "C" fn(*mut i32, i32, i32) -> i32>(c"cuDeviceGetAttribute")?;
        let uuid =
            driver.get::<unsafe extern "C" fn(*mut u8, i32) -> i32>(c"cuDeviceGetUuid_v2")?;
        let (mut driver_version, mut card, mut major, mut minor) = (0, 0, 0, 0);
        ensure!(
            version(&mut driver_version) == 0 && driver_version >= 13000,
            "CUDA 13 driver required"
        );
        ensure!(
            get(&mut card, 0) == 0
                && attribute(&mut major, 75, card) == 0
                && attribute(&mut minor, 76, card) == 0
                && (major, minor) >= (7, 5)
                && uuid(id.as_mut_ptr(), card) == 0
                && id != [0; 16],
            "Unsupported CUDA device"
        );
    }
    let uuid = crate::platform::cuda_uuid(id)?;
    let mut handle = 0;
    // SAFETY: use the NVML v1 memory and v3 process APIs. The opaque device
    // handle and the resolved functions stay valid while the library is held.
    unsafe {
        let nvml =
            Library::new("libnvidia-ml.so.1").context("Cannot load NVIDIA memory counters")?;
        let init = nvml.get::<unsafe extern "C" fn() -> i32>(c"nvmlInit_v2")?;
        let by_uuid = nvml
            .get::<unsafe extern "C" fn(*const std::ffi::c_char, *mut usize) -> i32>(
                c"nvmlDeviceGetHandleByUUID",
            )?;
        ensure!(
            init() == 0 && by_uuid(uuid.as_ptr(), &mut handle) == 0,
            "Cannot identify the NVIDIA memory budget"
        );
        Ok(Some(Device {
            id,
            uuid,
            handle,
            memory: *nvml.get(c"nvmlDeviceGetMemoryInfo")?,
            processes: *nvml.get(c"nvmlDeviceGetComputeRunningProcesses_v3")?,
            _driver: driver,
            _nvml: nvml,
        }))
    }
}

impl Device {
    pub(crate) fn memory(&self) -> Result<(u64, u64)> {
        let mut info = Memory::default();
        // SAFETY: handle and output layout match the loaded NVML API.
        ensure!(
            unsafe { (self.memory)(self.handle, &mut info) == 0 },
            "Cannot read NVIDIA memory"
        );
        Ok((info.total, info.free))
    }

    pub(crate) fn resident(&self, pid: u32) -> u64 {
        // SAFETY: the first call reports the required length. If another
        // process arrives between calls, charge the full reservation.
        let mut count = 0;
        if unsafe { (self.processes)(self.handle, &mut count, std::ptr::null_mut()) } != 7 {
            return 0; // Only NVML_ERROR_INSUFFICIENT_SIZE means a list is available.
        }
        let mut list = vec![Process::default(); count as usize];
        // SAFETY: count describes the writable array and is updated by NVML.
        if unsafe { (self.processes)(self.handle, &mut count, list.as_mut_ptr()) } != 0 {
            return 0;
        }
        list.iter()
            .find(|p| p.pid == pid && p.used != u64::MAX)
            .map_or(0, |p| p.used)
    }
}
