//! Framed jobs keep the lease until cancellation, failure or confirmed idle.
#[cfg(windows)]
use super::windows::Pipe as Stream;
use super::{Lease, budget};
use crate::{
    InferenceError,
    activity::processing,
    protocol::frames::{CANCEL, END, FAILED, IDLE, INVALID_INPUT, PROGRESS, header, parse},
};
use anyhow::{Result, bail, ensure};
#[cfg(unix)]
use std::os::unix::net::UnixStream as Stream;
use std::{
    io::{self, Read, Write},
    sync::atomic::{AtomicU32, Ordering},
    time::{Duration, Instant},
};

// Keep partial reads across timeouts. Invalid framing retires the lease.
fn receive(socket: &Stream, bytes: &mut [u8], check: impl FnMut() -> Result<()>) -> Result<()> {
    receive_until(
        socket,
        bytes,
        Instant::now() + Duration::from_secs(30),
        check,
    )
}

pub(super) fn receive_until(
    mut socket: &Stream,
    mut bytes: &mut [u8],
    deadline: Instant,
    mut check: impl FnMut() -> Result<()>,
) -> Result<()> {
    while !bytes.is_empty() {
        ensure!(Instant::now() < deadline, InferenceError::Timeout);
        match socket.read(bytes) {
            Ok(0) => bail!("Inference worker exited"),
            Ok(n) => bytes = &mut bytes[n..],
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::Interrupted
                        | io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                ) => {}
            Err(e) => return Err(e.into()),
        }
        // Continuous short reads never hit the socket timeout. Check even
        // the last read before handing a frame or reset back to the caller.
        check()?;
    }
    Ok(())
}

pub(crate) struct Job<'a> {
    lease: Option<Lease<'a>>,
    id: u32,
    resize: Option<(u64, u64)>,
    produced: bool,
}

