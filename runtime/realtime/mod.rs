//! Events from one active conversation.
#[derive(Debug, PartialEq)]
pub enum Output {
    Heard(String),
    Text(String),
    Audio(Vec<i16>),
    /// The modular runner detected speech and cancelled its reply.
    SpeechStarted,
    Done,
    /// The modular runner could not finish its reply. It can still answer the next turn.
    Failed(String),
    Interrupted,
    ContextCleared,
}
