//! One gateway for the desktop and headless service.
#[cfg(all(unix, test))]
use boubou_runtime::test_support;
#[cfg(all(unix, not(all(target_os = "macos", target_arch = "aarch64"))))]
use boubou_runtime::{Cancelled, progress};
#[cfg(unix)]
use boubou_runtime::{assets, check_cancel, voices as library};
#[cfg(all(unix, not(all(target_os = "macos", target_arch = "aarch64"))))]
pub mod host;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub use boubou_runtime::models::install as host;
#[cfg(unix)]
pub mod http;
#[cfg(unix)]
pub mod local;
#[cfg(any(windows, test))]
pub mod windows;

mod input;
use std::io::{self, ErrorKind, Read, Write};
/// The fixed alias sent to an individual model server.
const MODEL: &str = "boubou";
/// Bound the initial request and the parts of a runner response kept for parsing.
const MAX_HTTP_HEAD: usize = 8192;
/// Header fields in one request head.
const MAX_HEADERS: usize = 64;
/// Connections answered at once. Beyond this, a new connection is closed unread.
const MAX_REQUESTS: usize = 32;
use boubou_runtime::models::MAX_INPUT_CHARS;
/// A plain or TLS connection.
trait Stream: Read + Write + Send {}
impl<T: Read + Write + Send> Stream for T {}

/// An empty slice means no data yet. EOF ends the relay.
fn receive<'a>(from: &mut impl Read, buffer: &'a mut [u8]) -> io::Result<Option<&'a [u8]>> {
    match from.read(buffer) {
        Ok(0) => Ok(None),
        Ok(read) => Ok(Some(&buffer[..read])),
        Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
            Ok(Some(&[]))
        }
        Err(error) => Err(error),
    }
}

/// The port the gateway listens on unless told otherwise.
pub const DEFAULT_PORT: u16 = 2682;

/// Compares without stopping at the first difference.
fn same(given: &str, key: &str) -> bool {
    given.len() == key.len()
        && given
            .bytes()
            .zip(key.bytes())
            .fold(0, |difference, (a, b)| difference | (a ^ b))
            == 0
}
