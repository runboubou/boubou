//! Fetch a pinned file, or a range of it, into a working file that a later job can resume.
use super::{NoSpace, open_file};
use anyhow::{Context, Error, Result, ensure};
use reqwest::{
    StatusCode,
    blocking::{Client, Response},
    header::{ETAG, HeaderValue, IF_RANGE},
};
use std::{
    array,
    fs::File,
    io::{self, ErrorKind, Read, Seek, SeekFrom, Write},
    ops::Range,
    path::Path,
    thread,
    time::Duration,
};

#[path = "../../../assets/stream.rs"]
mod stream;

/// A connection that sends nothing for this long is lost.
pub(super) const STALL: Duration = Duration::from_secs(30);

// Tests do not wait.
const STEP: Duration = Duration::from_millis(if cfg!(test) { 0 } else { 100 });

type Retries = array::IntoIter<u32, 5>;

/// The seconds to wait before each new try.
pub(super) fn retries() -> Retries {
    [2, 4, 8, 16, 32].into_iter()
}

// Never truncate or append to a pre-existing file before checking it for
// links, aliases and non-local attributes just as we do for installed files.
pub(super) fn work_file(path: &Path) -> Result<File> {
    match File::create_new(path) {
        Ok(file) => Ok(file),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => open_file(path, true),
        Err(error) => Err(error.into()),
    }
}

/// Locks the file `path` until the returned handle closes. `busy` says that another job has it.
pub(super) fn lock(path: &Path, busy: &'static str) -> Result<File> {
    let file = work_file(path).map_err(|error| {
        // Windows already refuses to open it: ERROR_SHARING_VIOLATION.
        let code = error
            .downcast_ref::<io::Error>()
            .and_then(io::Error::raw_os_error);
        if cfg!(windows) && code == Some(32) {
            error.context(busy)
        } else {
            error
        }
    })?;
    file.try_lock().context(busy)?;
    Ok(file)
}

fn strong(tag: &HeaderValue) -> bool {
    let bytes = tag.as_bytes();
    (2..=256).contains(&bytes.len()) && bytes.starts_with(b"\"") && bytes.ends_with(b"\"")
}

/// Whether the connection failed, and not the server, the drive or anything else. An interrupted
/// body is an `io::Error` that holds reqwest's error.
pub(crate) fn disconnected(error: &Error) -> bool {
    let cause = error.downcast_ref().and_then(io::Error::get_ref);
    error.is::<reqwest::Error>() || cause.is_some_and(|cause| cause.is::<reqwest::Error>())
}

// A full or failing drive does not recover by itself.
fn drive_failed(error: &Error) -> bool {
    error.is::<io::Error>() && !disconnected(error)
}

/// The bytes `range` of a file with `size` bytes. `name` is also the working file's name.
pub(super) struct Item<'a> {
    pub url: String,
    pub name: &'a str,
    pub size: u64,
    pub range: Range<u64>,
}

impl Item<'_> {
    pub(super) fn len(&self) -> u64 {
        self.range.end - self.range.start
    }
}

pub(super) struct Transfer<'a> {
    client: Client,
    /// Holds the working files.
    staging: &'a Path,
    check: &'a dyn Fn() -> Result<()>,
    waits: Retries,
}

