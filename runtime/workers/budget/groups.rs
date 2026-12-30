//! A service's memory.max covers its descendants, not every user of the ledger.
use super::{Candidate, Peak, Reserved, Target};
use crate::{Unavailable, platform, workers::unix};
use anyhow::Result;
use std::path::Path;

pub(super) struct Charge {
    pub record: u64,
    pub bytes: u64,
    pub reader: Option<platform::Process>,
    pub target: bool,
}

// Keep only limits that need help from idle readers.
pub(super) fn tight(
    target: &Target,
    charges: &[Charge],
    peak: Peak,
    all: &Reserved,
    demand: u64,
    limits: &dyn Fn() -> Option<Vec<platform::Limit>>,
) -> Result<Vec<Group>> {
    let measure = || {
        limits().ok_or(Unavailable::Measurement(
            "Cannot measure the Linux memory limit.",
        ))
    };
    // When even the sum of full charges fits there is no need to look
    // up groups, grant residency credit or exclude any peers.
    let fits = |limit: &platform::Limit| {
        all.used.saturating_add(demand) <= limit.available.min(limit.total)
    };
    if measure()?.iter().all(fits) {
        return Ok(Vec::new());
    }
    // Only a complete view can exclude a peer. Own readers can still
    // establish their membership within a container's visible hierarchy.
    let complete = platform::complete_view();
    let locate = |c: &Charge| c.reader.and_then(|p| p.verified_group());
    let before: Vec<_> = charges.iter().map(locate).collect();
    let limits = measure()?;
    let places: Vec<_> = before
        .into_iter()
        .zip(charges)
        .map(|(current, c)| {
            let current = current.filter(|path| locate(c).as_ref() == Some(path));
            let launch = c.reader.and_then(|p| unix::launched(p.pid));
            (current, launch)
        })
        .collect();
    let replacing = target.readers.is_empty() && target.resize.is_some();
    let mut tight = Vec::new();
    for limit in limits {
        peak.check_host_memory(Some(limit.total), None)?;
        if fits(&limit) {
            continue;
        }
        let mut group = Group::new((limit.total, limit.available), demand);
        for (charge, (current, launch)) in charges.iter().zip(&places) {
            let resident = charge
                .reader
                .filter(|_| current.is_some())
                .map_or(0, |p| p.resident);
            let place = Place::in_group(
                &limit.group,
                current.as_deref(),
                launch.as_deref(),
                complete,
            );
            group.add(charge, resident, place, replacing);
        }
        if group.check(&[]).is_err() {
            tight.push(group);
        }
    }
    Ok(tight)
}

#[derive(PartialEq)]
enum Place {
    Outside,
    Own,
    Uncertain,
}

impl Place {
    fn in_group(
        group: &Path,
        current: Option<&Path>,
        launch: Option<&Path>,
        complete: bool,
    ) -> Self {
        match current {
            Some(path) if !path.starts_with(group) => {
                if complete {
                    Self::Outside
                } else {
                    Self::Uncertain
                }
            }
            Some(_) if launch.is_some_and(|p| p.starts_with(group)) => Self::Own,
            _ => Self::Uncertain,
        }
    }
}

pub(super) struct Group {
    memory: (u64, u64),
    all: Reserved,
    local: Reserved,
    members: Vec<Member>,
}

struct Member {
    record: u64,
    bytes: u64,
    // Removing a charge also removes its remaining growth. It does not
    // necessarily free any of its resident pages in this particular group.
    elsewhere: u64,
}

impl Group {
    fn new(memory: (u64, u64), demand: u64) -> Self {
        let mut all = Reserved::default();
        all.add(demand, 0);
        Self {
            memory,
            all,
            local: all,
            members: Vec::new(),
        }
    }

    fn add(&mut self, charge: &Charge, resident: u64, place: Place, replacing: bool) {
        let credit = if place == Place::Own { resident } else { 0 };
        let bytes = charge.bytes;
        let leaving = charge.target && replacing;
        self.all.add(bytes, if leaving { credit } else { resident });
        // A replacement always belongs here, even if the old reader did not.
        if !charge.target {
            if place == Place::Outside {
                return;
            }
            self.members.push(Member {
                record: charge.record,
                bytes,
                elsewhere: (resident - credit).min(bytes),
            });
        }
        self.local.add(bytes, credit);
    }

    pub(super) fn includes(&self, id: u64) -> bool {
        self.members.iter().any(|m| m.record == id)
    }

