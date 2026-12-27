use super::*;
use std::cell::Cell;

fn nvidia(high: i32, low: u32, dedicated_bytes: u64) -> Descriptor {
    Descriptor {
        luid: Luid(high, low),
        vendor: NVIDIA,
        flags: 0,
        dedicated_bytes,
        capability: Some((12, 0)),
        driver: OLDEST_DRIVER,
    }
}

fn rank(snapshot: &[Descriptor]) -> Result<u64> {
    select_card(snapshot, |_| Ok(1), || true).map(|card| card.luid.unsigned())
}

#[test]
fn a_card_that_cuda_cannot_run_on_never_wins() {
    let card = |low, gib: u64, capability| Descriptor {
        capability,
        ..nvidia(0, low, gib << 30)
    };
    let (gtx_1080_ti, rtx_2070) = (card(1, 11, Some((6, 1))), card(2, 8, Some((7, 5))));
    assert_eq!(rank(&[gtx_1080_ti, rtx_2070]).unwrap(), 2);
    assert_eq!(rank(&[rtx_2070, gtx_1080_ti]).unwrap(), 2);
    let outdated = Descriptor {
        driver: OLDEST_DRIVER - 1,
        ..card(3, 16, Some((8, 6)))
    };
    assert_eq!(rank(&[outdated, rtx_2070]).unwrap(), 2);
    // The driver that an RTX card needs may not list the older one at all.
    let unlisted = card(3, 11, None);
    assert_eq!(rank(&[unlisted, rtx_2070]).unwrap(), 2);
    assert_eq!(rank(&[rtx_2070, unlisted]).unwrap(), 2);
    assert_eq!(unlisted.check(), Err(Unfit::Missing));
    assert_eq!(gtx_1080_ti.check(), Err(Unfit::TooOld));
}

#[test]
fn cuda_requires_windows_11_on_x64() {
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
fn cuda_requires_memory_before_a_driver() {
    let check = |mib: u64, driver| {
        let card = Descriptor {
            driver,
            ..nvidia(0, 1, mib << 20)
        };
        card.check()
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
        let found = |cards: &[Descriptor]| select_card(cards, |_| Ok(1), || true).unwrap().check();
        let result = found(&cards);
        assert_eq!(found(&[cards[1], cards[0]]), result);
        result
    };
    let least = 8_053_063_680;
    assert_eq!(check((7, 5), least, 61_691), Err(Unfit::Driver));
    // The next try asks Windows again and finds the new driver.
    assert_eq!(check((7, 5), least, 61_692), Ok(()));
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
        (vec![], "No eligible NVIDIA hardware for CUDA."),
        (
            vec![Descriptor {
                flags: SOFTWARE,
                ..valid
            }],
            "No eligible NVIDIA hardware for CUDA.",
        ),
        (
            vec![valid, nvidia(0, 0, 1)],
            "Invalid CUDA adapter identity.",
        ),
        (vec![valid, valid], "Invalid CUDA adapter identity."),
        (
            vec![
                valid,
                Descriptor {
                    dedicated_bytes: 10,
                    ..valid
                },
            ],
            "Invalid CUDA adapter identity.",
        ),
        (
            vec![
                valid,
                Descriptor {
                    vendor: 0x8086,
                    ..valid
                },
            ],
            "Invalid CUDA adapter identity.",
        ),
        (
            vec![valid, nvidia(0, 1, 0)],
            "Invalid CUDA dedicated video memory.",
        ),
        (
            vec![
                valid,
                Descriptor {
                    flags: 4,
                    ..nvidia(0, 1, 1)
                },
            ],
            "Invalid CUDA adapter flags.",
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
        )
        .unwrap_err();
        assert_eq!(format!("{error:#}"), "Unsupported CUDA adapter topology.");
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
    let error = select_card(&inventory, count, current).unwrap_err();
    assert_eq!(format!("{error:#}"), "The CUDA adapter inventory changed.");
}

#[test]
fn requires_complete_enumeration() {
    assert!(enumerate(|_| Ok(None)).unwrap().is_empty());
    for expected in [
        "Cannot enumerate CUDA adapters.",
        "Cannot read a CUDA adapter descriptor.",
    ] {
        let result = enumerate(|index| {
            if index == 0 {
                Ok(Some(nvidia(0, 1, 10)))
            } else {
                anyhow::bail!(expected)
            }
        });
        assert_eq!(format!("{:#}", result.err().unwrap()), expected);
    }
}