impl<'a> Transfer<'a> {
    pub(super) fn new(
        staging: &'a Path,
        check: &'a dyn Fn() -> Result<()>,
        stall: Duration,
    ) -> Result<Self> {
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(15))
            // Not for a whole file: the wait for the headers and for each read starts anew.
            .timeout(stall);
        #[cfg(test)]
        let client = client.no_proxy();
        Ok(Self {
            // Tests of a debug build use a server on this machine.
            client: client
                .https_only(!cfg!(any(test, debug_assertions)))
                .build()?,
            staging,
            check,
            waits: retries(),
        })
    }

    /// Allows the next file as many new tries as the first.
    pub(super) fn renew(&mut self) {
        self.waits = retries();
    }

    /// Completes the working file `part`, unless it is `valid` already. False means that the
    /// server's bytes are not. The job still writes `needed` bytes, this item's included.
    pub(super) fn obtain(
        &mut self,
        item: &Item,
        part: &mut File,
        needed: u64,
        valid: &mut dyn FnMut(&mut File) -> Result<bool>,
        progress: &dyn Fn(u64),
    ) -> Result<bool> {
        if valid(part)? {
            return Ok(true);
        }
        while let Err(error) = self.fetch(item, part, &|bytes| {
            (self.check)()?;
            progress(bytes);
            Ok(())
        }) {
            if drive_failed(&error) {
                let needed = needed - part.metadata()?.len().min(item.len());
                return Err(explain(error, self.staging, needed));
            }
            let Some(seconds) = self.waits.next() else {
                return Err(error);
            };
            pause(seconds, self.check)?;
        }
        valid(part)
    }

    fn fetch(
        &self,
        item: &Item,
        part: &mut File,
        observe: &dyn Fn(u64) -> Result<()>,
    ) -> Result<()> {
        let mut validator = work_file(&self.staging.join(format!("{}.etag", item.name)))?;
        let mut bytes = Vec::new();
        Read::by_ref(&mut validator)
            .take(257)
            .read_to_end(&mut bytes)?;
        let previous = HeaderValue::from_bytes(&bytes).ok().filter(strong);
        let received = part.metadata()?.len();
        let resume = previous
            .as_ref()
            .filter(|_| received > 0 && received < item.len());
        let whole = item.range == (0..item.size);
        let open = |skip| -> Result<(Response, u64)> {
            let mut request = self.client.get(&item.url);
            if let Some(tag) = resume.filter(|_| skip > 0) {
                request = request.header(IF_RANGE, tag);
            }
            let range = item.range.start + skip..item.range.end;
            stream::open(request, item.name, item.size, range)
        };
        let mut offset = if resume.is_some() { received } else { 0 };
        let (mut response, _) = open(offset)?;
        let mut partial = response.status() == StatusCode::PARTIAL_CONTENT;
        // Some origins ignore If-Range even when returning 206. Do not combine
        // bytes from two revisions. A 200 already contains the complete object.
        if offset > 0 && (!partial || response.headers().get(ETAG) != resume) {
            if partial || !whole {
                drop(response);
                observe(offset)?;
                (response, _) = open(0)?;
                partial = response.status() == StatusCode::PARTIAL_CONTENT;
            }
            offset = 0;
        }
        ensure!(
            whole || partial,
            "The server of {} does not send ranges.",
            item.name
        );
        observe(offset)?;
        if offset == 0 {
            part.set_len(0)?;
            validator.rewind()?;
            validator.set_len(0)?;
            if let Some(tag) = response.headers().get(ETAG).filter(|tag| strong(tag)) {
                validator.write_all(tag.as_bytes())?;
            }
            validator.sync_all()?;
        }
        part.seek(SeekFrom::Start(offset))?;
        stream::write(response, part, item.name, item.len(), offset, observe)
    }
}

/// Waits in short steps, so that a cancelled job ends soon.
pub(super) fn pause(seconds: u32, check: &dyn Fn() -> Result<()>) -> Result<()> {
    for _ in 0..seconds * 10 {
        thread::sleep(STEP);
        check()?;
    }
    Ok(())
}

/// Says how much space is missing if the drive has just refused some of the `needed` bytes. The
/// job found enough when it began, so something else has used it since.
pub(super) fn explain(error: Error, folder: &Path, needed: u64) -> Error {
    if !error
        .downcast_ref::<io::Error>()
        .is_some_and(|error| error.kind() == ErrorKind::StorageFull)
    {
        return error;
    }
    let free = fs2::available_space(folder).unwrap_or(0);
    Error::msg(NoSpace(needed.saturating_sub(free).max(1)))
}
