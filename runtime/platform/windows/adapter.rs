//! Check Windows and select one physical NVIDIA GPU from a fresh DXGI inventory.

use anyhow::{Result, ensure};
use std::cmp::Reverse;

const NVIDIA: u32 = 0x10de;
const REMOTE: u32 = 1;
const SOFTWARE: u32 = 2;

/// Qualified minimum compute capability (RTX 20).
const OLDEST: (i32, i32) = (7, 5);
/// Cards sold with 8 GB report 7,949 MiB or more, and cards with 6 GB about 6,009 MiB (#554).
const LEAST_MEMORY: u64 = 7_680 << 20;
/// Driver minimum for the Windows CUDA build (#554).
const OLDEST_DRIVER: u32 = 61_692;

/// The Windows CUDA build targets Windows 11 x64 (#181 §3.8).
const OLDEST_WINDOWS: u32 = 22_000;

/// A local CUDA binding is unavailable on this computer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Unfit {
    /// Windows is older than Windows 11, or the processor is not x64.
    Windows,
    /// Windows lists no NVIDIA adapter. A card without a working driver looks the same.
    Missing,
    /// Every NVIDIA card is older than RTX 20. No driver helps.
    TooOld,
    Memory,
    Driver,
}

impl Unfit {
    pub(super) fn reason(&self) -> &'static str {
        match self {
            Self::Windows => "The CUDA build needs Windows 11 on an x64 PC.",
            Self::Missing => "No eligible NVIDIA hardware for CUDA.",
            Self::TooOld => "The CUDA build needs an RTX 20 or newer NVIDIA card.",
            Self::Memory => "The CUDA build needs an NVIDIA card with 8 GB of video memory.",
            Self::Driver => "The CUDA build needs NVIDIA driver 616.92 or later.",
        }
    }
}

impl std::fmt::Display for Unfit {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.reason())
    }
}

