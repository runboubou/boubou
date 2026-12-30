use super::*;
use crate::{
    models::catalog::POCKET,
    test_support::{passed_alone, responding_to_speech},
};
use std::{path::PathBuf, thread};

const SPEECH: Model = Model::Speech(POCKET);

#[cfg(target_os = "linux")]
#[test]
fn a_new_login_uses_the_same_worker_reservations() -> Result<()> {
    let Some(home) = crate::test_support::isolated_host()? else {
        return Ok(());
    };
    let dir = home.join(".local/state/boubou");
    let original = home.join("initial data/boubou");
    fs::create_dir_all(&dir)?;
    fs::write(dir.join("location"), original.to_str().unwrap())?;
    assert_eq!(folder()?, original.join("workers"));
    Ok(())
}

// A synthetic host has no connection to the test process's cgroup.
fn flat(host: &dyn Fn(u64) -> Option<(u64, u64)>) -> Readings<'_> {
    Readings {
        host,
        #[cfg(target_os = "linux")]
        limits: &|| Some(Vec::new()),
    }
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("boubou-budget-{name}-{}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn hold(&self, amounts: &[u64], free: u64) -> Result<Vec<File>> {
        let mut commands: Vec<_> = amounts.iter().map(|_| Command::new("worker")).collect();
        let mut claims: Vec<_> = commands
            .iter_mut()
            .zip(amounts.iter().map(|n| Peak::new(&SPEECH, *n)))
            .collect();
        let peak = claims.iter().map(|(_, p)| *p).sum();
        // The fixture specifies the worker budget after foreground headroom.
        Ok(claim(
            &self.0,
            &mut claims,
            peak,
            &Target::default(),
            None,
            &|| Ok(()),
            flat(&|reserve| Some((10 + reserve, free + reserve))),
        )?
        .1)
    }

    fn refused(&self, bytes: u64, free: u64) {
        let error = self.hold(&[bytes], free).unwrap_err();
        assert!(
            matches!(
                error.downcast_ref(),
                Some(Unavailable::Capacity | Unavailable::Limit(_))
            ),
            "{error:#}"
        );
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn a_suspended_peer_cannot_hold_admission_after_cancellation_or_timeout() -> Result<()> {
    let budget = Scratch::new("blocked");
    let lock = fs::File::create(budget.0.join("lock"))?;
    lock.lock_exclusive()?;
    let wait = |active: &dyn Fn() -> Result<()>| {
        claim(
            &budget.0,
            &mut [],
            Peak::default(),
            &Target::default(),
            None,
            active,
            flat(&|_| unreachable!("still locked")),
        )
        .unwrap_err()
    };
    assert!(wait(&|| Err(crate::Cancelled.into())).is::<crate::Cancelled>());
    assert!(matches!(
        wait(&|| Ok(())).downcast_ref(),
        Some(Unavailable::Busy)
    ));
    drop(lock);
    drop(budget.hold(&[10], 10)?);
    Ok(())
}

#[test]
fn file_and_live_startups_compete_for_one_atomic_reservation() -> Result<()> {
    if passed_alone() {
        return Ok(());
    }
    let budget = Scratch::new("race");
    let start = std::sync::Barrier::new(2);
    thread::scope(|scope| {
        let file = scope.spawn(|| {
            start.wait();
            budget.hold(&[3], 10)
        });
        start.wait();
        let live = budget.hold(&[2, 4, 2], 10);
        let file = file.join().unwrap();
        let (granted, refused, left) = match (file, live) {
            (Ok(held), Err(e)) => (held, e, 7),
            (Err(e), Ok(held)) => (held, e, 2),
            outcome => panic!("Invalid admission {outcome:?}"),
        };
        assert!(matches!(
            refused.downcast_ref(),
            Some(Unavailable::Capacity)
        ));
        budget.refused(left + 1, 10);
        drop(budget.hold(&[left], 10)?);
        drop(granted);
        drop(budget.hold(&[10], 10)?);
        Ok(())
    })
}

#[test]
fn never_truncate_a_linked_file_when_reusing_a_record() -> Result<()> {
    let budget = Scratch::new("linked");
    let unrelated = budget.0.join("unrelated");
    fs::write(&unrelated, b"untouched")?;
    fs::hard_link(&unrelated, budget.0.join("0"))?;
    assert!(budget.hold(&[1], 10).is_err());
    assert_eq!(fs::read(unrelated)?, b"untouched");
    Ok(())
}

#[test]
fn session_eligibility_includes_only_the_cold_launch_allowance() {
    let models =
        Selection::resolve([("stt", "whisper-large-v3-turbo"), ("tts", "omnivoice:0.6b")]).unwrap();
    assert_eq!(models.required_memory(), 14 << 30);
    let minimum = if cfg!(windows) { 16 } else { 14 } << 30;
    assert!(
        models
            .peak()
            .check_host_memory(Some(minimum - 1), None)
            .is_err()
    );
    assert!(models.peak().check_host_memory(Some(minimum), None).is_ok());
}

#[test]
fn windows_leaves_room_for_the_foreground_without_recharging_a_warm_session() {
    assert_eq!(windows_reserve(1, 0, None), 2 << 30);
    assert_eq!(windows_reserve(1, 1, None), 4 << 30);
    let old = Peak::new(&SPEECH, 1);
    assert_eq!(windows_reserve(2, 1, Some(old.ram)), 2 << 30);
    assert_eq!(windows_reserve(1, 1, Some(old.ram)), 0);
    assert_eq!(windows_reserve(4, 0, None), 2 << 30);
    assert_eq!(windows_reserve(4, 1, None), 4 << 30);
    assert_eq!(windows_reserve(0, 1, None), 0);
    let idle = Peak::new(&SPEECH, 8 << 30);
    let mut ram = Reserved::default();
    ram.add(idle.ram, idle.ram);
    let reserve = windows_reserve(idle.ram, ram.used - idle.ram, None);
    let replace = |available| ram.check(idle.ram, idle.ram, reserve, (16 << 30, available));
    assert!(replace(1 << 30).is_err());
    assert!(replace(2 << 30).is_ok());
}

#[test]
fn check_every_record_and_current_headroom_even_when_starting_alone() -> Result<()> {
    if passed_alone() {
        return Ok(());
    }
    let budget = Scratch::new("hole");
    budget.refused(11, 12);
    budget.refused(8, 7);
    let mut held = budget.hold(&[1, 1, 8], 10)?;
    let _live = held.pop().unwrap();
    drop(held);
    fs::remove_file(budget.0.join("1"))?;
    budget.refused(3, 10);
    budget.refused(1, 8);
    drop(budget.hold(&[2], 10)?);
    Ok(())
}

#[test]
#[cfg(unix)]
fn recovery_counts_only_held_idle_workers_and_stops_when_the_request_fits() -> Result<()> {
    use crate::test_support::Server;
    use std::io::Read;
    fn reader(record: File) -> Result<Server> {
        let mut command = Server::command("/bin/sh");
        command.args(["-c", "printf R >&4; read -r line <&4"]);
        let worker = Server::native(command, record)?;
        worker
            .stream()
            .set_read_timeout(Some(Duration::from_secs(2)))?;
        worker.stream().read_exact(&mut [0])?;
        Ok(worker)
    }
    if passed_alone() {
        return Ok(());
    }
    let scratch = Scratch::new("recover");
    let other = Model::select("transcription", "whisper-tiny").unwrap();
    let pair = || -> Result<Pool> {
        let [small, large] = scratch.hold(&[3, 6], 10)?.try_into().unwrap();
        Ok(Pool::with_workers(vec![
            (SPEECH, reader(small)?),
            (other.clone(), reader(large)?),
        ]))
    };
    let pool = pair()?;
    let admit = |mode: Recovery<'_>, free: Option<u64>, bytes, active: &dyn Fn() -> Result<()>| {
        claim(
            &scratch.0,
            &mut [],
            Peak::new(&SPEECH, bytes),
            &Target::default(),
            Some(mode),
            active,
            flat(&|_| free.map(|n| (10, n))),
        )
        .map(drop)
    };
    let recover = Recovery::Reclaim(&pool);
    assert!(matches!(
        admit(recover, None, 4, &|| Ok(()))
            .unwrap_err()
            .downcast_ref(),
        Some(Unavailable::Measurement(_))
    ));
    assert!(admit(recover, Some(2), 4, &|| Ok(())).is_err());
    admit(Recovery::Preview(&pool), Some(10), 4, &|| Ok(()))?;
    assert!(pool.loaded(&SPEECH) && pool.loaded(&other));
    scratch.refused(4, 10);

    // The worker's file still exists but a different host now owns its old name.
    let old = scratch.0.join("1");
    let hidden = scratch.0.join("stale");
    fs::rename(&old, &hidden)?;
    let peer = scratch.hold(&[7], 10)?;
    assert!(admit(recover, Some(10), 4, &|| Ok(())).is_err());
    assert!(pool.loaded(&SPEECH) && pool.loaded(&other));
    drop(peer);
    fs::rename(hidden, old)?;

    admit(recover, Some(10), 4, &|| Ok(()))?;
    assert!(!pool.loaded(&SPEECH) && pool.loaded(&other));
    drop(pool);

    let pool = pair()?;
    let recover = Recovery::Reclaim(&pool);
    // The 6-unit reader is leased after projection. Recompute before stopping
    // the 3-unit reader: it suffices for 4 but cannot make room for 7.
    let preview = Recovery::Preview(&pool);
    for (mode, bytes) in [(preview, 7), (preview, 4), (recover, 7), (recover, 4)] {
        let taken = std::cell::RefCell::new(None);
        let first = std::cell::Cell::new(true);
        let result = admit(mode, Some(10), bytes, &|| {
            if !first.replace(false) && taken.borrow().is_none() {
                taken.replace(Some(pool.acquire(&other, 6, || panic!("warm"))?));
            }
            Ok(())
        });
        assert_eq!(result.is_ok(), bytes == 4);
        assert_eq!(
            pool.loaded(&SPEECH),
            bytes == 7 || matches!(mode, Recovery::Preview(_))
        );
        taken.take().unwrap().release();
    }
    assert!(pool.loaded(&other));

    drop(pool);
    let pool = pair()?;
    // A request for 8 would require both.
    let cancelled = admit(Recovery::Reclaim(&pool), Some(10), 8, &|| {
        ensure!(pool.loaded(&SPEECH), crate::Cancelled);
        Ok(())
    });
    assert!(cancelled.unwrap_err().is::<crate::Cancelled>());
    assert!(!pool.loaded(&SPEECH) && pool.loaded(&other));
    drop(pool);

    // A newer idle reader crashed. Reaping it alone suffices.
    let pool = pair()?;
    let dying = pool.acquire(&other, 6, || panic!("warm"))?;
    dying
        .worker()
        .stream()
        .shutdown(std::net::Shutdown::Write)?;
    dying.release();
    let deadline = Instant::now() + Duration::from_secs(5);
    while pool.loaded(&other) {
        ensure!(Instant::now() < deadline, "reader still alive");
        thread::yield_now();
    }
    admit(Recovery::Reclaim(&pool), Some(10), 4, &|| Ok(()))?;
    assert!(pool.loaded(&SPEECH));
    Ok(())
}

