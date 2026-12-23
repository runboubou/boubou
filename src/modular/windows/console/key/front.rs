//! Whether the talk key is meant for the linked game (#181 §3.6). The mailbox
//! names no window or process, so the key counts only while a known program of
//! that game is in front. Anything unclear leaves typing only. The same programs
//! tell whether a game that went quiet still runs.

use serde::Deserialize;
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// An app of a shipped mailbox. `mailboxes.json` lists only programs that run nothing but that
/// app: `java.exe` runs any Java app.
#[derive(Deserialize)]
struct Known {
    /// The `game` of its `hello`.
    id: String,
    /// Its name for people.
    name: String,
    /// The file names of its programs that can take held speech.
    programs: Vec<String>,
}

static KNOWN: LazyLock<Vec<Known>> = LazyLock::new(|| {
    #[derive(Deserialize)]
    struct Folder {
        #[serde(default)]
        apps: Vec<Known>,
    }
    let shipped = include_str!("../../../../link/mailboxes.json");
    let folders: Vec<Folder> = serde_json::from_str(shipped).expect("valid mailbox list");
    folders.into_iter().flat_map(|folder| folder.apps).collect()
});

/// The programs that count as a game, and until when that matters.
type Term = (&'static [String], Instant);

/// Until when the linked game takes held speech, and the programs that count as
/// that game. The console keeps it up to date, and the key thread asks it at
/// every read of the key.
#[derive(Default)]
pub(in crate::windows) struct Grant(Mutex<State>);

#[derive(Clone, Copy, Default)]
struct State {
    talk: Option<Term>,
    /// The game whose program is looked for in front, to learn whether it can have
    /// held speech at all.
    look: Option<Term>,
    /// That program has been in front.
    seen: bool,
}

impl Grant {
    /// Replaces the last grant with a game and the time until which it takes
    /// held speech. `None`, or a game with no known program, withdraws it. The trace tells
    /// when the grant comes and goes, because a press made without one is never seen.
    pub(in crate::windows) fn set(&self, talk: Option<(&str, Instant)>) {
        let talk = term(talk);
        let before = std::mem::replace(&mut self.state().talk, talk);
        match (before, talk) {
            (None, Some(_)) => crate::trace("key.opened", format_args!("")),
            (Some(_), None) => crate::trace("key.closed", format_args!("")),
            _ => {}
        }
    }

    /// Looks for a program of this game in front until the given time. `None`, or a
    /// game with no known program, stops that.
    pub(in crate::windows) fn look(&self, game: Option<(&str, Instant)>) {
        self.state().look = term(game);
    }

    /// Whether a program looked for has been in front since the last `forget`. A
    /// game that runs as `java.exe` never gets there.
    pub(in crate::windows) fn seen(&self) -> bool {
        self.state().seen
    }

    /// The next game may run as another program.
    pub(in crate::windows) fn forget(&self) {
        self.state().seen = false;
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The actual deadline, including any temporary microphone-opening extension.
    #[cfg(windows)]
    pub(in crate::windows) fn until(&self) -> Option<Instant> {
        self.state().talk.map(|(_, until)| until)
    }

    /// Extends a live grant from the instant sampled under the lock.
    pub(in crate::windows) fn extend_if_live(
        &self,
        allowance: Duration,
        clock: impl FnOnce() -> Instant,
    ) -> bool {
        let mut state = self.state();
        let Some((_, until)) = state.talk.as_mut() else {
            return false;
        };
        let now = clock();
        if now >= *until {
            return false;
        }
        *until = (*until).max(now + allowance);
        true
    }

    /// Whether the talk key counts at `now`. `front` reads the path of the
    /// program in front, and is asked only while the grant or a look lasts.
    pub(in crate::windows) fn allows<'a>(
        &self,
        now: Instant,
        front: impl FnOnce() -> Option<&'a str>,
    ) -> bool {
        // Copied, so the console never waits for `front`.
        let State { talk, look, seen } = *self.state();
        let lasts = |term: &Term| now < term.1;
        let (talk, look) = (talk.filter(lasts), look.filter(|look| !seen && lasts(look)));
        if talk.is_none() && look.is_none() {
            return false;
        }
        let Some(path) = front() else {
            return false;
        };
        let counts = |term: Option<Term>| term.is_some_and(|(programs, _)| runs(programs, path));
        if counts(look) {
            self.state().seen = true;
        }
        counts(talk)
    }
}

fn term(game: Option<(&str, Instant)>) -> Option<Term> {
    game.and_then(|(game, until)| Some((programs(game)?, until)))
}

fn find(game: &str) -> Option<&'static Known> {
    KNOWN.iter().find(|known| known.id == game)
}

/// The programs that count as `game`, if any are known.
fn programs(game: &str) -> Option<&'static [String]> {
    Some(&find(game)?.programs)
}

/// The name of `game` for people, if it is known.
pub(in crate::windows) fn name(game: &str) -> Option<&'static str> {
    Some(&find(game)?.name)
}

/// Whether the talk key can ever count for `game`.
pub(in crate::windows) fn known(game: &str) -> bool {
    programs(game).is_some()
}

/// Whether the program at `path` is one of `programs`. Windows ignores case in
/// file names.
fn runs(programs: &[String], path: &str) -> bool {
    let name = path.rsplit('\\').next().unwrap_or_default();
    programs
        .iter()
        .any(|program| program.eq_ignore_ascii_case(name))
}

#[cfg(windows)]
pub(in crate::windows) mod win;

#[cfg(test)]
mod tests;
