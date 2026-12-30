//! Transfer and verify pinned files, including resumable downloads.
mod stream;
#[cfg(test)]
use crate::digest::sha256;
use crate::{
    activity::{Phase, phase},
    digest::hash,
};
use anyhow::{Context, Result, ensure};
use fs2::FileExt;
use reqwest::{
    StatusCode,
    blocking::{Client, RequestBuilder},
};
use std::{
    cell::Cell,
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, Write},
    ops::Range,
    path::Path,
    sync::{
        Arc, Condvar, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{self, RecvTimeoutError},
    },
    thread,
    time::{Duration, Instant},
};

#[derive(Debug, Clone, Copy)]
pub(super) struct Download<'a> {
    /// Shown to people.
    pub name: &'a str,
    /// Stored under this name.
    pub file: &'a str,
    pub url: &'a str,
    pub size: u64,
    pub sha256: &'a str,
}

// The CLI listens even when no Desktop operation is bound to this thread.
static REPORT: OnceLock<fn(&str)> = OnceLock::new();

pub fn listen(report: fn(&str)) {
    let _ = REPORT.set(report);
}

fn status(message: &str) {
    if let Some(send) = REPORT.get() {
        send(message);
    }
}

/// Files larger than two chunks download over several ranged connections, because one connection
/// to the Hub carries only part of a fast link. Chunks are appended in order, so a partial file
/// always holds a prefix and stays resumable.
const CHUNK: u64 = 16 << 20;
const CONNECTIONS: usize = 8;

/// How often a wait for the server checks whether anyone still wants the file.
const TICK: Duration = Duration::from_millis(100);

// Deletion needs the whole cache. Ordinary callers only exclude writers
// of the same digest, even when Desktop and a headless service start together.
#[cfg(any(windows, test, feature = "test-support"))]
pub(crate) fn preparation_lock(root: &Path) -> Result<File> {
    lock(&root.join("install.lock"), true, &|| {
        Err(crate::Unavailable::Busy).context("Another BouBou process is preparing models")
    })
}

pub(super) fn retain(root: &Path, check: &dyn Fn() -> Result<()>) -> Result<File> {
    super::integrity::safe_destination(root, Path::new("install.lock"))?;
    lock(&root.join("install.lock"), false, check)
}

pub(super) fn preparation(
    root: &Path,
    digest: &str,
    check: &dyn Fn() -> Result<()>,
) -> Result<(File, File)> {
    let guard = retain(root, check)?;
    let name = Path::new("locks").join(digest);
    super::integrity::safe_destination(root, &name)?;
    let writer = lock(&root.join(name), true, check)?;
    Ok((guard, writer))
}

/// A former cache can now be on a read-only volume. Only immutable
/// published files may be used without its writer lock.
pub(super) fn previous(
    root: &Path,
    digest: &str,
    check: &dyn Fn() -> Result<()>,
) -> Result<Option<(File, File)>> {
    match preparation(root, digest, check) {
        Err(error)
            if error.downcast_ref::<io::Error>().is_some_and(|e| {
                matches!(
                    e.kind(),
                    io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem
                )
            }) =>
        {
            Ok(None)
        }
        locked => locked.map(Some),
    }
}

pub(super) fn lock(path: &Path, exclusive: bool, check: &dyn Fn() -> Result<()>) -> Result<File> {
    let mut reported = false;
    fs::create_dir_all(path.parent().context("Missing cache parent")?)?;
    // An existing shared installation lock only needs read access. Keep
    // excluding removal while a cached file is inspected and published.
    let file = managed_file(path, exclusive || !path.try_exists()?)?;
    loop {
        let result = if exclusive {
            FileExt::try_lock_exclusive(&file)
        } else {
            FileExt::try_lock_shared(&file)
        };
        match result {
            Ok(()) => return Ok(file),
            Err(e) if e.raw_os_error() == fs2::lock_contended_error().raw_os_error() => {
                check()?;
                if !reported {
                    status("Waiting for access to model files...");
                    reported = true;
                }
                thread::sleep(TICK);
            }
            Err(e) => return Err(e.into()),
        }
    }
}

// Validate the open handle before truncation, even after waiting for a
// competing writer or a network response.
fn managed_file(path: &Path, write: bool) -> Result<File> {
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .mode(0o600);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        crate::platform::files::local(path.parent().context("Missing cache parent")?)?;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options
        .create(write)
        .truncate(false)
        .read(true)
        .write(write)
        .open(path)?;
    #[cfg(windows)]
    crate::platform::files::validate(&file)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = file.metadata()?;
        ensure!(meta.is_file() && meta.nlink() == 1, "Invalid cache entry");
    }
    Ok(file)
}

fn resume(path: &Path, offset: u64) -> Result<File> {
    use std::io::SeekFrom;
    let mut file = managed_file(path, true)?;
    if offset == 0 {
        file.set_len(0)?;
    } else {
        ensure!(
            file.seek(SeekFrom::End(0))? == offset,
            "Partial download changed"
        );
    }
    Ok(file)
}

pub(super) fn open(path: &Path) -> Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .map_err(anyhow::Error::from)
    }
    #[cfg(windows)]
    crate::platform::files::open(path)
}

/// Hand the worker the same open file that passed the digest check.
pub(super) fn verified(
    path: &Path,
    spec: &Download<'_>,
    check: &dyn Fn() -> Result<()>,
) -> Result<Option<File>> {
    let mut file = match open(path) {
        Ok(file) => file,
        Err(e)
            if e.downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            return Ok(None);
        }
        Err(e) => return Err(e).with_context(|| format!("Cannot read {}", path.display())),
    };
    let metadata = file.metadata()?;
    ensure!(metadata.is_file(), "Invalid model file");
    if metadata.len() != spec.size {
        return Ok(None);
    }
    if spec.file == spec.sha256 {
        status("Verifying pinned file");
    } else {
        status(&format!("Verifying {}", spec.name));
    }
    phase(Phase::Verifying);
    if hash(&file, check)? != spec.sha256 {
        return Ok(None);
    }
    file.rewind()?;
    Ok(Some(file))
}

