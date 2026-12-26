use super::*;
use crate::stt::transcription_command;

mod hosts;
mod inventory;
mod preparation;
mod runners;
mod voice_selection;

/// The codes `command` gives its runner. `Some(None)` keeps out those of the shell.
fn language_codes(command: &Command) -> Option<Option<&std::ffi::OsStr>> {
    let mut envs = command.get_envs();
    envs.find_map(|(name, codes)| (name == "BOUBOU_LANGUAGE_CODES").then_some(codes))
}
