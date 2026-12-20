//! Select one physical NVIDIA GPU from a fresh DXGI inventory.

use anyhow::{Context, Result, ensure};
use std::cmp::Reverse;

const NVIDIA: u32 = 0x10de;
const REMOTE: u32 = 1;
const SOFTWARE: u32 = 2;

/// Windows lists no NVIDIA adapter. A card without a working driver looks the same.
#[derive(Debug)]
pub(super) struct NoCard;

impl std::fmt::Display for NoCard {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("No eligible NVIDIA hardware for T1.")
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Luid(pub(super) i32, pub(super) u32);

impl Luid {
    fn unsigned(self) -> u64 {
        (u64::from(self.0 as u32) << 32) | u64::from(self.1)
    }
}

#[derive(Clone, Copy)]
pub(super) struct Descriptor {
    pub(super) luid: Luid,
    pub(super) vendor: u32,
    pub(super) flags: u32,
    pub(super) dedicated_bytes: u64,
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

pub(super) fn select_luid(
    snapshot: &[Descriptor],
    mut physical_count: impl FnMut(Luid) -> Result<u32>,
    current: impl FnOnce() -> bool,
    check: &impl Fn() -> Result<()>,
) -> Result<u64> {
    let mut best = None;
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
        best = best.max(Some((descriptor.dedicated_bytes, Reverse(luid))));
    }
    check()?;
    ensure!(current(), "The T1 adapter inventory changed.");
    best.map(|(_, Reverse(luid))| luid).context(NoCard)
}

#[cfg(windows)]
pub(super) use native::select;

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
                CreateDXGIFactory1, DXGI_ADAPTER_DESC1, DXGI_ERROR_NOT_FOUND, IDXGIFactory1,
            },
        },
    };

    impl From<DXGI_ADAPTER_DESC1> for Descriptor {
        fn from(desc: DXGI_ADAPTER_DESC1) -> Self {
            Self {
                luid: Luid(desc.AdapterLuid.HighPart, desc.AdapterLuid.LowPart),
                vendor: desc.VendorId,
                flags: desc.Flags,
                dedicated_bytes: desc.DedicatedVideoMemory as u64,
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
        unsafe { adapter.GetDesc1() }
            .map(|desc| Some(desc.into()))
            .map_err(|_| anyhow::anyhow!("Cannot read a T1 adapter descriptor."))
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

    pub(in crate::windows) fn select(check: &impl Fn() -> Result<()>) -> Result<Adapter> {
        check()?;
        // Lets CI start a stand-in runner on a machine without an NVIDIA card.
        #[cfg(debug_assertions)]
        if std::env::var_os("BOUBOU_TEST_CARD").is_some() {
            return Adapter::new(1, 0);
        }
        let factory = factory()?;
        let snapshot = enumerate(|index| descriptor(&factory, index), check)?;
        let luid = select_luid(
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
        )?;
        Adapter::new(luid, 0)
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
            assert_eq!(
                select_luid(&inventory, |_| Ok(1), || true, &|| Ok(())).unwrap(),
                0xffff_ffff_0000_002a
            );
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
            luid: Luid(high, low),
            vendor: NVIDIA,
            flags: 0,
            dedicated_bytes,
        }
    }

    fn rank(snapshot: &[Descriptor]) -> Result<u64> {
        select_luid(snapshot, |_| Ok(1), || true, &|| Ok(()))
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
            let error = select_luid(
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
        let error = select_luid(&inventory, count, current, &|| Ok(())).unwrap_err();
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
