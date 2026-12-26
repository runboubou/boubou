//! Mailbox v1 and v2.
//! See <https://runboubou.com/docs/mailbox-reference/> for the contract and `vectors/` for the shared examples.

use super::app::Button;
pub use boubou_runtime::models::definitions::Tier;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value, ser::CharEscape};
use std::{
    collections::{BTreeMap, HashSet},
    fmt, io,
};

/// The protocol version this side speaks.
pub const VERSION: u64 = 2;

/// The longest exact `reply` without a confirmed `long_reply`.
pub const REPLY_CHARACTERS: usize = 256;

/// The models that an app names and the backends that it insists on. A stage without a model
/// stays off.
pub const STAGES: [&str; 6] = [
    "stt",
    "llm",
    "tts",
    "stt_backend",
    "llm_backend",
    "tts_backend",
];

const MODEL_SETTINGS: [&str; 6] = [
    "context_budget",
    "max_output_tokens",
    "temperature",
    "top_p",
    "language",
    "reply_language",
];

/// Game facts: a flat object of strings, numbers and booleans.
pub type Flat = BTreeMap<String, Value>;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Message {
    pub v: u64,
    pub e: String,
    pub s: u64,
    #[serde(flatten)]
    pub body: Body,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Body {
    Hello(Box<Hello>),
    Welcome(Box<Welcome>),
    Turn(Turn),
    Say(Say),
    Delivery(Delivery),
    Act(Act),
    Result(Outcome),
    Cancel(Cancel),
    Event(Event),
    Ask(Ask),
    Answer(Answer),
    Status(Status),
    Report(Report),
    Key(TalkKey),
    Rejected(Rejected),
}

/// Readers ignore the fields a later version adds, so this one alone accepts unknown fields.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Hello {
    pub game: String,
    pub game_version: String,
    pub mod_version: String,
    pub save: String,
    pub name: String,
    pub instructions: String,
    pub tools: Vec<Tool>,
    pub voices: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback: Option<Fallback>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decision_turns: Option<bool>,
    /// Request that a failed player turn ends without a spoken line. `fallback` is then optional.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub silent_failure: Option<bool>,
    /// Omit this request for native selection.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decision_model: Option<DecisionRequest>,
    /// Request the chance to answer a user turn before generation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_reply: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review_offers: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event_reply: Option<bool>,
    /// Offer to report each press of the talk key that the app saw.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub talk_key: Option<bool>,
    /// Request the microphone's state for each reported press that is held.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mic_state: Option<bool>,
    /// Request to name the talk key in each status.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub named_key: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<bool>,
    /// Request `tool_choice` with or without the decision model. An older host ignores this,
    /// but drops a greeting with `tool_choice` alone.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_tool_choice: Option<bool>,
    /// Preserve explicit values, including null, for a field-specific
    /// refusal from Runtime. Ignore unrelated extensions to the greeting.
    #[serde(flatten, deserialize_with = "model_settings")]
    pub settings: Map<String, Value>,
    /// Request a deadline for each `ask`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ask_timeout: Option<bool>,
    /// Request that the model gets nothing but the instructions of an `ask` as its system message.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exact_instructions: Option<bool>,
    /// Request that BouBou leaves out its own rule that spoken replies are brief.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_reply_length: Option<bool>,
    /// Request an exact `reply` of more than 256 characters.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub long_reply: Option<bool>,
    /// Request a `rejected` for each message that BouBou reads and then drops.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rejections: Option<bool>,
    /// Request the ID of the voice that speaks.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub voice_id: Option<bool>,
    /// The model sets that the app works with, best first. A desktop app downloads one of them.
    /// A host that takes `STAGES` refuses this.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profiles: Option<Vec<String>>,
    /// Retain even a null whole-session selector so a native host can refuse it.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub model: Option<Value>,
    /// Keep the greeting readable so the host can refuse the repeated setting by name.
    #[serde(skip)]
    pub duplicate_setting: Option<&'static str>,
    /// See `STAGES`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub llm: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tts: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stt_backend: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub llm_backend: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tts_backend: Option<String>,
}

fn model_settings<'de, D: Deserializer<'de>>(d: D) -> Result<Map<String, Value>, D::Error> {
    let mut values = Map::deserialize(d)?;
    values.retain(|key, _| MODEL_SETTINGS.contains(&key.as_str()));
    Ok(values)
}

/// Keeps an explicit null apart from an omitted field.
fn present<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

impl Hello {
    /// The `STAGES` that the app sent.
    pub fn stages(&self) -> impl Iterator<Item = (&str, &str)> {
        let values = [
            &self.stt,
            &self.llm,
            &self.tts,
            &self.stt_backend,
            &self.llm_backend,
            &self.tts_backend,
        ];
        (STAGES.into_iter().zip(values)).filter_map(|(key, value)| Some((key, value.as_deref()?)))
    }