// A partial has no independent digest. Extend the account copy only when
// its existing bytes agree. A completed download still needs the full hash.
pub(super) fn inherit_partial(
    source: &Path,
    partial: &Path,
    spec: &Download<'_>,
    check: &dyn Fn() -> Result<()>,
) -> Result<Option<File>> {
    let size = source.symlink_metadata()?.len();
    if size == spec.size {
        return verified(source, spec, check);
    }
    let kept = partial.symlink_metadata().map_or(0, |m| m.len());
    // A failed full download must restart without importing a bad prefix again.
    if size <= kept || size > spec.size {
        return Ok(None);
    }
    let mut source = open(source)?;
    if kept > 0 && hash((&mut source).take(kept), check)? != hash(open(partial)?, check)? {
        return Ok(None);
    }
    let dir = partial.parent().unwrap();
    fs::create_dir_all(dir)?;
    check_space(dir, size - kept)?;
    copy(source.take(size - kept), resume(partial, kept)?, check)?;
    Ok(None)
}

fn copy(mut source: impl Read, mut out: File, check: &dyn Fn() -> Result<()>) -> Result<()> {
    while io::copy(&mut (&mut source).take(CHUNK), &mut out)? == CHUNK {
        check()?;
    }
    Ok(out.sync_all()?)
}

/// `network` is the most bytes a server may be asked for, or None when offline. Needing more
/// returns `Recheck` and keeps the resumable prefix.
/// `observe` gets the size of that prefix, or None while the server has sent nothing new.
/// Its error ends the download, also while the server is silent, and keeps that prefix for next time.
pub(super) fn fetch_observed(
    spec: &Download<'_>,
    dir: &Path,
    network: Option<u64>,
    cached: Option<&mut dyn Read>,
    observe: &dyn Fn(Option<u64>) -> Result<()>,
) -> Result<File> {
    let destination = dir.join(spec.file);
    let check = || observe(None);
    if let Some(file) = verified(&destination, spec, &check)? {
        return Ok(file);
    }
    let partial = dir.join(format!("{}.part", spec.file));
    // Keep the old store independent through rollback.
    if let Some(source) = cached {
        observe(None)?;
        fs::create_dir_all(dir)?;
        let kept = fs::metadata(&partial).map_or(0, |m| m.len());
        check_space(dir, spec.size.saturating_sub(kept))?;
        copy(source, resume(&partial, 0)?, &check)?;
    }
    if verified(&partial, spec, &check)?.is_none() {
        let limit = network.with_context(|| {
            format!(
                "{} is missing or corrupted and offline mode is enabled.",
                spec.name
            )
        })?;
        download(spec, dir, limit, observe)?;
        ensure!(
            verified(&partial, spec, &check)?.is_some(),
            VerificationFailed(spec.name.to_owned())
        );
    }
    check()?;
    fs::rename(&partial, &destination)?;
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    verified(&destination, spec, &check)?.with_context(|| VerificationFailed(spec.name.to_owned()))
}

/// Share the connection pool across sequential files as well as ranges within a file.
fn download_client() -> Result<&'static Client> {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client);
    }
    let client = Client::builder()
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            let url = attempt.url();
            let trusted = url.scheme() == "https"
                && url.port().is_none()
                && url.username().is_empty()
                && url.password().is_none()
                && url.host_str().is_some_and(|h| {
                    h == "huggingface.co" || h.ends_with(".huggingface.co") || h.ends_with(".hf.co")
                });
            if trusted && attempt.previous().len() < 8 {
                attempt.follow()
            } else {
                attempt.stop()
            }
        }))
        .connect_timeout(Duration::from_secs(30))
        // A connection that sends nothing for this long is lost. Not for a whole file: the wait for
        // the headers and for each read starts anew.
        .timeout(Duration::from_secs(30))
        .user_agent(concat!("boubou/", env!("CARGO_PKG_VERSION")));
    // Unit tests use local HTTP fixtures, independent of the developer's proxy.
    #[cfg(test)]
    let client = client.no_proxy();
    let _ = CLIENT.set(client.build()?);
    Ok(CLIENT.get().expect("download client initialized"))
}

/// Runs `request` on its own thread. An error of `check` leaves it behind, since a blocking request
/// to a silent server cannot be stopped.
pub(crate) fn abandonable<T: Send + 'static>(
    request: impl FnOnce() -> Result<T> + Send + 'static,
    check: &dyn Fn() -> Result<()>,
) -> Result<T> {
    let (send, answer) = mpsc::channel();
    thread::spawn(move || send.send(request()));
    loop {
        match answer.recv_timeout(TICK) {
            Err(RecvTimeoutError::Timeout) => check()?,
            result => return result.expect("request thread"),
        }
    }
}

#[derive(Debug)]
pub struct VerificationFailed(String);

impl std::fmt::Display for VerificationFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} failed its size or SHA-256 check. Run again to retry.",
            self.0
        )
    }
}

impl std::error::Error for VerificationFailed {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoSpace {
    Disk(u64),
    Records,
}

impl std::fmt::Display for NoSpace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Disk(bytes) => write!(
                f,
                "Free up {} MB, then try again.",
                bytes.div_ceil(1_000_000)
            ),
            Self::Records => f.write_str(
                "Model record storage is full. Run `boubou list --pins`, then `boubou forget ID` for an unused record."
            ),
        }
    }
}

impl std::error::Error for NoSpace {}

#[cfg(feature = "test-support")]
impl NoSpace {
    pub fn fixture(missing: u64) -> Self {
        Self::Disk(missing)
    }
}

pub(super) fn check_space(dir: &Path, needed: u64) -> Result<()> {
    let missing = needed.saturating_sub(fs2::available_space(dir)?);
    ensure!(missing == 0, NoSpace::Disk(missing));
    Ok(())
}

fn check_limit(spec: &Download<'_>, bytes: u64, limit: u64) -> Result<()> {
    ensure!(
        bytes <= limit,
        super::Recheck {
            digest: spec.sha256.to_owned(),
            bytes,
        }
    );
    Ok(())
}

/// Runs `attempt` again at most twice after a transient network failure. It advances the start of
/// the range past bytes it keeps. An error of `check` also ends the wait between attempts.
fn retried<T>(
    name: &str,
    mut range: Range<u64>,
    check: &dyn Fn() -> Result<()>,
    mut attempt: impl FnMut(&mut Range<u64>) -> Result<T>,
) -> Result<T> {
    for retry in 1..=2 {
        let error = match attempt(&mut range) {
            Err(error) => error,
            received => return received,
        };
        // The status deliberately omits the raw error, which can contain a redirect URL.
        let Some(stream::Transient(reason)) = error.downcast_ref() else {
            return Err(error);
        };
        status(&format!(
            "Retry {retry}/2: {reason} · {name} bytes {}-{}",
            range.start,
            range.end - 1
        ));
        // Measure elapsed time. A background task can sleep far longer than a tick.
        let until = Instant::now() + Duration::from_secs(retry);
        loop {
            check()?;
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            thread::sleep(TICK.min(left));
        }
    }
    attempt(&mut range)
}