#[test]
fn a_replaced_voice_returns_only_the_extra_charge() -> Result<()> {
    if passed_alone() {
        return Ok(());
    }
    assert!(folder()?.starts_with(std::env::var_os("HOME").unwrap()));
    let mut worker = Command::new("worker");
    let record = reserve_all(&mut [(&mut worker, Peak::new(&SPEECH, 40))], None, &|| {
        Ok(())
    })?
    .pop()
    .unwrap();
    for (next, expected) in [(80, 80), (60, 60), (20, 40), (40, 40)] {
        let change = Resize::AfterVoiceExit {
            record: &record,
            slot: 40,
            next,
        };
        resize(&SPEECH, change, None, &|| Ok(()))?;
        assert_eq!(read_peak(&record)?, expected);
    }
    Ok(())
}

#[test]
fn an_expansion_is_charged_before_use_and_shrink_waits_for_idle() -> Result<()> {
    if responding_to_speech()? || passed_alone() {
        return Ok(());
    }
    let worker = crate::workers::reserved_reader(&SPEECH, 40)?;
    let record = worker.reservation();
    let live = |peak| resize(&SPEECH, Resize::Live(&worker, peak), None, &|| Ok(()));
    assert_eq!(live(80)?, 40);
    assert_eq!(read_peak(record)?, 80);
    assert!(matches!(
        live(u64::MAX).unwrap_err().downcast_ref(),
        Some(Unavailable::Limit(_))
    ));
    assert_eq!(live(40)?, 80);
    assert_eq!(read_peak(record)?, 80);
    let admission = lock(&folder()?, &|| Ok(()))?;
    shrink(record, 40)?;
    assert_eq!(read_peak(record)?, 80);
    drop(admission);
    shrink(record, 40)?;
    assert_eq!(read_peak(record)?, 40);
    Ok(())
}

