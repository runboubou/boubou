//! Crash-released reservations across all hosts running as the same user.
#[cfg(target_os = "linux")]
mod groups;
use super::{Pool, Server, pool::Candidate};
use crate::{
    Unavailable,
    models::catalog::{Model, Selection},
    platform,
};
use anyhow::{Context, Result, ensure};
use fs2::FileExt;
#[cfg(windows)]
use std::os::windows::fs::{FileExt as _, OpenOptionsExt};
#[cfg(unix)]
use std::os::{
    fd::AsRawFd,
    unix::fs::{FileExt as _, OpenOptionsExt},
};
use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};
#[cfg(windows)]
use windows_sys::Win32::{
    Foundation::ERROR_SHARING_VIOLATION,
    Storage::FileSystem::{FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ},
};

/// Identifies which idle workers can free the missing memory. The public
/// refusal is the same on dedicated and unified memory hosts.
#[derive(Debug)]
struct DeviceMemory;

impl std::fmt::Display for DeviceMemory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Insufficient device memory")
    }
}

#[derive(Default, Clone, Copy)]
pub(super) struct Peak {
    ram: u64,
    vram: Option<u64>,
    // Linux services can also set a per-process address-space ceiling.
    #[cfg(target_os = "linux")]
    largest_reader: u64,
}

/// The CUDA decoder's weights and KV cache live on its device. Linux can
/// reclaim the upload's file cache. WDDM charges system commit for device
/// allocations plus driver and staging buffers.
fn host_bytes(peak: u64, cuda: bool) -> u64 {
    if cuda && cfg!(target_os = "linux") {
        peak.min(2 << 30)
    } else if cuda && cfg!(windows) && peak != 0 {
        peak.saturating_add(512 << 20)
    } else {
        peak
    }
}

impl Model {
    pub(crate) fn host_peak(&self, context: u32) -> u64 {
        host_bytes(self.peak_for(context), self.uses_vram())
    }

    /// Check physical feasibility at the binding's default context, without reserving it.
    pub fn check_capacity(&self) -> Result<(), Unavailable> {
        Peak::new(self, self.peak()).check_capacity()
    }
}

impl Selection {
    pub(super) fn peak(&self) -> Peak {
        self.models()
            .map(|model| Peak::new(&model, model.peak_for(self.context_tokens())))
            .sum()
    }

    pub fn required_memory(&self) -> u64 {
        self.peak().ram
    }

    /// A selection that exceeds physical RAM cannot recover by waiting
    /// for other sessions. Transient headroom is checked at admission.
    pub fn check_capacity(&self) -> Result<(), Unavailable> {
        self.peak().check_capacity()
    }
}

