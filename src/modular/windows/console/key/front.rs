//! Whether the talk key is meant for the linked app (#181 §3.6). The mailbox
//! names no window or process, so the key counts only while a program that BouBou
//! knows or the host approved for that app is in front. Anything unclear leaves
//! typing only. The same programs tell whether an app that went quiet still runs.

use crate::shared::link::{Button, app::App};
use approved::Approval;
pub(crate) use approved::{Approvals, Approved};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

pub(crate) mod approved;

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

/// The program file of a process.
pub(in crate::windows) struct Image {
    path: PathBuf,
    /// Its real path, looked up when first needed and then kept, or `None` if that failed.
    real: OnceLock<Option<PathBuf>>,
}

impl Image {
    pub(in crate::windows) fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            real: OnceLock::new(),
        }
    }

    fn real(&self) -> Option<&Path> {
        let real = || self.path.canonicalize().ok();
        self.real.get_or_init(real).as_deref()
    }
}

/// The programs that count as an app. Windows ignores case in file names.
#[derive(Clone)]
enum Programs {
    /// Any program with one of these file names.
    Named(&'static [String]),
    /// Only the approved one, while the approval stands.
    Approved(Arc<Approval>),
}

impl PartialEq for Programs {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Named(one), Self::Named(other)) => one == other,
            // The same program approved again is a new approval.
            (Self::Approved(one), Self::Approved(other)) => Arc::ptr_eq(one, other),
            _ => false,
        }
    }
}

impl Programs {
    /// Those of `app`, if any are known. An app in the shared folder has only the one that the
    /// host approved for its ID, even if that ID is the `game` of a shipped app.
    fn of(app: App, approvals: &Approvals) -> Option<Self> {
        match app {
            App::Shared(id) => Some(Self::Approved(approvals.of(id)?)),
            App::Named(game) => Some(Self::Named(&known(game)?.programs)),
        }
    }

    fn count(&self, image: &Image) -> bool {
        match self {
            Self::Named(programs) => {
                let path = image.path.to_string_lossy();
                let name = path.rsplit('\\').next().unwrap_or_default();
                programs
                    .iter()
                    .any(|program| program.eq_ignore_ascii_case(name))
            }
            Self::Approved(approval) => image.real().is_some_and(|real| approval.covers(real)),
        }
    }

    fn stand(&self) -> bool {
        match self {
            Self::Named(_) => true,
            Self::Approved(approval) => approval.stands(),
        }
    }
}

/// The programs that count as an app, and until when that matters.
type Term = (Programs, Instant);

/// Until when the linked app takes held speech, with which key, and the programs that
/// count as that app. The console keeps it up to date, and the key thread asks it at
/// every read of the key.
#[derive(Default)]
pub(in crate::windows) struct Grant {
    approvals: Arc<Approvals>,
    state: Mutex<State>,
}

#[derive(Clone, Default)]
struct State {
    talk: Option<Term>,
    /// The key that counts while `talk` lasts.
    button: Option<Button>,
    /// The app whose program is looked for in front, to learn whether it can have
    /// held speech at all.
    look: Option<Term>,
    /// The programs of which one has been in front.
    seen: Option<Programs>,
}

impl Grant {
    pub(in crate::windows) fn new(approvals: Arc<Approvals>) -> Self {
        Self {
            approvals,
            state: Mutex::default(),
        }
    }

    /// Whether the talk key can ever count for `app`.
    pub(in crate::windows) fn knows(&self, app: App) -> bool {
        Programs::of(app, &self.approvals).is_some()
    }

    /// The approval of this app in the shared folder, if it has one.
    pub(in crate::windows) fn approval(&self, app_id: &str) -> Option<Arc<Approval>> {
        self.approvals.of(app_id)
    }

    fn term(&self, app: Option<(App, Instant)>) -> Option<Term> {
        app.and_then(|(app, until)| Some((Programs::of(app, &self.approvals)?, until)))
    }

