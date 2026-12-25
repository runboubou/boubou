//! Why the desktop app answers no games, or why the connected one has no voice, in fixed words
//! for its menu.

use super::{desktop_setup, mic::MicError};
use crate::host::{
    adapter::Unfit,
    exit::ModelStopped,
    verify::{NoSpace, Unverified, download::disconnected},
};
use boubou_runtime::workers::pool::Unavailable;
use std::borrow::Cow;

/// The state beside BouBou's name in the menu, and the heading of the setup window.
pub const ATTENTION: &str = "Needs attention";

/// Games get no answer until the person does something about it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trouble {
    /// The start options don't name a complete runner.
    Options,
    /// A `--voice-program` option is wrong.
    VoiceProgram,
    /// Another BouBou holds the mailbox writer lock.
    Occupied,
    /// An API request still needs the installed files or memory.
    Busy,
    /// The installed runner failed its check.
    Files,
    /// The same for the runner that the app downloaded, so it can also repair it.
    Damaged,
    /// The drive lacks space for the runner.
    Space(NoSpace),
    /// The connection failed while the runner was downloaded.
    Download,
    /// The runner could not be prepared for another reason, as when Windows refuses its folder.
    Prepare,
    /// The downloaded runner did not complete its first reply.
    Reply,
    /// Windows is older than Windows 11, or the processor is not x64.
    Windows,
    /// No NVIDIA card was found.
    Card,
    /// No card is new enough.
    OldCard,
    /// The card has too little memory.
    Memory,
    /// The card's driver is too old.
    Driver,
    /// The local model's process ended by itself.
    Model,
    /// Anything else: the runner, lock file, game folder, mailbox or playback failed.
    Failed,
}

impl Trouble {
    pub fn cause(self) -> &'static str {
        match self {
            Self::Options => "Some start options are missing or wrong.",
            Self::VoiceProgram => "BouBou cannot use a program given for voice.",
            Self::Occupied => "Another BouBou is answering games.",
            Self::Busy => "BouBou is busy with another request.",
            Self::Files => "BouBou could not verify its runner files.",
            Self::Damaged => "BouBou's files need repair.",
            Self::Space(_) => "The drive is too full.",
            Self::Download => "BouBou could not get its files.",
            Self::Prepare => "BouBou could not prepare its files.",
            Self::Reply => "BouBou could not complete a local reply.",
            Self::Windows => "BouBou cannot run on this version of Windows.",
            Self::Card => "BouBou found no NVIDIA graphics card.",
            Self::OldCard => "BouBou cannot run on this graphics card.",
            Self::Memory => "This graphics card has too little memory.",
            Self::Driver => "The NVIDIA driver is too old.",
            Self::Model => "The local model stopped.",
            Self::Failed => "BouBou stopped answering games.",
        }
    }

    /// The one thing to do about it.
    pub fn advice(self) -> Cow<'static, str> {
        let advice = match self {
            Self::Space(space) => return space.to_string().into(),
            Self::Options => "Use --runner, --index and --index-sha256 together.",
            Self::VoiceProgram => "Use --voice-program <APP ID>=<PATH TO EXE>, once per app.",
            Self::Occupied => "Quit the other copy, then try again.",
            Self::Busy => "Wait for that request to finish, then try again.",
            Self::Files => "Reinstall them, then try again.",
            Self::Damaged => "Repair downloads only what is damaged.",
            Self::Download => "Check your internet connection, then try again.",
            Self::Reply => "Close other apps to free memory, then try again.",
            Self::Windows => "It needs Windows 11 on an x64 PC.",
            Self::Card => "If you have one, install its driver, then try again.",
            Self::OldCard | Self::Memory => "It needs an NVIDIA RTX card with 8 GB or more.",
            Self::Driver => "Install version 616.92 or later, then try again.",
            Self::Prepare | Self::Model | Self::Failed => {
                "Try again, or quit BouBou and start it again."
            }
        };
        advice.into()
    }

    /// The row in the menu that tries again. Only a new launch can correct the start options.
    pub fn retry(self) -> Option<&'static str> {
        match self {
            Self::Options | Self::VoiceProgram => None,
            Self::Damaged => Some("Repair"),
            _ => Some("Try again"),
        }
    }

    /// The same trouble with a runner that the app downloaded.
    pub fn repairable(self) -> Self {
        match self {
            Self::Files => Self::Damaged,
            trouble => trouble,
        }
    }
}

