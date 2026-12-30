//! One peer supplies request IDs, commands and player positions. Only that
//! peer knows how requests and events are represented on its transport.
use super::{Description, Item, Response, Update};
use serde::Serialize;
use serde_json::Value;

#[derive(Debug)]
pub struct InvalidSetting {
    pub code: &'static str,
    pub field: &'static str,
    pub range: Option<(u32, u32)>,
}

#[derive(Debug)]
pub enum Command {
    Update(Update),
    Append(Vec<i16>),
    Commit {
        after: Option<String>,
    },
    Clear,
    /// One independent mono clip at the session input rate. Leave the
    /// streaming input buffer and conversation untouched.
    Transcribe(Vec<i16>),
    Record {
        item: Item,
        after: Option<String>,
    },
    Retrieve(String),
    Delete {
        item_id: String,
        after: Option<String>,
    },
    Reply(Response),
    /// Supply more text for an open line. None seals the line.
    Say {
        response_id: String,
        text: Option<String>,
    },
    Cancel {
        target: Option<Target>,
        stopped: Option<bool>,
    },
    Playback {
        item_id: String,
        heard: Heard,
        stopped: Option<bool>,
    },
    /// Put a malformed input in order with valid requests. An earlier
    /// pending transcript cannot replace a later rejected question.
    Invalid {
        field: String,
        input: InvalidInput,
    },
}

#[derive(Debug)]
pub enum InvalidInput {
    User,
    Append,
    Commit,
    Say(Option<String>),
}

#[derive(Debug)]
pub enum Target {
    Request(String),
    Response(String),
}

/// Why a local client is ending prior output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Interrupt {
    /// Yield to other work. Cancelling private work preserves the dialogue.
    Cancel,
    /// Confirmed new input supersedes a previous turn before words arrive.
    NewInput,
    /// An explicit stop can mark an unheard answer in history.
    Stop,
}

/// Absolute position in the item's delivered audio, or a player that
/// switched to captions before accepting its first frame.
#[derive(Debug, Clone, Copy)]
pub enum Heard {
    Samples(u64),
    Millis(u64),
    TextOnly,
    /// The player will supply a final position for this item.
    Queued,
}

#[derive(Debug)]
pub struct Event {
    pub request: Option<String>,
    pub kind: Output,
}

#[derive(Debug)]
pub enum Output {
    Opened(Description),
    Updated(Description),
    Position(String),
    Refused {
        code: &'static str,
        field: String,
        range: Option<(u32, u32)>,
    },
    Cleared,
    Committed {
        item_id: String,
        retained: bool,
    },
    Started {
        item_id: String,
        at_ms: u64,
    },
    Stopped {
        item_id: String,
        at_ms: u64,
    },
    /// Replace the whole draft, including when the replacement is empty.
    Interim {
        item_id: String,
        text: String,
    },
    Discarded {
        item_id: String,
    },
    Transcript {
        item_id: String,
        text: String,
        language: Option<String>,
        position: Option<String>,
    },
    TranscriptionFailed {
        item_id: String,
        code: &'static str,
    },
    Recorded {
        item: Item,
        position: String,
    },
    Retrieved(Item),
    Deleted {
        item_id: String,
        position: String,
    },
    Truncated {
        item_id: String,
        text: String,
        position: Option<String>,
        audio_end_ms: u64,
    },
    Created(ReplyInfo),
    Announced {
        response_id: String,
        item_id: String,
        audio: bool,
    },
    Delta {
        response_id: String,
        item_id: String,
        text: String,
        audio: bool,
    },
    Audio {
        response_id: String,
        item_id: String,
        rate: u32,
        pcm: Vec<i16>,
    },
    Done {
        response: ReplyInfo,
        status: Status,
        item_id: Option<String>,
        text: String,
        calls: Vec<Call>,
        position: Option<String>,
    },
}

#[derive(Debug, Clone)]
pub struct ReplyInfo {
    pub id: String,
    pub conversation_id: Option<String>,
    pub metadata: Value,
    pub audio: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Completed,
    Failed(&'static str),
    /// Speech failed. A completed generation can still supply validated proposals.
    SpeechFailed(&'static str),
    Cancelled,
    Incomplete,
}

#[derive(Debug, Serialize)]
pub struct Call {
    pub id: String,
    pub call_id: String,
    pub name: String,
    pub arguments: String,
}
