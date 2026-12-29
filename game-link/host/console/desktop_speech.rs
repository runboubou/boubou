//! Held speech for one session of the desktop app (#181 §3.6): the talk key
//! thread, its permission and the microphone. Dropping it takes all three down. Until then it
//! tells the menu why a game that would get voice has none.

use super::super::turn::Talk;
use super::desktop_status::Switch;
use super::desktop_trouble::VoiceOff;
use super::key::front::{Approvals, Grant};
use super::key::{self, Link};
use super::lazy::Lazy;
use super::mic::{MicError, Microphone, Opening};
use crate::host::log::{Event, note};
use crate::link::app::App;
use anyhow::Result;
use std::io;
use std::mem;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Maximum grace for starting the native opener. Subsequent polls replace
/// this with the game's ordinary deadline, including while the driver waits.
const OPENING: Duration = Duration::from_secs(5);

/// How long each offer looks for the game's program in front. Offers follow each other
/// within moments while a game is linked.
const LOOKING: Duration = Duration::from_secs(1);

type Open<S> = Box<dyn FnMut() -> Result<Option<Opening<S>>, MicError>>;
type Check = Box<dyn FnMut() -> Option<Result<(), MicError>>>;

pub(super) struct Speech<S = cpal::Stream> {
    /// Whether the talk key counts. The key thread asks it at every read.
    grant: Arc<Grant>,
    lost: Arc<AtomicBool>,
    /// `None` after a `discard` that found the key thread ended, and while this is dropped.
    voice: Option<Lazy<Open<S>, Check, S>>,
    /// The key thread, or why there is none.
    thread: Result<JoinHandle<()>, VoiceOff>,
    /// The app of this conversation would get voice if it worked.
    known: bool,
    /// What the menu says about voice.
    menu: &'static Mutex<Option<VoiceOff>>,
}

#[cfg(windows)]
impl Speech {
    /// Starts the key thread. An accepted press opens the microphone. A process
    /// has one key thread at a time, so drop the last `Speech` first.
    /// `approvals` holds the programs that count for apps in the shared folder.
    pub(super) fn start(menu: &'static Mutex<Option<VoiceOff>>, approvals: Arc<Approvals>) -> Self {
        Self::new(
            menu,
            approvals,
            super::mic::denied(),
            |link, grant| key::raw::win::spawn(link, key::front::win::allowed(grant)),
            Microphone::open,
            super::mic::aside(Microphone::check),
            Instant::now,
        )
    }
}

impl<S> Speech<S> {
    /// `spawn` starts the key thread, which must end once its `Link` finds the console
    /// gone. `open` runs at an accepted press while the microphone is closed.
    fn new(
        menu: &'static Mutex<Option<VoiceOff>>,
        approvals: Arc<Approvals>,
        denied: bool,
        spawn: impl FnOnce(Link, Arc<Grant>) -> io::Result<JoinHandle<()>>,
        mut open: impl FnMut() -> Result<Opening<S>, MicError> + 'static,
        check: impl FnMut() -> Option<Result<(), MicError>> + 'static,
        clock: impl Fn() -> Instant + 'static,
    ) -> Self {
        let grant = Arc::new(Grant::new(approvals));
        let (link, keys) = key::link();
        let lost = Arc::clone(&link.lost);
        let thread = if denied {
            Err(VoiceOff::Denied)
        } else {
            spawn(link, Arc::clone(&grant)).map_err(|_| VoiceOff::Failed)
        };
        let opening = Arc::clone(&grant);
        let open: Open<S> = Box::new(move || {
            if !opening.extend_if_live(OPENING, &clock) {
                return Ok(None);
            }
            open().map(Some)
        });
        Self {
            grant,
            lost,
            voice: Some(Lazy::new(keys, open, Box::new(check))),
            thread,
            known: false,
            menu,
        }
    }

