//! Resume one pinned file. The caller owns the destination and verifies the digest.
use anyhow::{Context, Result, bail, ensure};
use reqwest::{
    StatusCode,
    blocking::{RequestBuilder, Response},
    header,
};
use std::{
    fs::File,
    io::{Read, Write},
};

pub(crate) fn open(
    request: RequestBuilder,
    name: &str,
    size: u64,
    offset: u64,
) -> Result<(Response, u64)> {
    let mut request = request.header(header::ACCEPT_ENCODING, "identity");
    if offset > 0 {
        request = request.header(header::RANGE, format!("bytes={offset}-"));
    }
    let response = request
        .send()
        .map_err(reqwest::Error::without_url)
        .with_context(|| format!("Cannot download {}", name))?;
    let start = match response.status() {
        StatusCode::OK => 0,
        StatusCode::PARTIAL_CONTENT => {
            let expected = format!("bytes {offset}-{}/{}", size - 1, size);
            ensure!(
                response
                    .headers()
                    .get(header::CONTENT_RANGE)
                    .and_then(|h| h.to_str().ok())
                    == Some(expected.as_str()),
                "{} returned an inconsistent Content-Range; partial download preserved",
                name
            );
            offset
        }
        status => bail!("Download of {} failed: HTTP {status}", name),
    };
    if let Some(length) = response.content_length() {
        ensure!(
            length == size - start,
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