/// Download or resume `spec` into its `.part` file.
fn download(
    spec: &Download<'_>,
    dir: &Path,
    limit: u64,
    observe: &dyn Fn(Option<u64>) -> Result<()>,
) -> Result<()> {
    let partial = dir.join(format!("{}.part", spec.file));
    fs::create_dir_all(dir)?;
    let kept = fs::metadata(&partial).map(|m| m.len()).unwrap_or(0);
    // A corrupt full partial takes disk space but contributes no reusable bytes.
    let offset = if kept < spec.size { kept } else { 0 };
    check_limit(spec, spec.size - offset, limit)?;
    check_space(dir, spec.size.saturating_sub(kept))?;
    observe(Some(offset))?;
    let client = download_client()?;
    status(&format!(
        "{} {}",
        if offset == 0 {
            "Downloading"
        } else {
            "Resuming"
        },
        spec.name,
    ));
    if spec.size - offset > 2 * CHUNK {
        download_ranges(
            client,
            spec,
            &partial,
            offset,
            (CHUNK, CONNECTIONS),
            limit,
            observe,
        )
    } else {
        download_stream(client, spec, &partial, offset, limit, observe)
    }
}

/// Appends the rest of the file from one request, restarting if the server ignores the range.
fn download_stream(
    client: &Client,
    spec: &Download<'_>,
    partial: &Path,
    offset: u64,
    limit: u64,
    observe: &dyn Fn(Option<u64>) -> Result<()>,
) -> Result<()> {
    status(&format!("Connecting to download server for {}", spec.name));
    let check = || observe(None);
    retried(spec.name, offset..spec.size, &check, |rest| {
        let (request, name, size) = (client.get(spec.url), spec.name.to_owned(), spec.size);
        let wanted = rest.clone();
        let (response, start) =
            abandonable(move || stream::open(request, &name, size, wanted), &check)?;
        // An ignored range needs the whole file. Check before giving up the prefix.
        check_limit(spec, spec.size - start, limit)?;
        check()?;
        status(&format!("Receiving {}", spec.name));

        let mut file = resume(partial, start)?;
        stream::write(
            response,
            &mut file,
            spec.name,
            spec.size,
            start,
            |received| {
                rest.start = received;
                observe(Some(received))
            },
        )
    })
}

#[derive(Default)]
struct Chunks {
    ready: BTreeMap<usize, Vec<u8>>,
    written: usize,
    failure: Option<anyhow::Error>,
    ignored_range: bool,
}

/// Downloads the rest of the file in `chunk`-sized ranges over `connections` connections and
/// appends them in order. Connections stay at most two chunks each ahead of the writer.
fn download_ranges(
    client: &Client,
    spec: &Download<'_>,
    partial: &Path,
    offset: u64,
    (chunk, connections): (u64, usize),
    limit: u64,
    observe: &dyn Fn(Option<u64>) -> Result<()>,
) -> Result<()> {
    let count = (spec.size - offset).div_ceil(chunk) as usize;
    let window = 2 * connections;
    status(&format!(
        "Connecting to download server for {} ({} connections)",
        spec.name,
        connections.min(count)
    ));
    let mut file = resume(partial, offset)?;
    let state = Mutex::new(Chunks::default());
    let changed = Condvar::new();
    let next = AtomicUsize::new(0);
    let connected = AtomicBool::new(false);
    thread::scope(|scope| {
        for _ in 0..connections.min(count) {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    if index >= count {
                        return;
                    }
                    let waiting = changed
                        .wait_while(state.lock().expect("download lock"), |chunks| {
                            index >= chunks.written + window && chunks.failure.is_none()
                        })
                        .expect("download lock");
                    if waiting.failure.is_some() {
                        return;
                    }
                    drop(waiting);
                    let start = offset + index as u64 * chunk;
                    let received = range(
                        client,
                        spec,
                        start,
                        (start + chunk).min(spec.size),
                        &|arrived| {
                            connected.fetch_or(arrived, Ordering::Relaxed);
                            let chunks = state.lock().expect("download lock");
                            ensure!(chunks.failure.is_none(), "another connection failed");
                            Ok(())
                        },
                    );
                    let mut chunks = state.lock().expect("download lock");
                    match received {
                        Ok(Some(bytes)) => {
                            chunks.ready.insert(index, bytes);
                        }
                        Ok(None) => {
                            chunks.ignored_range = chunks.failure.is_none() || chunks.ignored_range;
                            chunks.failure.get_or_insert_with(|| {
                                anyhow::anyhow!("{} ignored a ranged request", spec.name)
                            });
                        }
                        Err(error) => {
                            chunks.failure.get_or_insert(error);
                        }
                    }
                    changed.notify_all();
                }
            });
        }
        let mut chunks = state.lock().expect("download lock");
        while chunks.written < count {
            let written = chunks.written;
            let result = if let Some(bytes) = chunks.ready.remove(&written) {
                drop(chunks);
                let appended = file.write_all(&bytes);
                chunks = state.lock().expect("download lock");
                if appended.is_ok() {
                    status(&format!("Receiving {}", spec.name));
                    chunks.written += 1;
                    connected.store(true, Ordering::Relaxed);
                }
                changed.notify_all();
                appended.map_err(Into::into)
            } else if chunks.failure.is_some() {
                break;
            } else {
                chunks = changed.wait_timeout(chunks, TICK).expect("download lock").0;
                Ok(())
            };
            let kept = (offset + chunks.written as u64 * chunk).min(spec.size);
            drop(chunks);
            // The first bytes of a chunk already show that the server is back.
            let result =
                result.and_then(|()| observe(connected.load(Ordering::Relaxed).then_some(kept)));
            chunks = state.lock().expect("download lock");
            if let Err(error) = result {
                chunks.ignored_range = false;
                chunks.failure = Some(error);
                changed.notify_all();
                break;
            }
        }
    });
    file.sync_all()?;
    drop(file);
    let chunks = state.into_inner().expect("download lock");
    match chunks.failure {
        None => Ok(()),
        Some(_) if chunks.ignored_range && chunks.written == 0 => {
            observe(None)?;
            download_stream(client, spec, partial, offset, limit, observe)
        }
        Some(error) => Err(error.context(format!(
            "Download interrupted; run again to resume {}",
            spec.name
        ))),
    }
}

