//! The selected Pocket service on Windows. The runner serves HTTP itself, while its owner here
//! keeps the worker job until `stopped` is set.

use std::{
    io::{self, ErrorKind, Read, Write},
    net::{SocketAddr, TcpStream},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
#[cfg(windows)]
use {
    anyhow::{Result, bail},
    boubou_runtime::{
        models::windows as verify,
        workers::windows::{Owner, SelectedMode},
    },
    std::{path::Path, sync::Arc, thread},
};

/// Retries `bind` only while the port is in use. Returns nothing if `stopped` is set first.
fn claim<T>(
    stopped: &AtomicBool,
    mut bind: impl FnMut() -> io::Result<T>,
    mut pause: impl FnMut(),
) -> io::Result<Option<T>> {
    while !stopped.load(Ordering::Acquire) {
        match bind() {
            Err(error) if error.kind() == ErrorKind::AddrInUse => pause(),
            bound => return bound.map(Some),
        }
    }
    Ok(None)
}

fn ready(address: SocketAddr, deadline: Instant) -> bool {
    let attempt = deadline.min(Instant::now() + Duration::from_millis(300));
    let remaining = attempt.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return false;
    }
    let Ok(mut stream) = TcpStream::connect_timeout(&address, remaining) else {
        return false;
    };
    let request =
        format!("GET /v1/capabilities HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n");
    let mut written = 0;
    while written < request.len() {
        let remaining = attempt.saturating_duration_since(Instant::now());
        if remaining.is_zero() || stream.set_write_timeout(Some(remaining)).is_err() {
            return false;
        }
        match stream.write(&request.as_bytes()[written..]) {
            Ok(0) | Err(_) => return false,
            Ok(n) => written += n,
        }
    }
    let mut line = [0u8; 128];
    for i in 0..line.len() {
        let remaining = attempt.saturating_duration_since(Instant::now());
        if remaining.is_zero() || stream.set_read_timeout(Some(remaining)).is_err() {
            return false;
        }
        match stream.read(&mut line[i..i + 1]) {
            Ok(1) if line[i] == b'\n' => {
                return matches!(
                    &line[..=i],
                    b"HTTP/1.1 401 Unauthorized\r\n" | b"HTTP/1.0 401 Unauthorized\r\n"
                );
            }
            Ok(1) => (),
            _ => return false,
        }
    }
    false
}

/// Serves until `stopped` is set, then stops the runner.
#[cfg(windows)]
pub fn serve(
    root: &Path,
    index: &Path,
    pin: &str,
    mode: SelectedMode,
    stopped: Arc<AtomicBool>,
) -> Result<()> {
    let mut owner: Owner = Owner::default();
    owner.start_selected(root, index, pin, stopped.clone(), mode)?;
    let deadline = Instant::now() + Duration::from_secs(300);
    loop {
        if stopped.load(Ordering::Acquire) {
            return owner.stop();
        }
        let address = owner.check()?.address;
        if Instant::now() >= deadline {
            // A damaged file may be the cause.
            verify::recheck(root);
            bail!(
                "Timed out waiting for the {} service.",
                match mode {
                    SelectedMode::Speech => "speech",
                    SelectedMode::Transcription => "transcription",
                    SelectedMode::SpeechTranscription => "speech and transcription",
                }
            );
        }
        if ready(address, deadline) {
            if stopped.load(Ordering::Acquire) {
                return owner.stop();
            }
            owner.check()?;
            let key_path = owner.write_speech_key()?;
            if stopped.load(Ordering::Acquire) {
                return owner.stop();
            }
            owner.check()?;
            let mut out = std::io::stdout().lock();
            writeln!(out, "Ready: http://{address}")?;
            writeln!(out, "API key file: {}", key_path.display())?;
            out.flush()?;
            break;
        }
        thread::sleep(
            Duration::from_millis(75).min(deadline.saturating_duration_since(Instant::now())),
        );
    }
    loop {
        if stopped.load(Ordering::Acquire) {
            return owner.stop();
        }
        if let Err(error) = owner.check() {
            if stopped.load(Ordering::Acquire) {
                return owner.stop();
            }
            bail!(error);
        }
        thread::sleep(Duration::from_millis(75));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{net::TcpListener, thread};

    #[test]
    fn the_desktop_waits_only_for_a_port_in_use() {
        let running = AtomicBool::new(false);
        let mut waits = 0;
        let taken = Err(ErrorKind::AddrInUse);
        let mut results = [taken, taken, Ok(7)].into_iter();
        let bound = claim(
            &running,
            || results.next().unwrap().map_err(io::Error::from),
            || waits += 1,
        );
        assert_eq!(bound.unwrap(), Some(7));
        assert_eq!(waits, 2);

        let denied = claim(
            &running,
            || Err::<(), _>(ErrorKind::PermissionDenied.into()),
            || panic!("a refused port is not retried"),
        );
        assert_eq!(denied.unwrap_err().kind(), ErrorKind::PermissionDenied);
    }

    #[test]
    fn stopping_ends_the_wait_for_the_port() {
        let stopped = AtomicBool::new(false);
        let mut attempts = 0;
        let bound = claim(
            &stopped,
            || {
                attempts += 1;
                Err::<(), _>(ErrorKind::AddrInUse.into())
            },
            || stopped.store(true, Ordering::Release),
        );
        assert_eq!(bound.unwrap(), None);
        assert_eq!(attempts, 1);
    }

    #[test]
    fn readiness_requires_unauthenticated_capabilities_401() {
        for (status, expected) in [
            (b"HTTP/1.1 401 Unauthorized\r\n".as_slice(), true),
            (b"HTTP/1.1 200 OK\r\n".as_slice(), false),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let worker = thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut request = Vec::new();
                let mut byte = [0];
                while !request.ends_with(b"\r\n\r\n") {
                    stream.read_exact(&mut byte).unwrap();
                    request.push(byte[0]);
                }
                assert_eq!(request, format!("GET /v1/capabilities HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n").as_bytes());
                stream.write_all(status).unwrap();
            });
            assert_eq!(
                ready(address, Instant::now() + Duration::from_secs(2)),
                expected
            );
            worker.join().unwrap();
        }
    }
}

#[cfg(windows)]
#[path = "http/form.rs"]
mod form;
#[cfg(windows)]
mod local;
#[cfg(windows)]
#[path = "http/upload.rs"]
mod upload;
#[cfg(windows)]
pub use local::{desktop, serve as local};