impl Peak {
    fn check_host_memory(
        &self,
        total: Option<u64>,
        _previous: Option<u64>,
    ) -> Result<(), Unavailable> {
        let bytes = self.ram;
        #[cfg(windows)]
        let bytes = bytes.saturating_add(windows_reserve(bytes, 0, _previous));
        if bytes > total.ok_or(Unavailable::Measurement("Cannot measure total memory."))? {
            let gib = bytes.div_ceil(1 << 30);
            return Err(Unavailable::Limit(format!(
                "BouBou budgets {gib} GiB of memory for this selection and context. Choose a smaller model or context."
            )));
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn check_process_limit(self) -> Result<(), Unavailable> {
        if self.largest_reader == 0 {
            return Ok(());
        }
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: getrlimit fills the supplied structure on success.
        if unsafe { libc::getrlimit(libc::RLIMIT_AS, &mut limit) } != 0 {
            return Err(Unavailable::Measurement(
                "Cannot measure the per-process memory limit.",
            ));
        }
        if self.largest_reader > limit.rlim_cur {
            return Err(Unavailable::Limit(
                "A pinned model exceeds this host's per-process memory limit.".into(),
            ));
        }
        Ok(())
    }

    pub(super) fn check_capacity(&self) -> Result<(), Unavailable> {
        self.check_capacity_at(platform::memory())
    }

    pub(super) fn check_capacity_at(&self, total: Option<u64>) -> Result<(), Unavailable> {
        #[cfg(target_os = "linux")]
        self.check_process_limit()?;
        self.check_host_memory(total, None)?;
        #[cfg(all(feature = "cuda", any(windows, target_os = "linux")))]
        if self.vram.is_some() {
            let card = platform::device().ok();
            #[cfg(target_os = "linux")]
            let card = card.flatten();
            let (total, _) = card
                .and_then(|gpu| gpu.memory().ok())
                .ok_or(Unavailable::Measurement("Cannot measure video memory."))?;
            self.check_video_memory(total)?;
        }
        Ok(())
    }

    #[cfg(all(feature = "cuda", any(windows, target_os = "linux")))]
    fn check_video_memory(&self, total: u64) -> Result<(), Unavailable> {
        if let Some(needed) = self.vram
            && total < needed
        {
            let gib = needed.div_ceil(1 << 30);
            return Err(Unavailable::Limit(format!(
                "BouBou budgets {gib} GiB of video memory for this selection and context. Choose a smaller model or context."
            )));
        }
        Ok(())
    }

    pub(super) fn new(model: &Model, bytes: u64) -> Self {
        let cuda = model.uses_vram();
        Self {
            ram: host_bytes(bytes, cuda),
            vram: cuda.then_some(bytes),
            #[cfg(target_os = "linux")]
            // A new GGUF has no pin until its bytes have been checked.
            largest_reader: if model.pin().is_some()
                || model.preview_only() {
                bytes
            } else {
                0
            },
        }
    }
}

impl std::iter::Sum for Peak {
    fn sum<I: Iterator<Item = Self>>(iter: I) -> Self {
        let mut total = Self::default();
        for peak in iter {
            total.ram = total.ram.saturating_add(peak.ram);
            #[cfg(target_os = "linux")]
            {
                total.largest_reader = total.largest_reader.max(peak.largest_reader);
            }
            if let Some(vram) = peak.vram {
                total.vram = Some(total.vram.unwrap_or(0).saturating_add(vram));
            }
        }
        total
    }
}

#[derive(Clone, Copy)]
pub(super) enum Recovery<'a> {
    Preview(&'a Pool),
    Reclaim(&'a Pool),
}

// A replacement uses the launcher's limits even when it retains a slot.
// A running reader may belong to a different Linux service by now.
#[derive(Default)]
pub(super) struct Target {
    resize: Option<u64>,
    #[cfg(target_os = "linux")]
    readers: Vec<u32>,
}

impl Target {
    pub(super) fn launch(slot: Option<&File>) -> Result<Self> {
        Ok(Self {
            resize: slot.map(record_id).transpose()?,
            #[cfg(target_os = "linux")]
            readers: Vec::new(),
        })
    }

    pub(super) fn worker(_worker: &Server) -> Self {
        Self {
            #[cfg(target_os = "linux")]
            readers: vec![_worker.pid()],
            resize: None,
        }
    }

    pub(super) fn session(_workers: &[(Model, Server)]) -> Self {
        Self {
            #[cfg(target_os = "linux")]
            readers: _workers.iter().map(|(_, worker)| worker.pid()).collect(),
            resize: None,
        }
    }
}

pub(super) fn check(
    peak: Peak,
    target: Target,
    recovery: Option<Recovery<'_>>,
    active: &dyn Fn() -> Result<()>,
) -> Result<()> {
    admit(&mut [], peak, target, recovery, active).map(drop)
}

/// Attach all reservations under one lock, before starting any worker.
pub(super) fn reserve_all(
    commands: &mut [(&mut Command, Peak)],
    pool: Option<&Pool>,
    active: &dyn Fn() -> Result<()>,
) -> Result<Vec<File>> {
    let peak = commands.iter().map(|(_, peak)| *peak).sum();
    Ok(admit(
        commands,
        peak,
        Target::default(),
        pool.map(Recovery::Reclaim),
        active,
    )?
    .1)
}

#[cfg(unix)]
pub(super) fn attach(command: &mut Command, record: &File) -> Result<()> {
    // The watcher keeps the lock on descriptor 5. Close it in the reader
    // after the child identifies itself, before any pinned inputs are read.
    let fd = super::unix::inherit(command, record.as_raw_fd(), Some(5))?;
    platform::identify(command, fd, PEAK_WIDTH as i64);
    Ok(())
}

pub(super) enum Resize<'a> {
    // The worker supplies both the reader and its record.
    Live(&'a Server, u64),
    AfterVoiceExit {
        record: &'a File,
        slot: u64,
        next: u64,
    },
}

/// The lease is the only writer. Admit and publish under one lock so a
/// competing cold launch cannot claim the same capacity.
pub(super) fn resize(
    model: &Model,
    change: Resize<'_>,
    pool: Option<&Pool>,
    active: &dyn Fn() -> Result<()>,
) -> Result<u64> {
    let (record, peak, mut target) = match change {
        Resize::Live(worker, peak) => (worker.reservation(), peak, Target::worker(worker)),
        // The old voice has exited. Only the session floor and the new voice matter.
        Resize::AfterVoiceExit { record, slot, next } => {
            (record, slot.max(next), Target::default())
        }
    };
    let previous = read_peak(record)?;
    // Do not release a live decoder's cache until it confirms the shrink.
    let charge = match change {
        Resize::Live(..) => previous.max(peak),
        Resize::AfterVoiceExit { .. } => peak,
    };
    target.resize = Some(record_id(record)?);
    let _guard = admit(
        &mut [],
        Peak::new(model, peak),
        target,
        pool.map(Recovery::Reclaim),
        active,
    )?;
    if charge != previous {
        write_peak(record, charge)?;
    }
    Ok(previous)
}

// Leave the decimal peak readable while the child appends its identity.
const PEAK_WIDTH: usize = 21;
#[cfg(any(windows, target_os = "linux"))]
pub(super) const IDENTITY: u64 = PEAK_WIDTH as u64;
#[cfg(any(windows, target_os = "linux"))]
const ADAPTER: u64 = IDENTITY + 16;

#[cfg(target_os = "linux")]
fn adapter(record: &File) -> Result<Option<[u8; 16]>> {
    let mut raw = [0; 16];
    match record.read_at(&mut raw, ADAPTER)? {
        0 => Ok(None),
        16 => Ok(Some(raw)),
        _ => anyhow::bail!("Invalid GPU record"),
    }
}

#[cfg(windows)]
fn adapter(record: &File) -> Result<Option<u64>> {
    let mut raw = [0; 8];
    match record.seek_read(&mut raw, ADAPTER)? {
        0 => Ok(None),
        8 => Ok(Some(u64::from_le_bytes(raw))),
        _ => anyhow::bail!("Invalid GPU record"),
    }
}

pub(super) fn read_peak(record: &File) -> Result<u64> {
    let mut text = [0; PEAK_WIDTH];
    #[cfg(unix)]
    record.read_exact_at(&mut text, 0)?;
    #[cfg(windows)]
    ensure!(
        record.seek_read(&mut text, 0)? == PEAK_WIDTH,
        "Incomplete worker record"
    );
    std::str::from_utf8(&text)?
        .parse()
        .context("Invalid worker memory record")
}

fn write_peak(record: &File, peak: u64) -> Result<()> {
    let text = format!("{peak:0PEAK_WIDTH$}");
    #[cfg(unix)]
    record.write_all_at(text.as_bytes(), 0)?;
    #[cfg(windows)]
    ensure!(
        record.seek_write(text.as_bytes(), 0)? == PEAK_WIDTH,
        "Incomplete worker record"
    );
    Ok(())
}

/// A fixture resizes a private record without reserving the real model's memory.
#[cfg(any(test, feature = "test-support"))]
pub(super) fn test_record(path: &Path, model: &Model) -> Result<File> {
    let record = File::create_new(path)?;
    write_peak(&record, model.peak())?;
    Ok(record)
}

fn folder() -> Result<PathBuf> {
    // Windows known folders ignore HOME. Honor the isolated test process's
    // data directory so a lock test cannot block another test or a live app.
    #[cfg(all(test, windows))]
    if let Some(root) = std::env::var_os("XDG_DATA_HOME") {
        return Ok(PathBuf::from(root).join("boubou/workers"));
    }
    // Custom libraries on this account still compete for the same memory.
    #[cfg(unix)]
    let root = crate::models::cache::account_root()?;
    #[cfg(windows)]
    let root = dirs::data_local_dir()
        .context("Cannot find a folder for BouBou's data")?
        .join("boubou");
    Ok(root.join("workers"))
}

/// Keep another process from reading an in-progress rollback or shrink.
pub(super) fn shrink(record: &File, bytes: u64) -> Result<()> {
    // The worker is idle. On contention it is safe to keep the larger charge
    // until the next resize, but never publish a partial record.
    let _guard = match lock(&folder()?, &|| Ok(())) {
        Err(e) if matches!(e.downcast_ref(), Some(Unavailable::Busy)) => return Ok(()),
        other => other?,
    };
    write_peak(record, bytes)
}

struct Readings<'a> {
    host: &'a dyn Fn(u64) -> Option<(u64, u64)>,
    #[cfg(target_os = "linux")]
    limits: &'a dyn Fn() -> Option<Vec<platform::Limit>>,
}

fn admit(
    commands: &mut [(&mut Command, Peak)],
    peak: Peak,
    target: Target,
    recovery: Option<Recovery<'_>>,
    active: &dyn Fn() -> Result<()>,
) -> Result<(File, Vec<File>)> {
    #[cfg(target_os = "linux")]
    peak.check_process_limit()?;
    let readings = Readings {
        #[cfg(target_os = "linux")]
        host: &|_| platform::host_memory(),
        #[cfg(target_os = "linux")]
        limits: &|| platform::limits(&target.readers, true),
        #[cfg(not(target_os = "linux"))]
        host: &|_| Some((platform::memory()?, platform::available()?)),
    };
    claim(
        &folder()?,
        commands,
        peak,
        &target,
        recovery,
        active,
        readings,
    )
}

fn options() -> OpenOptions {
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    options
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    #[cfg(windows)]
    options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    options.read(true);
    options
}

pub(super) fn record_id(record: &File) -> Result<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let info = record.metadata()?;
        ensure!(info.is_file() && info.nlink() == 1, "Invalid worker record");
        Ok(info.ino())
    }
    #[cfg(windows)]
    platform::files::validate(record)
}