/// Bytes `start..end` of the file, or None if the server answered with the whole file. While it
/// waits, `check` gets whether any of them arrived, and its error ends the download.
fn range(
    client: &Client,
    spec: &Download<'_>,
    start: u64,
    end: u64,
    check: &dyn Fn(bool) -> Result<()>,
) -> Result<Option<Vec<u8>>> {
    let mut kept = Vec::with_capacity((end - start) as usize);
    // A dropped connection is retried, since one failure would otherwise stop all connections.
    retried(spec.name, start..end, &|| check(false), |rest| {
        let (request, name, size) = (client.get(spec.url), spec.name.to_owned(), spec.size);
        let (wanted, mut bytes) = (rest.clone(), std::mem::take(&mut kept));
        let arrived = Arc::new(AtomicBool::new(false));
        let flag = Arc::downgrade(&arrived);
        let shown = Cell::new(false);
        let (bytes, ranged) = abandonable(
            move || {
                let ranged = receive(request, &name, size, wanted, &mut bytes, flag);
                Ok((bytes, ranged))
            },
            &|| {
                let arrived = arrived.load(Ordering::Relaxed);
                if arrived && !shown.replace(true) {
                    status(&format!("Receiving {}", spec.name));
                }
                check(arrived)
            },
        )?;
        rest.start = start + bytes.len() as u64;
        kept = bytes;
        Ok(ranged?.then(|| std::mem::take(&mut kept)))
    })
}

