//! Why the desktop app answers no games, or why the connected one has no voice, in fixed words
//! for its menu.

use super::mic::MicError;

/// The state beside BouBou's name in the menu, and the heading of the setup window.
pub const ATTENTION: &str = "Needs attention";

/// Games get no answer until the person does something about it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trouble {
    Options,
    VoiceProgram,
    Model,
    Failed,
}

impl Trouble {
    pub fn cause(self) -> &'static str {
        match self {
            Self::Options => "Some start options are missing or wrong.",
            Self::VoiceProgram => "BouBou cannot use a program given for voice.",
            Self::Model => "BouBou could not prepare the selected models.",
            Self::Failed => "BouBou stopped answering games.",
        }
    }

    pub fn advice(self) -> &'static str {
        match self {
            Self::Options => "Check the game folder and voice program options.",
            Self::VoiceProgram => "Use --voice-program <APP ID>=<PATH TO EXE>, once per app.",
            Self::Model => "Check the connection and free memory, then try again.",
            Self::Failed => "Try again, or quit BouBou and start it again.",
        }
    }

    pub fn retry(self) -> Option<&'static str> {
        match self {
            Self::Options | Self::VoiceProgram => None,
            _ => Some("Try again"),
        }
    }
}

/// Why the connected game has no voice. Typing goes on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VoiceOff {
    /// Windows keeps the microphone from BouBou.
    Denied,
    /// There is no microphone.
    Missing,
    /// The microphone's format is not supported.
    Format,
    /// The microphone did not open for another reason, as when an app has it to itself.
    Unopened,
    /// The open microphone stopped, or another one became the default.
    Stopped,
    /// Anything else: the talk key, memory or the clock failed.
    Failed,
}

impl VoiceOff {
    pub fn cause(self) -> &'static str {
        match self {
            Self::Denied => "Windows may be blocking the microphone.",
            Self::Missing => "BouBou found no microphone.",
            Self::Format => "BouBou cannot use this microphone's format.",
            Self::Unopened => "The microphone did not open.",
            Self::Stopped => "The microphone stopped or changed.",
            Self::Failed => "Voice is not working.",
        }
    }

    /// The one thing to do about it. BouBou keeps looking for a microphone, but only a new
    /// session starts the talk key again.
    pub fn advice(self) -> &'static str {
        match self {
            Self::Denied => "Allow it in Windows settings, then restart the game.",
            Self::Missing => "Connect one, then hold the key again.",
            Self::Format => "Set it to 48000 Hz in Sound settings, then try again.",
            Self::Unopened => "Close other apps that use it, then hold the key again.",
            Self::Stopped => "Hold the key again to speak.",
            Self::Failed => "Restart the game. If that fails, restart BouBou.",
        }
    }

    /// Whether the menu offers **Open Microphone settings**.
    pub fn opens_settings(self) -> bool {
        self == Self::Denied
    }
}

impl From<MicError> for VoiceOff {
    fn from(error: MicError) -> Self {
        match error {
            MicError::Denied => Self::Denied,
            MicError::NoDevice => Self::Missing,
            MicError::Unsupported => Self::Format,
            MicError::Failed => Self::Unopened,
            MicError::Storage | MicError::Clock => Self::Failed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::desktop_state::SILENT;
    use super::*;
    use std::collections::HashSet;

    const TROUBLES: [Trouble; 4] = [
        Trouble::Options,
        Trouble::VoiceProgram,
        Trouble::Model,
        Trouble::Failed,
    ];

    const VOICE_OFF: [VoiceOff; 6] = [
        VoiceOff::Denied,
        VoiceOff::Missing,
        VoiceOff::Format,
        VoiceOff::Unopened,
        VoiceOff::Stopped,
        VoiceOff::Failed,
    ];

    #[test]
    fn every_reason_is_a_short_cause_and_a_short_action() {
        let mut reasons = TROUBLES.map(|why| (why.cause(), why.advice())).to_vec();
        reasons.extend(VOICE_OFF.map(|why| (why.cause(), why.advice())));
        reasons.push((SILENT[0], SILENT[1]));
        for (cause, advice) in &reasons {
            for line in [*cause, *advice] {
                assert!(line.ends_with('.') && line.len() <= 60, "{line}");
                // A menu starts a column at a tab and underlines the letter after an `&`.
                assert!(!line.contains(['\t', '\n', '&']), "{line}");
            }
        }
        // The menu tells them apart.
        let causes: HashSet<_> = reasons.iter().map(|(cause, _)| cause).collect();
        assert_eq!(causes.len(), reasons.len());
    }

    #[test]
    fn only_a_denial_leads_to_the_microphone_settings() {
        for why in VOICE_OFF {
            assert_eq!(why.opens_settings(), why == VoiceOff::Denied);
        }
    }

    #[test]
    fn only_wrong_options_need_a_new_launch() {
        for trouble in TROUBLES {
            let options = matches!(trouble, Trouble::Options | Trouble::VoiceProgram);
            assert_eq!(trouble.retry().is_none(), options);
        }
    }
}
