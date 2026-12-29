//! Windows host facts. Desktop decides how to present them.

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
    MissingFiles,
    Paused,
    Ready,
}

/// Games get no answer until the person does something about it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trouble {
    Options,
    VoiceProgram,
    Model,
    DiskSpace,
    Interrupted,
    Failed,
}

/// Why a program cannot be approved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProgramRefusal {
    /// Not the full path of an `.exe` file that exists.
    File,
    Runtime,
    /// In the Windows folder.
    System,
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

/// Fixed words and names, or the checked ID of an app in the shared folder. No other text that a
/// game sends can show in the menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum State {
    /// The runner is loading for a game, that game has not answered yet, or it went quiet.
    Preparing,
    /// The game has answered. Its app ID, or its name if BouBou knows the game, and the switch for
    /// its voice, if it has one. Then whether replies can sound.
    Connected(Option<String>, Option<Switch>, bool),
}

/// Whether the app in the shared folder may have voice, as the person decides in the menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Switch {
    pub app_id: String,
    pub on: bool,
    /// The person cannot change it now.
    pub fixed: bool,
}
