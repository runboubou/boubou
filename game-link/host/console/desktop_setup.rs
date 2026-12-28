//! Progress while Runtime prepares the models requested by one game.
use super::desktop_state::State;
use super::desktop_trouble::{ATTENTION, Trouble};

/// How far the setup is, for the menu and the window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Setup {
    Checking,
    /// BouBou can run here, but no app has asked for it yet, so it has downloaded nothing.
    Standby,
    Downloading {
        done: u64,
        total: u64,
    },
    WaitingForMemory,
    Paused,
    Ready,
}

impl Setup {
    /// Beside BouBou's name.
    #[cfg(windows)]
    pub fn name(self) -> &'static str {
        match self {
            Self::Checking => "Checking",
            Self::Standby => "Standby",
            Self::Downloading { .. } => "Preparing",
            Self::WaitingForMemory => "Waiting for memory",
            Self::Paused => "Paused",
            Self::Ready => "Ready",
        }
    }

    /// The row below it.
    pub fn line(self) -> Option<String> {
        match self {
            Self::Downloading { done, total } => {
                Some(format!("Downloading: {}", progress(done, total)))
            }
            Self::Paused => Some("Your progress is saved.".into()),
            _ => None,
        }
    }

    /// What the person can do about it, in the menu and in the window.
    pub fn action(self) -> Option<(Action, &'static str)> {
        match self {
            Self::Paused => Some((Action::Resume, "Resume")),
            Self::Standby | Self::Ready => None,
            _ => Some((Action::Pause, "Pause")),
        }
    }

    fn heading(self) -> &'static str {
        match self {
            Self::Checking => "Checking files",
            Self::Standby => "BouBou is installed.",
            Self::Downloading { .. } => "Getting ready",
            Self::WaitingForMemory => "Waiting for memory",
            Self::Paused => "Paused",
            Self::Ready => "BouBou is ready.",
        }
    }
}

/// How far a download is, in the unit of its total.
pub(super) fn progress(done: u64, total: u64) -> String {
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
        self == Self::Pause && setup.is_some_and(|setup| setup.action().is_some())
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
            page.detail = format!("{}\n{}", trouble.cause(), trouble.advice());
            page.action = trouble.retry().map(|retry| (Action::TryAgain, retry));
            return page;
        }
        let unfinished = setup.filter(|&setup| setup != Setup::Ready);
        if let (None, Some(setup)) = (state, unfinished) {
            page.heading = setup.heading();
            page.detail = "You can keep using your computer.".into();
            page.bar = Bar::Busy;
            page.startup = true;
            page.action = setup.action();
            match setup {
                Setup::Downloading { done, total } => {
                    let percent = (done.saturating_mul(100) / total.max(1)).min(100) as u8;
                    page.bar = Bar::Percent(percent);
                    page.amount = progress(done, total);
                }
                Setup::Standby => {
                    page.bar = Bar::Hidden;
                    page.detail = "Open an app that uses BouBou. The download starts then.".into();
                }
                Setup::WaitingForMemory => {
                    page.detail = "BouBou will continue when another session finishes.".into()
                }
                Setup::Paused => {
                    page.bar = Bar::Hidden;
                    page.detail = setup.line().unwrap_or_default();
                }
                _ => {}
            }
            return page;
        }
        page.done = true;
        let (heading, detail) = match (state, setup) {
            (Some(State::Connected(app, ..)), _) => (
                "Connected",
                app.as_deref().unwrap_or("An app is using BouBou."),
            ),
            (Some(State::Preparing), _) => ("Preparing", "BouBou is loading for your app."),
            (None, Some(setup)) => (
                setup.heading(),
                "Go back to your app. You can reopen BouBou from the Start menu.",
            ),
            // This launch had nothing to prepare.
            (None, None) => (
                "BouBou is running.",
                "You can reopen it from the Start menu.",
            ),
        };
        page.heading = heading;
        page.detail = detail.into();
        page
    }
}

#[cfg(test)]
mod tests;
