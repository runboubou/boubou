//! Windows setup and recovery. The tray and window present the same reason.
#[cfg(windows)]
use boubou_game_link::windows as status;
// Use the same data types in portable tests without linking the Windows host.
#[cfg(not(windows))]
#[path = "../../game-link/host/console/desktop_status.rs"]
mod status;
use status::{Setup, State, Trouble};

pub const ATTENTION: &str = "Needs attention";

pub fn guidance(trouble: Trouble) -> (&'static str, &'static str) {
    match trouble {
        Trouble::Options => (
            "Some start options are missing or wrong.",
            "Check the game folder and voice program options.",
        ),
        Trouble::VoiceProgram => (
            "BouBou cannot use a program given for voice.",
            "Use --voice-program <APP ID>=<PATH TO EXE>, once per app.",
        ),
        Trouble::Model => (
            "BouBou could not prepare the selected models.",
            "Check the connection and free memory, then try again.",
        ),
        Trouble::DiskSpace => (
            "There isn't enough disk space.",
            "Free up space, then try again.",
        ),
        Trouble::Interrupted => ("The conversation stopped.", "Try again in the game."),
        Trouble::Failed => (
            "BouBou stopped answering games.",
            "Try again, or quit BouBou and start it again.",
        ),
    }
}

pub fn retry(trouble: Trouble) -> Option<&'static str> {
    match trouble {
        Trouble::Options | Trouble::VoiceProgram => None,
        _ => Some("Try again"),
    }
}

/// Beside BouBou's name.
#[cfg(windows)]
pub fn name(setup: Setup) -> &'static str {
    match setup {
        Setup::Checking => "Checking",
        Setup::Standby => "Standby",
        Setup::Downloading { .. } => "Preparing",
        Setup::WaitingForMemory => "Waiting for memory",
        Setup::Paused => "Paused",
        Setup::Ready | Setup::MissingFiles => "Ready",
    }
}

/// The row below it.
pub fn line(setup: Setup) -> Option<String> {
    match setup {
        Setup::Downloading { done, total } => {
            Some(format!("Downloading: {}", progress(done, total)))
        }
        Setup::Paused => Some("Your progress is saved.".into()),
        _ => None,
    }
}

/// What the person can do about it, in the menu and in the window.
pub fn action(setup: Setup) -> Option<(Action, &'static str)> {
    match setup {
        Setup::MissingFiles => Some((Action::TryAgain, "Retry game download")),
        Setup::Paused => Some((Action::Resume, "Resume")),
        Setup::WaitingForMemory => Some((Action::Pause, "Pause")),
        _ => None,
    }
}

fn heading(setup: Setup) -> &'static str {
    match setup {
        Setup::Checking => "Checking files",
        Setup::Standby => "BouBou is installed.",
        Setup::Downloading { .. } => "Getting ready",
        Setup::WaitingForMemory => "Waiting for memory",
        Setup::Paused => "Paused",
        Setup::Ready => "BouBou is ready.",
        Setup::MissingFiles => "Game files needed",
    }
}

/// How far a download is, in the unit of its total.
fn progress(done: u64, total: u64) -> String {
    let megabytes = total.div_ceil(1_000_000);
    if megabytes < 1000 {
        return format!("{} of {megabytes} MB", done / 1_000_000);
    }
    format!("{:.1} of {:.1} GB", done as f64 / 1e9, total as f64 / 1e9)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Pause,
    Resume,
    TryAgain,
}

impl Action {
    /// Whether this choice leaves the setup paused, also if it is already. One that ended before
    /// the choice must not start paused the next time.
    pub fn pauses(self, setup: Option<Setup>) -> bool {
        self == Self::Pause && matches!(setup, Some(Setup::WaitingForMemory | Setup::Paused))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Bar {
    #[default]
    Hidden,
    /// Nobody can tell how long it takes.
    Busy,
    Percent(u8),
}

/// What the window shows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Page {
    pub heading: &'static str,
    pub detail: String,
    pub bar: Bar,
    pub amount: String,
    /// Whether it offers Start with Windows.
    pub startup: bool,
    pub action: Option<(Action, &'static str)>,
    /// Nothing is left to prepare. A window that showed how far that was soon closes by itself.
    pub done: bool,
}

impl Page {
    /// As in the menu, a trouble hides everything else, and a connected app comes after the setup.
    pub fn new(trouble: Option<Trouble>, setup: Option<Setup>, state: Option<&State>) -> Self {
        let mut page = Self::default();
        if let Some(trouble) = trouble {
            page.heading = ATTENTION;
            let (cause, advice) = guidance(trouble);
            page.detail = format!("{cause}\n{advice}");
            page.action = retry(trouble).map(|retry| (Action::TryAgain, retry));
            return page;
        }
        let unfinished = setup.filter(|&setup| setup != Setup::Ready);
        if let (None, Some(setup)) = (state, unfinished) {
            page.heading = heading(setup);
            page.detail = "You can keep using your computer.".into();
            page.bar = Bar::Busy;
            page.startup = true;
            page.action = action(setup);
            match setup {
                Setup::Downloading { done, total } => {
                    let percent = (done.saturating_mul(100) / total.max(1)).min(100) as u8;
                    page.bar = Bar::Percent(percent);
                    page.amount = progress(done, total);
                }
                Setup::Standby => {
                    page.bar = Bar::Hidden;
                    page.detail =
                        "Open an app that uses BouBou. Approve its download from the tray.".into();
                }
                Setup::WaitingForMemory => {
                    page.detail = "BouBou will continue when another session finishes.".into()
                }
                Setup::MissingFiles => {
                    page.bar = Bar::Hidden;
                    page.detail = "The game needs files to connect.".into();
                }
                Setup::Paused => {
                    page.bar = Bar::Hidden;
                    page.detail = line(setup).unwrap_or_default();
                }
                _ => {}
            }
            return page;
        }
        page.done = true;
        let (title, detail) = match (state, setup) {
            (Some(State::Connected(app, ..)), _) => (
                "Connected",
                app.as_deref().unwrap_or("An app is using BouBou."),
            ),
            (Some(State::Preparing), _) => ("Preparing", "BouBou is loading for your app."),
            (None, Some(setup)) => (
                heading(setup),
                "Go back to your app. You can reopen BouBou from the Start menu.",
            ),
            // This launch had nothing to prepare.
            (None, None) => (
                "BouBou is running.",
                "You can reopen it from the Start menu.",
            ),
        };
        page.heading = title;
        page.detail = detail.into();
        page
    }
}

#[cfg(test)]
#[path = "view/tests.rs"]
mod tests;