    /// Why voice is off, or `None` while it can work.
    fn off(&self) -> Option<VoiceOff> {
        let microphone = self.voice.as_ref().and_then(Lazy::off);
        microphone.or_else(|| match &self.thread {
            Ok(thread) => thread.is_finished().then_some(VoiceOff::Failed),
            Err(why) => Some(*why),
        })
    }

    /// Tells the menu why voice is off. For a game that would get none anyway, nothing is broken,
    /// so the menu stays quiet.
    fn tell(&self) {
        let failed = self.voice.as_ref().and_then(Lazy::trouble);
        let why = self.off().or(failed).filter(|_| self.known);
        let before = mem::replace(
            &mut *self.menu.lock().unwrap_or_else(PoisonError::into_inner),
            why,
        );
        if let Some(why) = why.filter(|_| before != why) {
            note(Event::VoiceOff(why));
        }
    }

    pub(super) fn busy(&self) -> bool {
        self.voice.as_ref().is_some_and(Lazy::busy)
    }

    pub(super) fn take_loss(&self) -> bool {
        // Discarding a single hold can itself make the key thread report
        // Away. Only an active native grant can lose focus.
        self.lost.swap(false, Ordering::Acquire) && self.grant.until().is_some()
            || self.grant.withdrawn()
    }

    pub(super) fn tick(&mut self, talk: &mut impl Talk, now: Instant) -> Result<()> {
        // Asked only now that the link has read the latest status. An answer from before a
        // slow open would have run out, and that would end the hold.
        let talk_until = talk.talk_until().filter(|_| !self.grant.withdrawn());
        let Some(talk_until) = talk_until else {
            // The key may be up already, and its release would still send the hold.
            self.discard(now);
            talk.release();
            return Ok(());
        };
        self.grant.set(Some(talk_until));
        let ticked = self
            .voice
            .as_mut()
            .map_or(Ok(()), |voice| voice.tick(talk, now));
        if ticked.is_err() {
            // No later edge would end this press.
            self.discard(now);
            talk.release();
        }
        self.tell();
        ticked
    }

    pub(super) fn discard(&mut self, now: Instant) {
        self.grant.set(None);
        if let Some(voice) = &mut self.voice {
            voice.discard(now);
        }
        // Without the key thread, nothing can use an open microphone. One that failed
        // keeps its own reason.
        if self.thread.as_ref().is_ok_and(JoinHandle::is_finished) {
            self.voice.take_if(|voice| !voice.stopped());
        }
        self.tell();
    }

    fn stopped(&self) -> bool {
        self.off().is_some()
    }

    pub(super) fn mic(&self, now: Instant) -> Option<bool> {
        self.voice.as_ref().and_then(|voice| voice.mic(now))
    }

    #[cfg(windows)]
    pub(super) fn grant_until(&self) -> Option<Instant> {
        self.grant.until()
    }

    pub(super) fn offers(&mut self, app: App) -> bool {
        self.known = self.grant.knows(app);
        self.tell();
        self.grant.look(Some((app, Instant::now() + LOOKING)));
        // Until its program has been in front, it may be one whose key never counts (#620).
        self.known && self.grant.seen() && !self.stopped()
    }

    /// It stays on until the microphone is closed.
    pub(super) fn switch(&self, app: App) -> Option<Switch> {
        let App::Shared(app_id) = app else {
            return None;
        };
        let approval = self.grant.approval(app_id);
        Some(Switch {
            app_id: app_id.into(),
            on: approval.is_some() || self.voice.as_ref().is_some_and(Lazy::captures),
            fixed: approval.is_some_and(|approval| approval.given),
        })
    }

    pub(super) fn offers_first(&mut self, app: App) -> bool {
        self.grant.forget();
        self.offers(app)
    }
}

impl<S> Drop for Speech<S> {
    fn drop(&mut self) {
        // The game is gone, and so is the reason.
        self.known = false;
        self.tell();
        self.grant.set(None);
        // Closes the microphone, then lets go of the key thread.
        self.voice = None;
        if let Ok(thread) = mem::replace(&mut self.thread, Err(VoiceOff::Failed)) {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests;