#[cfg(unix)]
#[test]
fn warm_residency_is_not_counted_twice_and_the_last_exit_frees_the_claim() -> Result<()> {
    use std::{
        io::{BufRead, BufReader},
        process::Stdio,
    };
    if passed_alone() {
        return Ok(());
    }
    let budget = Scratch::new("resident");
    let mut command = Command::new("/bin/sh");
    let peak = Peak::new(&SPEECH, 8);
    claim(
        &budget.0,
        &mut [(&mut command, peak)],
        peak,
        &Target::default(),
        None,
        &|| Ok(()),
        flat(&|_| Some((10, 10))),
    )?;
    budget.refused(0, 7);
    let mut child = command
        .args(["-c", "sleep 15 & echo $!; read line"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    drop(command);
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap()).read_line(&mut line)?;
    let descendant = line.trim().parse()?;
    // The shell's footprint covers this tiny claim. Only the incoming job needs RAM.
    drop(budget.hold(&[2], 2)?);
    budget.refused(2, 1);
    budget.refused(3, 10);
    // Exercise the actual scan and lock proof even on an unlimited host.
    #[cfg(target_os = "linux")]
    {
        let scoped = |group: PathBuf, total| {
            let readings = Readings {
                host: &|_| Some((10, 2)),
                limits: &|| {
                    Some(vec![platform::Limit {
                        group: group.clone(),
                        total,
                        available: 2,
                    }])
                },
            };
            claim(
                &budget.0,
                &mut [],
                Peak::new(&SPEECH, 2),
                &Target::default(),
                None,
                &|| Ok(()),
                readings,
            )
        };
        assert!(matches!(
            scoped(PathBuf::new(), 2).unwrap_err().downcast_ref(),
            Some(Unavailable::Capacity)
        ));
        // With room for both charges, the shell only needs to prove residency.
        assert_eq!(
            scoped(PathBuf::new(), 10).is_ok(),
            platform::group(child.id()).is_some()
        );
        let sibling = PathBuf::from(format!("boubou-sibling-{}", child.id()));
        assert_eq!(scoped(sibling, 2).is_ok(), platform::complete_view());
    }
    child.wait()?;
    // The leader's resident credit is gone but its child still holds the claim.
    budget.refused(2, 2);
    budget.refused(3, 10);
    unsafe { libc::kill(descendant, libc::SIGKILL) };
    let deadline = Instant::now() + Duration::from_secs(5);
    while budget.hold(&[10], 10).is_err() {
        assert!(Instant::now() < deadline, "still held");
        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

#[cfg(any(windows, target_os = "linux"))]
#[test]
fn a_cpu_host_accounts_for_a_gpu_peers_system_memory() -> Result<()> {
    if passed_alone() {
        return Ok(());
    }
    let budget = Scratch::new("shared-ram");
    let record = open(&budget.0.join("0"), true)?;
    write_peak(&record, 8 << 30)?;
    #[cfg(target_os = "linux")]
    record.write_all_at(&[1; 16], ADAPTER)?;
    #[cfg(windows)]
    assert_eq!(record.seek_write(&1u64.to_le_bytes(), ADAPTER)?, 8);
    let check = |free| {
        claim(
            &budget.0,
            &mut [],
            Peak::default(),
            &Target::default(),
            None,
            &|| Ok(()),
            flat(&|_| Some((16 << 30, free))),
        )
        .map(drop)
    };
    let host = if cfg!(windows) { 8704 << 20 } else { 2 << 30 };
    check(host)?;
    assert!(matches!(
        check(host - 1).unwrap_err().downcast_ref(),
        Some(Unavailable::Capacity)
    ));
    Ok(())
}

#[cfg(all(target_os = "linux", feature = "cuda"))]
#[test]
#[ignore = "requires a CUDA 13 device with more than half of VRAM available"]
fn a_cold_cuda_claim_pins_the_visible_gpu_before_loading() -> Result<()> {
    let card = platform::device()?.context("No CUDA device")?;
    let (total, free) = card.memory()?;
    let bytes = total / 2 + 1;
    ensure!(free >= bytes, "GPU is busy");
    let budget = Scratch::new("cuda");
    let model = crate::models::catalog::generation("Qwen3.5-4B-Q4_K_M", None).unwrap();
    let peak = Peak::new(&Model::Generation(model), bytes);
    let reserve = |command: &mut Command| {
        claim(
            &budget.0,
            &mut [(command, peak)],
            peak,
            &Target::default(),
            None,
            &|| Ok(()),
            flat(&|_| Some((u64::MAX, u64::MAX))),
        )
        .map(|(_, records)| records)
    };
    let mut first = Command::new("worker");
    let held = reserve(&mut first)?;
    let visible = first
        .get_envs()
        .find(|(name, _)| *name == "CUDA_VISIBLE_DEVICES")
        .unwrap()
        .1
        .unwrap();
    assert_eq!(visible, card.uuid.to_str()?);
    assert_eq!(adapter(&held[0])?, Some(card.id));
    let mut next = Command::new("worker");
    assert!(matches!(
        reserve(&mut next).unwrap_err().downcast_ref(),
        Some(Unavailable::Capacity)
    ));
    drop((first, held));
    reserve(&mut next)?;
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn a_process_limit_applies_to_one_reader_at_a_time() {
    let stage = |ram| Peak {
        ram,
        largest_reader: ram,
        vram: None,
    };
    let together: Peak = [stage(2), stage(3)].into_iter().sum();
    assert_eq!(together.ram, 5);
    assert_eq!(together.largest_reader, 3);
}

#[cfg(target_os = "linux")]
#[test]
fn a_hub_decoder_already_needs_the_process_limit_before_pinning() -> Result<()> {
    use crate::models::catalog::Bound;
    let pinned = crate::test_support::gguf().record()?.model(None, None)?;
    let Model::Generation(llm) = &pinned else {
        unreachable!()
    };
    let unpinned = Model::Generation(Bound::builtin(llm));
    assert!(unpinned.pin().is_none());
    assert_eq!(Peak::new(&unpinned, 7).largest_reader, 7);
    assert_eq!(Peak::new(&pinned, 7).largest_reader, 7);
    assert_eq!(Peak::new(&SPEECH, 7).largest_reader, 0);
    Ok(())
}