    pub(super) fn check(&self, idle: &[Candidate]) -> Result<()> {
        let mut all = self.all;
        let mut reclaim = 0u64;
        for member in &self.members {
            if idle.iter().any(|c| c.record == member.record) {
                reclaim = reclaim.saturating_add(member.bytes);
                all.growth = all.growth.saturating_add(member.elsewhere);
            }
        }
        // Keep the aggregate test on a shared parent. A decision that
        // needs an exclusion must stand on the local evidence alone.
        all.check(0, reclaim, 0, self.memory)
            .or_else(|_| self.local.check(0, reclaim, 0, self.memory))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn charge(record: u64, bytes: u64, target: bool) -> Charge {
        Charge {
            record,
            bytes,
            reader: None,
            target,
        }
    }

    #[test]
    fn growth_must_fit_both_the_leaf_and_the_common_parent() {
        let own = charge(1, 4, true);
        let peer = charge(2, 3, false);
        let a = Path::new("p/a");
        let b = Path::new("p/ab");
        for (scope, max) in [(a, 4), (Path::new("p"), 7)] {
            let mut group = Group::new((max, 1), 0);
            group.add(
                &own,
                3,
                Place::in_group(scope, Some(a), Some(a), true),
                false,
            );
            group.add(&peer, 3, Place::in_group(scope, Some(b), None, true), false);
            assert!(group.check(&[]).is_ok());
            group.memory.1 -= 1;
            assert!(group.check(&[]).is_err());
            group.memory = (max - 1, max);
            assert!(group.check(&[]).is_err());
        }
    }

    #[test]
    fn an_exclusion_requires_local_credit_and_proven_membership() {
        let a = Path::new("a");
        let b = Path::new("b");
        for (launch, other, fits) in [
            (Some(a), Some(b), true),
            (None, Some(b), false),
            (Some(b), Some(b), false),
            (Some(a), None, false),
        ] {
            let mut group = Group::new((4, 1), 1);
            group.add(
                &charge(1, 3, false),
                3,
                Place::in_group(a, Some(a), launch, true),
                false,
            );
            group.add(
                &charge(2, 3, false),
                3,
                Place::in_group(a, other, None, true),
                false,
            );
            assert_eq!(group.check(&[]).is_ok(), fits);
        }
    }

    #[test]
    fn an_outside_reader_cannot_pay_for_a_replacement() {
        let mut group = Group::new((4, 4), 0);
        group.add(&charge(1, 3, true), 3, Place::Outside, true);
        group.add(&charge(2, 2, false), 0, Place::Own, false);
        group.add(&charge(3, 2, false), 0, Place::Outside, false);
        let idle = |record| Candidate {
            record,
            since: Instant::now(),
        };
        assert!(group.check(&[idle(1), idle(3)]).is_err());
        assert!(group.check(&[idle(2)]).is_ok());
        assert_eq!([1, 2, 3].map(|id| group.includes(id)), [false, true, false]);
    }

    #[test]
    fn a_container_can_reclaim_its_own_reader_but_cannot_exclude_a_peer() {
        let a = Path::new("a");
        let own = Place::in_group(a, Some(a), Some(a), false);
        let peer = Place::in_group(a, Some(Path::new("b")), None, false);
        let mut group = Group::new((6, 2), 3);
        group.add(&charge(1, 4, false), 3, own, false);
        let idle = [Candidate {
            record: 1,
            since: Instant::now(),
        }];
        assert!(group.check(&idle).is_ok());
        group.add(&charge(2, 4, false), 0, peer, false);
        assert!(group.check(&idle).is_err());
    }

    #[test]
    fn only_a_local_launch_can_free_resident_pages_for_another_worker() {
        let a = Path::new("a");
        let b = Path::new("b");
        for (launch, current, fits) in [
            (Some(a), Some(a), true),
            (Some(b), Some(a), false),
            (Some(a), Some(b), false),
            (Some(b), Some(b), false),
            (None, None, false),
        ] {
            let mut voice = Group::new((4, 1), 0);
            voice.add(
                &charge(1, 3, true),
                3,
                Place::in_group(a, current, launch, true),
                true,
            );
            assert_eq!(voice.check(&[]).is_ok(), fits);
            let mut idle = Group::new((4, 1), 3);
            idle.add(
                &charge(1, 3, false),
                3,
                Place::in_group(a, current, launch, true),
                false,
            );
            let candidate = Candidate {
                record: 1,
                since: Instant::now(),
            };
            assert_eq!(idle.check(&[candidate]).is_ok(), fits);
        }
    }
}
