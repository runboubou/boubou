//! Resume one pinned file or a range of it. The caller owns the destination and verifies the digest.
use anyhow::{Context, Result, bail, ensure};
use reqwest::{
    StatusCode,
    blocking::{RequestBuilder, Response},
    header,
};
use std::{
    fs::File,
    io::{Read, Write},
    ops::Range,
    sync::mpsc::{self, RecvTimeoutError},
    thread,
};

/// Returns the response and where in the file its body starts. A server may ignore the range and
/// answer 200 with the whole file.
pub fn open(
    request: RequestBuilder,
    name: &str,
    size: u64,
    range: Range<u64>,
) -> Result<(Response, u64)> {
    let mut request = request.header(header::ACCEPT_ENCODING, "identity");
    let bytes = format!("{}-{}", range.start, range.end.saturating_sub(1));
    if range != (0..size) {
        request = request.header(header::RANGE, format!("bytes={bytes}"));
    }
    let response = request
        .send()
        .map_err(reqwest::Error::without_url)
        .with_context(|| format!("Cannot download {}", name))?;
    let (start, end) = match response.status() {
        StatusCode::OK => (0, size),
        StatusCode::PARTIAL_CONTENT => {
            let expected = format!("bytes {bytes}/{size}");
            ensure!(
                response
                    .headers()
                    .get(header::CONTENT_RANGE)
                    .and_then(|h| h.to_str().ok())
                    == Some(expected.as_str()),
                "{} returned an inconsistent Content-Range; partial download preserved",
                name
            );
            (range.start, range.end)
        }
        status => bail!("Download of {} failed: HTTP {status}", name),
    };
    if let Some(length) = response.content_length() {
        ensure!(
            length == end - start,
            "{} returned an unexpected download size; partial download preserved",
            name
        );
    }
    Ok((response, start))
}

pub fn write(
    mut response: Response,
    file: &mut File,
    name: &str,
    size: u64,
    start: u64,
    mut observe: impl FnMut(u64) -> Result<()>,
) -> Result<()> {
    // A stalled socket must not hold the install lock. Only this caller
    // owns the partial file, so a cancelled reader can never append again.
    let (send, parts) = mpsc::sync_channel(1);
    thread::spawn(move || {
        let mut buffer = vec![0; 256 * 1024];
        loop {
            let part = response.read(&mut buffer).map(|n| buffer[..n].to_vec());
            let more = part.as_ref().is_ok_and(|bytes| !bytes.is_empty());
            if send.send(part).is_err() || !more {
                break;
            }
        }
    });
    let mut received = start;
    loop {
        observe(received)?;
        let part = match parts.recv_timeout(super::TICK) {
            Err(RecvTimeoutError::Timeout) => continue,
            result => result
                .context("Download reader stopped")?
                .with_context(|| format!("Download interrupted; run again to resume {}", name))?,
        };
        if part.is_empty() {
            break;
        }
        received += part.len() as u64;
        ensure!(
            received <= size,
            "{} exceeded its expected size; download was not installed",
            name
        );
        file.write_all(&part)?;
    }
    file.sync_all()?;
    Ok(())
}