impl std::error::Error for Unfit {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Luid(i32, u32);

impl Luid {
    pub(super) fn unsigned(self) -> u64 {
        (u64::from(self.0 as u32) << 32) | u64::from(self.1)
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Descriptor {
    pub(super) luid: Luid,
    vendor: u32,
    flags: u32,
    pub(super) dedicated_bytes: u64,
    capability: Option<(i32, i32)>,
    /// 616.92 is 61692, and 0 means that no working driver answered.
    driver: u32,
}

impl Descriptor {
    fn check(&self) -> Result<(), Unfit> {
        if self.capability.ok_or(Unfit::Missing)? < OLDEST {
            return Err(Unfit::TooOld);
        }
        if self.dedicated_bytes < LEAST_MEMORY {
            return Err(Unfit::Memory);
        }
        if self.driver < OLDEST_DRIVER {
            return Err(Unfit::Driver);
        }
        Ok(())
    }
}

fn check_windows(build: u32, x64: bool) -> Result<()> {
    ensure!(build >= OLDEST_WINDOWS && x64, Unfit::Windows);
    Ok(())
}

/// Windows calls NVIDIA's 616.92 "32.0.16.1692": its last five digits are the version.
fn driver_version(windows: i64) -> u32 {
    let (third, fourth) = ((windows >> 16) as u16, windows as u16);
    (u32::from(third) * 10_000 + u32::from(fourth)) % 100_000
}

fn enumerate(mut next: impl FnMut(u32) -> Result<Option<Descriptor>>) -> Result<Vec<Descriptor>> {
    let mut snapshot = Vec::new();
    for index in 0..=u32::MAX {
        let Some(descriptor) = next(index)? else {
            return Ok(snapshot);
        };
        snapshot.push(descriptor);
    }
    anyhow::bail!("Cannot enumerate CUDA adapters.")
}

/// Choose by support and capacity, independent of current load.
fn select_card(
    snapshot: &[Descriptor],
    mut physical_count: impl FnMut(Luid) -> Result<u32>,
    current: impl FnOnce() -> bool,
) -> Result<Descriptor> {
    let mut best: Option<&Descriptor> = None;
    for descriptor in snapshot {
        if descriptor.vendor != NVIDIA || descriptor.flags & (REMOTE | SOFTWARE) != 0 {
            continue;
        }
        ensure!(descriptor.flags == 0, "Invalid CUDA adapter flags.");
        let luid = descriptor.luid.unsigned();
        ensure!(
            luid != 0
                && snapshot
                    .iter()
                    .filter(|other| other.luid == descriptor.luid)
                    .count()
                    == 1,
            "Invalid CUDA adapter identity."
        );
        ensure!(
            descriptor.dedicated_bytes > 0,
            "Invalid CUDA dedicated video memory."
        );
        ensure!(
            physical_count(descriptor.luid)? == 1,
            "Unsupported CUDA adapter topology."
        );
        let rank = |card: &Descriptor| {
            (
                match card.check() {
                    Ok(()) => 2,
                    Err(Unfit::Memory | Unfit::Driver) => 1,
                    Err(_) => 0,
                },
                card.dedicated_bytes,
                Reverse(card.luid.unsigned()),
            )
        };
        if best.is_none_or(|best| rank(best) <= rank(descriptor)) {
            best = Some(descriptor);
        }
    }
    ensure!(current(), "The CUDA adapter inventory changed.");
    Ok(*best.ok_or(Unfit::Missing)?)
}

#[cfg(all(windows, feature = "cuda"))]
pub(super) use native::{cuda, find};

#[cfg(all(windows, feature = "cuda"))]
mod native {
    use super::*;
    use ::windows::{
        Wdk::Graphics::Direct3D::{
            D3DKMT_CLOSEADAPTER, D3DKMT_OPENADAPTERFROMLUID, D3DKMT_PHYSICAL_ADAPTER_COUNT,
            D3DKMT_QUERYADAPTERINFO, D3DKMTCloseAdapter, D3DKMTOpenAdapterFromLuid,
            D3DKMTQueryAdapterInfo, KMTQAITYPE_PHYSICALADAPTERCOUNT,
        },
        Win32::{
            Foundation::{LUID, NTSTATUS, STATUS_SUCCESS},
            Graphics::Dxgi::{
                CreateDXGIFactory1, DXGI_ADAPTER_DESC1, DXGI_ERROR_NOT_FOUND, IDXGIDevice,
                IDXGIFactory1,
            },
        },
        core::Interface,
    };

    impl From<DXGI_ADAPTER_DESC1> for Descriptor {
        fn from(desc: DXGI_ADAPTER_DESC1) -> Self {
            Self {
                luid: Luid(desc.AdapterLuid.HighPart, desc.AdapterLuid.LowPart),
                vendor: desc.VendorId,
                flags: desc.Flags,
                dedicated_bytes: desc.DedicatedVideoMemory as u64,
                capability: None,
                driver: 0,
            }
        }
    }

    fn factory() -> Result<IDXGIFactory1> {
        // SAFETY: the binding requests IDXGIFactory1 and owns the returned reference.
        unsafe { CreateDXGIFactory1() }
            .map_err(|_| anyhow::anyhow!("Cannot create a CUDA adapter inventory."))
    }

    fn descriptor(factory: &IDXGIFactory1, index: u32) -> Result<Option<Descriptor>> {
        // SAFETY: the factory is live and the binding owns the returned reference.
        let adapter = match unsafe { factory.EnumAdapters1(index) } {
            Ok(adapter) => adapter,
            Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => return Ok(None),
            Err(_) => anyhow::bail!("Cannot enumerate CUDA adapters."),
        };
        // SAFETY: the adapter is live and the binding provides the output buffer.
        let description = unsafe { adapter.GetDesc1() }
            .map_err(|_| anyhow::anyhow!("Cannot read a CUDA adapter descriptor."))?;
        // SAFETY: the adapter and the interface name are live. A card without a working driver fails.
        let driver = unsafe { adapter.CheckInterfaceSupport(&IDXGIDevice::IID) };
        Ok(Some(Descriptor {
            driver: driver.map_or(0, driver_version),
            ..description.into()
        }))
    }

    fn physical_count(
        luid: Luid,
        open: impl FnOnce(&mut D3DKMT_OPENADAPTERFROMLUID) -> NTSTATUS,
        query: impl FnOnce(&mut D3DKMT_QUERYADAPTERINFO) -> NTSTATUS,
        close: impl FnOnce(&D3DKMT_CLOSEADAPTER) -> NTSTATUS,
    ) -> Result<u32> {
        let mut adapter = D3DKMT_OPENADAPTERFROMLUID {
            AdapterLuid: LUID {
                HighPart: luid.0,
                LowPart: luid.1,
            },
            ..Default::default()
        };
        let unavailable = "Cannot establish CUDA adapter topology.";
        ensure!(open(&mut adapter) == STATUS_SUCCESS, unavailable);
        let mut count = D3DKMT_PHYSICAL_ADAPTER_COUNT::default();
        let queried = query(&mut D3DKMT_QUERYADAPTERINFO {
            hAdapter: adapter.hAdapter,
            Type: KMTQAITYPE_PHYSICALADAPTERCOUNT,
            pPrivateDriverData: std::ptr::from_mut(&mut count).cast(),
            PrivateDriverDataSize: size_of::<D3DKMT_PHYSICAL_ADAPTER_COUNT>() as u32,
        });
        let closed = close(&D3DKMT_CLOSEADAPTER {
            hAdapter: adapter.hAdapter,
        });
        ensure!(
            queried == STATUS_SUCCESS && closed == STATUS_SUCCESS,
            unavailable
        );
        Ok(count.Count)
    }

    /// The build of Windows, and whether the processor is x64. An Arm PC can also run this program.
    fn system() -> Result<(u32, bool)> {
        use windows_sys::{
            Wdk::System::SystemServices::RtlGetVersion,
            Win32::System::{
                SystemInformation::{IMAGE_FILE_MACHINE_AMD64, OSVERSIONINFOW},
                Threading::{GetCurrentProcess, IsWow64Process2},
            },
        };
        let mut version = OSVERSIONINFOW {
            dwOSVersionInfoSize: size_of::<OSVERSIONINFOW>() as u32,
            ..Default::default()
        };
        let (mut process, mut native) = (0, 0);
        // SAFETY: every output is live, and the version names its own size.
        let known = unsafe {
            RtlGetVersion(&mut version) == 0
                && IsWow64Process2(GetCurrentProcess(), &mut process, &mut native) != 0
        };
        ensure!(known, "Cannot read the Windows version.");
        Ok((version.dwBuildNumber, native == IMAGE_FILE_MACHINE_AMD64))
    }

    pub(crate) fn find() -> Result<Descriptor> {
        let (build, x64) = system()?;
        check_windows(build, x64)?;
        let factory = factory()?;
        let mut snapshot = enumerate(|index| descriptor(&factory, index))?;
        if snapshot.iter().any(|card| card.vendor == NVIDIA) {
            let capabilities = cuda::capabilities();
            for card in &mut snapshot {
                card.capability = capabilities
                    .get(&card.luid.unsigned())
                    .map(|d| d.capability);
            }
        }
        let card = select_card(
            &snapshot,
            |luid| {
                physical_count(
                    luid,
                    // SAFETY: open receives a live, initialized adapter request.
                    |adapter| unsafe { D3DKMTOpenAdapterFromLuid(adapter) },
                    // SAFETY: the opened handle and writable count buffer are live.
                    |query| unsafe { D3DKMTQueryAdapterInfo(query) },
                    // SAFETY: the handle was opened by D3DKMTOpenAdapterFromLuid.
                    |adapter| unsafe { D3DKMTCloseAdapter(adapter) },
                )
            },
            // SAFETY: the factory stays live throughout selection.
            || unsafe { factory.IsCurrent() }.as_bool(),
        )?;
        card.check()?;
        Ok(card)
    }

    /// Map one physical DXGI node to one CUDA device.
    pub(crate) mod cuda {
        use std::{
            collections::HashMap,
            ffi::{CStr, c_char, c_int, c_uint},
        };
        use windows_sys::Win32::System::LibraryLoader::{
            GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
        };

        const MAJOR: c_int = 75;
        const MINOR: c_int = 76;

        /// The compute capability of each card by its LUID. Empty without a usable driver.
        pub struct Card {
            pub capability: (i32, i32),
            pub uuid: [u8; 16],
        }

        pub fn capabilities() -> &'static HashMap<u64, Card> {
            static DEVICES: std::sync::OnceLock<HashMap<u64, Card>> = std::sync::OnceLock::new();
            DEVICES.get_or_init(|| read().unwrap_or_default())
        }

        fn read() -> Option<HashMap<u64, Card>> {
            let name: Vec<u16> = "nvcuda.dll\0".encode_utf16().collect();
            // The library stays loaded, because the driver may keep threads of its own.
            // SAFETY: the name ends with NUL, and only the system directory is searched.
            let library = unsafe {
                LoadLibraryExW(
                    name.as_ptr(),
                    std::ptr::null_mut(),
                    LOAD_LIBRARY_SEARCH_SYSTEM32,
                )
            };
            if library.is_null() {
                return None;
            }
            let find = |name: &CStr| {
                // SAFETY: the library is loaded and the name ends with NUL.
                unsafe { GetProcAddress(library, name.as_ptr().cast()) }
            };
            // SAFETY: these are the signatures in NVIDIA's cuda.h.
            let (init, count, get, luid, attribute, uuid) = unsafe {
                use std::mem::transmute;
                type Proc = unsafe extern "system" fn() -> isize;
                (
                    transmute::<Proc, unsafe extern "system" fn(c_uint) -> c_int>(find(c"cuInit")?),
                    transmute::<Proc, unsafe extern "system" fn(*mut c_int) -> c_int>(find(
                        c"cuDeviceGetCount",
                    )?),
                    transmute::<Proc, unsafe extern "system" fn(*mut c_int, c_int) -> c_int>(find(
                        c"cuDeviceGet",
                    )?),
                    transmute::<
                        Proc,
                        unsafe extern "system" fn(*mut c_char, *mut c_uint, c_int) -> c_int,
                    >(find(c"cuDeviceGetLuid")?),
                    transmute::<Proc, unsafe extern "system" fn(*mut c_int, c_int, c_int) -> c_int>(
                        find(c"cuDeviceGetAttribute")?,
                    ),
                    transmute::<Proc, unsafe extern "system" fn(*mut u8, c_int) -> c_int>(find(
                        c"cuDeviceGetUuid_v2",
                    )?),
                )
            };
            let mut devices = 0;
            // SAFETY: the output is live, and cuInit comes first.
            if unsafe { init(0) != 0 || count(&mut devices) != 0 } {
                return None;
            }
            let mut found = HashMap::new();
            for ordinal in 0..devices {
                let (mut device, mut nodes, mut major, mut minor) = (0, 0, 0, 0);
                let mut bytes = [0u8; 8];
                let mut id = [0u8; 16];
                // SAFETY: every output is live, and a LUID has eight bytes.
                let failed = unsafe {
                    get(&mut device, ordinal) != 0
                        || luid(bytes.as_mut_ptr().cast(), &mut nodes, device) != 0
                        || attribute(&mut major, MAJOR, device) != 0
                        || attribute(&mut minor, MINOR, device) != 0
                        || uuid(id.as_mut_ptr(), device) != 0
                };
                let luid = u64::from_le_bytes(bytes);
                if failed
                    || nodes != 1
                    || luid == 0
                    || id == [0; 16]
                    || found.values().any(|card: &Card| card.uuid == id)
                    || found
                        .insert(
                            luid,
                            Card {
                                capability: (major, minor),
                                uuid: id,
                            },
                        )
                        .is_some()
                {
                    return None;
                }
            }
            Some(found)
        }

        #[cfg(test)]
        #[test]
        fn asking_is_safe_with_and_without_a_driver() {
            // CI has no NVIDIA driver, so only a PC with a card checks the values.
            assert!(
                capabilities()
                    .values()
                    .all(|found| found.capability >= (1, 0))
            );
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use ::windows::Win32::{
            Foundation::STATUS_INVALID_PARAMETER,
            Graphics::Dxgi::{DXGI_ADAPTER_FLAG_REMOTE, DXGI_ADAPTER_FLAG_SOFTWARE},
        };
        use std::cell::Cell;

        #[test]
        fn reads_the_version_and_processor_of_this_pc() {
            let (build, x64) = system().unwrap();
            // Rust programs need Windows 10 or later. CI and the supported PCs are x64.
            assert!(build >= 10_240 && x64, "{build} {x64}");
        }

        #[test]
        fn enumerates_the_native_factory_without_an_nvidia_requirement() -> Result<()> {
            let factory = factory()?;
            enumerate(|index| descriptor(&factory, index))?;
            Ok(())
        }

        #[test]
        fn ignores_names_and_non_video_memory_in_native_descriptors() {
            assert_eq!(REMOTE, DXGI_ADAPTER_FLAG_REMOTE.0 as u32);
            assert_eq!(SOFTWARE, DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32);
            let mut first = DXGI_ADAPTER_DESC1 {
                VendorId: NVIDIA,
                DedicatedVideoMemory: usize::MAX,
                AdapterLuid: LUID {
                    HighPart: -1,
                    LowPart: 42,
                },
                ..Default::default()
            };
            for (dst, src) in first
                .Description
                .iter_mut()
                .zip("Intel Software".encode_utf16())
            {
                *dst = src;
            }
            let mut next = first;
            next.AdapterLuid.HighPart = i32::MIN;
            next.DedicatedVideoMemory -= 1;
            next.DedicatedSystemMemory = usize::MAX;
            next.SharedSystemMemory = usize::MAX;
            let inventory = [next.into(), first.into()];
            let card = select_card(&inventory, |_| Ok(1), || true).unwrap();
            assert_eq!(card.luid.unsigned(), 0xffff_ffff_0000_002a);
        }

        #[test]
        fn closes_every_opened_kmt_handle_even_when_querying_fails() {
            for (opened, queried, closed) in [
                (false, false, false),
                (true, false, true),
                (true, true, false),
                (true, true, true),
            ] {
                let query_calls = Cell::new(0);
                let close_calls = Cell::new(0);
                let status = |ok| {
                    if ok {
                        STATUS_SUCCESS
                    } else {
                        STATUS_INVALID_PARAMETER
                    }
                };
                let result = physical_count(
                    Luid(i32::MIN, 42),
                    |request| {
                        assert_eq!(request.AdapterLuid.HighPart, i32::MIN);
                        assert_eq!(request.AdapterLuid.LowPart, 42);
                        request.hAdapter = 47;
                        status(opened)
                    },
                    |request| {
                        query_calls.set(query_calls.get() + 1);
                        assert_eq!(request.hAdapter, 47);
                        assert_eq!(request.Type, KMTQAITYPE_PHYSICALADAPTERCOUNT);
                        assert_eq!(
                            request.PrivateDriverDataSize as usize,
                            size_of::<D3DKMT_PHYSICAL_ADAPTER_COUNT>()
                        );
                        // SAFETY: physical_count supplies its live count buffer.
                        let count = unsafe {
                            &mut *request
                                .pPrivateDriverData
                                .cast::<D3DKMT_PHYSICAL_ADAPTER_COUNT>()
                        };
                        assert_eq!(count.Count, 0);
                        count.Count = 1;
                        status(queried)
                    },
                    |request| {
                        close_calls.set(close_calls.get() + 1);
                        assert_eq!(request.hAdapter, 47);
                        status(closed)
                    },
                );
                assert_eq!(query_calls.get(), u32::from(opened));
                assert_eq!(close_calls.get(), u32::from(opened));
                if opened && queried && closed {
                    assert_eq!(result.unwrap(), 1);
                } else {
                    assert_eq!(
                        format!("{:#}", result.unwrap_err()),
                        "Cannot establish CUDA adapter topology."
                    );
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "adapter/tests.rs"]
mod tests;
