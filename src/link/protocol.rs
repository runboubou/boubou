//! Protocol v1 of the game link: its messages, the rules each must pass, and the ASCII JSON both
//! files carry. Its text, JSON Schemas and test vectors live with the game's side; `vectors/` is a
//! pinned copy of the vectors, which the tests replay.

use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Map, Value, ser::CharEscape};
use std::{collections::BTreeMap, io};

/// The protocol version this side speaks.
pub const VERSION: u64 = 1;

/// Game facts: a flat object of strings, numbers and booleans.
pub type Flat = BTreeMap<String, Value>;

#[derive(Clone, Debug, PartialEq)]
pub struct Message {
    pub v: u64,
    pub e: String,
    pub s: u64,
    pub body: Body,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Body {
    Hello(Box<Hello>),
    Welcome(Welcome),
    Turn(Turn),
    Say(Say),
    Act(Act),
    Result(Outcome),
    Cancel(Cancel),
    Event(Event),
    Memory(Memory),
    Status(Status),
    Report(Report),
}

/// Readers ignore the fields a later version adds, so this one alone accepts unknown fields.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Hello {
    pub game: String,
    pub game_version: String,
    pub mod_version: String,
    pub save: String,
    pub player: String,
    pub card: Card,
    pub world: String,
    pub actions: Vec<Action>,
    pub memory: Memory,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Card {
    pub v: u64,
    pub id: String,
    pub name: String,
    pub voices: BTreeMap<String, String>,
    pub background: String,
    pub style: String,
    pub boundaries: String,
    pub fallback: Fallback,
}

/// Lines by situation, used in turn.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fallback {
    pub no_answer: Vec<String>,
    pub refused: Vec<String>,
    pub coming_home: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Action {
    pub name: String,
    pub description: String,
    /// The JSON Schema of the arguments.
    pub args: Map<String, Value>,
    pub tier: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Memory {
    pub summary: String,
    pub facts: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Welcome {
    pub b: String,
    pub boubou: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub voice: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tier: Option<Tier>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<Refusal>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum Tier {
    T1,
    T2,
    T3,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Refusal {
    pub code: Code,
    pub fix: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Code {
    UpdateMod,
    UpdateBoubou,
    NotReady,
    UnsupportedModel,
    BelowMinimum,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Turn {
    pub id: String,
    pub r#gen: u64,
    pub input: String,
    pub state: Flat,
    pub offered: Vec<String>,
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
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ending {
    Started,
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
    pub kind: Kind,
    pub facts: Flat,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    ComingHome,
    ActionDone,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub r#gen: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paused: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<Flat>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offered: Option<Vec<String>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Idle,
    Listening,
    Thinking,
    Speaking,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Report {
    pub note: String,
    pub turns: Vec<String>,
    pub mods: Vec<String>,
    pub log: String,
}

impl Message {
    /// Reads one line. An error names the rule the message breaks.
    pub fn parse(line: &str) -> Result<Self, String> {
        let mut object: Map<String, Value> =
            serde_json::from_str(line).map_err(|error| error.to_string())?;
        let mut number = |key: &str| object.remove(key).and_then(|value| value.as_u64());
        let (v, s) = (number("v"), number("s"));
        let e = object.remove("e");
        let (Some(v @ 1..), Some(s @ 1..), Some(Value::String(e))) = (v, s, e) else {
            return Err("the envelope needs v, e and s, with v and s from 1".into());
        };
        let body: Body =
            serde_json::from_value(Value::Object(object)).map_err(|error| error.to_string())?;
        let message = Self { v, e, s, body };
        message.check()?;
        Ok(message)
    }

    /// The rules the schemas add to the shapes the types already enforce.
    fn check(&self) -> Result<(), String> {
        let rule = |holds: bool, rule: &str| if holds { Ok(()) } else { Err(rule.to_owned()) };
        rule(token(&self.e), "e is 8 to 16 characters from 0-9a-z")?;
        // A welcome with an error and a hello are read in every version; the rest are v 1.
        let error_welcome = matches!(&self.body, Body::Welcome(w) if w.error.is_some());
        let any_version = error_welcome || matches!(self.body, Body::Hello(_));
        rule(any_version || self.v == VERSION, "this message is v 1")?;
        match &self.body {
            Body::Hello(hello) => {
                rule(self.s == 1, "hello is always s 1")?;
                let names = [
                    &hello.game,
                    &hello.game_version,
                    &hello.mod_version,
                    &hello.save,
                ];
                rule(
                    names.iter().all(|name| !name.is_empty()),
                    "names are not empty",
                )?;
                let card = &hello.card;
                let texts = [&card.name, &card.background, &card.style, &card.boundaries];
                let lines = [
                    &card.fallback.no_answer,
                    &card.fallback.refused,
                    &card.fallback.coming_home,
                ];
                rule(
                    card.v == 1
                        && !card.id.is_empty()
                        && card
                            .id
                            .bytes()
                            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_'))
                        && texts.iter().all(|text| !text.is_empty())
                        && card.voices.values().all(|voice| !voice.is_empty())
                        && lines
                            .iter()
                            .all(|lines| !lines.is_empty() && lines.iter().all(|l| !l.is_empty())),
                    "the card follows its schema",
                )?;
                for action in &hello.actions {
                    rule(
                        (1..=64).contains(&action.name.len())
                            && action
                                .name
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'),
                        "an action's name is 1 to 64 of a-z, A-Z, 0-9, _ and -",
                    )?;
                    rule(
                        !action.description.is_empty()
                            && !action.description.contains(['\r', '\n']),
                        "an action's description is one line",
                    )?;
                    let args = Value::Object(action.args.clone());
                    rule(
                        action.args.get("type") == Some(&Value::from("object")) && schema(&args),
                        "an action's args is a JSON Schema of an object",
                    )?;
                    rule(action.tier == 2, "actions are tier 2")?;
                }
                memory(&hello.memory)
            }
            Body::Welcome(welcome) => {
                rule(token(&welcome.b), "b is 8 to 16 characters from 0-9a-z")?;
                rule(!welcome.boubou.is_empty(), "boubou names a version")?;
                let ready = [
                    welcome.voice.is_some(),
                    welcome.text.is_some(),
                    welcome.tier.is_some(),
                    welcome
                        .model
                        .as_ref()
                        .is_some_and(|model| !model.is_empty()),
                ];
                match &welcome.error {
                    Some(error) => rule(
                        !error.fix.is_empty() && !ready.iter().any(|&field| field),
                        "a welcome carries capabilities or an error, not both",
                    ),
                    None => rule(ready.iter().all(|&field| field), "a welcome is complete"),
                }
            }
            Body::Turn(turn) => {
                rule(game_id(&turn.id), "a game turn id is g1, g2, ...")?;
                rule(turn.r#gen >= 1, "a turn raises gen, so it is at least 1")?;
                rule(!turn.input.is_empty(), "input is not empty")?;
                flat(&turn.state)?;
                offered(&turn.offered)
            }
            Body::Say(say) => {
                rule(turn_id(&say.turn), "a turn id is g1, b1, ...")?;
                rule(
                    say.heard.is_some() == say.turn.starts_with('b'),
                    "heard is on every say of a speech turn and on no other",
                )
            }
            Body::Act(act) => {
                rule(
                    !act.call.is_empty() && !act.name.is_empty(),
                    "act names its call",
                )?;
                rule(turn_id(&act.turn), "a turn id is g1, b1, ...")
            }
            Body::Result(outcome) => {
                rule(!outcome.call.is_empty(), "result names its call")?;
                let reason = outcome.reason.as_ref().map(|reason| !reason.is_empty());
                match outcome.status {
                    Ending::Started | Ending::Done => {
                        rule(reason != Some(false), "a reason is not empty")
                    }
                    _ => rule(reason == Some(true), "this result needs a reason"),
                }
            }
            Body::Cancel(cancel) => rule(cancel.r#gen >= 1, "cancel carries the raised gen"),
            Body::Event(event) => {
                rule(game_id(&event.id), "a game turn id is g1, g2, ...")?;
                flat(&event.facts)?;
                let facts = &event.facts;
                match event.kind {
                    Kind::ComingHome => rule(
                        event.call.is_none()
                            && facts
                                .get("hours")
                                .and_then(Value::as_f64)
                                .is_some_and(|hours| hours > 0.0)
                            && facts.get("last_line").is_some_and(Value::is_string),
                        "coming_home has hours and last_line, and no call",
                    ),
                    Kind::ActionDone => rule(
                        event.call.as_ref().is_some_and(|call| !call.is_empty())
                            && match facts.get("status").and_then(Value::as_str) {
                                Some("done") => facts.get("reason").is_none_or(Value::is_string),
                                Some("failed") => facts.get("reason").is_some_and(Value::is_string),
                                _ => false,
                            },
                        "action_done has its call and status, and a reason if it failed",
                    ),
                }
            }
            Body::Memory(memory) => self::memory(memory),
            Body::Status(status) => {
                let boubou = [status.b.is_some(), status.mode.is_some()];
                let game = [
                    status.r#gen.is_some(),
                    status.paused.is_some(),
                    status.state.is_some(),
                    status.offered.is_some(),
                ];
                let shape = |fields: &[bool], all| fields.iter().all(|&field| field == all);
                if shape(&boubou, true) && shape(&game, false) {
                    rule(token(status.b.as_ref().unwrap()), "b is a token")
                } else if shape(&boubou, false) && shape(&game, true) {
                    flat(status.state.as_ref().unwrap())?;
                    offered(status.offered.as_ref().unwrap())
                } else {
                    Err("a status is BouBou's or the game's, whole".into())
                }
            }
            Body::Report(report) => {
                rule(
                    report.turns.iter().all(|turn| turn_id(turn)),
                    "report turns are turn ids",
                )?;
                let mods = &report.mods;
                rule(
                    mods.len() <= 500
                        && mods.iter().enumerate().all(|(i, id)| {
                            (1..=100).contains(&id.chars().count()) && !mods[..i].contains(id)
                        }),
                    "report mods are at most 500 unique ids of 1 to 100 characters",
                )?;
                rule(
                    log_path(&report.log),
                    "report log is a relative path, with at most two ../ at its start",
                )
            }
        }
    }
}

impl Serialize for Message {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Wire<'a> {
            v: u64,
            e: &'a str,
            s: u64,
            #[serde(flatten)]
            body: &'a Body,
        }
        let (v, e, s, body) = (self.v, &self.e, self.s, &self.body);
        Wire { v, e, s, body }.serialize(serializer)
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

/// `g` or `b` followed by a number from 1.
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

fn flat(facts: &Flat) -> Result<(), String> {
    if facts
        .values()
        .all(|value| value.is_string() || value.is_number() || value.is_boolean())
    {
        Ok(())
    } else {
        Err("state and facts are flat".into())
    }
}

fn offered(names: &[String]) -> Result<(), String> {
    let unique = names
        .iter()
        .enumerate()
        .all(|(i, name)| !names[..i].contains(name));
    if names.len() <= 8 && unique {
        Ok(())
    } else {
        Err("at most 8 offered actions, each once".into())
    }
}

fn memory(memory: &Memory) -> Result<(), String> {
    if memory.summary.chars().count() <= 500
        && memory.facts.len() <= 50
        && memory
            .facts
            .iter()
            .all(|fact| (1..=160).contains(&fact.chars().count()))
    {
        Ok(())
    } else {
        Err("memory keeps a summary of at most 500 characters and 50 facts of 160".into())
    }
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
            "properties" | "patternProperties" | "dependentSchemas" | "$defs" => value
                .as_object()
                .is_some_and(|map| map.values().all(schema)),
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
            "minLength" | "maxLength" | "minItems" | "maxItems" | "minProperties"
            | "maxProperties" | "minContains" | "maxContains" => value.is_u64(),
            "minimum" | "maximum" | "exclusiveMinimum" | "exclusiveMaximum" => value.is_number(),
            "multipleOf" => value.as_f64().is_some_and(|step| step > 0.0),
            "uniqueItems" | "deprecated" | "readOnly" | "writeOnly" => value.is_boolean(),
            "title" | "description" | "pattern" | "format" | "$comment" | "$id" | "$schema"
            | "$ref" | "$anchor" | "$dynamicRef" | "$dynamicAnchor" | "contentEncoding"
            | "contentMediaType" => value.is_string(),
            _ => true,
        })
}
