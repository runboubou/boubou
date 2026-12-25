//! Check Windows and select one physical NVIDIA GPU from a fresh DXGI inventory.

use anyhow::{Result, ensure};
use std::cmp::Reverse;

const NVIDIA: u32 = 0x10de;
const REMOTE: u32 = 1;
const SOFTWARE: u32 = 2;

/// The CUDA compute capability of RTX 20 cards. The model server has no code for older ones.
const OLDEST: (i32, i32) = (7, 5);
/// Cards sold with 8 GB report 7,949 MiB or more, and cards with 6 GB about 6,009 MiB (#554).
const LEAST_MEMORY: u64 = 7_680 << 20;
/// 616.92, the oldest Windows driver that T1 has run on (#554).
const OLDEST_DRIVER: u32 = 61_692;

/// The first build of Windows 11, which T1 needs on x64 (#181 §3.8).
const OLDEST_WINDOWS: u32 = 22_000;

/// Why T1 cannot run on this computer.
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

impl std::fmt::Display for Unfit {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Windows => "T1 needs Windows 11 on an x64 PC.",
            Self::Missing => "No eligible NVIDIA hardware for T1.",
            Self::TooOld => "T1 needs an RTX 20 or newer NVIDIA card.",
            Self::Memory => "T1 needs an NVIDIA card with 8 GB of video memory.",
            Self::Driver => "T1 needs NVIDIA driver 616.92 or later.",
        })
    }
}