fn open(path: &Path, exclusive: bool) -> std::io::Result<File> {
    let mut options = options();
    #[cfg(windows)]
    if exclusive {
        options.share_mode(FILE_SHARE_READ);
    }
    let file = options
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?;
    record_id(&file).map_err(std::io::Error::other)?;
    #[cfg(unix)]
    if exclusive {
        file.try_lock_exclusive()?;
    }
    Ok(file)
}

/// Windows byte-range locks belong to one process and prevent reads by peers.
/// Denying write sharing lasts until the last inherited handle closes.
fn held(error: &std::io::Error) -> bool {
    #[cfg(unix)]
    let code = fs2::lock_contended_error().raw_os_error();
    #[cfg(windows)]
    let code = Some(ERROR_SHARING_VIOLATION as i32);
    error.raw_os_error() == code
}

#[derive(Default, Clone, Copy)]
struct Reserved {
    used: u64,
    growth: u64,
}

impl Reserved {
    fn add(&mut self, peak: u64, resident: u64) {
        self.used = self.used.saturating_add(peak);
        self.growth = self.growth.saturating_add(peak.saturating_sub(resident));
    }

    fn check(
        &self,
        bytes: u64,
        reclaim: u64,
        reserve: u64,
        (total, available): (u64, u64),
    ) -> Result<()> {
        // Preserve the foreground allowance even when free RAM is lower
        // than the allowance before idle workers have exited.
        let required = bytes.saturating_add(reserve);
        ensure!(
            self.used.saturating_sub(reclaim).saturating_add(required) <= total
                && self.growth.saturating_add(required) <= available.saturating_add(reclaim),
            Unavailable::Capacity
        );
        Ok(())
    }
}