    /// A hello from a version this host cannot read, kept only to refuse it.
    fn newer(object: &Map<String, Value>) -> Self {
        let text = |key: &str| {
            object
                .get(key)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        };
        Self {
            game: text("game"),
            game_version: text("game_version"),
            mod_version: text("mod_version"),
            save: text("save"),
            name: text("name"),
            ..Self::default()
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionRequest {
    Disabled,
    Enabled,
}

/// Lines by situation, used in turn.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fallback {
    pub no_answer: Vec<String>,
    pub refused: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tool {
    pub name: String,
    pub description: String,
    /// The JSON Schema of the arguments.
    pub parameters: Map<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum Offer {
    Name(String),
    Subset {
        name: String,
        parameter: String,
        values: Vec<String>,
    },
}

impl Offer {
    pub fn name(&self) -> &str {
        match self {
            Self::Name(name) | Self::Subset { name, .. } => name,
        }
    }

    pub fn allows(&self, tool: &Tool, args: &Map<String, Value>) -> bool {
        match self {
            Self::Name(_) => true,
            Self::Subset {
                parameter, values, ..
            } => match args.get(parameter) {
                Some(value) => values.iter().any(|choice| value == choice),
                None => !tool
                    .parameters
                    .get("required")
                    .and_then(Value::as_array)
                    .is_some_and(|keys| keys.iter().any(|key| key == parameter)),
            },
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Welcome {
    pub b: String,
    pub boubou: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub voice: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<bool>,
    /// `tier` and `model` describe a runner with fixed models. Otherwise the stages below do.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tier: Option<Tier>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The model and backend of each stage that runs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub llm: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tts: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stt_backend: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub llm_backend: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tts_backend: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<Refusal>,
    /// A ready v2 welcome confirms the decision status. Pending and failed welcomes omit it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decision_model: Option<DecisionStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decision_turns: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub silent_failure: Option<bool>,
    /// Only after the runner has confirmed manual response creation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_reply: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review_offers: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event_reply: Option<bool>,
    /// The host ignores a press of the talk key that the app did not report.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub talk_key: Option<bool>,
    /// The host's status carries `mic` while a reported press is held.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mic_state: Option<bool>,
    /// The host listens for the key that the app's status names.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub named_key: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_tool_choice: Option<bool>,
    /// Only for an app that sent `context_budget`, once the runner has confirmed it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_budget: Option<ContextBudget>,
    /// The limit in effect, only for an app that asked for it, once the runner has confirmed it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
    /// Effective values, only for settings the app requested.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_language: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f64>,
    /// Only for an app that sent `ask_timeout`, once the runner has left the deadlines to the host.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ask_timeout: Option<AskTimeout>,
    /// Only after the runner has confirmed it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exact_instructions: Option<bool>,
    /// Only after the runner has confirmed it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_reply_length: Option<bool>,
    /// Only for an app that sent `long_reply`, once the runner has confirmed that it reads
    /// every sentence of a line.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub long_reply: Option<LongReply>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rejections: Option<bool>,
    /// Only for an app that sent `voice_id`. Never a private name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub voice_id: Option<String>,
    /// The model set that runs, only for an app that sent `profiles`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
}

impl Welcome {
    /// Each stage with its model and backend.
    pub fn stages(&self) -> [(&'static str, &Option<String>, &Option<String>); 3] {
        [
            ("stt", &self.stt, &self.stt_backend),
            ("llm", &self.llm, &self.llm_backend),
            ("tts", &self.tts, &self.tts_backend),
        ]
    }
}

/// How long an exact `reply` can be.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LongReply {
    /// In Unicode characters.
    pub maximum_characters: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextBudget {
    /// What each prompt and its reply can use together.
    pub total_tokens: u64,
    /// The most that an app can ask for.
    pub maximum_tokens: u64,
}

/// What `ask.timeout_ms` can say.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AskTimeout {
    pub default_ms: u64,
    pub maximum_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionStatus {
    Disabled,
    Enabled,
    Unavailable,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Refusal {
    pub code: Code,
    pub fix: String,
    /// The refused field of the hello.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    /// The range of the refused setting, only with `unsupported_setting`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub minimum: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub maximum: Option<u64>,
}

impl Refusal {
    pub fn new(code: Code, fix: impl Into<String>) -> Self {
        Self {
            code,
            fix: fix.into(),
            field: None,
            minimum: None,
            maximum: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Code {
    UpdateMod,
    UpdateBoubou,
    NotReady,
    /// The hello's fields do not go together, or this host cannot honor one of them.
    InvalidRequest,
    UnsupportedModel,
    UnsupportedBackend,
    BelowMinimum,
    InsufficientCapacity,
    TooLong,
    /// Only for an app that sent the setting.
    UnsupportedSetting,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Turn {
    pub id: String,
    pub r#gen: u64,
    pub input: String,
    pub state: Flat,
    pub offered: Vec<Offer>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<ToolChoice>,
    /// The most tokens of each reply to this turn, in place of the epoch's.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
}

/// A decision about one held utterance. Omit the line to let the model answer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Review {
    pub turn: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offered: Option<Vec<Offer>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<ToolChoice>,
    /// The most tokens of each reply to this turn, in place of the epoch's.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
}

/// Link accepts a subset of Realtime choices. Omission keeps normal selection.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "Value", into = "Value")]
pub enum ToolChoice {
    None,
    Function(String),
}

impl TryFrom<Value> for ToolChoice {
    type Error = &'static str;

    fn try_from(value: Value) -> Result<Self, Self::Error> {
        if value == "none" {
            return Ok(Self::None);
        }
        if let Value::Object(fields) = value
            && fields.len() == 2
            && fields.get("type").is_some_and(|kind| kind == "function")
            && let Some(Value::String(name)) = fields.get("name")
            && tool_name(name)
        {
            return Ok(Self::Function(name.clone()));
        }
        Err("choose none or one function by name")
    }
}

impl From<ToolChoice> for Value {
    fn from(choice: ToolChoice) -> Self {
        match choice {
            ToolChoice::None => Value::from("none"),
            ToolChoice::Function(name) => serde_json::json!({"type":"function","name":name}),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Say {
    pub turn: String,
    pub r#gen: u64,
    pub text: String,
    #[serde(rename = "final")]
    pub done: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heard: Option<String>,
    /// The reply reached its token limit. Only after a welcome confirmed `max_output_tokens`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub incomplete: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Delivery {
    pub b: String,
    pub turn: String,
    pub r#gen: u64,
    pub say: u64,
    pub status: DeliveryStatus,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryStatus {
    TextOnly,
    Completed,
    Interrupted,
    Silent,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Act {
    pub call: String,
    pub turn: String,
    pub r#gen: u64,
    pub name: String,
    pub args: Map<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Outcome {
    pub call: String,
    pub status: Ending,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Optional player-facing line, separate from the reason recorded for the model.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ending {
    Started,
    Silent,
    Done,
    Failed,
    Refused,
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Cancel {
    pub r#gen: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Event {
    pub id: String,
    pub r#gen: u64,
    pub kind: String,
    pub facts: Flat,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offered: Option<Vec<Offer>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply: Option<String>,
    /// The most tokens of each reply to this event, in place of the epoch's.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ask {
    pub id: String,
    pub instructions: String,
    pub input: String,
    /// The total time for the answer. Any value reads, so that a bad one gets the range.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub timeout_ms: Option<Value>,
    /// The most tokens of the answer, in place of the epoch's.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum Answer {
    Done {
        id: String,
        text: String,
    },
    Cancelled {
        id: String,
    },
    Failed {
        id: String,
        reason: Failure,
        /// The refused field and its range, only with `invalid`.
        #[serde(skip_serializing_if = "Option::is_none")]
        field: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        minimum: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        maximum: Option<u64>,
    },
}

impl Answer {
    pub fn failed(id: String, reason: Failure) -> Self {
        Self::Failed {
            id,
            reason,
            field: None,
            minimum: None,
            maximum: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Failure {
    Busy,
    InsufficientCapacity,
    TooLong,
    Timeout,
    Error,
    /// Only for an `ask` with a field that a welcome confirmed.
    Invalid,
    /// Cut off by its token limit. Only after a welcome confirmed `max_output_tokens`.
    MaxOutputTokens,
}

/// BouBou's heartbeat carries `b` and `mode`; the game's carries the rest.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Status {
    pub ack: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub b: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<Mode>,
    /// Only while a press is held, and only after a welcome confirmed `mic_state`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mic: Option<Mic>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub r#gen: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paused: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<Flat>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offered: Option<Vec<Offer>>,
    /// The app's decision on the speech input covered by this acknowledgement.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review: Option<Review>,
    /// The key that the app's player holds to talk, once a welcome confirmed `named_key`.
    /// Without it, BouBou then listens for none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub talk_key: Option<Button>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Idle,
    Listening,
    Thinking,
    Speaking,
}

/// The microphone during the press that the app reported in its `key` message `key`.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mic {
    pub key: u64,
    pub state: MicState,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MicState {
    Preparing,
    Ready,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Report {
    pub note: String,
    pub turns: Vec<String>,
    pub mods: Vec<String>,
    pub log: String,
}

/// A press of the talk key that the app saw, in milliseconds since 1970 on this computer's clock.
/// The message's `s` identifies the press.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TalkKey {
    /// The check before the last one that found the key up.
    pub up: u64,
    /// The first check that found it down.
    pub at: u64,
}

/// Why BouBou dropped a message of the app, or could not fit its turn into the context.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rejected {
    /// The `s` of the app's message.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<u64>,
    /// Names a speech turn, which has no message of its own.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    pub rule: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub minimum: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub maximum: Option<u64>,
    /// The message was a status, which repeats. Not on the wire.
    #[serde(skip)]
    pub status: bool,
}

/// The rule that a message breaks. Only fixed text, so that it never quotes the message.
#[derive(Clone, Debug, PartialEq)]
pub struct Fault {
    pub rule: &'static str,
    pub field: Option<&'static str>,
    pub minimum: Option<u64>,
    pub maximum: Option<u64>,
}

impl Fault {
    pub fn at(field: &'static str, rule: &'static str) -> Self {
        Self {
            field: Some(field),
            ..rule.into()
        }
    }
}

impl From<&'static str> for Fault {
    fn from(rule: &'static str) -> Self {
        Self {
            rule,
            field: None,
            minimum: None,
            maximum: None,
        }
    }
}

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(self.rule)?;
        if let Some(field) = self.field {
            write!(f, " ({field})")?;
        }
        Ok(())
    }
}

/// The top-level fields that a fault can name.
const FIELDS: [&str; 39] = [
    "id",
    "gen",
    "input",
    "state",
    "offered",
    "reply",
    "tool_choice",
    "max_output_tokens",
    "kind",
    "facts",
    "call",
    "status",
    "reason",
    "instructions",
    "timeout_ms",
    "ack",
    "paused",
    "review",
    "b",
    "mode",
    "mic",
    "talk_key",
    "up",
    "at",
    "note",
    "turns",
    "mods",
    "log",
    "game",
    "game_version",
    "mod_version",
    "save",
    "name",
    "tools",
    "voices",
    "fallback",
    "decision_model",
    "context_budget",
    "t",
];

/// Finds the field that keeps `object` from being a message. Serde's `error` may quote the app.
fn misshapen(object: &Value, error: &serde_json::Error) -> Fault {
    let error = error.to_string();
    let missing = |field: &&&str| error == format!("missing field `{field}`");
    if let Some(field) = FIELDS.iter().find(missing) {
        return Fault::at(field, "a required field is missing");
    }
    // Without the field at fault, the message reads or fails for another reason.
    let object = object.as_object().expect("a message is an object");
    let at_fault = |field: &&&str| {
        let rest = object.iter().filter(|(key, _)| key != *field);
        let rest: Map<_, _> = rest.map(|(k, v)| (k.clone(), v.clone())).collect();
        rest.len() < object.len()
            && Body::deserialize(Value::Object(rest))
                .map_or_else(|e| e.to_string() != error, |_| true)
    };
    // Every message needs its type, so only an unknown one is at fault.
    let unknown_type = error.starts_with("unknown variant");
    let mut fields = FIELDS.iter().filter(|field| **field != "t" || unknown_type);
    match fields.find(at_fault) {
        Some(field) => Fault::at(
            field,
            "this type of message does not have this field, or its value is wrong",
        ),
        None => "a message has only the fields of its type, with the right types".into(),
    }
}

// A plain JSON map would silently keep the last choice for each stage.
struct Fields;

impl<'de> serde::de::Visitor<'de> for Fields {
    type Value = (Map<String, Value>, Option<&'static str>);

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a message object")
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut object = Map::new();
        let mut duplicate = None;
        while let Some((key, value)) = map.next_entry::<String, Value>()? {
            if duplicate.is_none() && object.contains_key(&key) {
                duplicate = STAGES
                    .into_iter()
                    .chain(MODEL_SETTINGS)
                    .find(|field| *field == key);
            }
            object.insert(key, value);
        }
        Ok((object, duplicate))
    }
}

impl Message {
    /// Reads one line. An error names the rule the message breaks.
    pub fn parse(line: &str) -> Result<Self, Fault> {
        Self::parse_for(line, VERSION)
    }

    pub fn parse_for(line: &str, version: u64) -> Result<Self, Fault> {
        Self::parse_in_epoch(line, version, version, REPLY_CHARACTERS)
    }

    /// Even during a v1 epoch, a new greeting negotiates with the host's current reader.
    /// An exact `reply` has at most `longest` characters.
    pub fn parse_in_epoch(
        line: &str,
        reader: u64,
        version: u64,
        longest: usize,
    ) -> Result<Self, Fault> {
        if !matches!(reader, 1 | 2) || !matches!(version, 1 | 2) {
            return Err("unsupported reader version".into());
        }
        let mut decoder = serde_json::Deserializer::from_str(line);
        let (mut object, mut duplicate) = match decoder.deserialize_map(Fields) {
            Ok(fields) if decoder.end().is_ok() => fields,
            _ => return Err("a message is one JSON object".into()),
        };
        let mut number = |key: &str| object.remove(key).and_then(|value| value.as_u64());
        let (v, s) = (number("v"), number("s"));
        let e = object.remove("e");
        let (Some(v @ 1..), Some(s @ 1..), Some(Value::String(e))) = (v, s, e) else {
            // A message with an `s` and an epoch that BouBou could read lacks only this.
            return Err(Fault::at(
                "v",
                "the envelope needs v, e and s, with v and s from 1",
            ));
        };
        // Serde also accepts positional arrays for structs, objects for unit variants
        // and null for absent fields. The wire format has just one spelling of each.
        let kind = object.get("t").and_then(Value::as_str);
        let hello = kind == Some("hello");
        // A later version may reshape any field, so read only the envelope and the names
        // the refusal note shows. The welcome still echoes e, and a hello is always s 1.
        if hello && v > reader + 1 {
            if !token(&e) {
                return Err("e is 8 to 16 characters from 0-9a-z".into());
            }
            if s != 1 {
                return Err(Fault::at("s", "hello is always s 1"));
            }
            let body = Body::Hello(Box::new(Hello::newer(&object)));
            return Ok(Self { v, e, s, body });
        }
        let welcome = kind == Some("welcome");
        if !hello
            && object.get("review").is_some_and(|value| {
                !value.is_object()
                    || value.get("offered").is_some_and(Value::is_null)
                    || value.get("reply").is_some_and(Value::is_null)
                    || value.get("tool_choice").is_some_and(Value::is_null)
                    || value.get("max_output_tokens").is_some_and(Value::is_null)
            })
        {
            return Err(Fault::at(
                "review",
                "review must be an object without null fields",
            ));
        }
        if object.get("mic").is_some_and(|value| !value.is_object()) {
            return Err(Fault::at("mic", "mic must be an object, otherwise omit it"));
        }
        for key in ["context_budget", "ask_timeout", "long_reply"] {
            if welcome && object.get(key).is_some_and(|v| !v.is_object()) {
                return Err(Fault::at(
                    key,
                    "confirm this with an object, otherwise omit it",
                ));
            }
        }
        // Legacy greetings treat these as extensions.
        if hello && (reader == 1 || v == 1) {
            duplicate = None;
            for key in ["decision_model"].into_iter().chain(STAGES) {
                object.remove(key);
            }
        } else if hello && let Some(key) = duplicate {
            // Refuse the repeated field even if the last value would not parse.
            object.remove(key);
        }
        for key in STAGES {
            if hello && object.get(key).is_some_and(|value| !value.is_string()) {
                return Err(Fault::at(
                    key,
                    "name one model or backend, otherwise omit it",
                ));
            }
        }
        let flags = [
            "decision_turns",
            "silent_failure",
            "app_reply",
            "event_reply",
            "talk_key",
            "mic_state",
            "named_key",
            "turn_tool_choice",
            "exact_instructions",
            "app_reply_length",
            "rejections",
        ];
        let requests = ["ask_timeout", "long_reply", "voice_id"];
        if hello && (reader == 1 || v != 2) {
            let settings = ["review_offers", "tool_choice", "profiles"];
            for key in flags
                .into_iter()
                .chain(requests)
                .chain(settings)
                .chain(MODEL_SETTINGS)
            {
                object.remove(key);
            }
        }
        let id = |id: &Value| id.as_str().is_some_and(|id| !id.is_empty());
        if hello
            && !(object.get("profiles").is_none_or(|ids| {
                ids.as_array()
                    .is_some_and(|ids| !ids.is_empty() && ids.iter().all(id))
            }))
        {
            return Err(Fault::at(
                "profiles",
                "list one or more model IDs, otherwise omit it",
            ));
        }
        for key in requests {
            if hello && object.get(key).is_some_and(|flag| flag != true) {
                return Err(Fault::at(key, "request this with true, otherwise omit it"));
            }
        }
        let review = object.get("review").filter(|_| !hello);
        // Native settings reach Runtime even when malformed, so it can
        // answer the first hello with a field and the model's actual range.
        let native = hello && STAGES.iter().any(|key| object.contains_key(*key));
        for (field, limit) in [
            (
                "max_output_tokens",
                object.get("max_output_tokens").filter(|_| !native),
            ),
            (
                "review.max_output_tokens",
                review.and_then(|review| review.get("max_output_tokens")),
            ),
        ] {
            if limit.is_some_and(|limit| limit.as_u64().is_none_or(|limit| limit == 0)) {
                return Err(Fault {
                    minimum: Some(1),
                    ..Fault::at(field, "max_output_tokens is an integer of at least 1")
                });
            }
        }
        for key in flags {
            if (hello || welcome) && object.get(key).is_some_and(|flag| flag != true) {
                return Err(Fault::at(
                    key,
                    "request or confirm this with true, otherwise omit it",
                ));
            }
        }
        if (hello || welcome)
            && let Some(flag) = object.get("review_offers")
            && (flag != true
                || object.get("app_reply") != Some(&Value::Bool(true))
                || object.get("decision_turns") != Some(&Value::Bool(true)))
        {
            return Err("review_offers requires app_reply and native decision turns".into());
        }
        if (hello || welcome)
            && (object.contains_key("mic_state") || object.contains_key("named_key"))
            && !object.contains_key("talk_key")
        {
            return Err("mic_state and named_key require talk_key".into());
        }
        if (hello || welcome)
            && let Some(flag) = object.get("tool_choice")
            && (flag != true
                || !object.contains_key("app_reply")
                || object.get("decision_model").is_none_or(|v| v != "enabled"))
        {
            return Err(
                "tool_choice requires true, app_reply and an enabled decision model".into(),
            );
        }
        let has_decision = object.contains_key("decision_model");
        if has_decision && !object["decision_model"].is_string() {
            return Err("decision_model must be a string".into());
        }
        if hello {
            let (turns, fallback) = (
                object.contains_key("decision_turns"),
                object.contains_key("fallback"),
            );
            if turns && fallback
                || !turns && !fallback && !object.contains_key("silent_failure")
                || object
                    .get("fallback")
                    .is_some_and(|value| !value.is_object())
                || !object
                    .get("tools")
                    .and_then(Value::as_array)
                    .is_some_and(|tools| tools.iter().all(Value::is_object))
            {
                return Err(
                    "provide decision_turns, a fallback object or silent_failure, never the first two together, and a list of tools".into(),
                );
            }
        } else if let Some((key, _)) = object
            .iter()
            // Only an ask has timeout_ms, and a bad one gets an answer.
            .find(|(key, value)| value.is_null() && *key != "timeout_ms")
        {
            return Err(Fault {
                field: FIELDS.into_iter().find(|field| field == key),
                .."omit optional fields instead of sending null".into()
            });
        } else if let Some(key) = ["t", "tier", "mode", "status", "reason"]
            .into_iter()
            .find(|key| object.get(*key).is_some_and(|value| !value.is_string()))
        {
            return Err(Fault::at(
                key,
                "message types, tiers, modes, statuses and reasons are strings",
            ));
        } else if object
            .get("error")
            .is_some_and(|error| !error["code"].is_string())
        {
            return Err("codes are strings".into());
        }
        let object = Value::Object(object);
        let mut body = Body::deserialize(&object).map_err(|error| misshapen(&object, &error))?;
        if let Body::Hello(hello) = &mut body {
            hello.duplicate_setting = duplicate;
        }
        let message = Self { v, e, s, body };
        message.check(version, longest)?;
        Ok(message)
    }

    /// Rules beyond the shapes the types enforce. Size errors need a reply, so the link
    /// checks the content limit after parsing.
    fn check(&self, version: u64, longest: usize) -> Result<(), Fault> {
        let rule = |holds: bool, rule: &'static str| holds.then_some(()).ok_or(Fault::from(rule));
        let field = |holds: bool, field, rule| holds.then_some(()).ok_or(Fault::at(field, rule));
        rule(token(&self.e), "e is 8 to 16 characters from 0-9a-z")?;
        // A welcome with an error and a hello are read in every version.
        let error_welcome = matches!(&self.body, Body::Welcome(w) if w.error.is_some());
        let any_version = error_welcome || matches!(self.body, Body::Hello(_));
        field(
            any_version || self.v == version,
            "v",
            "message version must match the reader version",
        )?;
        let mut name = "max_output_tokens";
        let (limit, line) = match &self.body {
            Body::Turn(turn) => (turn.max_output_tokens, &turn.reply),
            Body::Event(event) => (event.max_output_tokens, &event.reply),
            Body::Ask(ask) => (ask.max_output_tokens, &None),
            Body::Status(Status {
                review: Some(review),
                ..
            }) => {
                name = "review.max_output_tokens";
                (review.max_output_tokens, &review.reply)
            }
            _ => (None, &None),
        };
        field(
            limit.is_none_or(|_| self.v == 2 && line.is_none()),
            name,
            "only a v2 message without an app reply can set max_output_tokens",
        )?;
        match &self.body {
            Body::Hello(hello) => {
                rule(
                    hello.decision_turns.is_none()
                        || hello.decision_model != Some(DecisionRequest::Enabled),
                    "decision turns use native selection",
                )?;
                field(self.s == 1, "s", "hello is always s 1")?;
                let names = [
                    &hello.game,
                    &hello.game_version,
                    &hello.mod_version,
                    &hello.save,
                    &hello.name,
                    &hello.instructions,
                ];
                rule(
                    names.iter().all(|name| !name.is_empty()),
                    "names and instructions are not empty",
                )?;
                rule(
                    hello
                        .voices
                        .iter()
                        .all(|(engine, voice)| !engine.is_empty() && !voice.is_empty()),
                    "each voice names an engine and a voice",
                )?;
                if let Some(fallback) = &hello.fallback {
                    for lines in [&fallback.no_answer, &fallback.refused] {
                        rule(
                            !lines.is_empty() && lines.iter().all(|line| !line.is_empty()),
                            "each fallback needs at least one non-empty line",
                        )?;
                    }
                }
                let mut names = HashSet::new();
                for tool in &hello.tools {
                    rule(
                        tool_name(&tool.name),
                        "a tool name is 1 to 64 of a-z, A-Z, 0-9, _ and -",
                    )?;
                    rule(names.insert(&tool.name), "tool names are unique")?;
                    rule(
                        !tool.description.is_empty() && !tool.description.contains(['\r', '\n']),
                        "a tool description is one line",
                    )?;
                    rule(
                        tool.parameters.get("type").and_then(Value::as_str) == Some("object")
                            && schema(&Value::Object(tool.parameters.clone())),
                        "tool parameters must be a JSON Schema of an object",
                    )?;
                }
                Ok(())
            }
            Body::Welcome(welcome) => {
                rule(token(&welcome.b), "b is 8 to 16 characters from 0-9a-z")?;
                rule(
                    welcome.decision_turns.is_none()
                        || welcome.decision_model == Some(DecisionStatus::Disabled),
                    "decision turns use native selection",
                )?;
                rule(!welcome.boubou.is_empty(), "boubou names a version")?;
                let stages = welcome.stages();
                let selected = stages.iter().any(|(_, model, _)| model.is_some());
                rule(
                    stages
                        .iter()
                        .all(|(_, model, backend)| model.is_some() == backend.is_some()),
                    "a stage names both its model and its backend",
                )?;
                rule(
                    welcome.decision_model.is_some() == (self.v == 2 && welcome.error.is_none()),
                    "only a successful v2 welcome carries decision_model",
                )?;
                rule(
                    (!selected
                        && welcome.decision_turns.is_none()
                        && welcome.silent_failure.is_none()
                        && welcome.app_reply.is_none()
                        && welcome.event_reply.is_none()
                        && welcome.talk_key.is_none()
                        && welcome.turn_tool_choice.is_none()
                        && welcome.context_budget.is_none()
                        && welcome.max_output_tokens.is_none()
                        && welcome.ask_timeout.is_none()
                        && welcome.exact_instructions.is_none()
                        && welcome.app_reply_length.is_none()
                        && welcome.long_reply.is_none()
                        && welcome.rejections.is_none()
                        && welcome.voice_id.is_none()
                        && welcome.profile.is_none())
                        || self.v == 2 && welcome.error.is_none(),
                    "only a successful v2 welcome can confirm capabilities",
                )?;
                rule(
                    welcome.voice_id.as_deref() != Some(""),
                    "voice_id names a voice",
                )?;
                rule(
                    welcome.profile.as_deref() != Some(""),
                    "profile names a model",
                )?;
                rule(
                    welcome.turn_tool_choice.is_none()
                        || welcome.decision_model != Some(DecisionStatus::Unavailable),
                    "an unavailable decision model leaves no tools to choose",
                )?;
                rule(
                    welcome.context_budget.is_none_or(|budget| {
                        (1..=budget.maximum_tokens).contains(&budget.total_tokens)
                    }),
                    "a context budget is between 1 and its maximum",
                )?;
                rule(
                    welcome.ask_timeout.is_none_or(|timeout| {
                        (1..=timeout.maximum_ms).contains(&timeout.default_ms)
                    }),
                    "a default ask timeout is between 1 and its maximum",
                )?;
                if let Some(error) = &welcome.error {
                    let ranged = error.code == Code::UnsupportedSetting;
                    let named = match error.code {
                        Code::UnsupportedSetting
                        | Code::InvalidRequest
                        | Code::UnsupportedBackend => error.field.is_some(),
                        Code::UnsupportedModel => true,
                        _ => error.field.is_none(),
                    };
                    rule(
                        named
                            && error.minimum.is_some() == ranged
                            && error.maximum.is_some() == ranged
                            && (self.v == 2 || error.field.is_none()),
                        "a v2 refusal of a field names it, and unsupported_setting also its range",
                    )?;
                }
                let ready = [welcome.voice.is_some(), welcome.text.is_some()];
                let fixed = [welcome.tier.is_some(), welcome.model.is_some()];
                match &welcome.error {
                    Some(error) => rule(
                        !error.fix.is_empty()
                            && !error.fix.contains(['\r', '\n'])
                            && !ready.into_iter().chain(fixed).any(|field| field),
                        "a welcome carries capabilities or an error, not both",
                    ),
                    None => rule(
                        ready == [true; 2]
                            && fixed == [!selected; 2]
                            && welcome.model.as_deref() != Some(""),
                        "a welcome is complete, with either fixed models or stages",
                    ),
                }
            }
            Body::Turn(turn) => {
                field(game_id(&turn.id), "id", "a game turn id is g1, g2, ...")?;
                field(
                    turn.r#gen >= 1,
                    "gen",
                    "a turn raises gen, so it is at least 1",
                )?;
                field(!turn.input.is_empty(), "input", "input is not empty")?;
                if let Some(choice) = &turn.tool_choice {
                    field(
                        self.v == 2 && turn.reply.is_none() && !turn.input.trim().is_empty(),
                        "tool_choice",
                        "a tool choice requires a v2 input with words and no app reply",
                    )?;
                    if let ToolChoice::Function(name) = choice {
                        field(
                            turn.offered.iter().any(|offer| offer.name() == name),
                            "tool_choice",
                            "choose an offered function",
                        )?;
                    }
                }
                if let Some(line) = &turn.reply {
                    field(
                        self.v == 2 && turn.offered.is_empty() && !turn.input.trim().is_empty(),
                        "reply",
                        "a typed app reply requires a v2 input with words and no offers",
                    )?;
                    reply_line("reply", line, longest)?;
                }
                flat("state", &turn.state)?;
                offered("offered", self.v, &turn.offered)
            }
            Body::Say(say) => {
                rule(turn_id(&say.turn), "a turn id is g1, b1, ...")?;
                rule(
                    say.heard.is_some() == say.turn.starts_with('b'),
                    "heard is on every say of a speech turn and on no other",
                )?;
                rule(
                    say.incomplete.is_none()
                        || self.v == 2 && say.done && say.incomplete == Some(true),
                    "only a final v2 say can be incomplete, as true",
                )
            }
            Body::Delivery(delivery) => rule(
                self.v == 2
                    && token(&delivery.b)
                    && turn_id(&delivery.turn)
                    && (1..self.s).contains(&delivery.say),
                "a v2 delivery identifies a boot, turn and earlier final say",
            ),
            Body::Act(act) => {
                rule(
                    !act.call.is_empty() && !act.name.is_empty(),
                    "act names its call",
                )?;
                rule(turn_id(&act.turn), "a turn id is g1, b1, ...")
            }
            Body::Result(outcome) => {
                field(!outcome.call.is_empty(), "call", "result names its call")?;
                field(
                    self.v == 2 || outcome.status != Ending::Silent,
                    "status",
                    "silent requires v2",
                )?;
                if let Some(reply) = &outcome.reply {
                    field(
                        self.v == 2 && matches!(outcome.status, Ending::Done | Ending::Failed),
                        "reply",
                        "only v2 done and failed results can supply a reply",
                    )?;
                    reply_line("reply", reply, longest)?;
                }
                let reason = outcome.reason.as_ref().map(|reason| !reason.is_empty());
                match outcome.status {
                    Ending::Started | Ending::Done | Ending::Silent => {
                        field(reason != Some(false), "reason", "a reason is not empty")
                    }
                    _ => field(reason == Some(true), "reason", "this result needs a reason"),
                }
            }
            Body::Cancel(cancel) => {
                field(cancel.r#gen >= 1, "gen", "cancel carries the raised gen")
            }
            Body::Event(event) => {
                field(game_id(&event.id), "id", "a game turn id is g1, g2, ...")?;
                field(
                    (1..=64).contains(&event.kind.len())
                        && event
                            .kind
                            .bytes()
                            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_')),
                    "kind",
                    "an event kind is 1 to 64 of a-z, 0-9 and _",
                )?;
                field(
                    event.call.as_ref().is_none_or(|call| !call.is_empty()),
                    "call",
                    "an event call is not empty",
                )?;
                if let Some(names) = &event.offered {
                    field(
                        self.v == 2
                            && event.call.is_none()
                            && event.reply.is_none()
                            && !names.is_empty(),
                        "offered",
                        "only a new v2 event without a reply can offer tools",
                    )?;
                    offered("offered", self.v, names)?;
                }
                if let Some(reply) = &event.reply {
                    field(self.v == 2, "reply", "only v2 events can supply a reply")?;
                    reply_line("reply", reply, longest)?;
                }
                flat("facts", &event.facts)
            }
            Body::Ask(ask) => {
                for (name, text) in [
                    ("id", &ask.id),
                    ("instructions", &ask.instructions),
                    ("input", &ask.input),
                ] {
                    let needs = "ask needs a non-empty id, instructions and input";
                    field(!text.is_empty(), name, needs)?;
                }
                field(
                    self.v == 2 || ask.timeout_ms.is_none(),
                    "timeout_ms",
                    "only a v2 ask can set its timeout",
                )
            }
            Body::Answer(answer) => {
                let (Answer::Done { id, .. }
                | Answer::Cancelled { id }
                | Answer::Failed { id, .. }) = answer;
                rule(!id.is_empty(), "answer needs a non-empty id")?;
                if let Answer::Failed {
                    reason,
                    field,
                    minimum,
                    maximum,
                    ..
                } = answer
                {
                    rule(
                        self.v == 2 || *reason != Failure::MaxOutputTokens,
                        "only a v2 answer can reach a token limit",
                    )?;
                    let invalid = *reason == Failure::Invalid;
                    rule(
                        field.is_some() == invalid
                            && minimum.is_some() == invalid
                            && maximum.is_some() == invalid
                            && (self.v == 2 || !invalid),
                        "only a v2 invalid answer names a field and its range",
                    )?;
                }
                Ok(())
            }
            Body::Status(status) => {
                if let Some(review) = &status.review {
                    field(
                        self.v == 2 && status.r#gen.is_some() && numbered(&review.turn, &['b']),
                        "review",
                        "a review belongs to an app's v2 status for a speech turn",
                    )?;
                    if let Some(names) = &review.offered {
                        field(
                            review.reply.is_none(),
                            "review.offered",
                            "only a model review can narrow offers",
                        )?;
                        offered("review.offered", self.v, names)?;
                    }
                    if let Some(line) = &review.reply {
                        field(
                            review.tool_choice.is_none(),
                            "review.tool_choice",
                            "a review can answer or choose a tool",
                        )?;
                        reply_line("review.reply", line, longest)?;
                    }
                }
                let boubou = [status.b.is_some(), status.mode.is_some()];
                let game = [
                    status.r#gen.is_some(),
                    status.paused.is_some(),
                    status.state.is_some(),
                    status.offered.is_some(),
                ];
                let shape = |fields: &[bool], all| fields.iter().all(|&field| field == all);
                if let Some(mic) = &status.mic {
                    rule(
                        self.v == 2 && status.b.is_some() && mic.key > 0,
                        "mic belongs to BouBou's v2 status and names a key message",
                    )?;
                }
                if let Some(button) = status.talk_key {
                    let named = match button {
                        Button::Key(code) => code & 0x7F != 0,
                        Button::Mouse(number) => (1..=5).contains(&number),
                    };
                    field(
                        self.v == 2 && status.b.is_none() && named,
                        "talk_key",
                        "talk_key belongs to an app's v2 status and names a key or a mouse button",
                    )?;
                }
                if shape(&boubou, true) && shape(&game, false) {
                    rule(token(status.b.as_ref().unwrap()), "b is a token")
                } else if shape(&boubou, false) && shape(&game, true) {
                    flat("state", status.state.as_ref().unwrap())?;
                    offered("offered", self.v, status.offered.as_ref().unwrap())
                } else {
                    let missing = ["gen", "paused", "state", "offered"].into_iter().zip(game);
                    Err(Fault {
                        field: missing
                            .filter(|_| shape(&boubou, false))
                            .find_map(|(field, sent)| (!sent).then_some(field)),
                        .."a status is BouBou's or the game's, whole".into()
                    })
                }
            }
            Body::Report(report) => {
                field(
                    report.turns.iter().all(|turn| turn_id(turn)),
                    "turns",
                    "report turns are turn ids",
                )?;
                let mods = &report.mods;
                field(
                    mods.len() <= 500
                        && mods.iter().enumerate().all(|(i, id)| {
                            (1..=100).contains(&id.chars().count()) && !mods[..i].contains(id)
                        }),
                    "mods",
                    "report mods are at most 500 unique ids of 1 to 100 characters",
                )?;
                field(
                    log_path(&report.log),
                    "log",
                    "report log is a relative path, with at most two ../ at its start",
                )
            }
            // A clock set back between the checks leaves `up` after `at`. No press matches that.
            Body::Key(key) => rule(
                self.v == 2 && key.up >= 1 && key.at >= 1,
                "a key report is v2, with both times from 1",
            ),
            Body::Rejected(rejected) => {
                let one_line = |text: &str| !text.is_empty() && !text.contains(['\r', '\n']);
                rule(
                    self.v == 2
                        && match (rejected.message, &rejected.turn) {
                            (Some(s), None) => s >= 1,
                            (None, Some(turn)) => numbered(turn, &['b']),
                            _ => false,
                        },
                    "a rejection is v2 and names one message or one speech turn",
                )?;
                rule(
                    one_line(&rejected.rule) && rejected.field.as_deref().is_none_or(one_line),
                    "a rejection has its rule on one line",
                )
            }
        }
    }
}

/// Compact JSON in ASCII: every character outside 0x20 to 0x7E other than line feed, carriage
/// return and tab becomes `\u` and four lowercase hex digits, a surrogate pair above U+FFFF.
pub fn ascii(value: &impl Serialize) -> String {
    struct Ascii;
    impl serde_json::ser::Formatter for Ascii {
        fn write_string_fragment<W: ?Sized + io::Write>(
            &mut self,
            writer: &mut W,
            fragment: &str,
        ) -> io::Result<()> {
            for c in fragment.chars() {
                if c.is_ascii() && c != '\x7f' {
                    writer.write_all(&[c as u8])?;
                } else {
                    for unit in c.encode_utf16(&mut [0; 2]) {
                        write!(writer, "\\u{unit:04x}")?;
                    }
                }
            }
            Ok(())
        }

        fn write_char_escape<W: ?Sized + io::Write>(
            &mut self,
            writer: &mut W,
            escape: CharEscape,
        ) -> io::Result<()> {
            match escape {
                CharEscape::Backspace => writer.write_all(b"\\u0008"),
                CharEscape::FormFeed => writer.write_all(b"\\u000c"),
                escape => serde_json::ser::CompactFormatter.write_char_escape(writer, escape),
            }
        }
    }
    let mut out = Vec::new();
    value
        .serialize(&mut serde_json::Serializer::with_formatter(&mut out, Ascii))
        .expect("protocol messages serialize");
    String::from_utf8(out).expect("ASCII")
}

fn token(text: &str) -> bool {
    (8..=16).contains(&text.len()) && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'z'))
}

fn reply_line(field: &'static str, line: &str, longest: usize) -> Result<(), Fault> {
    if line.chars().count() > longest {
        return Err(Fault {
            maximum: Some(longest as u64),
            ..Fault::at(field, "a reply has too many characters")
        });
    }
    if line.trim().is_empty()
        || line.contains(|c: char| {
            c.is_ascii_control() || matches!(c, '\u{85}' | '\u{2028}' | '\u{2029}')
        })
    {
        return Err(Fault::at(
            field,
            "a reply is one nonblank line without control characters",
        ));
    }
    Ok(())
}

/// A supported prefix followed by a number from 1.
fn numbered(text: &str, prefixes: &[char]) -> bool {
    text.strip_prefix(prefixes).is_some_and(|number| {
        !number.starts_with('0') && !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit())
    })
}

fn game_id(text: &str) -> bool {
    numbered(text, &['g'])
}

fn turn_id(text: &str) -> bool {
    numbered(text, &['g', 'b'])
}

/// A path like `../../console.txt`: names of `A-Za-z0-9_.-` that start with no dot, between `/`.
fn log_path(text: &str) -> bool {
    let mut rest = text;
    for _ in 0..2 {
        rest = rest.strip_prefix("../").unwrap_or(rest);
    }
    text.len() <= 100
        && rest.split('/').all(|name| {
            !name.starts_with('.')
                && !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
        })
}

fn flat(field: &'static str, facts: &Flat) -> Result<(), Fault> {
    if facts
        .values()
        .all(|value| value.is_string() || value.is_number() || value.is_boolean())
    {
        Ok(())
    } else {
        Err(Fault::at(field, "state and facts are flat"))
    }
}

fn tool_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn offered(field: &'static str, version: u64, offers: &[Offer]) -> Result<(), Fault> {
    let mut names = HashSet::new();
    for offer in offers {
        if !names.insert(offer.name()) {
            return Err(Fault::at(field, "each tool can be offered only once"));
        }
        if let Offer::Subset {
            name,
            parameter,
            values,
        } = offer
        {
            let mut seen = HashSet::new();
            if version != 2
                || !tool_name(name)
                || parameter.is_empty()
                || values.is_empty()
                || !values.iter().all(|v| !v.is_empty() && seen.insert(v))
            {
                return Err(Fault::at(
                    field,
                    "a restricted v2 offer needs a tool, parameter and distinct nonempty values",
                ));
            }
        }
    }
    Ok(())
}

/// A plain-name fragment: `^[A-Za-z_][-A-Za-z0-9._]*$` with no line break before the end.
fn anchor(name: &str) -> bool {
    name.bytes()
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

/// Whether `value` is a JSON Schema: the 2020-12 meta-schema's rule for each keyword's value.
/// Formats and regular expressions are left to the runner that reads the schema.
fn schema(value: &Value) -> bool {
    let Some(object) = value.as_object() else {
        return value.is_boolean();
    };
    let strings = |value: &Value| {
        value.as_array().is_some_and(|items| {
            items
                .iter()
                .enumerate()
                .all(|(i, item)| item.is_string() && !items[..i].contains(item))
        })
    };
    object
        .iter()
        .all(|(keyword, value)| match keyword.as_str() {
            "items"
            | "contains"
            | "additionalProperties"
            | "propertyNames"
            | "if"
            | "then"
            | "else"
            | "not"
            | "unevaluatedItems"
            | "unevaluatedProperties"
            | "contentSchema" => schema(value),
            "properties" | "patternProperties" | "dependentSchemas" | "$defs" | "definitions" => {
                value
                    .as_object()
                    .is_some_and(|map| map.values().all(schema))
            }
            "dependencies" => value
                .as_object()
                .is_some_and(|map| map.values().all(|value| schema(value) || strings(value))),
            "allOf" | "anyOf" | "oneOf" | "prefixItems" => value
                .as_array()
                .is_some_and(|items| !items.is_empty() && items.iter().all(schema)),
            "type" => {
                const TYPES: [&str; 7] = [
                    "array", "boolean", "integer", "null", "number", "object", "string",
                ];
                let simple =
                    |value: &Value| value.as_str().is_some_and(|name| TYPES.contains(&name));
                simple(value)
                    || (strings(value)
                        && value
                            .as_array()
                            .is_some_and(|items| !items.is_empty() && items.iter().all(simple)))
            }
            "required" => strings(value),
            "dependentRequired" => value
                .as_object()
                .is_some_and(|map| map.values().all(strings)),
            "enum" | "examples" => value.is_array(),
            // A JSON Schema integer is any whole number, including 10.0 and 1e20.
            "minLength" | "maxLength" | "minItems" | "maxItems" | "minProperties"
            | "maxProperties" | "minContains" | "maxContains" => value
                .as_f64()
                .is_some_and(|count| count >= 0.0 && count.fract() == 0.0),
            "minimum" | "maximum" | "exclusiveMinimum" | "exclusiveMaximum" => value.is_number(),
            "multipleOf" => value.as_f64().is_some_and(|step| step > 0.0),
            "uniqueItems" | "deprecated" | "readOnly" | "writeOnly" => value.is_boolean(),
            "$vocabulary" => value
                .as_object()
                .is_some_and(|map| map.values().all(Value::is_boolean)),
            // A base URI with at most an empty fragment. As with `anchor`, a trailing line
            // break after `#` is refused, though Python's `$` would let it through.
            "$id" => value.as_str().is_some_and(|id| match id.split_once('#') {
                Some((_, fragment)) => fragment.is_empty(),
                None => true,
            }),
            "$anchor" | "$dynamicAnchor" | "$recursiveAnchor" => value.as_str().is_some_and(anchor),
            "title" | "description" | "pattern" | "format" | "$comment" | "$schema" | "$ref"
            | "$dynamicRef" | "$recursiveRef" | "contentEncoding" | "contentMediaType" => {
                value.is_string()
            }
            _ => true,
        })
}

#[cfg(test)]
mod tests;
