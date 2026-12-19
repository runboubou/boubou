//! Repair the selected, pinned decision package outside the base T1 tree.
use super::{NoSpace, matches_file, open, open_file};
use crate::windows::decision::{self, Package};
use anyhow::{Context, Result, ensure};
use reqwest::{
    blocking::Client,
    header::{ETAG, HeaderValue, IF_RANGE},
};
use std::{
    fs::{self, File},
    io::{ErrorKind, Read, Seek, SeekFrom, Write},
    path::Path,
    time::Duration,
};

#[path = "../../../assets/stream.rs"]
mod stream;

// Never truncate or append to a pre-existing file before checking it for
// links, aliases and non-local attributes just as we do for installed files.
fn work_file(path: &Path) -> Result<File> {
    match File::create_new(path) {
        Ok(file) => Ok(file),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => open_file(path, true),
        Err(error) => Err(error.into()),
    }
}

fn strong(tag: &HeaderValue) -> bool {
    let bytes = tag.as_bytes();
    (2..=256).contains(&bytes.len()) && bytes.starts_with(b"\"") && bytes.ends_with(b"\"")
}

fn present(path: &Path) -> Result<bool> {
    match path.symlink_metadata() {
        Ok(info) => {
            ensure!(super::ordinary(&info) && info.is_file());
            Ok(true)
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn fetch(
    client: &Client,
    url: &str,
    file: &decision::File,
    part: &mut File,
    mut validator: File,
    observe: &dyn Fn(u64) -> Result<()>,
) -> Result<()> {
    let mut bytes = Vec::new();
    Read::by_ref(&mut validator)
        .take(257)
        .read_to_end(&mut bytes)?;
    let previous = HeaderValue::from_bytes(&bytes).ok().filter(strong);
    let offset = part.metadata()?.len();
    let mut request = client.get(url);
    let resume = previous
        .as_ref()
        .filter(|_| offset > 0 && offset < file.size);
    if let Some(tag) = resume {
        request = request.header(IF_RANGE, tag);
    }
    let (mut response, mut offset) = stream::open(
        request,
        &file.path,
        file.size,
        if resume.is_some() { offset } else { 0 },
    )?;
    // Some origins ignore If-Range even when returning 206. Do not combine
    // bytes from two revisions. A 200 already contains the complete object.
    if offset > 0 && response.headers().get(ETAG) != resume {
        drop(response);
        observe(offset)?;
        (response, offset) = stream::open(client.get(url), &file.path, file.size, 0)?;
    }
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
    stream::write(response, part, &file.path, file.size, offset, observe)
}

pub(super) fn install(
    root: &Path,
    package: &Package,
    check: &dyn Fn() -> Result<()>,
    progress: &dyn Fn(u64, u64),
    url: impl Fn(&str, &str) -> String,
) -> Result<()> {
    check()?;
    #[cfg(windows)]
    super::local(root)?;
    let mut buffer = vec![0; 1024 * 1024];
    let mut pending = Vec::new();
    let mut total = 0;
    for item in &package.files {
        check()?;
        let path = root.join(&item.path);
        if present(&path)?
            && matches_file(open(&path)?, item.size, &item.sha256, &mut buffer, check)?
        {
            continue;
        }
        total += item.size;
        pending.push(item);
    }
    if pending.is_empty() {
        return Ok(());
    }
    // Keep partial and quarantined files outside the exact installation.
    let staging = root.with_added_extension("download");
    match fs::create_dir(&staging) {
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
        result => result?,
    }
    #[cfg(windows)]
    super::local(&staging)?;
    let lock = work_file(&staging.join("lock"))?;
    lock.try_lock()
        .context("Another transfer is still stopping.")?;

    // What an earlier job left behind counts as received.
    let mut received = 0;
    for item in &pending {
        check()?;
        let length = work_file(&staging.join(&item.path))?.metadata()?.len();
        received += length.min(item.size);
    }
    let lacking = (total - received).saturating_sub(fs2::available_space(root)?);
    ensure!(lacking == 0, NoSpace(lacking));
    progress(received, total);
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(600));
    #[cfg(test)]
    let client = client.no_proxy();
    let client = client.https_only(!cfg!(test)).build()?;
    for item in pending {
        check()?;
        let source = staging.join(&item.path);
        let target = root.join(&item.path);
        let mut part = work_file(&source)?;
        // The transfer itself reports the bytes of this file.
        received -= part.metadata()?.len().min(item.size);
        let mut valid = |part: &mut File| {
            part.rewind()?;
            matches_file(
                part.try_clone()?,
                item.size,
                &item.sha256,
                &mut buffer,
                check,
            )
        };
        if !valid(&mut part)? {
            let validator = work_file(&staging.join(format!("{}.etag", item.path)))?;
            fetch(
                &client,
                &url(&package.revision, &item.path),
                item,
                &mut part,
                validator,
                &|bytes| {
                    check()?;
                    progress(received + bytes, total);
                    Ok(())
                },
            )?;
            ensure!(
                valid(&mut part)?,
                "The downloaded decision file failed verification."
            );
        }
        drop(part);
        check()?;
        #[cfg(windows)]
        {
            super::local(root)?;
            super::local(&staging)?;
        }
        if present(&target)? {
            fs::rename(&target, staging.join(format!("{}.bad", item.path)))?;
        }
        fs::rename(&source, target)?;
        received += item.size;
    }
    Ok(())
}
