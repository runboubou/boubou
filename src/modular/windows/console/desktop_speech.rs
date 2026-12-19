//! Held speech for one runner session of the desktop app (#181 §3.6): the talk key
//! thread, its permission and the microphone. Dropping it takes all three down.

use super::super::turn::{Holds, Output, Sink, Talk};
use super::held::Voice;
use super::key::front::{Grant, known};
use super::key::{self, Link};
use super::lazy::Lazy;
use super::mic::{MicError, Microphone};
use anyhow::Result;
use std::io;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How long the talk key counts while the microphone opens, when nothing reads the game's
/// status. A game that hears nothing for this long starts over, and that ends the hold
/// anyway.
const OPENING: Duration = Duration::from_secs(5);

type Open<S> = Box<dyn FnOnce() -> Result<Microphone<S>, MicError>>;

pub(super) struct Speech<S = cpal::Stream> {
    /// Whether the talk key counts. The key thread asks it at every read.
    grant: Arc<Grant>,
    /// `None` only while this is dropped.
    voice: Option<Lazy<Open<S>, S>>,
    /// `None` if Windows denies the microphone or the thread did not start.
    thread: Option<JoinHandle<()>>,
}

#[cfg(windows)]
impl Speech {
    /// Starts the key thread. The first accepted press opens the microphone. A process
    /// has one key thread at a time, so drop the last `Speech` first.
    pub(super) fn start() -> Self {
        Self::new(
            super::mic::consent::denied(),
            |link, grant| key::raw::win::spawn(link, key::front::win::allowed(grant)),
            Microphone::open_unless_denied,
        )
    }
}

impl<S> Speech<S> {
    /// `spawn` starts the key thread, which must end once its `Link` finds the console
    /// gone. `open` runs at most once, at the first accepted press.
    fn new(
        denied: bool,
        spawn: impl FnOnce(Link, Arc<Grant>) -> io::Result<JoinHandle<()>>,
        open: impl FnOnce() -> Result<Microphone<S>, MicError> + 'static,
    ) -> Self {
        let grant = Arc::new(Grant::default());
        let (link, keys) = key::link();
        let thread = if denied {
            None
        } else {
            spawn(link, Arc::clone(&grant)).ok()
        };
        let opening = Arc::clone(&grant);
        let open: Open<S> = Box::new(move || {
            opening.extend(Instant::now() + OPENING);
            open()
        });
        Self {
            grant,
            voice: Some(Lazy::new(keys, open)),
            thread,
        }
    }
}

impl<S> Voice for Speech<S> {
    fn busy(&self) -> bool {
        self.voice.busy()
    }

    fn tick(
        &mut self,
        talk: &mut impl Talk,
        runner: &mut impl Holds,
        sink: &mut impl Sink,
        now: Instant,
    ) -> Result<Option<Output>> {
        // Asked only now that the link has read the latest status. An answer from before a
        // slow open would have run out, and that would end the hold.
        let Some(talk_until) = talk.talk_until() else {
            // The key may be up already, and its release would still send the hold.
            self.discard(now);
            talk.release();
            return Ok(None);
        };
        self.grant.set(Some(talk_until));
        self.voice.tick(talk, runner, sink, now)
    }

    fn notice(&mut self) -> Option<&'static str> {
        self.voice.notice()
    }

    fn discard(&mut self, now: Instant) {
        self.grant.set(None);
        self.voice.discard(now);
    }

    fn stopped(&self) -> bool {
        self.thread.as_ref().is_none_or(JoinHandle::is_finished) || self.voice.stopped()
    }

    fn offers(&self, game: &str) -> bool {
        !self.stopped() && known(game)
    }
}

impl<S> Drop for Speech<S> {
    fn drop(&mut self) {
        self.grant.set(None);
        // Closes the microphone, then lets go of the key thread.
        self.voice = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests;