fn lock(folder: &Path, active: &dyn Fn() -> Result<()>) -> Result<File> {
    fs::create_dir_all(folder).context("Cannot create worker records")?;
    #[cfg(windows)]
    platform::files::local(folder)?;
    let admission = open(&folder.join("lock"), false)?;
    // A suspended peer must not hold a caller past cancellation or shutdown.
    let until = Instant::now() + Duration::from_secs(1);
    while let Err(error) = admission.try_lock_exclusive() {
        if error.raw_os_error() != fs2::lock_contended_error().raw_os_error() {
            return Err(error).context("Cannot lock the worker memory records");
        }
        active()?;
        if Instant::now() >= until {
            return Err(Unavailable::Busy).context("Timed out waiting for worker memory records");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(admission)
}

// Keep headroom for Windows. Allow extra launch space for a new group of
// workers alongside a live one. Expanding an existing cache starts no process.
#[cfg(any(windows, test))]
fn windows_reserve(bytes: u64, occupied: u64, previous: Option<u64>) -> u64 {
    if bytes <= previous.unwrap_or_default() {
        0
    } else if previous.is_none() && occupied > 0 {
        4 << 30
    } else {
        2 << 30
    }
}

// Never credit an idle slot unless this scan found the same locked file.
fn scan(
    folder: &Path,
    wanted: usize,
    mut visit: impl FnMut(File) -> Result<()>,
) -> Result<(Vec<File>, u64)> {
    let mut free = Vec::new();
    let mut next = 0_u64;
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(number) = name.to_str().and_then(|s| s.parse::<u64>().ok()) else {
            continue;
        };
        if name != number.to_string().as_str() {
            continue;
        }
        next = next.max(number.checked_add(1).context("Invalid worker number")?);
        ensure!(entry.file_type()?.is_file(), "Invalid worker record");
        match open(&entry.path(), true) {
            Ok(record) => {
                if free.len() < wanted {
                    free.push(record);
                }
            }
            Err(error) if held(&error) => {
                let record = options().open(entry.path())?;
                visit(record)?;
            }
            Err(error) => return Err(error).context("Cannot lock a worker memory record"),
        }
    }
    Ok((free, next))
}

fn claim(
    folder: &Path,
    commands: &mut [(&mut Command, Peak)],
    peak: Peak,
    target: &Target,
    recovery: Option<Recovery<'_>>,
    active: &dyn Fn() -> Result<()>,
    readings: Readings<'_>,
) -> Result<(File, Vec<File>)> {
    let resizing = target.resize;
    #[cfg(all(feature = "cuda", any(windows, target_os = "linux")))]
    let device = if peak.vram.is_some() {
        let card = platform::device().ok();
        #[cfg(target_os = "linux")]
        let card = card.flatten();
        Some(card.ok_or(Unavailable::Measurement("Cannot measure video memory."))?)
    } else {
        None
    };
    let mut remaining: Option<Vec<Candidate>> = None;
    loop {
        active()?;
        if remaining.is_some()
            && let Some(Recovery::Preview(pool) | Recovery::Reclaim(pool)) = recovery
        {
            pool.reap_finished();
        }
        let admission = lock(folder, active)?;
        let mut charges = HashMap::new();
        let mut previous: Option<u64> = None;
        let mut demand = peak;
        let mut ram = Reserved::default();
        #[cfg(target_os = "linux")]
        let mut groups = Vec::new();
        #[cfg(windows)]
        let mut commit = Reserved::default();
        #[cfg(all(feature = "cuda", any(windows, target_os = "linux")))]
        let mut vram = Reserved::default();
        let (mut free, mut next) = scan(folder, commands.len(), |record| {
            let id = record_id(&record)?;
            let bytes = read_peak(&record)?;
            #[cfg(any(windows, target_os = "linux"))]
            let process = platform::process(&record, IDENTITY);
            #[cfg(target_os = "linux")]
            let resident = process.map_or(0, |p| p.resident);
            #[cfg(target_os = "macos")]
            let resident = platform::resident(record.as_raw_fd(), PEAK_WIDTH as i64);
            #[cfg(windows)]
            let (resident, private) = process.as_ref().map_or((0, 0), platform::resident);
            // A CPU-only host also shares RAM with installed GPU builds.
            #[cfg(any(windows, target_os = "linux"))]
            let gpu = adapter(&record)?;
            #[cfg(any(windows, target_os = "linux"))]
            let host = host_bytes(bytes, gpu.is_some());
            #[cfg(target_os = "macos")]
            let host = bytes;
            // Replace the target in this calculation only. Other requests
            // still see the larger published charge until a confirmed shrink.
            let target = resizing == Some(id);
            let charge = if target {
                previous = Some(host);
                demand.ram = 0;
                peak.ram
            } else {
                host
            };
            ram.add(charge, resident);
            #[cfg(target_os = "linux")]
            groups.push(groups::Charge {
                record: id,
                bytes: charge,
                reader: process,
                target,
            });
            #[cfg(windows)]
            commit.add(charge, private);
            let cost = Peak {
                ram: host,
                ..Peak::default()
            };
            #[cfg(all(feature = "cuda", any(windows, target_os = "linux")))]
            let mut cost = cost;
            #[cfg(all(feature = "cuda", any(windows, target_os = "linux")))]
            if let Some(card) = device {
                #[cfg(target_os = "linux")]
                let matches = gpu == Some(card.id);
                #[cfg(windows)]
                let matches = gpu == Some(card.luid);
                if matches {
                    cost.vram = Some(bytes);
                    #[cfg(target_os = "linux")]
                    let used = process.map_or(0, |p| card.resident(p.pid));
                    #[cfg(windows)]
                    let used = process.as_ref().map_or(0, |p| card.resident(p));
                    let size = if target {
                        demand.vram.take().unwrap()
                    } else {
                        bytes
                    };
                    vram.add(size, used);
                }
            }
            if !target && remaining.is_some() {
                charges.insert(id, cost);
            }
            Ok(())
        })?;
        #[cfg(windows)]
        let allowance = |idle| windows_reserve(peak.ram, ram.used.saturating_sub(idle), previous);
        #[cfg(not(windows))]
        let allowance = |_: u64| 0;
        let host = (readings.host)(allowance(0))
            .ok_or(Unavailable::Measurement("Cannot measure system memory."))?;
        #[cfg(windows)]
        let committed = platform::commit()
            .ok_or(Unavailable::Measurement("Cannot measure available commit."))?;
        #[cfg(windows)]
        let host = (host.0.min(committed.0), host.1);
        peak.check_host_memory(Some(host.0), previous)?;
        #[cfg(all(feature = "cuda", any(windows, target_os = "linux")))]
        let video = device
            .map(|card| card.memory())
            .transpose()
            .map_err(|_| Unavailable::Measurement("Cannot measure video memory."))?;
        #[cfg(all(feature = "cuda", any(windows, target_os = "linux")))]
        if let Some((total, _)) = video {
            peak.check_video_memory(total)?;
        }
        #[cfg(target_os = "linux")]
        let tight = groups::tight(target, &groups, peak, &ram, demand.ram, readings.limits)?;
        let fits = |candidates: &[Candidate]| -> Result<()> {
            let idle: Peak = candidates.iter().map(|c| charges[&c.record]).sum();
            #[cfg(all(feature = "cuda", any(windows, target_os = "linux")))]
            if let Some(video) = video {
                vram.check(demand.vram.unwrap_or(0), idle.vram.unwrap_or(0), 0, video)
                    .context(DeviceMemory)?;
            }
            let reserve = allowance(idle.ram);
            ram.check(demand.ram, idle.ram, reserve, host)?;
            #[cfg(target_os = "linux")]
            for group in &tight {
                group.check(candidates)?;
            }
            #[cfg(windows)]
            commit.check(demand.ram, idle.ram, reserve, committed)?;
            Ok(())
        };
        if let Err(shortage) = fits(&[]) {
            let Some(Recovery::Preview(pool) | Recovery::Reclaim(pool)) = recovery else {
                return Err(shortage);
            };
            let Some(prior) = remaining.take() else {
                // Freeze the set before reaping crashed readers outside both
                // locks. A warm hit never needs this second scan.
                remaining = Some(pool.candidates());
                continue;
            };
            // A busy worker or a peer can now hold the same record. Credit
            // only workers still idle in this pool and charged in this scan.
            let mut candidates = pool.candidates();
            candidates.retain(|item| prior.contains(item) && charges.contains_key(&item.record));
            fits(&candidates)?;
            if matches!(recovery, Some(Recovery::Preview(_))) {
                return Ok((admission, Vec::new()));
            }
            let device_only = shortage.is::<DeviceMemory>();
            let (index, _) = candidates
                .iter()
                .enumerate()
                .filter(|(_, c)| {
                    if device_only {
                        return charges[&c.record].vram.is_some();
                    }
                    #[cfg(target_os = "linux")]
                    if !tight.is_empty() {
                        return tight.iter().any(|g| g.includes(c.record));
                    }
                    true
                })
                .min_by_key(|(_, c)| c.since)
                .ok_or(Unavailable::Capacity)?;
            drop(free);
            drop(admission);
            active()?;
            if let Some((victim, worker)) = pool.take_idle(&mut candidates, index) {
                // A delayed exit remains charged on the next pass.
                pool.retire(&victim, worker);
            }
            remaining = Some(candidates);
            continue;
        }
        let mut records = Vec::with_capacity(commands.len());
        for (_command, worker) in commands {
            let record = match free.pop() {
                Some(record) => record,
                None => {
                    let record = open(&folder.join(next.to_string()), true)?;
                    next += 1;
                    record
                }
            };
            record.set_len(0)?;
            write_peak(&record, worker.vram.unwrap_or(worker.ram))?;
            #[cfg(unix)]
            attach(_command, &record)?;
            #[cfg(all(feature = "cuda", any(windows, target_os = "linux")))]
            if let Some(card) = device
                && worker.vram.is_some()
            {
                #[cfg(target_os = "linux")]
                record.write_all_at(&card.id, ADAPTER)?;
                #[cfg(windows)]
                ensure!(
                    record.seek_write(&card.luid.to_le_bytes(), ADAPTER)? == 8,
                    "Cannot record GPU"
                );
                _command.env("CUDA_VISIBLE_DEVICES", card.uuid.to_str()?);
            }
            records.push(record);
        }
        return Ok((admission, records));
    }
}

#[cfg(test)]
mod tests;
