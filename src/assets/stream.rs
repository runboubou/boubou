//! Resume one pinned file or a range of it. The caller owns the destination and verifies the digest.
use anyhow::{Context, Error, Result, bail, ensure};
use reqwest::{
    StatusCode,
    blocking::{RequestBuilder, Response},
    header,
};
use std::{
    fs::File,
    io::{self, Read, Write},
    ops::Range,
};

/// Whether the connection failed, and not the drive or the server's answer. The error of an
/// interrupted body is an `io::Error` that holds reqwest's error.
pub(crate) fn disconnected(error: &Error) -> bool {
    error.is::<reqwest::Error>()
        || error
            .downcast_ref::<io::Error>()
            .and_then(io::Error::get_ref)
            .is_some_and(|cause| cause.is::<reqwest::Error>())
}

/// Returns the response and where in the file its body starts. A server may ignore the range and
/// answer 200 with the whole file.
pub(crate) fn open(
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

pub(crate) fn write(
    mut response: Response,
    file: &mut File,
    name: &str,
    size: u64,
    start: u64,
    mut observe: impl FnMut(u64) -> Result<()>,
) -> Result<()> {
    let mut received = start;
    let mut buffer = vec![0; 256 * 1024];
    loop {
        observe(received)?;
        let n = response
            .read(&mut buffer)
            .with_context(|| format!("Download interrupted; run again to resume {}", name))?;
        if n == 0 {
            break;
        }
        ensure!(
            received + n as u64 <= size,
            "{} exceeded its expected size; download was not installed",
            name
        );
        file.write_all(&buffer[..n])?;
        received += n as u64;
    }
    file.sync_all()?;
    Ok(())
}
