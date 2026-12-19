//! Why the desktop app answers no games, in fixed words for its menu.

/// Games get no answer until the person does something about it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Trouble {
    /// The start options don't name a complete runner.
    Options,
    /// Another BouBou holds the mailbox writer lock.
    Occupied,
    /// The host stopped answering games: the runner, lock file, game folder, mailbox or sound failed.
    Failed,
}

impl Trouble {
    pub(crate) fn cause(self) -> &'static str {
        match self {
            Self::Options => "Some start options are missing or wrong.",
            Self::Occupied => "Another BouBou is answering games.",
            Self::Failed => "BouBou stopped answering games.",
        }
    }

    /// The one thing to do about it.
    pub(crate) fn advice(self) -> &'static str {
        match self {
            Self::Options => "Use --runner, --index and --index-sha256 together.",
            Self::Occupied => "Quit the other copy, then try again.",
            Self::Failed => "Try again, or quit BouBou and start it again.",
        }
    }

    /// Whether the menu offers **Try again**. Only a new launch can correct the start options.
    pub(crate) fn can_retry(self) -> bool {
        self != Self::Options
    }
}

/// Drops the error, because its text can hold private paths.
impl From<anyhow::Error> for Trouble {
    fn from(_: anyhow::Error) -> Self {
        Self::Failed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_trouble_is_a_short_cause_and_a_short_action() {
        let troubles = [Trouble::Options, Trouble::Occupied, Trouble::Failed];
        for trouble in troubles {
            for line in [trouble.cause(), trouble.advice()] {
                assert!(line.ends_with('.') && line.len() <= 60, "{line}");
                // A menu starts a column at a tab and underlines the letter after an `&`.
                assert!(!line.contains(['\t', '\n', '&']), "{line}");
            }
        }
    }

    #[test]
    fn only_wrong_options_need_a_new_launch() {
        assert!(!Trouble::Options.can_retry());
        assert!(Trouble::Occupied.can_retry() && Trouble::Failed.can_retry());
    }

    #[test]
    fn an_error_leaves_only_fixed_words() {
        let error = anyhow::anyhow!(r"Cannot open C:\Users\Mara\runner");
        assert_eq!(Trouble::from(error), Trouble::Failed);
    }
}