/// Keeps only the cause that the error's type proves, because its text can hold private paths.
impl From<anyhow::Error> for Trouble {
    fn from(error: anyhow::Error) -> Self {
        if error.is::<Unverified>() {
            Self::Files
        } else if error.is::<Unavailable>() {
            Self::Busy
        } else if error.is::<ModelStopped>() {
            Self::Model
        } else if let Some(unfit) = error.downcast_ref() {
            match unfit {
                Unfit::Windows => Self::Windows,
                Unfit::Missing => Self::Card,
                Unfit::TooOld => Self::OldCard,
                Unfit::Memory => Self::Memory,
                Unfit::Driver => Self::Driver,
            }
        } else if let Some(space) = error.downcast_ref() {
            Self::Space(*space)
        } else if let Some(failed) = error.downcast_ref() {
            match failed {
                desktop_setup::Failed::Download if disconnected(&error) => Self::Download,
                desktop_setup::Failed::Download => Self::Prepare,
                desktop_setup::Failed::Reply => Self::Reply,
            }
        } else {
            Self::Failed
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
    use crate::host::{
        adapter::select_card, exit::unclean, playback::PlaybackError, turn::playback,
        verify::runner_until,
    };
    use anyhow::{Result, anyhow, bail};
    use std::{collections::HashSet, path::Path};

    const TROUBLES: [Trouble; 17] = [
        Trouble::Options,
        Trouble::VoiceProgram,
        Trouble::Occupied,
        Trouble::Busy,
        Trouble::Files,
        Trouble::Damaged,
        Trouble::Space(NoSpace(u64::MAX)),
        Trouble::Download,
        Trouble::Prepare,
        Trouble::Reply,
        Trouble::Windows,
        Trouble::Card,
        Trouble::OldCard,
        Trouble::Memory,
        Trouble::Driver,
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
        reasons.extend(VOICE_OFF.map(|why| (why.cause(), why.advice().into())));
        reasons.push((SILENT[0], SILENT[1].into()));
        for (cause, advice) in &reasons {
            for line in [*cause, &**advice] {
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

    #[test]
    fn only_a_downloaded_runner_offers_a_repair() {
        for trouble in TROUBLES {
            let repairs = trouble == Trouble::Damaged;
            assert_eq!(trouble.retry() == Some("Repair"), repairs);
            let files = matches!(trouble, Trouble::Files | Trouble::Damaged);
            assert_eq!(trouble.repairable() == Trouble::Damaged, files);
        }
    }

    #[test]
    fn an_error_leaves_only_fixed_words() {
        let error = anyhow!(r"Cannot open C:\Users\Mara\runner");
        assert_eq!(Trouble::from(error), Trouble::Failed);
    }

    #[test]
    fn only_the_type_of_an_error_names_its_cause() {
        type Check = fn() -> Result<()>;
        let (go, cancelled): (Check, Check) = (|| Ok(()), || bail!("T1 startup cancelled."));
        let absent = Path::new("absent");
        let files = |pin: &str, check| runner_until(absent, absent, pin, check).unwrap_err();
        let card =
            |current, check: Check| select_card(&[], |_| Ok(1), || current, &check).unwrap_err();
        let digest = "0".repeat(64);
        for (error, trouble) in [
            (files(&digest, go), Trouble::Files),
            // A malformed digest says nothing about the files.
            (files("0", go), Trouble::Failed),
            (files(&digest, cancelled), Trouble::Failed),
            (card(true, go), Trouble::Card),
            // A card may have come or gone meanwhile.
            (card(false, go), Trouble::Failed),
            (card(true, cancelled), Trouble::Failed),
            (Unfit::Windows.into(), Trouble::Windows),
            (Unfit::TooOld.into(), Trouble::OldCard),
            (Unfit::Memory.into(), Trouble::Memory),
            (Unfit::Driver.into(), Trouble::Driver),
            (unclean(71), Trouble::Model),
            (unclean(1), Trouble::Failed),
            (Unavailable::Capacity.into(), Trouble::Busy),
            (
                anyhow::Error::new(Unavailable::Busy).context(desktop_setup::Failed::Download),
                Trouble::Busy,
            ),
            (
                anyhow::Error::msg(NoSpace(1)).context(desktop_setup::Failed::Download),
                Trouble::Space(NoSpace(1)),
            ),
            (
                anyhow!("Refused.").context(desktop_setup::Failed::Download),
                Trouble::Prepare,
            ),
            (
                anyhow!("Silent.").context(desktop_setup::Failed::Reply),
                Trouble::Reply,
            ),
            // The step hides no better cause.
            (
                files(&digest, go).context(desktop_setup::Failed::Reply),
                Trouble::Files,
            ),
            (
                unclean(71).context(desktop_setup::Failed::Reply),
                Trouble::Model,
            ),
            (playback(PlaybackError::QueueFull), Trouble::Failed),
            (playback(PlaybackError::Storage), Trouble::Failed),
        ] {
            let text = error.to_string();
            // Words that a caller adds hide no cause.
            assert_eq!(
                Trouble::from(error.context("Cannot start.")),
                trouble,
                "{text}"
            );
            // The same words without the type prove nothing.
            assert_eq!(Trouble::from(anyhow!(text)), Trouble::Failed);
        }
    }
}