/// Appends `range` of the file to `bytes`, also on failure as far as it arrived. Returns false if
/// the server answered with the whole file.
fn receive(
    request: RequestBuilder,
    name: &str,
    size: u64,
    range: Range<u64>,
    bytes: &mut Vec<u8>,
    arrived: Weak<AtomicBool>,
) -> Result<bool> {
    let left = range.end - range.start;
    let expected = bytes.len() as u64 + left;
    let (response, _) = stream::open(request, name, size, range)?;
    if response.status() == StatusCode::OK {
        return Ok(false);
    }
    let mut body = response.take(left + 1);
    loop {
        match body.by_ref().take(16 << 10).read_to_end(bytes) {
            Ok(0) => break,
            Ok(_) => {
                // Nobody waits for an abandoned request.
                let arrived = arrived.upgrade().context("abandoned")?;
                arrived.store(true, Ordering::Relaxed);
            }
            // Nothing is left to resume. The digest decides.
            Err(_) if bytes.len() as u64 >= expected => break,
            Err(error) => return Err(stream::interrupted(error)),
        }
    }
    let received = bytes.len() as u64;
    if received < expected {
        return Err(stream::interrupted(io::ErrorKind::UnexpectedEof.into()));
    }
    ensure!(received == expected, "unexpected chunk size");
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::activity::{Activity, Source};
    use std::{
        io::BufRead,
        net::TcpListener,
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
        thread,
    };

    #[test]
    fn cancellation_interrupts_a_silent_request() {
        let (_send, answer) = mpsc::channel::<()>();
        let error = abandonable(
            move || Ok(answer.recv_timeout(Duration::from_secs(2))?),
            &|| Err(crate::Cancelled.into()),
        )
        .unwrap_err();
        assert!(error.is::<crate::Cancelled>());
    }

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "boubou-assets-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn serve(response: &'static str) -> (String, thread::JoinHandle<String>) {
        serve_sequence(&[response])
    }

    use crate::test_support::serve_sequence;
    fn spec<'a>(url: &'a str, hash: &'a str) -> Download<'a> {
        Download {
            name: "weights",
            file: "weights",
            url,
            size: 6,
            sha256: hash,
        }
    }

    fn fetch(spec: &Download<'_>, dir: &Path, offline: bool) -> Result<File> {
        let network = (!offline).then_some(u64::MAX);
        fetch_observed(spec, dir, network, None, &|_| Ok(()))
    }

    fn contents(mut file: File) -> Vec<u8> {
        let mut data = Vec::new();
        file.read_to_end(&mut data).unwrap();
        data
    }

    #[test]
    fn verification_reports_to_the_cli_without_an_operation() -> Result<()> {
        // The listener is process-wide.
        if crate::test_support::passed_alone() {
            return Ok(());
        }
        static MESSAGE: OnceLock<String> = OnceLock::new();
        listen(|text| {
            let _ = MESSAGE.set(text.to_owned());
        });
        let dir = TestDir::new();
        fs::write(dir.0.join("weights"), b"abcdef")?;
        fetch(&spec("", &sha256(&b"abcdef"[..])?), &dir.0, true)?;
        assert_eq!(MESSAGE.get().map(String::as_str), Some("Verifying weights"));
        Ok(())
    }

    #[test]
    fn independent_downloads_share_only_the_removal_lock() -> Result<()> {
        if crate::test_support::passed_alone() {
            return Ok(());
        }
        let root = TestDir::new();
        let stop = || Err(crate::Cancelled.into());
        let first = preparation(&root.0, "one", &stop)?;
        let second = preparation(&root.0, "two", &stop)?;
        assert!(
            preparation(&root.0, "one", &stop)
                .unwrap_err()
                .is::<crate::Cancelled>()
        );
        assert!(preparation_lock(&root.0).is_err());
        drop(first);
        drop(preparation(&root.0, "one", &stop)?);
        assert!(preparation_lock(&root.0).is_err());
        drop(second);
        drop(preparation_lock(&root.0)?);
        Ok(())
    }

    #[test]
    fn a_waiter_reuses_a_verified_copy_without_sharing_writes() -> Result<()> {
        if crate::test_support::passed_alone() {
            return Ok(());
        }
        let dir = TestDir::new();
        let api = dir.0.join("api");
        let desktop = dir.0.join("desktop");
        let digest = sha256(&b"abcdef"[..])?;
        let spec = spec("", &digest);
        for (source, target) in [(&api, &desktop), (&desktop, &api)] {
            let first = preparation_lock(&api)?;
            assert!(matches!(
                preparation_lock(&api).unwrap_err().downcast_ref(),
                Some(crate::Unavailable::Busy)
            ));
            assert!(
                preparation(&api, &digest, &|| Err(crate::Cancelled.into()))
                    .unwrap_err()
                    .is::<crate::Cancelled>()
            );
            fs::write(source.join("weights"), b"abcdef")?;
            drop(first);
            let _second = preparation_lock(&api)?;
            let read = || {
                fetch_observed(
                    &spec,
                    target,
                    None,
                    verified(&source.join("weights"), &spec, &|| Ok(()))?
                        .as_mut()
                        .map(|file| file as &mut dyn Read),
                    &|_| Ok(()),
                )
            };
            let copy = read()?;
            fs::write(source.join("weights"), b"broken")?;
            assert_eq!(contents(copy), b"abcdef");
            fs::remove_file(target.join("weights"))?;
            assert!(read().is_err());
        }
        Ok(())
    }

    /// Serves `body` with byte ranges on any number of connections. With `fail_from`, ranges
    /// starting there or later fail; with `ignore_ranges`, every answer is the whole body.
    fn serve_ranges(body: &'static [u8], fail_from: Option<u64>, ignore_ranges: bool) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/weights", listener.local_addr().unwrap());
        thread::spawn(move || {
            for socket in listener.incoming() {
                let mut socket = socket.unwrap();
                thread::spawn(move || {
                    let mut reader = std::io::BufReader::new(socket.try_clone().unwrap());
                    let mut range = None;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                            break;
                        }
                        if let Some(bytes) = line.to_lowercase().strip_prefix("range: bytes=") {
                            let (start, end) = bytes.trim().split_once('-').unwrap();
                            range = Some((
                                start.parse::<usize>().unwrap(),
                                end.parse::<usize>().unwrap(),
                            ));
                        }
                    }
                    let head = match range {
                        Some((start, _)) if fail_from.is_some_and(|from| start as u64 >= from) => {
                            "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned()
                        }
                        Some((start, end)) if !ignore_ranges => format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {start}-{end}/{}\r\nConnection: close\r\n\r\n",
                            end + 1 - start,
                            body.len()
                        ),
                        _ => format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()),
                    };
                    let payload = match range {
                        _ if head.starts_with("HTTP/1.1 500") => &[][..],
                        Some((start, end)) if !ignore_ranges => &body[start..=end],
                        _ => body,
                    };
                    let _ = socket.write_all(head.as_bytes());
                    let _ = socket.write_all(payload);
                });
            }
        });
        url
    }

    fn ranged(dir: &TestDir, url: &str, offset: u64, hash: &str) -> Result<Vec<u8>> {
        let spec = Download {
            name: "weights",
            file: "weights",
            url,
            size: 100,
            sha256: hash,
        };
        let client = Client::builder().no_proxy().build()?;
        let partial = dir.0.join("weights.part");
        download_ranges(&client, &spec, &partial, offset, (7, 3), u64::MAX, &|_| {
            Ok(())
        })?;
        Ok(fs::read(partial)?)
    }

    #[test]
    fn ranged_download_appends_chunks_in_order_and_resumes() {
        static BODY: [u8; 100] = {
            let mut body = [0; 100];
            let mut i = 0;
            while i < 100 {
                body[i] = i as u8;
                i += 1;
            }
            body
        };
        let dir = TestDir::new();
        let hash = sha256(&BODY[..]).unwrap();
        assert_eq!(
            ranged(&dir, &serve_ranges(&BODY, None, false), 0, &hash).unwrap(),
            BODY
        );

        // A failed range stops every connection; the partial keeps only whole chunks before it.
        fs::remove_file(dir.0.join("weights.part")).unwrap();
        let error = ranged(&dir, &serve_ranges(&BODY, Some(35), false), 0, &hash).unwrap_err();
        assert!(
            error.to_string().contains("run again to resume"),
            "{error:#}"
        );
        let kept = fs::read(dir.0.join("weights.part")).unwrap();
        assert!(kept.len() <= 35 && kept.len().is_multiple_of(7) && kept == BODY[..kept.len()]);
        let resumed = ranged(
            &dir,
            &serve_ranges(&BODY, None, false),
            kept.len() as u64,
            &hash,
        );
        assert_eq!(resumed.unwrap(), BODY);

        // A server without ranges is read as one stream.
        fs::remove_file(dir.0.join("weights.part")).unwrap();
        assert_eq!(
            ranged(&dir, &serve_ranges(&BODY, None, true), 0, &hash).unwrap(),
            BODY
        );
    }

    #[test]
    fn pausing_a_transfer_keeps_only_the_contiguous_prefix() {
        let dir = TestDir::new();
        let path = dir.0.join("weights.part");
        let body = b"fourfive";
        let url = serve_ranges(body, None, false);
        let hash = sha256(&body[..]).unwrap();
        let spec = Download {
            name: "weights",
            file: "weights",
            url: &url,
            size: 8,
            sha256: &hash,
        };
        let client = Client::builder().no_proxy().build().unwrap();
        let result = download_ranges(&client, &spec, &path, 0, (4, 2), 8, &|n| {
            ensure!(n.is_none_or(|n| n < 4), "Paused");
            Ok(())
        });
        assert!(result.is_err());
        assert_eq!(fs::read(&path).unwrap(), b"four");
    }

    #[test]
    fn ranged_download_retries_transient_failure_and_keeps_its_attempt_limit() {
        const FAILED: &str =
            "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        const RECEIVED: &str = "HTTP/1.1 206 Partial Content\r\nContent-Length: 6\r\nContent-Range: bytes 0-5/6\r\nConnection: close\r\n\r\nabcdef";
        let dir = TestDir::new();
        let client = Client::builder().no_proxy().build().unwrap();
        let hash = sha256(&b"abcdef"[..]).unwrap();
        let partial = dir.0.join("weights.part");
        let (url, worker) = serve_sequence(&[FAILED, RECEIVED]);
        download_ranges(&client, &spec(&url, &hash), &partial, 0, (6, 1), 6, &|_| {
            Ok(())
        })
        .unwrap();
        assert_eq!(fs::read(&partial).unwrap(), b"abcdef");
        assert_eq!(worker.join().unwrap().matches("GET /weights ").count(), 2);

        let (url, worker) = serve_sequence(&[FAILED; 3]);
        let error = download_ranges(
            &client,
            &spec(&url, &hash),
            &partial,
            0,
            (6, 1),
            6,
            &|kept| {
                assert!(kept.is_none());
                Ok(())
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("run again to resume"));
        assert_eq!(worker.join().unwrap().matches("GET /weights ").count(), 3);
        assert_eq!(fs::read(&partial).unwrap(), b"");
    }

    #[test]
    fn a_short_range_requests_only_its_missing_suffix_within_the_attempt_limit() {
        const FIRST: &str = "HTTP/1.1 206 Partial Content\r\nContent-Length: 3\r\nContent-Range: bytes 0-2/6\r\nConnection: close\r\n\r\nabc";
        const SHORT: &str = "HTTP/1.1 206 Partial Content\r\nContent-Length: 3\r\nContent-Range: bytes 3-5/6\r\nConnection: close\r\n\r\nd";
        // Without a length, only the byte count shows that the body is short.
        const MORE: &str = "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 4-5/6\r\nConnection: close\r\n\r\ne";
        // The connection drops after the last byte but before the end of the body.
        const REST: &str = "HTTP/1.1 206 Partial Content\r\nTransfer-Encoding: chunked\r\nContent-Range: bytes 5-5/6\r\nConnection: close\r\n\r\n1\r\nf\r\n";
        const NONE: &str = "HTTP/1.1 206 Partial Content\r\nContent-Length: 1\r\nContent-Range: bytes 5-5/6\r\nConnection: close\r\n\r\n";
        let client = Client::builder().no_proxy().build().unwrap();
        for (last, complete) in [(REST, true), (NONE, false)] {
            let dir = TestDir::new();
            let partial = dir.0.join("weights.part");
            let (url, worker) = serve_sequence(&[FIRST, SHORT, MORE, last]);
            let spec = spec(&url, "unused");
            let result = download_ranges(&client, &spec, &partial, 0, (3, 1), 6, &|_| Ok(()));
            let requests = worker.join().unwrap().to_lowercase();
            for range in ["0-2", "3-5", "4-5", "5-5"] {
                let header = format!("range: bytes={range}\r\n");
                assert_eq!(requests.matches(&header).count(), 1, "{requests}");
            }
            if complete {
                result.unwrap();
                assert_eq!(fs::read(&partial).unwrap(), b"abcdef");
            } else {
                assert!(result.unwrap_err().is::<io::Error>());
                assert_eq!(fs::read(&partial).unwrap(), b"abc");
            }
        }
    }

    #[test]
    fn a_short_range_that_loses_its_range_needs_approval_for_the_whole_file() {
        const SHORT: &str = "HTTP/1.1 206 Partial Content\r\nContent-Length: 3\r\nContent-Range: bytes 3-5/6\r\nConnection: close\r\n\r\nd";
        const WHOLE: &str =
            "HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nabcdef";
        let dir = TestDir::new();
        let partial = dir.0.join("weights.part");
        let client = Client::builder().no_proxy().build().unwrap();
        for (limit, kept) in [(3, "abc"), (6, "abcdef")] {
            fs::write(&partial, b"abc").unwrap();
            let (url, worker) = serve_sequence(&[SHORT, WHOLE, WHOLE]);
            let spec = spec(&url, "unused");
            let result = download_ranges(&client, &spec, &partial, 3, (3, 1), limit, &|_| Ok(()));
            match result {
                Ok(()) => assert_eq!(limit, 6),
                Err(error) => assert!(
                    limit == 3 && error.is::<crate::models::cache::Recheck>(),
                    "{error:#}"
                ),
            }
            assert_eq!(fs::read(&partial).unwrap(), kept.as_bytes());
            worker.join().unwrap();
        }
    }

    #[test]
    fn sequential_files_reuse_one_http_connection() {
        let dir = TestDir::new();
        let hash = sha256(&b"abcdef"[..]).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/weights", listener.local_addr().unwrap());
        let worker = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            for _ in 0..2 {
                let mut reader = std::io::BufReader::new(&mut socket);
                loop {
                    let mut line = String::new();
                    assert_ne!(
                        reader.read_line(&mut line).unwrap(),
                        0,
                        "connection must stay open"
                    );
                    if line == "\r\n" {
                        break;
                    }
                }
                socket
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nabcdef")
                    .unwrap();
            }
        });
        for name in ["first", "second"] {
            let spec = Download {
                name,
                file: name,
                ..spec(&url, &hash)
            };
            assert_eq!(contents(fetch(&spec, &dir.0, false).unwrap()), b"abcdef");
        }
        worker.join().unwrap();
    }

    #[test]
    fn sha256_is_lowercase_hex() {
        assert_eq!(
            sha256(&b"abc"[..]).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn resumes_partial_and_publishes_only_verified_bytes() {
        let dir = TestDir::new();
        fs::write(dir.0.join("weights.part"), b"abc").unwrap();
        let hash = sha256(&b"abcdef"[..]).unwrap();
        let (url, worker) = serve(
            "HTTP/1.1 206 Partial Content\r\nContent-Length: 3\r\nContent-Range: bytes 3-5/6\r\nConnection: close\r\n\r\ndef",
        );
        let file = fetch(&spec(&url, &hash), &dir.0, false).unwrap();
        assert_eq!(contents(file), b"abcdef");
        assert!(!dir.0.join("weights.part").exists());
        assert!(
            worker
                .join()
                .unwrap()
                .to_lowercase()
                .contains("range: bytes=3-")
        );
    }

    #[test]
    fn restarts_when_server_ignores_range() {
        let dir = TestDir::new();
        fs::write(dir.0.join("weights.part"), b"abc").unwrap();
        let hash = sha256(&b"abcdef"[..]).unwrap();
        let (url, worker) =
            serve("HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nabcdef");
        let file = fetch(&spec(&url, &hash), &dir.0, false).unwrap();
        assert_eq!(contents(file), b"abcdef");
        worker.join().unwrap();
    }

    #[test]
    fn an_approved_download_never_exceeds_its_amount_or_loses_its_prefix() {
        const WHOLE: &str =
            "HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nabcdef";
        let dir = TestDir::new();
        let partial = dir.0.join("weights.part");
        let hash = sha256(&b"abcdef"[..]).unwrap();
        let approved = |url: &str, bytes| {
            fetch_observed(&spec(url, &hash), &dir.0, Some(bytes), None, &|_| Ok(()))
        };
        let refused = |url: &str, bytes| {
            let error = approved(url, bytes).unwrap_err();
            let reason = error.downcast_ref::<crate::models::cache::Recheck>();
            let reason = reason.expect("a new estimate");
            assert_eq!(reason.digest, hash);
            reason.bytes
        };
        // A shorter prefix or a corrupt full partial needs more before any request.
        for (body, needed) in [(b"a".as_slice(), 5), (b"badbad".as_slice(), 6)] {
            fs::write(&partial, body).unwrap();
            assert_eq!(refused("http://127.0.0.1:1", 3), needed);
            assert_eq!(fs::read(&partial).unwrap(), body);
        }
        // The server ignores the range. One approval of the whole file is enough.
        fs::write(&partial, b"abc").unwrap();
        let (url, worker) = serve_sequence(&[WHOLE; 2]);
        assert_eq!(refused(&url, 3), 6);
        assert_eq!(fs::read(&partial).unwrap(), b"abc");
        assert_eq!(contents(approved(&url, 6).unwrap()), b"abcdef");
        worker.join().unwrap();
    }

    #[test]
    fn a_waiter_resumes_after_other_consumers_cancel() -> Result<()> {
        if crate::test_support::passed_alone() {
            return Ok(());
        }
        let dir = TestDir::new();
        let hash = sha256(&b"abcdef"[..])?;
        let (url, server) = serve_sequence(&[
            "HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nabc",
            "HTTP/1.1 206 Partial Content\r\nContent-Length: 3\r\nContent-Range: bytes 3-5/6\r\nConnection: close\r\n\r\ndef",
        ]);
        let spec = spec(&url, &hash);
        let stop = || Err(crate::Cancelled.into());
        let writer = preparation(&dir.0, &hash, &stop)?;
        let error = fetch_observed(&spec, &dir.0, Some(6), None, &|received| {
            if received == Some(0) {
                // Withdrawing a waiter leaves this transfer running.
                let waiter = preparation(&dir.0, &hash, &stop).unwrap_err();
                assert!(waiter.is::<crate::Cancelled>());
            }
            ensure!(received != Some(3), crate::Cancelled);
            Ok(())
        })
        .unwrap_err();
        assert!(error.is::<crate::Cancelled>());

        let (waiting, blocked) = mpsc::channel();
        let file = thread::scope(|scope| {
            let next = scope.spawn(|| {
                let _lock = preparation(&dir.0, &hash, &|| {
                    waiting.send(())?;
                    Ok(())
                })?;
                fetch_observed(&spec, &dir.0, Some(3), None, &|_| Ok(()))
            });
            blocked.recv_timeout(Duration::from_secs(5)).unwrap();
            drop(writer);
            next.join().unwrap()
        })?;
        assert_eq!(contents(file), b"abcdef");
        let requests = server.join().unwrap().to_lowercase();
        assert_eq!(requests.matches("get /weights ").count(), 2);
        assert!(requests.contains("range: bytes=3-"));
        Ok(())
    }

    #[test]
    fn refuses_inconsistent_range_without_destroying_partial() {
        let dir = TestDir::new();
        fs::write(dir.0.join("weights.part"), b"abc").unwrap();
        let hash = sha256(&b"abcdef"[..]).unwrap();
        let (url, worker) = serve(
            "HTTP/1.1 206 Partial Content\r\nContent-Length: 3\r\nContent-Range: bytes 0-2/6\r\nConnection: close\r\n\r\nabc",
        );
        assert!(fetch(&spec(&url, &hash), &dir.0, false).is_err());
        assert_eq!(fs::read(dir.0.join("weights.part")).unwrap(), b"abc");
        assert!(!dir.0.join("weights").exists());
        worker.join().unwrap();
    }

    #[test]
    fn offline_checks_hash_and_never_connects() {
        let dir = TestDir::new();
        let hash = sha256(&b"abcdef"[..]).unwrap();
        let spec = spec("http://127.0.0.1:1/must-not-connect", &hash);
        assert!(
            fetch(&spec, &dir.0, true)
                .unwrap_err()
                .to_string()
                .contains("offline mode")
        );
        fs::write(dir.0.join("weights"), b"badbad").unwrap();
        assert!(
            fetch(&spec, &dir.0, true)
                .unwrap_err()
                .to_string()
                .contains("offline mode")
        );
        let partial = dir.0.join("weights.part");
        for body in [b"badbad".as_slice(), b"abc".as_slice()] {
            fs::write(&partial, body).unwrap();
            assert!(
                fetch(&spec, &dir.0, true)
                    .unwrap_err()
                    .to_string()
                    .contains("offline mode")
            );
            assert_eq!(fs::read(&partial).unwrap(), body);
        }
        fs::write(dir.0.join("weights"), b"abcdef").unwrap();
        assert_eq!(contents(fetch(&spec, &dir.0, true).unwrap()), b"abcdef");
        assert_eq!(fs::read(partial).unwrap(), b"abc");
    }

    #[test]
    fn recovers_complete_partial_without_network() {
        let dir = TestDir::new();
        fs::write(dir.0.join("weights"), b"badbad").unwrap();
        fs::write(dir.0.join("weights.part"), b"abcdef").unwrap();
        let hash = sha256(&b"abcdef"[..]).unwrap();
        let activity = Activity::default();
        let operation = activity.admit(Source::Http, None).unwrap();
        let file = operation
            .run(|| fetch(&spec("http://127.0.0.1:1", &hash), &dir.0, true))
            .unwrap();
        assert_eq!(contents(file), b"abcdef");
        let entry = &activity.snapshot().entries[0];
        assert_eq!((entry.active, entry.phase), (false, Phase::Verifying));
    }

    #[test]
    fn does_not_install_corrupted_download() {
        let dir = TestDir::new();
        let hash = sha256(&b"abcdef"[..]).unwrap();
        let (url, worker) =
            serve("HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nabcdeg");
        assert!(
            fetch(&spec(&url, &hash), &dir.0, false)
                .unwrap_err()
                .is::<VerificationFailed>()
        );
        assert!(!dir.0.join("weights").exists());
        worker.join().unwrap();
    }

    #[test]
    fn insufficient_disk_space_rejects_before_contacting_the_server() {
        let dir = TestDir::new();
        let huge = Download {
            size: u64::MAX,
            ..spec("invalid", "unused")
        };
        assert!(fetch(&huge, &dir.0, false).unwrap_err().is::<NoSpace>());
        assert!(!dir.0.join("weights.part").exists());
    }

    #[test]
    fn cancellation_interrupts_verification_before_the_next_block() {
        let mut bytes = std::io::repeat(0).take(4 << 20);
        let started = Cell::new(false);
        let result = hash(&mut bytes, &|| {
            ensure!(!started.replace(true), crate::Cancelled);
            Ok(())
        });
        assert!(result.unwrap_err().is::<crate::Cancelled>());
        assert_eq!(bytes.limit(), 3 << 20);
    }

    #[test]
    fn cancellation_during_a_silent_body_releases_the_partial() -> Result<()> {
        if crate::test_support::passed_alone() {
            return Ok(());
        }
        let dir = TestDir::new();
        let hash = sha256(&b"abcdef"[..])?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let url = format!("http://{}/weights", listener.local_addr()?);
        let (release, pause) = mpsc::channel::<()>();
        let worker = thread::spawn(move || -> Result<()> {
            let (mut socket, _) = listener.accept()?;
            let mut request = std::io::BufReader::new(&socket);
            while request.read_line(&mut String::new())? > 2 {}
            socket.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nabc",
            )?;
            let _ = pause.recv_timeout(Duration::from_secs(5));
            let _ = socket.write_all(b"def");
            Ok(())
        });
        let paused = Cell::new(false);
        let error = fetch_observed(&spec(&url, &hash), &dir.0, Some(6), None, &|received| {
            if received == Some(3) && paused.replace(true) {
                return Err(crate::Cancelled.into());
            }
            Ok(())
        })
        .unwrap_err();
        assert!(error.is::<crate::Cancelled>());
        let partial = dir.0.join("weights.part");
        assert_eq!(fs::read(&partial)?, b"abc");
        fs::rename(&partial, dir.0.join("resuming"))?;
        release.send(())?;
        worker.join().unwrap()?;
        assert!(!partial.exists() && !dir.0.join("weights").exists());
        Ok(())
    }

    #[test]
    fn a_dropped_body_resumes_at_its_offset_within_the_attempt_limit() {
        const HEAD: &str = "HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nabc";
        // Without a length, only the byte count shows that the body is short.
        const MORE: &str = "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 3-5/6\r\nConnection: close\r\n\r\nd";
        // The connection drops after the last byte but before the end of the body.
        const REST: &str = "HTTP/1.1 206 Partial Content\r\nTransfer-Encoding: chunked\r\nContent-Range: bytes 4-5/6\r\nConnection: close\r\n\r\n2\r\nef\r\n";
        const NONE: &str = "HTTP/1.1 206 Partial Content\r\nContent-Length: 2\r\nContent-Range: bytes 4-5/6\r\nConnection: close\r\n\r\n";
        let hash = sha256(&b"abcdef"[..]).unwrap();
        for (last, complete) in [(REST, true), (NONE, false)] {
            let dir = TestDir::new();
            let (url, worker) = serve_sequence(&[HEAD, MORE, last]);
            let progress = std::cell::RefCell::new(Vec::new());
            let result = fetch_observed(&spec(&url, &hash), &dir.0, Some(6), None, &|received| {
                progress.borrow_mut().extend(received);
                Ok(())
            });
            assert!(progress.borrow().is_sorted());
            let requests = worker.join().unwrap().to_lowercase();
            assert_eq!(requests.matches("get /weights ").count(), 3);
            for range in ["range: bytes=3-5\r\n", "range: bytes=4-5\r\n"] {
                assert!(requests.contains(range), "{requests}");
            }
            if complete {
                assert_eq!(contents(result.unwrap()), b"abcdef");
            } else {
                assert!(result.unwrap_err().is::<io::Error>());
                assert_eq!(fs::read(dir.0.join("weights.part")).unwrap(), b"abcd");
                assert!(!dir.0.join("weights").exists());
            }
        }
    }

    #[test]
    fn a_retry_that_loses_its_range_needs_approval_for_the_whole_file() {
        let dir = TestDir::new();
        let partial = dir.0.join("weights.part");
        fs::write(&partial, b"abc").unwrap();
        let hash = sha256(&b"abcdef"[..]).unwrap();
        let (url, worker) = serve_sequence(&[
            "HTTP/1.1 206 Partial Content\r\nContent-Length: 3\r\nContent-Range: bytes 3-5/6\r\nConnection: close\r\n\r\nd",
            "HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nabcdef",
        ]);
        let error =
            fetch_observed(&spec(&url, &hash), &dir.0, Some(3), None, &|_| Ok(())).unwrap_err();
        assert!(error.is::<crate::models::cache::Recheck>());
        assert_eq!(fs::read(&partial).unwrap(), b"abcd");
        worker.join().unwrap();
    }

    #[test]
    fn retry_backoff_includes_time_spent_in_the_progress_check() -> Result<()> {
        let checks = Cell::new(0);
        let check = || {
            if checks.get() == 0 {
                thread::sleep(Duration::from_secs(1) + TICK);
            }
            checks.set(checks.get() + 1);
            Ok(())
        };
        let mut attempts = 0;
        retried("weights", 0..1, &check, |_| {
            attempts += 1;
            if attempts == 1 {
                return Err(stream::Transient("disconnected").into());
            }
            Ok(())
        })?;
        assert_eq!(attempts, 2);
        // The first check spans the entire delay. No more polling is needed.
        assert_eq!(checks.get(), 1);
        Ok(())
    }

    #[test]
    fn permanent_refusals_and_cancelled_waits_are_not_retried() {
        let dir = TestDir::new();
        let partial = dir.0.join("weights.part");
        let client = Client::builder().no_proxy().build().unwrap();
        for (answer, cancel) in [
            (
                "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                false,
            ),
            (
                "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                false,
            ),
            (
                "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                true,
            ),
        ] {
            for ranged in [false, true] {
                let (url, server) = serve(answer);
                let spec = spec(&url, "unused");
                let observe = |_| {
                    ensure!(!cancel || !server.is_finished(), crate::Cancelled);
                    Ok(())
                };
                let error = if ranged {
                    download_ranges(&client, &spec, &partial, 0, (6, 1), 6, &observe)
                } else {
                    download_stream(&client, &spec, &partial, 0, 6, &observe)
                }
                .unwrap_err();
                assert_eq!(error.is::<crate::Cancelled>(), cancel, "{error:#}");
                if !cancel {
                    // A retry would see a refused connection instead of the original status.
                    assert!(format!("{error:#}").contains(&answer[9..12]), "{error:#}");
                }
                server.join().unwrap();
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_full_drive_preserves_the_storage_error() {
        let (url, worker) =
            serve("HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nabcdef");
        let mut full = File::options().write(true).open("/dev/full").unwrap();
        let response = download_client().unwrap().get(&url).send().unwrap();
        let error = stream::write(response, &mut full, "weights", 6, 0, |_| Ok(())).unwrap_err();
        let kind = error.downcast_ref::<std::io::Error>().unwrap().kind();
        assert_eq!(kind, std::io::ErrorKind::StorageFull);
        worker.join().unwrap();
    }
}
