//! Whether the talk key is meant for the linked game (#181 §3.6). The mailbox
//! names no window or process, so the key counts only while a known program of
//! that game is in front. Anything unclear leaves typing only.

use std::sync::{Mutex, PoisonError};
use std::time::Instant;

/// The name of each known game, and its programs that can take held speech, by
/// the `game` of its `hello`. List only a program that runs nothing but that
/// game: `java.exe` runs any Java app.
const GAMES: &[(&str, &str, &[&str])] = &[(
    "projectzomboid",
    "Project Zomboid",
    &["ProjectZomboid64.exe"],
)];

/// Until when the linked game takes held speech, and the programs that count as
/// that game. The console keeps it up to date, and the key thread asks it at
/// every read of the key.
#[derive(Default)]
pub(in crate::windows) struct Grant(Mutex<Option<(&'static [&'static str], Instant)>>);

impl Grant {
    /// Replaces the last grant with a game and the time until which it takes
    /// held speech. `None`, or a game with no known program, withdraws it.
    pub(in crate::windows) fn set(&self, talk: Option<(&str, Instant)>) {
        let talk = talk.and_then(|(game, until)| Some((programs(game)?, until)));
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = talk;
    }

    /// Moves the end of the last grant, unless it was withdrawn.
    pub(in crate::windows) fn extend(&self, end: Instant) {
        if let Some((_, until)) = &mut *self.0.lock().unwrap_or_else(PoisonError::into_inner) {
            *until = end;
        }
    }

    /// Whether the talk key counts at `now`. `front` reads the path of the
    /// program in front, and is asked only while the grant lasts.
    pub(in crate::windows) fn allows<'a>(
        &self,
        now: Instant,
        front: impl FnOnce() -> Option<&'a str>,
    ) -> bool {
        // Copied, so the console never waits for `front`.
        let talk = *self.0.lock().unwrap_or_else(PoisonError::into_inner);
        talk.is_some_and(|(programs, until)| {
            now < until && front().is_some_and(|path| runs(programs, path))
        })
    }
}

/// The programs that count as `game`, if any are known.
fn programs(game: &str) -> Option<&'static [&'static str]> {
    let (_, _, programs) = GAMES.iter().find(|(known, ..)| *known == game)?;
    Some(programs)
}

/// The name of `game` for people, if it is known.
pub(in crate::windows) fn name(game: &str) -> Option<&'static str> {
    let (_, name, _) = GAMES.iter().find(|(known, ..)| *known == game)?;
    Some(name)
}

/// Whether the talk key can ever count for `game`.
pub(in crate::windows) fn known(game: &str) -> bool {
    programs(game).is_some()
}

/// Whether the program at `path` is one of `programs`. Windows ignores case in
/// file names.
fn runs(programs: &[&str], path: &str) -> bool {
    let name = path.rsplit('\\').next().unwrap_or_default();
    programs
        .iter()
        .any(|program| program.eq_ignore_ascii_case(name))
}

#[cfg(windows)]
pub(in crate::windows) mod win;

#[cfg(test)]
mod tests;