    /// Replaces the last grant with an app, its talk key and the time until which it takes
    /// held speech. `None`, or an app with no known program, withdraws it. The trace tells
    /// when the grant comes and goes, because a press made without one is never seen.
    pub(in crate::windows) fn set(&self, talk: Option<(App, Button, Instant)>) {
        let button = talk.map(|(_, button, _)| button);
        let talk = self.term(talk.map(|(app, _, until)| (app, until)));
        let opens = talk.is_some();
        let mut state = self.state();
        state.button = button;
        let before = std::mem::replace(&mut state.talk, talk);
        drop(state);
        match (before.is_some(), opens) {
            (false, true) => crate::trace("key.opened", format_args!("")),
            (true, false) => crate::trace("key.closed", format_args!("")),
            _ => {}
        }
    }

    /// Whether the person has withdrawn the approval behind the last grant, even if they have
    /// approved the app again.
    pub(in crate::windows) fn withdrawn(&self) -> bool {
        (self.state().talk.as_ref()).is_some_and(|(programs, _)| !programs.stand())
    }

    /// Looks for a program of this app in front until the given time. `None`, or an
    /// app with no known program, stops that.
    pub(in crate::windows) fn look(&self, app: Option<(App, Instant)>) {
        self.state().look = self.term(app);
    }

    /// Whether a program looked for now has been in front since the last `forget`. A
    /// game that runs as `java.exe` never gets there.
    pub(in crate::windows) fn seen(&self) -> bool {
        let state = self.state();
        (state.look.as_ref()).is_some_and(|look| state.seen.as_ref() == Some(&look.0))
    }

    /// The next app may run as another program.
    pub(in crate::windows) fn forget(&self) {
        self.state().seen = None;
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The actual deadline, including any temporary microphone-opening extension.
    #[cfg(windows)]
    pub(in crate::windows) fn until(&self) -> Option<Instant> {
        self.state().talk.as_ref().map(|(_, until)| *until)
    }

    /// Extends a live grant from the instant sampled under the lock.
    pub(in crate::windows) fn extend_if_live(
        &self,
        allowance: Duration,
        clock: impl FnOnce() -> Instant,
    ) -> bool {
        let mut state = self.state();
        let Some((programs, until)) = state.talk.as_mut() else {
            return false;
        };
        let now = clock();
        if now >= *until || !programs.stand() {
            return false;
        }
        *until = (*until).max(now + allowance);
        true
    }

    /// The key that counts at `now`. `front` reads the program in front, and is asked only
    /// while the grant or a look lasts.
    pub(in crate::windows) fn button<'a>(
        &self,
        now: Instant,
        front: impl FnOnce() -> Option<&'a Image>,
    ) -> Option<Button> {
        // Copied, so the console never waits for the files.
        let State {
            talk, look, seen, ..
        } = self.state().clone();
        let lasts = |term: &Term| now < term.1;
        let unseen = |look: &Term| seen.as_ref() != Some(&look.0) && lasts(look);
        let (talk, look) = (talk.filter(lasts), look.filter(unseen));
        if talk.is_none() && look.is_none() {
            return None;
        }
        let image = front()?;
        let counts = |(programs, _): &Term| programs.count(image);
        let (talk, look) = (talk.filter(counts), look.filter(counts));
        // The console may have gone on to another app meanwhile.
        let mut state = self.state();
        let stands = |found: &Option<Term>, now: &Option<Term>| {
            let both = found.as_ref().zip(now.as_ref());
            both.is_some_and(|(found, now)| found.0 == now.0)
        };
        if stands(&look, &state.look) {
            state.seen = look.map(|(programs, _)| programs);
        }
        state.button.filter(|_| stands(&talk, &state.talk))
    }
}

fn known(game: &str) -> Option<&'static Known> {
    KNOWN.iter().find(|known| known.id == game)
}

/// The name of `game` for people, if it is known.
pub(in crate::windows) fn name(game: &str) -> Option<&'static str> {
    Some(&known(game)?.name)
}

#[cfg(windows)]
pub(in crate::windows) mod win;

#[cfg(test)]
mod tests;