impl std::error::Error for Unfit {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Luid(pub(super) i32, pub(super) u32);

impl Luid {
    fn unsigned(self) -> u64 {
        (u64::from(self.0 as u32) << 32) | u64::from(self.1)
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Descriptor {
    /// As Windows calls it, with zeros after it.
    pub(super) name: [u16; 128],
    pub(super) luid: Luid,
    pub(super) vendor: u32,
    pub(super) flags: u32,
    pub(super) dedicated_bytes: u64,
    /// Unknown if CUDA does not list the card. It is then used only when no other card will do.
    pub(super) capability: Option<(i32, i32)>,
    /// 616.92 is 61692, and 0 means that no working driver answered.
    pub(super) driver: u32,
}

impl Descriptor {
    fn too_old(&self) -> bool {
        self.capability.is_some_and(|found| found < OLDEST)
    }

    /// `floors` also requires enough video memory and a new enough driver, as the desktop app does.
    /// A developer may try less.
    pub(super) fn check(&self, floors: bool) -> Result<()> {
        ensure!(!self.too_old(), Unfit::TooOld);
        if floors {
            ensure!(self.dedicated_bytes >= LEAST_MEMORY, Unfit::Memory);
            ensure!(self.driver >= OLDEST_DRIVER, Unfit::Driver);
        }
        Ok(())
    }
}

/// Its name and the memory that it is sold with, which is a little more than Windows reports.
impl std::fmt::Display for Descriptor {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let length = self.name.iter().take_while(|&&unit| unit != 0).count();
        let name = String::from_utf16_lossy(&self.name[..length]);
        let gigabytes = self.dedicated_bytes.div_ceil(1 << 30);
        write!(formatter, "{name} · {gigabytes} GB")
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

fn enumerate(
    mut next: impl FnMut(u32) -> Result<Option<Descriptor>>,
    check: &impl Fn() -> Result<()>,
) -> Result<Vec<Descriptor>> {
    let mut snapshot = Vec::new();
    for index in 0..=u32::MAX {
        check()?;
        let Some(descriptor) = next(index)? else {
            return Ok(snapshot);
        };
        snapshot.push(descriptor);
    }
    anyhow::bail!("Cannot enumerate T1 adapters.")
}

/// The best card, even one that `check` refuses if there is no other.
pub(super) fn select_card(
    snapshot: &[Descriptor],
    mut physical_count: impl FnMut(Luid) -> Result<u32>,
    current: impl FnOnce() -> bool,
    check: &impl Fn() -> Result<()>,
) -> Result<Descriptor> {
    let mut best: Option<&Descriptor> = None;
    for descriptor in snapshot {
        check()?;
        if descriptor.vendor != NVIDIA || descriptor.flags & (REMOTE | SOFTWARE) != 0 {
            continue;
        }
        ensure!(descriptor.flags == 0, "Invalid T1 adapter flags.");
        let luid = descriptor.luid.unsigned();
        ensure!(
            luid != 0
                && snapshot
                    .iter()
                    .filter(|other| other.luid == descriptor.luid)
                    .count()
                    == 1,
            "Invalid T1 adapter identity."
        );
        ensure!(
            descriptor.dedicated_bytes > 0,
            "Invalid T1 dedicated video memory."
        );
        ensure!(
            physical_count(descriptor.luid)? == 1,
            "Unsupported T1 adapter topology."
        );
        // The new driver may not list an old card, so one that CUDA knows goes first.
        let rank = |card: &Descriptor| {
            (
                !card.too_old(),
                card.capability.is_some(),
                card.dedicated_bytes,
                Reverse(card.luid.unsigned()),
            )
        };
        if best.is_none_or(|best| rank(best) <= rank(descriptor)) {
            best = Some(descriptor);
        }
    }
    check()?;
    ensure!(current(), "The T1 adapter inventory changed.");
    Ok(*best.ok_or(Unfit::Missing)?)
}

#[cfg(windows)]
pub(super) use native::{find, select};

#[cfg(windows)]
mod native {
    use super::*;
    use crate::windows::runner::Adapter;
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
                name: desc.Description,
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
            .map_err(|_| anyhow::anyhow!("Cannot create a T1 adapter inventory."))
    }

    fn descriptor(factory: &IDXGIFactory1, index: u32) -> Result<Option<Descriptor>> {
        // SAFETY: the factory is live and the binding owns the returned reference.
        let adapter = match unsafe { factory.EnumAdapters1(index) } {
            Ok(adapter) => adapter,
            Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => return Ok(None),
            Err(_) => anyhow::bail!("Cannot enumerate T1 adapters."),
        };
        // SAFETY: the adapter is live and the binding provides the output buffer.
        let description = unsafe { adapter.GetDesc1() }
            .map_err(|_| anyhow::anyhow!("Cannot read a T1 adapter descriptor."))?;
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
        let unavailable = "Cannot establish T1 adapter topology.";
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

    /// `floors` requires a supported Windows, enough video memory and a new enough driver.
    pub(in crate::windows) fn select(
        floors: bool,
        check: &impl Fn() -> Result<()>,
    ) -> Result<Adapter> {
        let card = find(floors, check)?;
        card.check(floors)?;
        Adapter::new(card.luid.unsigned(), 0)
    }

    /// The card to use, before `Descriptor::check`. `floors` requires a supported Windows.
    pub(in crate::windows) fn find(
        floors: bool,
        check: &impl Fn() -> Result<()>,
    ) -> Result<Descriptor> {
        check()?;
        if floors {
            let (build, x64) = system()?;
            check_windows(build, x64)?;
        }
        // Lets CI start a stand-in runner on a machine without an NVIDIA card.
        // The named file holds the driver version of its card, which a test can correct.
        #[cfg(debug_assertions)]
        if let Some(driver) = std::env::var_os("BOUBOU_TEST_CARD") {
            let mut name = [0; 128];
            for (to, from) in name.iter_mut().zip("Test card".encode_utf16()) {
                *to = from;
            }
            return Ok(Descriptor {
                name,
                luid: Luid(0, 1),
                vendor: NVIDIA,
                flags: 0,
                dedicated_bytes: LEAST_MEMORY,
                capability: Some(OLDEST),
                driver: std::fs::read_to_string(driver)?.trim().parse()?,
            });
        }
        let factory = factory()?;
        let mut snapshot = enumerate(|index| descriptor(&factory, index), check)?;
        if snapshot.iter().any(|card| card.vendor == NVIDIA) {
            let capabilities = cuda::capabilities();
            for card in &mut snapshot {
                card.capability = capabilities.get(&card.luid.unsigned()).copied();
            }
        }
        check()?;
        select_card(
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
            check,
        )
    }

    /// Asks the installed NVIDIA driver, as cuda_device.py does in the runner.
    mod cuda {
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
        pub(super) fn capabilities() -> HashMap<u64, (i32, i32)> {
            read().unwrap_or_default()
        }

        fn read() -> Option<HashMap<u64, (i32, i32)>> {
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
            let (init, count, get, luid, attribute) = unsafe {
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
                // SAFETY: every output is live, and a LUID has eight bytes.
                let failed = unsafe {
                    get(&mut device, ordinal) != 0
                        || luid(bytes.as_mut_ptr().cast(), &mut nodes, device) != 0
                        || attribute(&mut major, MAJOR, device) != 0
                        || attribute(&mut minor, MINOR, device) != 0
                };
                if !failed {
                    // Windows stores LowPart first.
                    found.insert(u64::from_le_bytes(bytes), (major, minor));
                }
            }
            Some(found)
        }

        #[cfg(test)]
        #[test]
        fn asking_is_safe_with_and_without_a_driver() {
            // CI has no NVIDIA driver, so only a PC with a card checks the values.
            assert!(capabilities().values().all(|found| *found >= (1, 0)));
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
            enumerate(|index| descriptor(&factory, index), &|| Ok(()))?;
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
            let card = select_card(&inventory, |_| Ok(1), || true, &|| Ok(())).unwrap();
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
                        "Cannot establish T1 adapter topology."
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn nvidia(high: i32, low: u32, dedicated_bytes: u64) -> Descriptor {
        Descriptor {
            name: [0; 128],
            luid: Luid(high, low),
            vendor: NVIDIA,
            flags: 0,
            dedicated_bytes,
            capability: Some((12, 0)),
            driver: OLDEST_DRIVER,
        }
    }

    fn rank(snapshot: &[Descriptor]) -> Result<u64> {
        select_card(snapshot, |_| Ok(1), || true, &|| Ok(())).map(|card| card.luid.unsigned())
    }

    #[test]
    fn a_card_shows_its_name_and_the_memory_it_is_sold_with() {
        for (name, mib, shown) in [
            (
                "NVIDIA GeForce RTX 4070",
                11_994,
                "NVIDIA GeForce RTX 4070 · 12 GB",
            ),
            (
                "NVIDIA GeForce RTX 4060",
                7_949,
                "NVIDIA GeForce RTX 4060 · 8 GB",
            ),
            (
                "NVIDIA GeForce GTX 1660",
                6_009,
                "NVIDIA GeForce GTX 1660 · 6 GB",
            ),
        ] {
            let mut card = nvidia(0, 1, mib << 20);
            for (to, from) in card.name.iter_mut().zip(name.encode_utf16()) {
                *to = from;
            }
            assert_eq!(card.to_string(), shown);
        }
    }

    #[test]
    fn a_card_that_t1_cannot_run_on_never_wins() {
        let card = |low, gib: u64, capability| Descriptor {
            capability,
            ..nvidia(0, low, gib << 30)
        };
        let (gtx_1080_ti, rtx_2070) = (card(1, 11, Some((6, 1))), card(2, 8, Some((7, 5))));
        assert_eq!(rank(&[gtx_1080_ti, rtx_2070]).unwrap(), 2);
        assert_eq!(rank(&[rtx_2070, gtx_1080_ti]).unwrap(), 2);
        // The driver that an RTX card needs may not list the older one at all.
        let unlisted = card(3, 11, None);
        assert_eq!(rank(&[unlisted, rtx_2070]).unwrap(), 2);
        assert_eq!(rank(&[rtx_2070, unlisted]).unwrap(), 2);
        assert_eq!(rank(&[gtx_1080_ti, unlisted]).unwrap(), 3);
        // Without another one, it is found and then refused, so its name can show.
        assert_eq!(rank(&[gtx_1080_ti]).unwrap(), 1);
        for (old, floors) in [(gtx_1080_ti, false), (card(1, 32, Some((7, 0))), true)] {
            let why = old.check(floors).unwrap_err().downcast::<Unfit>().unwrap();
            assert_eq!(why, Unfit::TooOld);
        }
    }

    #[test]
    fn the_desktop_requires_windows_11_on_x64() {
        for (build, x64, supported) in [
            (19_045, true, false),
            (21_999, true, false),
            (22_000, true, true),
            (26_200, true, true),
            (26_200, false, false),
        ] {
            let why = check_windows(build, x64).map_err(|error| error.downcast::<Unfit>().unwrap());
            let expected = if supported {
                Ok(())
            } else {
                Err(Unfit::Windows)
            };
            assert_eq!(why, expected, "{build} {x64}");
        }
    }

    #[test]
    fn the_desktop_requires_memory_before_a_driver() {
        let check = |mib: u64, driver| {
            let card = Descriptor {
                driver,
                ..nvidia(0, 1, mib << 20)
            };
            card.check(true)
                .map_err(|error| error.downcast::<Unfit>().unwrap())
        };
        assert_eq!(check(7_680, 61_692), Ok(()));
        assert_eq!(check(7_949, 61_714), Ok(()));
        assert_eq!(check(7_679, 0), Err(Unfit::Memory));
        assert_eq!(check(6_009, 61_714), Err(Unfit::Memory));
        for driver in [0, 59_584, 61_691] {
            assert_eq!(check(8_188, driver), Err(Unfit::Driver));
        }
    }

    #[test]
    fn a_larger_old_card_does_not_stand_in_for_an_eligible_one() {
        let (old, eligible) = (1, 2);
        let check = |capability, bytes, driver| {
            let cards = [
                Descriptor {
                    capability: Some((7, 4)),
                    driver: 61_714,
                    ..nvidia(0, old, 11 << 30)
                },
                Descriptor {
                    capability: Some(capability),
                    driver,
                    ..nvidia(0, eligible, bytes)
                },
            ];
            let found = |cards: &[Descriptor]| {
                select_card(cards, |_| Ok(1), || true, &|| Ok(()))
                    .and_then(|card| card.check(true).map(|()| card.luid.1))
                    .map_err(|error| error.downcast::<Unfit>().unwrap())
            };
            let result = found(&cards);
            assert_eq!(found(&[cards[1], cards[0]]), result);
            result
        };
        let least = 8_053_063_680;
        assert_eq!(check((7, 5), least, 61_691), Err(Unfit::Driver));
        // The next try asks Windows again and finds the new driver.
        assert_eq!(check((7, 5), least, 61_692), Ok(eligible));
        assert_eq!(check((7, 5), least - 1, 61_692), Err(Unfit::Memory));
        assert_eq!(check((7, 4), least, 61_692), Err(Unfit::TooOld));
    }

    #[test]
    fn reads_nvidias_version_from_the_one_windows_shows() {
        for (parts, version) in [
            ([32, 0, 16, 1692], 61_692),
            ([32, 0, 16, 1714], 61_714),
            ([32, 0, 15, 9584], 59_584),
            ([31, 0, 15, 3623], 53_623),
        ] {
            let windows = parts.iter().fold(0, |all, part| (all << 16) | part);
            assert_eq!(driver_version(windows), version, "{parts:?}");
        }
    }

    #[test]
    fn ranks_exact_dedicated_bytes_without_pooling_or_using_display_order() {
        let almost_eight_gib = (8 << 30) - (17 << 20) - 1;
        let winner = nvidia(i32::MIN, 42, almost_eight_gib);
        let smaller = nvidia(1, 42, almost_eight_gib - 1);
        let mut inventory = [
            Descriptor {
                vendor: 0x8086,
                ..nvidia(0, 1, 0)
            },
            smaller,
            Descriptor {
                vendor: 0x1002,
                ..nvidia(0, 2, u64::MAX)
            },
            nvidia(0, 3, 5 << 30),
            Descriptor {
                flags: SOFTWARE,
                ..nvidia(0, 4, u64::MAX)
            },
            Descriptor {
                flags: REMOTE,
                ..nvidia(0, 5, u64::MAX)
            },
            winner,
        ];
        for _ in 0..inventory.len() {
            assert_eq!(rank(&inventory).unwrap(), (1 << 63) + 42);
            inventory.rotate_left(1);
        }
        let tied = Descriptor {
            dedicated_bytes: almost_eight_gib,
            ..smaller
        };
        assert_eq!(rank(&[winner, tied]).unwrap(), (1 << 32) + 42);
        assert_eq!(rank(&[tied, winner]).unwrap(), (1 << 32) + 42);
    }

    #[test]
    fn preserves_every_unsigned_luid_bit() {
        for (high, low, expected) in [
            (i32::MIN, 0, 1 << 63),
            (-1, u32::MAX, u64::MAX),
            (0, u32::MAX, u64::from(u32::MAX)),
            (0x1234_0056, 0x7800_90ab, 0x1234_0056_7800_90ab),
        ] {
            assert_eq!(rank(&[nvidia(high, low, 1)]).unwrap(), expected);
        }
    }

    #[test]
    fn rejects_missing_or_malformed_candidates_including_conflicting_duplicates() {
        let valid = nvidia(i32::MIN, 42, 100);
        for (inventory, expected) in [
            (vec![], "No eligible NVIDIA hardware for T1."),
            (
                vec![Descriptor {
                    flags: SOFTWARE,
                    ..valid
                }],
                "No eligible NVIDIA hardware for T1.",
            ),
            (vec![valid, nvidia(0, 0, 1)], "Invalid T1 adapter identity."),
            (vec![valid, valid], "Invalid T1 adapter identity."),
            (
                vec![
                    valid,
                    Descriptor {
                        dedicated_bytes: 10,
                        ..valid
                    },
                ],
                "Invalid T1 adapter identity.",
            ),
            (
                vec![
                    valid,
                    Descriptor {
                        vendor: 0x8086,
                        ..valid
                    },
                ],
                "Invalid T1 adapter identity.",
            ),
            (
                vec![valid, nvidia(0, 1, 0)],
                "Invalid T1 dedicated video memory.",
            ),
            (
                vec![
                    valid,
                    Descriptor {
                        flags: 4,
                        ..nvidia(0, 1, 1)
                    },
                ],
                "Invalid T1 adapter flags.",
            ),
        ] {
            assert_eq!(format!("{:#}", rank(&inventory).unwrap_err()), expected);
        }
    }

    #[test]
    fn requires_topology_for_even_the_smallest_candidate_and_checks_final_freshness() {
        let inventory = [nvidia(0, 1, 99), nvidia(0, 2, 1)];
        for count in [0, 2, 32] {
            let error = select_card(
                &inventory,
                |luid| Ok(if luid.1 == 2 { count } else { 1 }),
                || true,
                &|| Ok(()),
            )
            .unwrap_err();
            assert_eq!(format!("{error:#}"), "Unsupported T1 adapter topology.");
        }
        let validated = Cell::new(0);
        let current = || {
            assert_eq!(validated.get(), 2);
            false
        };
        let count = |_| {
            validated.set(validated.get() + 1);
            Ok(1)
        };
        let error = select_card(&inventory, count, current, &|| Ok(())).unwrap_err();
        assert_eq!(format!("{error:#}"), "The T1 adapter inventory changed.");
    }

    #[test]
    fn requires_complete_enumeration_and_checks_cancellation_between_adapters() {
        assert!(enumerate(|_| Ok(None), &|| Ok(())).unwrap().is_empty());
        for expected in [
            "Cannot enumerate T1 adapters.",
            "Cannot read a T1 adapter descriptor.",
        ] {
            let result = enumerate(
                |index| {
                    if index == 0 {
                        Ok(Some(nvidia(0, 1, 10)))
                    } else {
                        anyhow::bail!(expected)
                    }
                },
                &|| Ok(()),
            );
            assert_eq!(format!("{:#}", result.err().unwrap()), expected);
        }
        let calls = Cell::new(0);
        let result = enumerate(
            |index| {
                assert_eq!(index, 0);
                calls.set(calls.get() + 1);
                Ok(Some(nvidia(0, 1, 10)))
            },
            &|| {
                ensure!(calls.get() == 0, "T1 startup cancelled.");
                Ok(())
            },
        );
        assert_eq!(
            format!("{:#}", result.err().unwrap()),
            "T1 startup cancelled."
        );
    }
}