impl<'a> Job<'a> {
    pub(crate) fn begin(
        lease: Lease<'a>,
        input: &[u8],
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Self> {
        Self::start(lease, input, check, None)
    }

    pub(super) fn start(
        lease: Lease<'a>,
        input: &[u8],
        check: &dyn Fn() -> Result<()>,
        resize: Option<(u64, u64)>,
    ) -> Result<Self> {
        static NEXT: AtomicU32 = AtomicU32::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let _processing = processing();
        let mut socket = lease.worker().stream();
        let mut sent = false;
        let message = header(id, input.len().try_into()?);
        // A stalled decoder may not have read a long recording. Retire
        // the lease on a partial write, before the stream can be reused.
        let until = Instant::now() + Duration::from_secs(30);
        for mut input in [message.as_slice(), input] {
            while !input.is_empty() {
                if let Err(error) = check() {
                    if !sent {
                        if let Some((old, new)) = resize
                            && old < new
                        {
                            // No bytes reached the worker. Cancellation must not abort rollback.
                            budget::shrink(lease.worker().reservation(), old)?;
                        }
                        lease.release_unused();
                    }
                    return Err(error);
                }
                ensure!(Instant::now() < until, InferenceError::Timeout);
                match socket.write(input) {
                    Ok(0) => bail!(InferenceError::Failed),
                    Ok(n) => {
                        sent = true;
                        input = &input[n..];
                    }
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::Interrupted
                                | io::ErrorKind::WouldBlock
                                | io::ErrorKind::TimedOut
                        ) => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }
        Ok(Self {
            lease: Some(lease),
            id,
            resize,
            produced: false,
        })
    }

    /// The decoder keeps its previous cache when the counted prompt
    /// cannot fit. Undo a tentative growth only after the worker is idle.
    pub(crate) fn refused_context(&mut self) {
        self.resize = self.resize.map(|(old, new)| (new, old));
    }

    pub(crate) fn retire(&mut self) {
        self.lease = None;
    }

    /// The consumer stopped at a frame boundary. Use the same bounded
    /// cancellation and reset path as an interruption during a read.
    pub(crate) fn cancel(&mut self, frame: &mut [u8]) {
        let _ = self.next(frame, false, &|| Err(crate::Cancelled.into()));
    }

    /// A cancelled decode may have changed recurrent state. Reuse requires
    /// a matching terminal status and reset receipt within the grace period.
    pub(crate) fn next(
        &mut self,
        frame: &mut [u8],
        can_end: bool,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Option<usize>> {
        // A worker can exit or send an invalid reset while unwinding. Its
        // response decides reuse, but the caller's stop reason takes priority.
        let mut cancelled = None;
        let result = self.read_frame(frame, can_end, check, &mut cancelled);
        cancelled.map_or(result, |(error, _)| Err(error))
    }

    fn read_frame(
        &mut self,
        frame: &mut [u8],
        can_end: bool,
        check: &dyn Fn() -> Result<()>,
        cancelled: &mut Option<(anyhow::Error, Instant)>,
    ) -> Result<Option<usize>> {
        let Some(lease) = self.lease.take() else {
            return Ok(None);
        };
        // Retiring a worker is teardown, so this ends before the lease drops.
        let _processing = processing();
        let socket = lease.worker().stream();
        let mut message = [0; 8];
        loop {
            let mut active = || {
                if let Some((_, until)) = cancelled {
                    if Instant::now() >= *until {
                        return Err(cancelled.take().unwrap().0);
                    }
                } else if let Err(e) = check() {
                    // Reference workers retire immediately without a reset.
                    if !lease.reusable() {
                        return Err(e);
                    }
                    let mut control = socket;
                    if control.write_all(&header(self.id, CANCEL)).is_err() {
                        return Err(e);
                    }
                    *cancelled = Some((e, Instant::now() + Duration::from_millis(500)));
                }
                Ok(())
            };
            active()?;
            receive(socket, &mut message, &mut active)?;
            let (id, size) = parse(message);
            ensure!(id == self.id, "Unexpected inference job");
            match size {
                END | INVALID_INPUT => {
                    receive(socket, &mut message, &mut active)?;
                    ensure!(parse(message) == (id, IDLE), "Missing worker reset");
                    if size == INVALID_INPUT {
                        ensure!(!self.produced, InferenceError::Failed);
                        // A rejected template leaves the previous context intact.
                        // The idle receipt makes it safe to undo tentative growth.
                        if let Some((old, new)) = self.resize
                            && old < new
                        {
                            budget::shrink(lease.worker().reservation(), old)?;
                        }
                        lease.release_rejected();
                        return Err(InferenceError::InvalidInput.into());
                    }
                    ensure!(can_end || cancelled.is_some(), InferenceError::Failed);
                    // A cancelled count may have discarded the only evidence
                    // of which size the decoder kept. Leave the larger one
                    // charged until a later job settles it.
                    if let Some((old, new)) = self.resize
                        && new < old
                        && cancelled.is_none()
                    {
                        budget::shrink(lease.worker().reservation(), new)?;
                    }
                    lease.release();
                    return Ok(None);
                }
                FAILED => return Err(InferenceError::Failed.into()),
                PROGRESS => continue,
                size => {
                    let n = size as usize;
                    ensure!(n <= frame.len(), "Oversized inference frame");
                    receive(socket, &mut frame[..n], &mut active)?;
                    self.produced = true;
                    if cancelled.is_none() {
                        self.lease = Some(lease);
                        return Ok(Some(n));
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancellation_during_a_split_frame_discards_the_completed_bytes() -> Result<()> {
        let (socket, mut peer) = Stream::pair()?;
        #[cfg(unix)]
        socket.set_read_timeout(Some(Duration::from_millis(40)))?;
        peer.write_all(b"a")?;
        let mut frame = [0; 2];
        let mut sent = false;
        let result = receive(&socket, &mut frame, || {
            ensure!(!sent, crate::Cancelled);
            sent = true;
            peer.write_all(b"b")?;
            Ok(())
        });
        assert!(result.unwrap_err().is::<crate::Cancelled>());
        assert_eq!(&frame, b"ab");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_rejected_prompt_keeps_the_cache_and_cancellation_keeps_the_larger_charge() -> Result<()> {
        use crate::{
            test_support,
            workers::{Pool, reserved_reader},
        };
        if test_support::responding_to_speech()? || test_support::passed_alone() {
            return Ok(());
        }
        let model = test_support::gguf().record()?.model(None, None)?;
        let worker = reserved_reader(&model, 40)?;
        let reader = worker.reservation().try_clone()?;
        let pool = Pool::new(1);
        let reject = |lease, resize| -> Result<()> {
            let mut rejected = Job::start(lease, b"reject", &|| Ok(()), resize)?;
            let error = rejected.next(&mut [], false, &|| Ok(())).unwrap_err();
            assert!(matches!(
                error.downcast_ref(),
                Some(InferenceError::InvalidInput)
            ));
            assert_eq!(budget::read_peak(&reader)?, 40);
            Ok(())
        };
        reject(pool.acquire(&model, 1, || Ok(worker))?, None)?;
        let lease = pool.acquire(&model, 1, || panic!("lost the warm worker"))?;
        let resize = |lease: &Lease<'_>, size| {
            let change = budget::Resize::Live(lease.worker(), size);
            budget::resize(&model, change, None, &|| Ok(()))
        };
        let old = resize(&lease, 80)?;
        let start = Job::start(
            lease,
            b"clean",
            &|| Err(crate::Cancelled.into()),
            Some((old, 80)),
        );
        assert!(start.is_err());
        assert_eq!(budget::read_peak(&reader)?, 40);
        for size in [80, 20] {
            let lease = pool.acquire(&model, 1, || panic!("lost the warm worker"))?;
            let old = resize(&lease, size)?;
            reject(lease, Some((old, size)))?;
        }
        for (size, cancelled, charged) in [
            (80, true, 80),
            (40, false, 40),
            (80, false, 80),
            (40, true, 80),
            (40, false, 40),
        ] {
            let lease = pool.acquire(&model, 1, || panic!("lost the warm worker"))?;
            let old = resize(&lease, size)?;
            let input: &[u8] = if cancelled { b"cooperate" } else { b"clean" };
            let mut job = Job::start(lease, input, &|| Ok(()), Some((old, size)))?;
            let mut frame = [0; 2];
            if cancelled {
                job.cancel(&mut frame);
            } else {
                assert_eq!(job.next(&mut frame, false, &|| Ok(()))?, Some(2));
                assert_eq!(job.next(&mut frame, true, &|| Ok(()))?, None);
            }
            assert!(pool.loaded(&model), "{size} {cancelled}");
            assert_eq!(budget::read_peak(&reader)?, charged);
        }
        Ok(())
    }
}
